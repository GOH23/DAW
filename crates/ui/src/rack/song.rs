//! Shared arranger for the studio, offline command and MCP. No inference in the audio callback.
mod arrangement;
pub mod lyrics;
mod sound;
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
    /// New .daw file. Without --output print the plan only.
    #[arg(long)]
    output: Option<PathBuf>,
}
impl Offline {
    pub fn run(self) -> Result<()> {
        let plan = Plan::new(self.song)?;
        let mut result = plan.preview();
        if let Some(path) = self.output {
            ensure!(
                path.extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("daw"))
                    && !path.try_exists()?,
                "Укажите новый файл .daw"
            );
            plan.build(48000)?.session().save(&path, false)?;
            result["output"] = json!(path);
        }
        println!("{result}");
        Ok(())
    }
}

pub struct Plan {
    style: Style,
    bpm: u16,
    bars: u32,
    seed: u32,
    root: u8,
    neural: bool,
    harmony: bool,
    voice: Option<Voice>,
    text: String,
    scores: Vec<Score>,
    expression: u8,
}
impl Plan {
    pub fn new(song: Song) -> Result<Self> {
        let style = song.style;
        let bpm = song.bpm.unwrap_or_else(|| style.tempo());
        let bars = song.bars.unwrap_or(32);
        let seed = song.seed.unwrap_or(7);
        let root = [57, 59, 60, 58][seed as usize % 4];
        let expression = song.expression.unwrap_or(68);
        ensure!((80..=190).contains(&bpm), "Темп от 80 до 190 BPM");
        ensure!(matches!(bars, 32 | 48 | 64), "Укажите 32, 48 или 64 такта");
        ensure!(expression <= 100, "Экспрессия от 0 до 100");
        ensure!(
            song.voice.is_some()
                || (!song.harmony && song.lyrics.is_none() && song.expression.is_none()),
            "Укажите язык вокала"
        );
        let text = song
            .lyrics
            .unwrap_or_else(|| song.voice.map(lyrics::example).unwrap_or_default().into());
        let scores = match song.voice {
            Some(v) => lyrics::scores(style, v, &text, bpm, root)?,
            None => vec![],
        };
        Ok(Self {
            style,
            bpm,
            bars,
            seed,
            root,
            neural: song.neural,
            harmony: song.harmony,
            voice: song.voice,
            text,
            scores,
            expression,
        })
    }
    fn phrases(&self) -> Vec<(u32, usize)> {
        if self.voice.is_none() {
            return vec![];
        }
        let mut starts = vec![(4, 0, 4), (16, 4, 4)];
        match self.bars {
            64 => starts.extend([(32, 0, 4), (48, 4, 4), (56, 4, 3)]),
            48 => starts.push((32, 4, 4)),
            _ => starts.push((28, 6, 2)),
        }
        starts
            .into_iter()
            .flat_map(|(bar, i, n)| (0..n).map(move |k| (bar + 2 * k, i as usize + k as usize)))
            .collect()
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
        let sections = (0..self.bars)
            .filter_map(|bar| {
                let name = self.section(bar);
                (bar == 0 || self.section(bar - 1) != name)
                    .then(|| json!({"bar":bar+1,"name":name}))
            })
            .collect::<Vec<_>>();
        json!({"style":self.style,"name":self.style.name(),"bars":self.bars,"bpm":self.bpm,"seed":self.seed,
            "seconds":self.bars as f64*240./self.bpm as f64,"lanes":lanes,"sections":sections,"score":self.voice.map(|_|score),"key_midi":self.root,"scale":"minor",
            "instrumental_motif":if self.neural{"melody"}else{"arranger"},
            "melody_installed":home.as_ref().is_some_and(|p|native_audio::find("melody").is_ok_and(|m|m.installed(p))),
            "voice":self.voice,"harmony":self.harmony,"singer_installed":home.as_ref().is_some_and(|p|native_audio::singer::available(p)),
            "lyrics":self.voice.map(|_|&self.text),"expression":self.voice.map(|_|self.expression),
            "vocal_entries":self.phrases().iter().map(|(bar,i)|json!({"bar":bar+1,"line":i+1})).collect::<Vec<_>>()})
    }
    pub fn build(self, rate: u32) -> Result<ChannelRack> {
        let motif = if self.neural {
            Some(native_audio::motif(&studio_control::home()?, self.seed)?)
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
            let (name, clip) = sound::sample(i, self.style, self.bpm, rate, self.seed)?;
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
        let phrases = self.phrases();
        let mut active = None;
        let mut versions = [0; 6];
        for bar in 0..self.bars {
            let singing = phrases.iter().any(|&(b, _)| bar == b || bar == b + 1);
            let parts = self.notes(bar, ids, singing, motif.as_ref());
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
                if lane == 0 && (active.is_none() || bar == 16) {
                    active = Some(id);
                }
                place(&mut r, lane, bar, 1, ClipSource::Pattern { id, offset: 0 })?;
            }
        }
        let fx = super::genre::sound::sweep(rate, self.bpm, self.seed)?;
        let asset = r.keep_audio("Rise.wav".into(), crate::Waveform::new(&fx, rate), fx);
        r.project.playlist.add_lane("Transitions");
        for bar in [4, 16, if self.bars == 32 { 28 } else { 32 }, 48, 56] {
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
            let mut singer = Singer::load(&studio_control::home()?)?;
            singer.preflight(&self.scores, lyrics::language(voice))?;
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
                for (i, lead) in self.scores.iter().enumerate() {
                    if harmony && i < 4 {
                        continue;
                    }
                    let score = if harmony {
                        lyrics::harmony(lead, self.root, self.style)
                    } else {
                        lead.clone()
                    };
                    let strength = if i < 4 || harmony {
                        self.expression - self.expression / 4
                    } else {
                        self.expression
                    };
                    let seed = self
                        .seed
                        .wrapping_add(i as u32 + if harmony { 997 } else { 0 });
                    let clip = singer
                        .sing(&score, lyrics::language(voice), strength, seed, rate)
                        .with_context(|| format!("Вокальная строка {}", i + 1))?;
                    let asset = keep_take(
                        &mut r,
                        format!("{} {}", if harmony { "Harmony" } else { "CHiAKi" }, i + 1),
                        score,
                        clip,
                    )?;
                    for &(bar, line) in &phrases {
                        if line != i {
                            continue;
                        }
                        let gain_db = if harmony {
                            if self.style == Style::CinematicPhonk {
                                -12
                            } else {
                                -15
                            }
                        } else if i < 4 {
                            -5
                        } else {
                            -4
                        };
                        place(
                            &mut r,
                            lane,
                            bar,
                            2,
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
        }
        r.pattern_id = active.context("Нет ударных")?;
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
                let plan = Plan::new(req.clone()).unwrap();
                let preview = plan.preview();
                req.lyrics = Some(preview["score"].as_str().unwrap().into());
                assert_eq!(plan.scores, Plan::new(req).unwrap().scores);
                for s in &plan.scores {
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
        let score = lyrics::scores(Style::Lofi, Voice::Ru, lyrics::example(Voice::Ru), 120, 57)
            .unwrap()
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
