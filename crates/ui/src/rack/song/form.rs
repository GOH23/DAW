//! A score is a sequence of sections with budgets measured in bars.
//! Text, breaths, requested instrumental breaks and the seed drive the timeline.
use super::{
    Style, Voice, lyrics,
    words::{Reader, Syllable},
};
use anyhow::{Context, Result, bail, ensure};
use native_audio::audio::singing::Score;
use serde_json::{Value, json};
use std::collections::HashMap;

pub(super) const MAX_BARS: u32 = 512;
pub(super) const LAYERS: [&str; 6] = ["drums", "perc", "bass", "keys", "lead", "pad"];
pub(super) struct Dice(pub u32);
impl Dice {
    pub fn draw(&mut self, n: u32) -> u32 {
        self.0 = self.0.wrapping_add(0x9e3779b9);
        let mut x = self.0;
        x = (x ^ (x >> 16)).wrapping_mul(0x21f0aaad);
        x = (x ^ (x >> 15)).wrapping_mul(0x735a2d97);
        (x ^ (x >> 15)) % n
    }
}
#[derive(Default)]
struct Part {
    name: String,
    length: Option<u32>,
    energy: Option<u8>,
    harmony: Option<bool>,
    layers: Option<u8>,
    chords: Vec<i32>,
    lines: Vec<Line>,
}
struct Line {
    syllables: Vec<Syllable>,
    bars: u32,
    source: usize,
}
impl Part {
    fn parse(header: &str) -> Result<Self> {
        let mut part = Self::default();
        for word in header.split_whitespace() {
            let Some((key, value)) = word.split_once('=') else {
                if !part.name.is_empty() {
                    part.name.push(' ');
                }
                part.name.push_str(word);
                continue;
            };
            match key {
                "energy" => {
                    let e = value.parse::<u8>()?;
                    ensure!(e <= 100, "Энергия от 0 до 100");
                    part.energy = Some(e);
                }
                "bars" => {
                    let n = value.parse()?;
                    ensure!(
                        (1..=MAX_BARS).contains(&n),
                        "Длина секции от 1 до {MAX_BARS}"
                    );
                    part.length = Some(n);
                }
                "harmony" => {
                    part.harmony = Some(match value {
                        "on" => true,
                        "off" => false,
                        _ => bail!("harmony=on или harmony=off"),
                    })
                }
                "layers" => {
                    let mut mask = 0;
                    for name in value.split(',') {
                        let bit = LAYERS
                            .iter()
                            .position(|&s| s == name)
                            .with_context(|| format!("Нет партии {name}"))?;
                        mask |= 1 << bit;
                    }
                    part.layers = Some(mask);
                }
                "chords" => {
                    for degree in value.split(',') {
                        let d = degree.parse::<i32>()?;
                        ensure!((1..=7).contains(&d), "Укажите ступени от 1 до 7");
                        part.chords.push(d - 1);
                    }
                }
                _ => bail!("Неизвестный параметр секции {key}"),
            }
        }
        ensure!(
            !part.name.is_empty() && part.name.len() <= 96,
            "Укажите название секции"
        );
        Ok(part)
    }
    fn needed(&self) -> u32 {
        self.lines.iter().map(|l| l.bars).sum()
    }
}
pub(super) struct Measure {
    pub degree: i32,
    pub energy: u8,
    pub layers: u8,
    pub local: u32,
    pub remaining: u32,
    pub groove: u32,
    pub vowels: u16,
    pub singing: bool,
}
pub(super) struct Entry {
    pub at: u32,
    pub length: u32,
    pub source: usize,
    pub harmony: bool,
    pub energy: u8,
}
pub(super) struct Form {
    pub measures: Vec<Measure>,
    pub entries: Vec<Entry>,
    pub sections: Vec<Value>,
    pub transitions: Vec<u32>,
    pub scores: Vec<Score>,
}

