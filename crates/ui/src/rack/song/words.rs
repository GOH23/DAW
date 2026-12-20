//! Translate ordinary lyrics or the explicit R8 note syntax into singable units.
use super::{Voice, lyrics::language};
use anyhow::{Context, Result, bail, ensure};
use native_audio::singer::pickup;
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub(super) struct Syllable {
    pub text: String,
    pub phones: String,
    pub accent: bool,
    pub manual: Option<(u8, u64, u64)>,
}
impl Syllable {
    fn new(text: &str, phones: String, accent: bool) -> Self {
        Self {
            text: text.into(),
            phones,
            accent,
            manual: None,
        }
    }
}
pub(super) struct Reader {
    voice: Voice,
    dictionary: Option<HashMap<String, String>>,
}

impl Reader {
    pub fn new(voice: Voice) -> Self {
        Self {
            voice,
            dictionary: None,
        }
    }
    pub fn line(&mut self, line: &str) -> Result<Vec<Syllable>> {
        let mut out = vec![];
        if line.contains('=') {
            for token in line.split_whitespace() {
                let (word, manual) = token
                    .split_once('@')
                    .map_or((token, None), |(w, n)| (w, Some(n)));
                let (label, phones) = word.split_once('=').context("Нужны слоги текст=фонемы")?;
                let mut syllable = Syllable::new(label, phones.into(), false);
                if let Some(spec) = manual {
                    let v: Vec<_> = spec.split(',').collect();
                    ensure!(v.len() == 3, "Укажите @MIDI,начало,конец");
                    let (key, start, end) = (v[0].parse()?, v[1].parse()?, v[2].parse()?);
                    ensure!(
                        (42..=84).contains(&key) && start >= 1 && start < end && end <= 32,
                        "Проверьте ноту {label}"
                    );
                    syllable.manual = Some((key, start, end));
                }
                out.push(syllable);
            }
        } else if self.voice == Voice::Ja {
            out = kana(line)?;
        } else {
            let mut prefix = String::new();
            let normalized = line.replace('’', "'");
            for w in normalized
                .split(|c: char| !(c.is_alphabetic() || c == '\u{301}' || c == '\''))
                .filter(|w| !w.is_empty())
            {
                let word = w.trim_matches('\'').to_lowercase();
                if word.is_empty() {
                    continue;
                }
                let mut units = match self.voice {
                    Voice::En => self.english(&word)?,
                    _ => {
                        prefix.push_str(&word);
                        let units = spell(&prefix, self.voice)?;
                        if !units.is_empty() {
                            prefix.clear();
                        }
                        units
                    }
                };
                out.append(&mut units);
            }
            ensure!(prefix.is_empty(), "Нет гласной в «{prefix}»");
        }
        ensure!(!out.is_empty(), "Пустая вокальная строка");
        for s in &out {
            ensure!(
                !s.text.is_empty() && s.text.len() <= 96 && s.phones.len() <= 32,
                "Проверьте слог {}",
                s.text
            );
            pickup(&s.phones, language(self.voice))?;
        }
        Ok(out)
    }
    fn english(&mut self, word: &str) -> Result<Vec<Syllable>> {
        if self.dictionary.is_none() {
            let installed = native_audio::CMUDICT.path(&studio_control::home()?);
            let file = if installed.is_file() {
                installed
            } else {
                std::env::current_exe()?.with_file_name("cmudict.dict")
            };
            ensure!(
                file.metadata()
                    .is_ok_and(|m| m.is_file() && m.len() < 16 << 20),
                "Установите английский словарь через daw model install cmudict"
            );
            let dict=std::fs::read_to_string(file).context("Для обычного английского текста нужен models/cmudict.dict или ввод слогов текст=фонемы")?;
            self.dictionary = Some(
                dict.lines()
                    .filter_map(|line| {
                        let (w, s) = line.split_once(' ')?;
                        Some((w.into(), s.split('#').next()?.trim().to_ascii_lowercase()))
                    })
                    .collect(),
            );
        }
        let phones = self
            .dictionary
            .as_ref()
            .unwrap()
            .get(word)
            .with_context(|| {
                format!("В CMUdict нет слова {word}. Укажите фонемы для этой строки")
            })?;
        let mut out = vec![];
        let mut pending = Vec::new();
        for p in phones.split_whitespace() {
            let symbol = p.trim_end_matches(|c: char| c.is_ascii_digit());
            if symbol != p {
                // Keep one onset consonant for the next syllable.
                let split = if out.is_empty() {
                    0
                } else {
                    pending.len().saturating_sub(1)
                };
                let mut onset = pending.split_off(split);
                close(&mut out, &pending);
                pending.clear();
                onset.push(symbol);
                out.push(Syllable::new(
                    if out.is_empty() { word } else { "·" },
                    onset.join("-"),
                    p.ends_with('1'),
                ));
            } else {
                pending.push(symbol);
            }
        }
        close(&mut out, &pending);
        Ok(out)
    }
}
fn close(out: &mut [Syllable], tail: &[&str]) {
    if let Some(last) = out.last_mut() {
        for p in tail {
            last.phones.push('-');
            last.phones.push_str(p);
        }
    }
}

