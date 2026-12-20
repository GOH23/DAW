//! Shared arranger for the studio, offline command and MCP. No inference in the audio callback.
mod arrangement;
mod form;
pub mod lyrics;
mod sound;
mod words;
use super::{BAR_TICKS, ChannelRack, Mode, session::VocalTake};
use anyhow::{Context, Result, ensure};
use native_audio::{audio::singing::Score, singer::Singer};
use project_model::{ChannelId, ClipSource, InsertId, Placement};
use serde_json::{Value, json};
use std::path::PathBuf;
use studio_control::{Song, Style, Voice};

const LANES: [&str; 6] = [
    "Drums",
    "Percussion",
    "Bass",
    "Chords",
    "Lead",
    "Atmosphere",
];

#[derive(clap::Args)]
pub struct Offline {
    #[command(flatten)]
    song: Song,
    /// Read a UTF-8 lyric sheet including optional section directions.
    #[arg(long, conflicts_with_all = ["lyrics","brief"])]
    lyrics_file: Option<PathBuf>,
    /// Reuse matching saved vocal takes instead of inference (local CLI only).
    #[arg(long, requires = "voice", conflicts_with = "brief")]
    takes_from: Option<PathBuf>,
    /// New .daw file. Without --output print the plan only.
    #[arg(long)]
    output: Option<PathBuf>,
}
impl Offline {
    pub fn run(mut self) -> Result<()> {
        if let Some(ref path) = self.output {
            ensure!(
                path.extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("daw"))
                    && !path.try_exists()?,
                "Укажите новый файл .daw"
            );
        }
        if let Some(file) = self.lyrics_file {
            ensure!(file.metadata()?.len() <= 65536, "Партитура больше 64 КиБ");
            self.song.lyrics = Some(std::fs::read_to_string(file)?);
        }
        if let Some(brief) = self.song.brief.take() {
            Plan::new(self.song.clone())?;
            self.song.lyrics = Some(write(&self.song, &brief, || false)?);
        }
        let plan = Plan::new(self.song)?;
        let mut result = plan.preview();
        if let Some(path) = self.output {
            let rack = if let Some(source) = self.takes_from {
                let prior = super::session::Session::load(&source, Some(48000))?.restore()?;
                result["takes_from"] = json!(source);
                plan.assemble(48000, Some(&prior), |_, _| Ok(()))?
            } else {
                plan.build(48000)?
            };
            rack.session().save(&path, false)?;
            result["output"] = json!(path);
        }
        println!("{result}");
        Ok(())
    }
}

fn diverse(text: &str) -> bool {
    let lines: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('['))
        .map(|s| {
            s.chars()
                .filter(|c| c.is_alphabetic())
                .collect::<String>()
                .to_lowercase()
        })
        .collect();
    lines.len() < 5
        || lines.iter().collect::<std::collections::HashSet<_>>().len() * 5 >= lines.len() * 3
}
pub fn write(song: &Song, brief: &str, cancelled: impl Fn() -> bool) -> Result<String> {
    let lang = match song.voice.context("Укажите язык вокала")? {
        Voice::Ru => "Use only Russian words in Cyrillic, no Latin letters",
        Voice::Ja => "Use Japanese words written exclusively in hiragana, no Kanji",
        Voice::En => "Use English words in the CMU pronunciation dictionary",
        Voice::El => "Use modern Greek words in the Greek alphabet",
    };
    let context = format!(
        "{}. {} at {} BPM. {}",
        lang,
        song.style.name(),
        song.bpm.unwrap_or_else(|| song.style.tempo()),
        song.bars.map_or_else(
            || "Length is free".into(),
            |n| format!("Fit into {n} bars. Allow two bars per lyric line.")
        )
    );
    let mut feedback = None;
    for _ in 0..3 {
        ensure!(!cancelled(), "Создание песни отменено");
        let text = native_audio::writer::write_song(brief, &context, feedback.as_deref())?;
        ensure!(!cancelled(), "Создание песни отменено");
        if !diverse(&text) {
            feedback=Some("Too many repeats. Write new verses with different words. Repeat only a short hook twice.".into());
            continue;
        }
        let mut candidate = song.clone();
        candidate.lyrics = Some(text.clone());
        match Plan::new(candidate) {
            Ok(_) => return Ok(text),
            Err(err) => feedback = Some(format!("{err:#}")),
        }
    }
    anyhow::bail!(
        "Проверьте текст локальной модели · {}",
        feedback.unwrap_or_default()
    )
}

