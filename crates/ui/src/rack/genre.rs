//! Editable pattern templates. Every voice is a normal sampler channel and
//! repeating a bar links its PatternId, just like repeating it in Playlist.
pub(super) mod sound;
use super::{BAR_TICKS, ChannelRack, Mode};
use Genre::*;
use anyhow::{Result, ensure};
use project_model::{ChannelId, ClipSource, InsertId, Note, Placement, STEP_TICKS};
use serde_json::{Value, json};
use sound::{Drum, KIT, random};
use std::path::PathBuf;
use studio_control::{Beat, Genre};

const LANES: [&str; 6] = ["Batida", "Tambor", "808", "Hook", "Vox", "Acordes"];
const BUS: [u64; 8] = [1, 1, 2, 2, 3, 4, 4, 4];
const LANE: [usize; 8] = [0, 0, 1, 1, 2, 3, 4, 5];

#[derive(clap::Args)]
pub struct Offline {
    #[command(flatten)]
    beat: Beat,
    /// New .daw file. Without --output print the plan only.
    #[arg(long)]
    output: Option<PathBuf>,
}
impl Offline {
    pub fn run(self) -> Result<()> {
        let plan = Recipe::new(self.beat)?;
        let mut result = plan.preview();
        if let Some(path) = self.output {
            ensure!(
                path.extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("daw")),
                "Укажите новый файл .daw"
            );
            let rack = plan.build(48000)?;
            rack.session().save(&path, false)?;
            result["output"] = json!(path);
        }
        println!("{result}");
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub struct Recipe {
    genre: Genre,
    bpm: u16,
    bars: u32,
    seed: u32,
}
impl Recipe {
    pub fn new(beat: Beat) -> Result<Self> {
        let genre = beat.genre;
        let bpm = beat.bpm.unwrap_or_else(|| genre.bpm());
        let bars = beat.bars.unwrap_or(16);
        ensure!(
            matches!(bars, 4 | 8 | 16 | 32),
            "Длина · 4, 8, 16 или 32 такта"
        );
        ensure!((80..=200).contains(&bpm), "Темп от 80 до 200 BPM");
        Ok(Self {
            genre,
            bpm,
            bars,
            seed: beat.seed.unwrap_or(7),
        })
    }
    pub fn preview(self) -> Value {
        let mut lanes = LANES.to_vec();
        if self.bars >= 16 {
            lanes.push("Virada FX");
        }
        json!({"genre":self.genre,"name":self.genre.name(),"bars":self.bars,"bpm":self.bpm,"seed":self.seed,
            "seconds":self.bars as f64*240./self.bpm as f64,"lanes":lanes,"kit":KIT.map(|x|x.name(self.genre))})
    }

    pub fn build(self, rate: u32) -> Result<ChannelRack> {
        let mut r = ChannelRack::default();
        r.project.bpm = self.bpm as f64;
        r.project.playlist.lanes.clear();
        for name in LANES {
            r.project.playlist.add_lane(name);
        }
        r.project.patterns.clear();
        let mut ids = [ChannelId(0); 8];
        for (i, sound) in KIT.into_iter().enumerate() {
            let clip = sound.sample(self.genre, self.bpm, rate, self.seed)?;
            let name = sound.name(self.genre);
            let id = r
                .add_row(format!("{name}.wav"), clip, [false; 16], None)
                .map_err(anyhow::Error::msg)?;
            ids[i] = id;
            let ch = r.project.channels.get_mut(&id).unwrap();
            ch.insert = Some(InsertId(BUS[i]));
            ch.name = name.into();
            r.rows[i].name = name.into();
        }
        for (bus, name) in
            r.project
                .mixer
                .inserts
                .values_mut()
                .zip(["Batida", "Percussão", "Sub", "Melodia"])
        {
            bus.name = name.into();
        }
        let fx = &mut r.project.mixer.effects;
        fx[0].limiter = true;
        fx[0].compressor = 0.22;
        fx[2].room = 0.13;
        fx[3].sidechain = 1;
        fx[3].compressor = 0.82;
        fx[4].room = 0.46;
        fx[4].delay = if matches!(self.genre, Montagem | Bruxaria) {
            0.19
        } else {
            0.12
        };
        let mut active = None;
        let mut versions = [0; 6];
        for bar in 0..self.bars {
            let parts = self.notes(bar, ids);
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
                if lane == 0 && (active.is_none() || bar == 4) {
                    active = Some(id);
                }
                r.project
                    .playlist
                    .place(
                        None,
                        lane,
                        Placement {
                            start: u64::from(bar) * BAR_TICKS,
                            length: BAR_TICKS,
                            source: ClipSource::Pattern { id, offset: 0 },
                        },
                    )
                    .map_err(anyhow::Error::msg)?;
            }
        }
        if self.bars >= 16 {
            self.transitions(&mut r, rate)?;
        }
        r.pattern_id = active.ok_or_else(|| anyhow::anyhow!("Нет ударных"))?;
        r.selected = Some(ids[Drum::Kick as usize]);
        r.arrangement.mode = Mode::Song;
        r.resync_steps();
        r.session().plan(true, None)?;
        Ok(r)
    }