fn read(text: &str, voice: Option<Voice>, bpm: u16, rng: &mut Dice) -> Result<Vec<Part>> {
    ensure!(text.len() <= 65536, "Текст превышает 64 КиБ");
    let mut parts: Vec<Part> = vec![];
    let mut reader = voice.map(Reader::new);
    let mut boundary = true;
    let mut explicit = false;
    let mut group = 3 + rng.draw(4);
    let mut used = 0;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            boundary = true;
            continue;
        }
        if line.starts_with('[') {
            ensure!(
                line.ends_with(']'),
                "Закройте скобку в строке {}",
                index + 1
            );
            let section = Part::parse(&line[1..line.len() - 1])
                .with_context(|| format!("Секция в строке {}", index + 1))?;
            parts.push(section);
            explicit = true;
            boundary = false;
            ensure!(parts.len() <= MAX_BARS as usize, "Слишком много секций");
            continue;
        }
        let syllables = reader
            .as_mut()
            .context("Укажите язык вокала")?
            .line(line)
            .with_context(|| format!("Строка {}", index + 1))?;
        let manual = syllables.iter().any(|s| s.manual.is_some());
        ensure!(
            !manual || syllables.len() <= 16,
            "Разбейте строку {} с ручными нотами на фразы до 16 слогов",
            index + 1
        );
        let capacity = if manual {
            16
        } else if bpm >= 160 {
            10
        } else {
            12
        };
        let count = syllables.len().div_ceil(capacity);
        for chunk in syllables.chunks(syllables.len().div_ceil(count)) {
            if parts.is_empty()
                || (!explicit && (boundary || parts.last().unwrap().lines.len() >= group as usize))
            {
                parts.push(Part {
                    name: format!("Part {}", parts.len() + 1),
                    ..Default::default()
                });
                group = 3 + rng.draw(4);
            }
            boundary = false;
            let one = chunk.len() <= if bpm >= 160 { 4 } else { 5 }
                && chunk
                    .iter()
                    .all(|s| s.manual.is_none_or(|(_, _, e)| e <= 16));
            let bars = if one { 1 } else { 2 };
            used += bars;
            ensure!(used <= MAX_BARS, "Текст занимает больше {MAX_BARS} тактов");
            parts.last_mut().unwrap().lines.push(Line {
                syllables: chunk.to_vec(),
                bars,
                source: index + 1,
            });
        }
    }
    ensure!(voice.is_none() || used > 0, "Введите слова песни");
    Ok(parts)
}

// Prefer smooth bass movement and common chord tones, but let tension build
// towards the end of a phrase. Repeated section names recall the same harmony.
fn next_chord(previous: i32, rng: &mut Dice) -> i32 {
    let mut best = (0, 0);
    for d in 0i32..7 {
        let dist = (d - previous).rem_euclid(7);
        let score = match dist {
            0 => 0,
            2 | 5 => 34,
            3 | 4 => 40,
            _ => 26,
        } + rng.draw(72);
        let value = if d == 1 { score / 2 } else { score };
        if value > best.0 {
            best = (value, d);
        }
    }
    best.1
}
fn intensity(name: &str, prior: u8, rng: &mut Dice) -> u8 {
    let n = name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|s| n.contains(s));
    let base = if has(&["pre-", "prechorus", "build", "разгон"]) {
        63
    } else if has(&["chorus", "drop", "hook", "припев", "дроп"]) {
        87
    } else if has(&["intro", "outro", "break", "вступ", "финал"]) {
        20
    } else if has(&["verse", "куплет"]) {
        46
    } else if prior > 66 {
        25 + rng.draw(25)
    } else {
        58 + rng.draw(29)
    };
    (base + rng.draw(14)).min(100) as u8
}
fn texture(e: u8, rng: &mut Dice) -> u8 {
    let mut mask = 0;
    for i in 0..6 {
        let chance = match i {
            0 => e as u32 + 28,
            1 => e as u32 + 12,
            2 => e as u32 + 36,
            3 => 81,
            4 => 54 + e as u32 / 3,
            _ => 75,
        };
        if rng.draw(100) < chance {
            mask |= 1 << i;
        }
    }
    if e >= 72 {
        mask |= 7;
    }
    if mask & 56 == 0 {
        mask |= 32;
    }
    mask
}