pub struct Plan {
    style: Style,
    bpm: u16,
    bars: u32,
    seed: u32,
    backing_seed: u32,
    root: u8,
    neural: bool,
    harmony: bool,
    voice: Option<Voice>,
    text: String,
    form: form::Form,
    demo: bool,
    expression: u8,
}
impl Plan {
    pub fn new(song: Song) -> Result<Self> {
        ensure!(song.brief.is_none(), "Сначала подготовьте текст песни");
        let style = song.style;
        let bpm = song.bpm.unwrap_or_else(|| style.tempo());

        let seed = song.seed.unwrap_or(7);
        let root = [57, 59, 60, 58][seed as usize % 4];
        let expression = song.expression.unwrap_or(68);
        ensure!((80..=190).contains(&bpm), "Темп от 80 до 190 BPM");

        ensure!(expression <= 100, "Экспрессия от 0 до 100");
        ensure!(
            song.voice.is_some() || (!song.harmony && song.expression.is_none()),
            "Укажите язык вокала"
        );
        let demo = song.voice.is_some() && song.lyrics.is_none();
        let text = song.lyrics.unwrap_or_default();
        let mut form = form::Form::compose(
            &text,
            if demo { None } else { song.voice },
            song.bars,
            bpm,
            root,
            seed,
            style,
        )?;
        let harmony = song.harmony && (demo || form.entries.iter().any(|e| e.harmony));
        if !harmony {
            for section in &mut form.sections {
                section["harmony"] = json!(false);
            }
        }
        let bars = form.measures.len() as u32;
        Ok(Self {
            style,
            bpm,
            bars,
            seed,
            backing_seed: song.backing_seed.unwrap_or(seed),
            root,
            neural: song.neural,
            harmony,
            voice: song.voice,
            text,
            form,
            demo,
            expression,
        })
    }
    pub fn preview(&self) -> Value {
        let home = studio_control::home().ok();
        let mut lanes = LANES.to_vec();
        lanes.push("Transitions");
        if self.voice.is_some() {
            lanes.push("CHiAKi · DiffSinger");
        }
        if self.harmony {
            lanes.push("Harmony");
        }
        let score = self
            .form
            .scores
            .iter()
            .map(|line| {
                line.units
                    .iter()
                    .map(|u| {
                        format!(
                            "{}={}@{},{},{}",
                            u.text,
                            u.phones,
                            u.key,
                            u.start / 240,
                            (u.start + u.length) / 240
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut phrases = self.form.entries.iter().zip(score.lines()).peekable();
        let mut sheet = vec![];
        for (i, line) in self.text.lines().enumerate() {
            if line.trim().is_empty() || line.trim_start().starts_with('[') {
                sheet.push(line);
            }
            while phrases
                .peek()
                .is_some_and(|(entry, _)| entry.source == i + 1)
            {
                sheet.push(phrases.next().unwrap().1);
            }
        }
        let sheet = sheet.join("\n");
        json!({"style":self.style,"name":self.style.name(),"bars":self.bars,"bpm":self.bpm,"seed":self.seed,"backing_seed":self.backing_seed,
            "seconds":self.bars as f64*240./self.bpm as f64,"lanes":lanes,"sections":self.form.sections,"needs_lyrics":self.demo,"score":self.voice.map(|_|score),"score_sheet":self.voice.map(|_|sheet),"key_midi":self.root,"scale":"minor",
            "instrumental_motif":if self.neural{"melody"}else{"arranger"},
            "melody_installed":home.as_ref().is_some_and(|p|native_audio::find("melody").is_ok_and(|m|m.installed(p))),
            "voice":self.voice,"harmony":self.harmony,"singer_installed":home.as_ref().is_some_and(|p|native_audio::singer::available(p)),
            "lyrics":(!self.text.is_empty()).then_some(&self.text),"expression":self.voice.map(|_|self.expression),
            "vocal_entries":self.form.entries.iter().enumerate().map(|(i,e)|json!({"bar":e.at+1,"line":i+1,"source_line":e.source,"bars":e.length,"energy":e.energy,"harmony":self.harmony&&e.harmony})).collect::<Vec<_>>()})
    }
    pub fn build(self, rate: u32) -> Result<ChannelRack> {
        self.render(rate, |_, _| Ok(()))
    }
    pub fn render(
        self,
        rate: u32,
        progress: impl FnMut(usize, usize) -> Result<()>,
    ) -> Result<ChannelRack> {
        self.assemble(rate, None, progress)
    }
    pub(crate) fn assemble(
        self,
        rate: u32,
        prior: Option<&ChannelRack>,
        mut progress: impl FnMut(usize, usize) -> Result<()>,
    ) -> Result<ChannelRack> {
        let total = self.form.entries.len()
            + self
                .form
                .entries
                .iter()
                .filter(|e| self.harmony && e.harmony)
                .count();
        let mut completed = 0;
        progress(0, total)?;
        ensure!(
            !self.demo,
            "Задайте оригинальный текст через lyrics, --lyrics-file или --brief"
        );
        let voice_bars: u64 = self
            .form
            .entries
            .iter()
            .map(|e| u64::from(e.length) * (1 + u64::from(e.harmony && self.harmony)))
            .sum();
        ensure!(
            voice_bars * 240 * u64::from(rate) * 16 / u64::from(self.bpm) < 1900 << 20,
            "Для такого объёма вокала снизьте частоту проекта или разделите песню"
        );
        let motif = if self.neural {
            Some(native_audio::composition(
                &studio_control::home()?,
                self.backing_seed,
                self.bars,
            )?)
        } else {
            None
        };
        let mut r = ChannelRack::default();
        r.project.bpm = self.bpm.into();
        r.project.playlist.lanes.clear();
        for name in LANES {
            r.project.playlist.add_lane(name);
        }
        r.project.patterns.clear();
        let mut ids = [ChannelId(0); 8];
        for (i, id) in ids.iter_mut().enumerate() {
            let (name, clip) = sound::sample(i, self.style, self.bpm, rate, self.backing_seed)?;
            *id = r
                .add_row(format!("{name}.wav"), clip, [false; 16], None)
                .map_err(anyhow::Error::msg)?;
            let ch = r.project.channels.get_mut(id).unwrap();
            ch.insert = Some(InsertId([1, 1, 1, 1, 2, 3, 3, 3][i]));
            ch.name = name.into();
            r.rows[i].name = name.into();
        }
        for (bus, name) in r
            .project
            .mixer
            .inserts
            .values_mut()
            .zip(["Drums", "Sub", "Music", "CHiAKi"])
        {
            bus.name = name.into();
        }
        let fx = &mut r.project.mixer.effects;
        fx[0].limiter = true;
        fx[0].compressor = 0.13;
        fx[2].sidechain = 1;
        fx[2].compressor = 0.53;
        fx[3].room = 0.31;
        fx[3].delay = 0.15;
        fx[4].room = if self.style == Style::CinematicPhonk {
            0.56
        } else {
            0.39
        };
        fx[4].delay = 0.12;
        fx[4].compressor = 0.23;

        let mut active = None;
        let mut versions = [0; 6];
        for bar in 0..self.bars {
            let parts = self.notes(bar, ids, motif.as_deref());
            for (lane, notes) in parts.into_iter().enumerate() {
                if notes.is_empty() {
                    continue;
                }
                let existing = r
                    .project
                    .patterns
                    .iter()
                    .find(|(_, p)| p.notes == notes)
                    .map(|(&id, _)| id);
                let id = existing.unwrap_or_else(|| {
                    versions[lane] += 1;
                    let id = r
                        .project
                        .add_pattern(format!("{} {}", LANES[lane], versions[lane]), BAR_TICKS);
                    r.project.patterns.get_mut(&id).unwrap().notes = notes;
                    id
                });
                if active.is_none() || (lane == 0 && self.form.measures[bar as usize].energy >= 70)
                {
                    active = Some(id);
                }
                place(&mut r, lane, bar, 1, ClipSource::Pattern { id, offset: 0 })?;
            }
        }
        let fx = super::genre::sound::sweep(rate, self.bpm, self.seed)?;
        let asset = r.keep_audio("Rise.wav".into(), crate::Waveform::new(&fx, rate), fx);
        r.project.playlist.add_lane("Transitions");
        for &bar in &self.form.transitions {
            if bar < self.bars {
                place(
                    &mut r,
                    6,
                    bar - 1,
                    2,
                    ClipSource::Audio {
                        asset,
                        offset_frames: 0,
                        gain_db: -6,
                        insert: InsertId(3),
                    },
                )?;
            }
        }
        if let Some(voice) = self.voice {
            let mut singer = if prior.is_none() {
                let model = Singer::load(&studio_control::home()?)?;
                model.preflight(&self.form.scores, lyrics::language(voice))?;
                Some(model)
            } else {
                None
            };
            for harmony in [false, true] {
                if harmony && !self.harmony {
                    break;
                }
                let name = if harmony {
                    "Harmony"
                } else {
                    "CHiAKi · DiffSinger"
                };
                let lane = r.project.playlist.lanes.len();
                r.project.playlist.add_lane(name);
                for (i, (lead, e)) in self.form.scores.iter().zip(&self.form.entries).enumerate() {
                    if harmony && !e.harmony {
                        continue;
                    }
                    let score = if harmony {
                        lyrics::harmony(lead, self.root, self.style)
                    } else {
                        lead.clone()
                    };
                    let intensity = if harmony { 50 } else { 65 } + u16::from(e.energy) / 2;
                    let strength = (u16::from(self.expression) * intensity / 100).min(100) as u8;
                    let seed = self
                        .seed
                        .wrapping_add(i as u32 + if harmony { 997 } else { 0 });
                    progress(completed, total)?;
                    let clip = if let Some(source) = prior {
                        reuse(source, name, e, &score)?
                    } else {
                        singer
                            .as_mut()
                            .context("Нет голосового банка")?
                            .sing(&score, lyrics::language(voice), strength, seed, rate)
                            .with_context(|| format!("Вокальная строка {}", e.source))?
                    };
                    completed += 1;
                    let asset = keep_take(
                        &mut r,
                        format!("{} {}", if harmony { "Harmony" } else { "CHiAKi" }, i + 1),
                        score,
                        clip,
                    )?;
                    let gain_db =
                        if e.harmony && self.harmony && self.style == Style::CinematicPhonk {
                            // Trade the foreground between soprano and low octave.
                            if (i % 2 == 1) == harmony { -4 } else { -10 }
                        } else if harmony {
                            -14
                        } else if e.energy < 56 {
                            -5
                        } else {
                            -4
                        };
                    place(
                        &mut r,
                        lane,
                        e.at,
                        e.length,
                        ClipSource::Audio {
                            asset,
                            offset_frames: 0,
                            gain_db,
                            insert: InsertId(4),
                        },
                    )?;
                }
            }
        }
        progress(completed, total)?;
        r.pattern_id = active.context("В проекте нет паттернов")?;
        r.selected = Some(ids[0]);
        r.arrangement.mode = Mode::Song;
        r.resync_steps();
        r.session().plan(true, None)?;
        Ok(r)
    }
}
fn place(r: &mut ChannelRack, lane: usize, bar: u32, len: u32, source: ClipSource) -> Result<()> {
    r.project
        .playlist
        .place(
            None,
            lane,
            Placement {
                start: u64::from(bar) * BAR_TICKS,
                length: u64::from(len) * BAR_TICKS,
                source,
            },
        )
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

fn reuse(
    source: &ChannelRack,
    lane: &str,
    entry: &form::Entry,
    score: &Score,
) -> Result<audio_engine::Clip> {
    let row = source
        .playlist()
        .lanes
        .iter()
        .find(|l| l.name == lane)
        .with_context(|| format!("Нет дорожки {lane}"))?;
    let clip = row
        .clips
        .iter()
        .find(|p| {
            p.start == u64::from(entry.at) * BAR_TICKS
                && p.length == u64::from(entry.length) * BAR_TICKS
        })
        .with_context(|| format!("Сдвинут дубль {lane}, такт {}", entry.at + 1))?;
    let ClipSource::Audio {
        asset,
        offset_frames: 0,
        ..
    } = clip.source
    else {
        anyhow::bail!("Нужна полная вокальная запись")
    };
    ensure!(
        source.vocal_take(asset).is_some_and(|t| t.score == *score),
        "Другая партитура {lane}, такт {}",
        entry.at + 1
    );
    Ok(source.asset(asset).context("Нет дубля")?.1.clone())
}

fn keep_take(
    r: &mut ChannelRack,
    name: String,
    score: Score,
    clip: audio_engine::Clip,
) -> Result<project_model::AssetId> {
    score.validate(clip.frames().len(), clip.rate())?;
    let wave = crate::Waveform::new(&clip, clip.rate());
    let original = r.keep_audio(format!("{name} original.wav"), wave.clone(), clip.clone());
    let asset = r.keep_distinct_audio(format!("{name}.wav"), wave, clip);
    r.arrangement
        .vocals
        .insert(asset, VocalTake { original, score });
    Ok(asset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rack::session::Session;
    fn request(style: Style) -> Song {
        serde_json::from_value(json!({"style":style})).unwrap()
    }
    #[test]
    fn palettes_render_to_portable_arrangements_without_models() {
        let folder = tempfile::tempdir().unwrap();
        for (i, style) in Style::ALL.into_iter().enumerate() {
            let mut req = request(style);
            req.bars = Some([32, 48, 64, 32][i]);
            let p = Plan::new(req).unwrap();
            let bars = p.bars;
            let r = p.build(24000).unwrap();
            let path = folder.path().join(format!("{i}.daw"));
            assert_eq!(r.playlist().lanes.len(), 7);
            assert_eq!(r.project.channels.len(), 8);
            assert_eq!(
                r.playlist()
                    .lanes
                    .iter()
                    .flat_map(|l| &l.clips)
                    .map(|p| p.start + p.length)
                    .max()
                    .unwrap(),
                u64::from(bars) * BAR_TICKS
            );
            r.session().save(&path, false).unwrap();
            assert!(r.session().save(&path, false).is_err());
            let restored = Session::load(&path, None).unwrap();
            assert!(restored.song());
            restored.plan(true, None).unwrap();
        }
    }
    #[test]
    fn score_round_trips_as_editable_lyrics_and_harmony_stays_in_key() {
        for style in Style::ALL {
            for voice in Voice::ALL {
                let mut req = request(style);
                req.voice = Some(voice);
                req.harmony = true;
                req.lyrics = Some(lyrics::example(voice).into());
                let plan = Plan::new(req.clone()).unwrap();
                let preview = plan.preview();
                req.lyrics = Some(preview["score"].as_str().unwrap().into());
                assert_eq!(plan.form.scores, Plan::new(req).unwrap().form.scores);
                for s in &plan.form.scores {
                    let lower = lyrics::harmony(s, plan.root, style);
                    for (n, m) in s.notes.iter().zip(lower.notes) {
                        assert_eq!((n.start, n.length), (m.start, m.length));
                        assert!([0, 2, 3, 5, 7, 8, 10].contains(&((m.key + 24 - plan.root) % 12)));
                    }
                }
            }
        }
    }
    #[test]
    fn new_take_has_separate_original_after_reopening_and_resampling() {
        let mut req = request(Style::Lofi);
        req.bpm = Some(120);
        let mut rack = Plan::new(req).unwrap().build(24000).unwrap();
        let score = form::Form::compose(
            lyrics::example(Voice::Ru),
            Some(Voice::Ru),
            None,
            120,
            57,
            1,
            Style::Lofi,
        )
        .unwrap()
        .scores
        .remove(0);
        let clip = audio_engine::Clip::from_stereo(vec![0.1; 192000], 24000, 24000, (96000, 24000))
            .unwrap();
        let asset = keep_take(&mut rack, "Lead".into(), score.clone(), clip).unwrap();
        rack.project.playlist.add_lane("Lead");
        place(
            &mut rack,
            7,
            4,
            2,
            ClipSource::Audio {
                asset,
                offset_frames: 0,
                gain_db: -4,
                insert: InsertId(4),
            },
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.daw");
        rack.session().save(&path, false).unwrap();
        let rack = Session::load(&path, Some(48000))
            .unwrap()
            .restore()
            .unwrap();
        let take = rack.vocal_take(asset).unwrap();
        assert_ne!(asset, take.original);
        assert_eq!(score, take.score);
        assert!(rack.asset(take.original).is_some());
    }
}

#[cfg(test)]
mod composition_tests {
    use super::*;
    fn russian(body: &str) -> Song {
        serde_json::from_value(
            json!({"style":"cinematic-phonk","voice":"ru","lyrics":body,"harmony":true}),
        )
        .unwrap()
    }

    #[test]
    fn short_odd_and_long_sheets_preserve_all_lines() {
        for n in [1, 3, 7, 9, 13, 35, 96] {
            let lyrics = vec!["Мой маяк зажёг огни"; n].join("\n");
            let plan = Plan::new(russian(&lyrics)).unwrap();
            assert_eq!(plan.form.entries.len(), n);
            assert!(plan.bars >= n as u32 * 2);
            for (i, p) in plan.form.entries.iter().enumerate() {
                assert_eq!(p.source, i + 1);
                assert!(p.at + p.length <= plan.bars);
                if i > 0 {
                    let last = &plan.form.entries[i - 1];
                    assert!(p.at >= last.at + last.length);
                }
            }
        }
        let mut too_short = russian(&["Идёт вечерний поезд"; 11].join("\n"));
        too_short.bars = Some(15);
        assert!(Plan::new(too_short).is_err());
    }
    #[test]
    fn composer_honors_solo_chords_and_return_with_a_new_take() {
        let mut req = russian(
            "[Тень energy=35 layers=pad]\nСвет луны\n[Волна bars=3 energy=62 layers=lead,bass chords=1,7,5]\n[Свет energy=91 harmony=on]\nМой маяк зажёг огни\n[Свет energy=90 harmony=on]\nМой маяк зажёг огни",
        );
        let p = Plan::new(req.clone()).unwrap();
        let data = p.preview();
        assert_eq!(data["sections"][1]["chords"], json!([1, 7, 5]));
        let parts = p.notes(3, [ChannelId(1); 8], None);
        assert!(parts[0].is_empty() && parts[3].is_empty() && parts[5].is_empty());
        assert!(!parts[2].is_empty() && !parts[4].is_empty());
        assert_eq!(p.form.entries.len(), 3);
        assert!(!p.form.entries[0].harmony && p.form.entries[1].harmony);
        assert_ne!(p.form.entries[1].at, p.form.entries[2].at);
        req.lyrics = Some(data["score_sheet"].as_str().unwrap().into());
        let again = Plan::new(req).unwrap();
        assert_eq!(p.form.scores, again.form.scores);
        assert_eq!(p.form.sections, again.form.sections);
    }
    #[test]
    fn long_lines_wrap_without_dropping_syllables() {
        let words = "Ты лети над землёй и храни мою память о тёплом дожде до рассвета";
        let p = Plan::new(russian(words)).unwrap();
        assert!(p.form.entries.len() > 1);
        assert!(p.form.entries.iter().all(|e| e.source == 1));
        assert_eq!(
            p.form.scores.iter().map(|s| s.notes.len()).sum::<usize>(),
            words.chars().filter(|&c| "аеёиоуыэюя".contains(c)).count()
        );
    }
    #[test]
    fn seed_changes_composition_beyond_transposition() {
        let mut song = russian(&["Лети через море"; 12].join("\n"));
        song.seed = Some(12);
        let a = Plan::new(song.clone()).unwrap();
        let replay = Plan::new(song.clone()).unwrap();
        assert_eq!(a.form.scores, replay.form.scores);
        assert_eq!(a.form.sections, replay.form.sections);
        song.seed = Some(16);
        let b = Plan::new(song).unwrap();
        assert_eq!(a.root, b.root);
        assert_ne!(a.form.scores, b.form.scores);
        assert_ne!(a.form.sections, b.form.sections);
        assert_ne!(
            a.notes(3, [ChannelId(1); 8], None),
            b.notes(3, [ChannelId(1); 8], None)
        );
    }
    #[test]
    fn invalid_directives_and_manual_time_are_rejected() {
        for bad in [
            "[a energy=130]",
            "[b chords=8]",
            "[c layers=bad]",
            "[d harmony=maybe]",
            "[e bars=0]",
            "[f shell=bad]",
            "[g",
        ] {
            assert!(Plan::new(russian(&format!("{bad}\nЛуна"))).is_err());
        }
        assert!(Plan::new(russian("Лу=l-u@64,5,8 на=n-a@72,6,12")).is_err());
        assert!(Plan::new(russian("Лу=l-u@64,5,8 на=n-a@72,8,14")).is_ok());
    }
    #[test]
    fn instrumentals_can_be_edited_and_cancelled() {
        let song: Song = serde_json::from_value(
            json!({"style":"lofi","bars":37,"lyrics":"[Piano bars=4 layers=keys]"}),
        )
        .unwrap();
        let plan = Plan::new(song).unwrap();
        assert_eq!(plan.bars, 37);
        assert!(
            plan.render(48000, |_, _| anyhow::bail!("cancelled"))
                .is_err()
        );
    }
    #[test]
    fn repeated_drafts_trigger_revision_but_explicit_repetition_is_allowed() {
        let chorus = ["Гори, гори!"; 10].join("\n");
        assert!(!diverse(&chorus));
        assert!(Plan::new(russian(&chorus)).is_ok());
    }

    #[test]
    fn remix_changes_drums_but_preserves_the_performance() {
        let mut req =
            russian("[Солнце energy=99 layers=drums,bass,lead]\nПоследняя звезда\nЯ вижу океан");
        let a = Plan::new(req.clone()).unwrap();
        req.backing_seed = Some(218);
        let b = Plan::new(req).unwrap();
        assert_eq!(a.form.scores, b.form.scores);
        assert_eq!(a.form.sections, b.form.sections);
        assert_ne!(
            a.notes(0, [ChannelId(1); 8], None)[0],
            b.notes(0, [ChannelId(1); 8], None)[0]
        );
        let empty = ChannelRack::default();
        assert!(b.assemble(48000, Some(&empty), |_, _| Ok(())).is_err());
    }
}