fn spell(word: &str, voice: Voice) -> Result<Vec<Syllable>> {
    let greek = voice == Voice::El;
    let normalized = if greek {
        word.replace("ου", "ū")
            .replace("ού", "ú")
            .replace("αι", "ε")
            .replace("αί", "έ")
            .replace("ει", "ι")
            .replace("εί", "ί")
            .replace("οι", "ι")
            .replace("οί", "ί")
    } else {
        word.to_owned()
    };
    let chars: Vec<_> = normalized.chars().collect();
    let mut out: Vec<Syllable> = vec![];
    let mut pending = vec![];
    let mut label = String::new();
    let mut prev_vowel = true;
    for (i, &c) in chars.iter().enumerate() {
        let next = chars.get(i + 1).copied().unwrap_or(' ');
        if c == '\u{301}' || c == '\'' {
            continue;
        }
        match c {
            'ū' => label.push_str("ου"),
            'ú' => label.push_str("ού"),
            _ => label.push(c),
        };
        if matches!(c, 'ь' | 'ъ') {
            prev_vowel = true;
            continue;
        }
        let vowel = match c {
            'а' | 'я' | 'α' | 'ά' => "a",
            'о' | 'ё' | 'ο' | 'ό' | 'ω' | 'ώ' => "o",
            'е' | 'э' | 'ε' | 'έ' => "e",
            'ы' => "y",
            'и' | 'ι' | 'ί' | 'η' | 'ή' | 'ϊ' | 'ΐ' | 'υ' | 'ύ' => "i",
            'у' | 'ю' | 'ū' | 'ú' => "u",
            _ => "",
        };
        if !vowel.is_empty() {
            if prev_vowel && "еёюя".contains(c) {
                pending.push("j");
            }
            let split = if out.is_empty() {
                0
            } else {
                pending.len().saturating_sub(1)
            };
            let mut onset = pending.split_off(split);
            close(&mut out, &pending);
            pending.clear();
            onset.push(vowel);
            out.push(Syllable::new(
                &label,
                onset.join("-"),
                "ёάόώέίήύú".contains(c) || next == '\u{301}',
            ));
            label.clear();
            prev_vowel = true;
            continue;
        }
        let soft = "иеяёью".contains(next);
        let p = match c {
            'б' => {
                if soft {
                    "bj"
                } else {
                    "b"
                }
            }
            'в' => {
                if soft {
                    "vj"
                } else {
                    "v"
                }
            }
            'г' => {
                if soft {
                    "gj"
                } else {
                    "g"
                }
            }
            'д' => {
                if soft {
                    "dj"
                } else {
                    "d"
                }
            }
            'ж' => "zh",
            'з' => {
                if soft {
                    "zj"
                } else {
                    "z"
                }
            }
            'й' => "j",
            'к' => {
                if soft {
                    "kj"
                } else {
                    "k"
                }
            }
            'л' => {
                if soft {
                    "lj"
                } else {
                    "l"
                }
            }
            'м' => {
                if soft {
                    "mj"
                } else {
                    "m"
                }
            }
            'н' => {
                if soft {
                    "nj"
                } else {
                    "n"
                }
            }
            'п' => {
                if soft {
                    "pj"
                } else {
                    "p"
                }
            }
            'р' => {
                if soft {
                    "rj"
                } else {
                    "r"
                }
            }
            'с' => {
                if soft {
                    "sj"
                } else {
                    "s"
                }
            }
            'т' => {
                if soft {
                    "tj"
                } else {
                    "t"
                }
            }
            'ф' => {
                if soft {
                    "fj"
                } else {
                    "f"
                }
            }
            'х' => "h",
            'ц' => "c",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "shj",
            'β' => "v",
            'γ' => "G",
            'δ' => "D",
            'ζ' => "z",
            'θ' => "T",
            'κ' => "k",
            'λ' => "l",
            'μ' => "m",
            'ν' => "n",
            'ξ' => {
                pending.push("k");
                "s"
            }
            'π' => "p",
            'ρ' => "r",
            'ς' | 'σ' => "s",
            'τ' => "t",
            'φ' => "f",
            'χ' => "x",
            'ψ' => {
                pending.push("p");
                "s"
            }
            _ => bail!("Проверьте язык и произношение «{word}»"),
        };
        if pending.last() != Some(&p) {
            pending.push(p);
        }
        prev_vowel = false;
    }
    close(&mut out, &pending);
    if let Some(s) = out.last_mut() {
        s.text.push_str(&label);
    }
    Ok(out)
}