    fn transitions(self, r: &mut ChannelRack, rate: u32) -> Result<()> {
        let lane = r.project.playlist.lanes.len();
        r.project.playlist.add_lane("Virada FX");
        let fx = sound::sweep(rate, self.bpm, self.seed)?;
        let wave = crate::Waveform::new(&fx, rate);
        let asset = r.keep_audio("Virada.wav".into(), wave, fx);
        for bar in [4, 12, 20, 28] {
            if bar >= self.bars {
                break;
            }
            r.project
                .playlist
                .place(
                    None,
                    lane,
                    Placement {
                        start: u64::from(bar - 1) * BAR_TICKS,
                        length: BAR_TICKS * 2,
                        source: ClipSource::Audio {
                            asset,
                            offset_frames: 0,
                            gain_db: if bar % 16 == 4 { 0 } else { -6 },
                            insert: InsertId(4),
                        },
                    },
                )
                .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    fn notes(self, bar: u32, ids: [ChannelId; 8]) -> [Vec<Note>; 6] {
        use Drum::*;
        let mut parts: [Vec<Note>; 6] = Default::default();
        let g = self.genre;
        let looped = self.bars <= 8;
        let intro = !looped && bar < 4;
        let bridge = self.bars == 32 && (16..20).contains(&bar);
        let outro = !looped && bar + 2 >= self.bars;
        let stop = !looped && (bar == 3 || bar == 19 || bar + 1 == self.bars);
        let fill = bar % 4 == 3;
        let strong = !intro && !bridge && !outro;
        let answer = bar % 8 >= 4;
        let variation = bar >= self.bars / 2 && self.bars >= 8;
        let motif = (bar % 4) as usize;
        let key = [-2, 0, 1, 3, 2, 0, 3, 0][self.seed as usize % 8];
        let chord = match g {
            Montagem => [0, -4, 3, -2],
            Funk => [0, 0, 5, 0],
            Mandelao => [0, 0, 1, -2],
            Bruxaria => [0, 1, 0, -1],
            BrazilianPhonk => [0, -2, -4, -2],
        }[motif];
        let swing = match g {
            Funk => 37,
            Mandelao => 23,
            Montagem => 12,
            Bruxaria => 8,
            BrazilianPhonk => 0,
        };
        let mut rng = self.seed.wrapping_mul(65537).wrapping_add(bar % 4);
        // Position and nominal editor length are in sixteenths. The sampler
        // plays each hit's own envelope. Song clips cut tails at the bar line.
        let mut hit = |sound: Drum, step: u64, offset: i32, vel: i32, len: u64| {
            if stop && step >= if outro { 9 } else { 12 } {
                return;
            }
            let i = sound as usize;
            let start = STEP_TICKS * step + if step % 2 == 1 { swing } else { 0 };
            parts[LANE[i]].push(Note {
                channel: ids[i],
                key: (60 + offset) as u8,
                start,
                length: (STEP_TICKS * len).min(BAR_TICKS - start),
                velocity: (vel + (random(&mut rng) * 4.) as i32).clamp(1, 127) as u8,
            });
        };
        let groove = groove(g);
        if strong || bar == 2 || (bridge && bar >= 18) || (outro && !stop) {
            for &step in groove.kick {
                if !(fill && step >= 12 || variation && step == 7 && answer) {
                    hit(Kick, step, 0, if step % 4 == 0 { 105 } else { 92 }, 2);
                }
            }
            if fill && strong {
                hit(Kick, 14, 0, 102, 2);
            }
            if variation && answer && !fill && !groove.kick.contains(&11) {
                hit(Kick, 11, 0, 82, 2);
            }
        }
        if strong || bar % 4 >= 1 {
            for &step in groove.clap {
                hit(Caixa, step, 0, 96, 1);
            }
            if fill && !stop {
                for step in 13..16 {
                    hit(
                        Caixa,
                        step,
                        (step - 13) as i32,
                        48 + (step as i32 - 13) * 17,
                        1,
                    );
                }
            }
        }
        if strong || bar % 4 >= 1 {
            for step in 0..16 {
                let on = match g {
                    BrazilianPhonk => step % 2 == 0 || (step > 10 && (answer || fill)),
                    Funk => step % 4 != 0,
                    Mandelao => step % 4 == 2,
                    Bruxaria => matches!(step, 1 | 3 | 6 | 9 | 11 | 14 | 15),
                    Montagem => step % 4 == 2 || (step % 4 == 3 && answer) || step == 5,
                };
                if on {
                    hit(
                        Hat,
                        step,
                        if step % 4 == 2 { 0 } else { 3 },
                        if step % 4 == 2 { 88 } else { 45 },
                        1,
                    );
                }
            }
            for &(step, pitch) in groove.tom {
                hit(Tambor, step, pitch, if step % 4 == 3 { 93 } else { 72 }, 2);
            }
            if fill {
                hit(Tambor, 12, 5, 102, 2);
                if !groove.tom.iter().any(|&(s, _)| s == 15) {
                    hit(Tambor, 15, -5, 98, 1);
                }
            }
        }
        if strong || (intro && bar == 2) || (outro && stop) {
            for &step in groove.bass {
                if !outro || step == 0 {
                    let pitch = if step >= 12 && fill {
                        7
                    } else if variation && step == 6 {
                        12
                    } else {
                        0
                    };
                    hit(Bass, step, key + chord + pitch, 98, 3);
                }
            }
        }
        let stripped = strong && motif == 2 && (variation || (bar > 4 && !answer));
        if !bridge || bar % 2 == 1 {
            let turn = (bar % 2 == 1) ^ ((self.seed & 1) == 0);
            let melody = if turn { groove.reply } else { groove.call };
            for &(step, pitch) in melody {
                if ((intro && bar == 0 || bridge || outro) && step % 2 != 0)
                    || (stripped && step < 8)
                {
                    continue;
                }
                let octave = if variation && answer && step >= 8 && pitch <= 5 {
                    12
                } else {
                    0
                };
                let offset = if matches!(g, Bruxaria | Mandelao) {
                    chord
                } else {
                    0
                };
                hit(
                    Hook,
                    step,
                    key + offset + pitch + octave,
                    if intro { 75 } else { 95 },
                    2,
                );
            }
        }
        if (strong && (fill || (answer && motif == 0))) || motif == 1 || stop {
            let chants: &[u64] = match g {
                Montagem => {
                    if fill {
                        &[2, 5, 6, 10]
                    } else {
                        &[3, 10]
                    }
                }
                Funk => &[0, 3, 9, 14],
                Mandelao => &[1, 4, 10],
                Bruxaria => &[2, 3, 10, 15],
                BrazilianPhonk => &[3, 13],
            };
            for (j, &step) in chants.iter().enumerate() {
                let pitch = if j % 3 == 1 { 3 } else { 0 };
                hit(
                    Chant,
                    step,
                    key + chord + pitch,
                    if j % 2 == 0 { 82 } else { 57 },
                    2,
                );
            }
        }
        if intro
            || bridge
            || outro
            || (looped && fill)
            || (matches!(g, Montagem | BrazilianPhonk) && answer)
            || g == Funk
        {
            let third = if chord == 0 || g == Funk { 3 } else { 4 };
            let time = if g == Funk && strong { 2 } else { 0 };
            for interval in [0, third, 7] {
                hit(
                    Keys,
                    time,
                    key + chord + interval,
                    if strong { 63 } else { 98 },
                    8,
                );
            }
        }
        for part in &mut parts {
            part.sort_by_key(|n| n.start);
        }
        parts
    }
}

struct Groove {
    kick: &'static [u64],
    clap: &'static [u64],
    tom: &'static [(u64, i32)],
    bass: &'static [u64],
    call: &'static [(u64, i32)],
    reply: &'static [(u64, i32)],
}
fn groove(g: Genre) -> Groove {
    match g {
        Montagem => Groove {
            kick: &[0, 3, 6, 8, 11, 14],
            clap: &[4, 12],
            tom: &[(2, 5), (5, -4), (7, 0), (10, 5), (13, -4), (15, 0)],
            bass: &[0, 6, 11],
            call: &[(0, 12), (3, 7), (5, 8), (6, 7), (8, 3), (11, 5), (14, 7)],
            reply: &[(0, 8), (3, 7), (6, 3), (8, 5), (10, 3), (11, 2), (14, 0)],
        },
        Funk => Groove {
            kick: &[0, 3, 6, 10, 12],
            clap: &[4, 7, 12],
            tom: &[
                (2, 5),
                (5, 0),
                (7, 7),
                (8, -4),
                (9, 0),
                (11, 5),
                (14, 2),
                (15, 5),
            ],
            bass: &[0, 6, 12],
            call: &[(2, 7), (5, 12), (7, 7), (10, 10), (13, 7)],
            reply: &[(1, 3), (3, 0), (7, 5), (9, 0), (14, 3)],
        },
        Mandelao => Groove {
            kick: &[0, 3, 7, 10, 14],
            clap: &[5, 12],
            tom: &[(2, -6), (4, 9), (8, -6), (11, 9), (15, -4)],
            bass: &[0, 4, 7, 10, 14],
            call: &[(2, 0), (6, 0), (9, 7), (13, 0)],
            reply: &[(1, 0), (4, 12), (6, 7), (10, 0), (15, -5)],
        },
        Bruxaria => Groove {
            kick: &[0, 2, 5, 8, 11, 13],
            clap: &[3, 7, 12],
            tom: &[(1, 1), (4, -4), (6, 3), (10, -1), (15, -5)],
            bass: &[0, 5, 8, 13],
            call: &[(0, -5), (3, 1), (7, 0), (9, 6), (12, 1), (14, 0)],
            reply: &[(2, 7), (4, 6), (5, 7), (8, 0), (11, -1), (13, 0)],
        },
        BrazilianPhonk => Groove {
            kick: &[0, 3, 6, 8, 10, 14],
            clap: &[4, 12],
            tom: &[(3, 0), (7, 7), (11, -3), (15, 5)],
            bass: &[0, 6, 10, 14],
            call: &[
                (0, 0),
                (2, 12),
                (3, 7),
                (5, 8),
                (6, 7),
                (8, 0),
                (10, 3),
                (12, 5),
                (14, 7),
            ],
            reply: &[
                (0, 8),
                (2, 7),
                (4, 3),
                (6, 0),
                (8, 12),
                (11, 10),
                (13, 7),
                (15, 3),
            ],
        },
    }
}

/// Drum accents of the first full bar for the style selector.
pub fn accents(g: Genre) -> [&'static [u64]; 2] {
    let p = groove(g);
    [p.kick, p.clap]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rack::session::Session;
    use std::collections::BTreeSet;

    fn recipe(genre: Genre, bars: u32) -> Recipe {
        Recipe::new(Beat {
            genre,
            bars: Some(bars),
            bpm: None,
            seed: Some(7),
        })
        .unwrap()
    }

    #[test]
    fn styles_have_distinct_hits_repeatable_variations_and_portable_patterns() {
        let mut rhythms = BTreeSet::new();
        let dir = tempfile::tempdir().unwrap();
        for genre in Genre::ALL {
            let plan = recipe(genre, 16);
            let rack = plan.build(24000).unwrap();
            assert!(rhythms.insert(groove(genre).kick));
            assert_eq!(rack.len(), 8);
            assert_eq!(rack.mode(), Mode::Song);
            assert_eq!(rack.bpm(), genre.bpm() as f64);
            assert_eq!(rack.playlist().lanes.len(), 7);
            assert!(rack.playlist().lanes.iter().all(|l| !l.clips.is_empty()));
            assert!(!rack.pattern().unwrap().notes.is_empty());
            for row in rack.rows() {
                let samples = row.clip.frames().as_flattened();
                assert!(samples.iter().all(|v| v.is_finite() && v.abs() <= 1.));
                assert!(samples.iter().any(|v| v.abs() > 0.05));
            }
            let file = dir.path().join(format!("{genre:?}.daw"));
            rack.session().save(&file, false).unwrap();
            let saved = Session::load(&file, None).unwrap();
            assert_eq!(
                saved.plan(true, None).unwrap().1.frames(),
                (24000. * 16. * 240. / rack.bpm()).round() as u64
            );
            assert_eq!(saved.restore().unwrap().project, rack.project);
            let ids = std::array::from_fn(|i| rack.rows()[i].channel);
            assert_eq!(plan.notes(4, ids), plan.notes(4, ids));
            assert_ne!(plan.notes(4, ids), Recipe { seed: 8, ..plan }.notes(4, ids));
        }
    }

    #[test]
    fn all_sections_have_audible_notes_and_valid_grid_positions() {
        for genre in Genre::ALL {
            for bars in [4, 8, 16, 32] {
                let plan = recipe(genre, bars);
                for bar in 0..bars {
                    let notes = plan.notes(bar, std::array::from_fn(|i| ChannelId(i as u64 + 1)));
                    let mut keys = BTreeSet::new();
                    for note in notes.into_iter().flatten() {
                        assert!(note.start + note.length <= BAR_TICKS && note.length > 0);
                        assert!(
                            keys.insert((note.channel, note.start, note.key)),
                            "{genre:?} {bar} {note:?}"
                        );
                    }
                    assert!(!keys.is_empty());
                }
            }
        }
        let mut beat = Beat {
            genre: Funk,
            bars: Some(0),
            bpm: None,
            seed: None,
        };
        assert!(Recipe::new(beat).is_err());
        beat.bars = Some(8);
        beat.bpm = Some(0);
        assert!(Recipe::new(beat).is_err());
    }
}