impl Form {
    pub fn compose(
        text: &str,
        voice: Option<Voice>,
        requested: Option<u32>,
        bpm: u16,
        root: u8,
        seed: u32,
        style: Style,
    ) -> Result<Self> {
        let mut rng = Dice(seed);
        let mut parts = read(text, voice, bpm, &mut rng)?;
        let mut lengths = Vec::new();
        for part in &parts {
            let need = part.needed();
            let n = part.length.unwrap_or_else(|| need.max(2));
            ensure!(
                n >= need,
                "Секции «{}» нужно минимум {need} тактов",
                part.name
            );
            lengths.push(n);
        }
        let minimum = lengths.iter().sum::<u32>();
        let fixed = text.lines().any(|line| line.trim_start().starts_with('['));
        let total = requested.unwrap_or_else(|| {
            if fixed {
                minimum
            } else {
                (minimum + minimum / 4 + 4)
                    .max(32)
                    .next_multiple_of(2)
                    .min(MAX_BARS)
            }
        });
        ensure!(
            (1..=MAX_BARS).contains(&total),
            "Длина от 1 до {MAX_BARS} тактов"
        );
        ensure!(
            total >= minimum,
            "В тексте минимум {minimum} тактов. Увеличьте длину или включите авто"
        );
        let mut extra = total - minimum;
        // An unmarked instrumental has no predefined sections. Divide its budget
        // into independently voiced stretches with related rhythmic material.
        if parts.is_empty() {
            while extra > 0 {
                let n = if extra <= 10 {
                    extra
                } else {
                    4 + 2 * rng.draw(4)
                };
                parts.push(Part {
                    name: format!("Instrumental {}", parts.len() + 1),
                    ..Default::default()
                });
                lengths.push(n);
                extra -= n;
            }
        }
        let mut gaps = vec![0; parts.len() + 1];
        while extra > 0 {
            let slot = rng.draw(gaps.len() as u32) as usize;
            let count = extra.min(2 + 2 * rng.draw(2));
            gaps[slot] += count;
            extra -= count;
        }
        let mut flow = vec![];
        for (i, (part, n)) in parts.into_iter().zip(lengths).enumerate() {
            if gaps[i] > 0 {
                flow.push((
                    Part {
                        name: if i == 0 {
                            "Intro".into()
                        } else {
                            format!("Interlude {i}")
                        },
                        ..Default::default()
                    },
                    gaps[i],
                ));
            }
            flow.push((part, n));
        }
        if *gaps.last().unwrap() > 0 {
            flow.push((
                Part {
                    name: "Outro".into(),
                    ..Default::default()
                },
                *gaps.last().unwrap(),
            ));
        }
        let mut form = Form {
            measures: vec![],
            entries: vec![],
            sections: vec![],
            transitions: vec![],
            scores: vec![],
        };
        let mut previous = 0;
        let mut prior = 0;
        let mut themes = HashMap::new();
        let mut hooks = HashMap::new();
        for (part, length) in flow {
            let start = form.measures.len() as u32;
            let energy = part
                .energy
                .unwrap_or_else(|| intensity(&part.name, prior, &mut rng));
            let layers = part.layers.unwrap_or_else(|| texture(energy, &mut rng));
            let groove = *themes
                .entry(part.name.clone())
                .or_insert_with(|| rng.draw(u32::MAX));
            let mut harmonic = Dice(groove);
            if start > 0
                && energy > prior + 16
                && form.transitions.last().is_none_or(|&b| start >= b + 2)
            {
                form.transitions.push(start);
            }
            let mut chords = vec![];
            for local in 0..length {
                let degree = if !part.chords.is_empty() {
                    part.chords[local as usize % part.chords.len()]
                } else if start + local == total - 1 || start + local == 0 {
                    0
                } else if local == 0 {
                    [0, 2, 3, 5][harmonic.draw(4) as usize]
                } else if local % 2 == 1 && harmonic.draw(100) > u32::from(energy) {
                    previous
                } else {
                    next_chord(previous, &mut harmonic)
                };
                previous = degree;
                chords.push(degree + 1);
                let rise = if length > 1 {
                    (local as i32 * 12 / (length as i32 - 1)) - 6
                } else {
                    0
                };
                let level = (i32::from(energy) + rise + rng.draw(7) as i32 - 3).clamp(0, 100) as u8;
                form.measures.push(Measure {
                    degree,
                    energy: level,
                    layers,
                    local,
                    remaining: length - local,
                    groove,
                    vowels: 0,
                    singing: false,
                });
            }
            let double = part.harmony.unwrap_or(energy >= 74);
            form.sections.push(json!({"bar":start+1,"name":part.name,"bars":length,"energy":energy,
                "chords":chords,"harmony":double&&!part.lines.is_empty(),
                "layers":LAYERS.iter().enumerate().filter_map(|(i,&s)|(layers&(1<<i)!=0).then_some(s)).collect::<Vec<_>>()}));
            let mut slack = length - part.needed();
            let mut at = start;
            let n = part.lines.len();
            for (i, line) in part.lines.into_iter().enumerate() {
                if slack > 0 && rng.draw(3) == 0 {
                    at += 1;
                    slack -= 1;
                }
                let measures = &mut form.measures[at as usize..(at + line.bars) as usize];
                let key = line
                    .syllables
                    .iter()
                    .map(|s| s.phones.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let phrase_seed = *hooks.entry(key).or_insert_with(|| rng.draw(u32::MAX));
                let score = lyrics::sing(
                    &line.syllables,
                    measures,
                    root,
                    bpm,
                    voice.unwrap(),
                    phrase_seed,
                    style,
                )
                .with_context(|| format!("Строка {}", line.source))?;
                for m in &mut *measures {
                    m.singing = true;
                }
                for note in &score.notes {
                    let step = note.start / 240;
                    measures[step as usize / 16].vowels |= 1 << (step % 16);
                }
                form.entries.push(Entry {
                    at,
                    length: line.bars,
                    source: line.source,
                    harmony: double,
                    energy: measures[0].energy,
                });
                form.scores.push(score);
                at += line.bars;
                if i + 1 < n && slack > 0 {
                    let gap = slack / (n - i) as u32;
                    at += gap;
                    slack -= gap;
                }
            }
            prior = energy;
        }
        Ok(form)
    }
}