fn kana(line: &str) -> Result<Vec<Syllable>> {
    let mut out: Vec<Syllable> = vec![];
    for c in line.chars().filter(|c| c.is_alphabetic() || *c == 'ー') {
        let c = if ('ァ'..='ヶ').contains(&c) {
            char::from_u32(c as u32 - 96).unwrap()
        } else {
            c
        };
        if "んっゃゅょー".contains(c) {
            let last = out.last_mut().context("Уточните первую кану")?;
            match c {
                'ん' => last.phones.push_str("-N"),
                'っ' => last.phones.push_str("-cl"),
                'ー' => last.accent = true,
                _ => {
                    let (cons, _) = last
                        .phones
                        .split_once('-')
                        .context("Нужна согласная перед малой каной")?;
                    let y = if matches!(cons, "sh" | "ch" | "j") {
                        ""
                    } else {
                        "y"
                    };
                    last.phones = format!(
                        "{cons}{y}-{}",
                        match c {
                            'ゃ' => "a",
                            'ゅ' => "u",
                            _ => "o",
                        }
                    );
                }
            }
            last.text.push(c);
            continue;
        }
        let mut sound = None;
        for (row, k) in [
            ("あいうえお", ""),
            ("かきくけこ", "k"),
            ("がぎぐげご", "g"),
            ("さしすせそ", "s"),
            ("ざじずぜぞ", "z"),
            ("たちつてと", "t"),
            ("だぢづでど", "d"),
            ("なにぬねの", "n"),
            ("はひふへほ", "h"),
            ("ばびぶべぼ", "b"),
            ("ぱぴぷぺぽ", "p"),
            ("まみむめも", "m"),
            ("や_ゆ_よ", "y"),
            ("らりるれろ", "r"),
            ("わ___を", "w"),
        ] {
            if let Some(i) = row.chars().position(|x| x == c) {
                let onset = match c {
                    'し' => "sh",
                    'じ' | 'ぢ' => "j",
                    'ち' => "ch",
                    'つ' => "ts",
                    'づ' => "z",
                    'ふ' => "f",
                    'を' => "",
                    _ => k,
                };
                let v = ["a", "i", "u", "e", "o"][i];
                sound = Some(if onset.is_empty() {
                    v.into()
                } else {
                    format!("{onset}-{v}")
                });
                break;
            }
        }
        out.push(Syllable::new(
            &c.to_string(),
            sound.with_context(|| format!("Запишите {c} каной или задайте фонемы"))?,
            false,
        ));
    }
    Ok(out)
}
