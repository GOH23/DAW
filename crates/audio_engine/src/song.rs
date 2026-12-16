//! Offline compilation of a Playlist into sample-addressable stereo regions.
//! Every stream is sorted and non-overlapping. The callback follows at most
//! MAX_STREAMS cursors, without searching the editable project or cloning PCM.
use crate::mixer::{Buses, INSERTS, MixerDsp};
use crate::{
    Clip, Rack,
    plan::{Plan, frames_for_tick},
};
use anyhow::{Context, Result, ensure};
use project_model::{AssetId, ClipSource, MASTER, Project};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const MAX_STREAMS: usize = 32;
const MAX_REGIONS: usize = 65_536;
const UNIT: u64 = 1 << 32;

#[derive(Clone, Debug)]
pub(crate) struct Song {
    pub rate: u32,
    pub bpm: f64,
    pub cue: Option<u64>,
    streams: Vec<Vec<Region>>,
}

#[derive(Clone, Debug)]
struct Region {
    source: Source,
    start: u64,
    end: u64,
    clip: Clip,
    phase: u64,
    step: u64,
    gain: f32,
}

#[derive(Clone, Copy, Debug)]
enum Source {
    Channel(project_model::ChannelId),
    Bus(usize),
}

impl Region {
    fn sample(&self, frame: u64) -> [f32; 2] {
        let local = frame - self.start;
        // The compiler caps end at the last available source frame.
        let phase = self.phase + local * self.step;
        let pos = (phase >> 32) as usize;
        let a = self.clip.frames()[pos];
        let b = self.clip.frames()[(pos + 1).min(self.clip.frames().len() - 1)];
        let f = phase as u32 as f32 / UNIT as f32;
        let ramp = ((self.end - self.start) / 2).clamp(1, 64);
        let fade = if self.end - self.start < 3 {
            1.
        } else {
            local.min(self.end - frame - 1).min(ramp) as f32 / ramp as f32
        };
        let gain = fade * self.gain;
        std::array::from_fn(|i| (a[i] + (b[i] - a[i]) * f) * gain)
    }
}

impl Song {
    pub fn seek(&self, at: u64) -> [usize; MAX_STREAMS] {
        let mut positions = [0; MAX_STREAMS];
        for (next, stream) in positions.iter_mut().zip(&self.streams) {
            *next = stream.partition_point(|r| r.end <= at);
        }
        positions
    }

    /// Calls are consecutive except on wrap, where the renderer resets indices.
    pub fn sample(&self, at: u64, indices: &mut [usize; MAX_STREAMS], mixer: &MixerDsp) -> Buses {
        let mut mix = Buses::default();
        for (stream, i) in self.streams.iter().zip(indices) {
            if stream.get(*i).is_some_and(|r| r.end <= at) {
                *i += 1;
            }
            if let Some(region) = stream.get(*i)
                && region.start <= at
            {
                let frame = region.sample(at);
                match region.source {
                    Source::Bus(bus) => mix.add(bus, frame),
                    Source::Channel(ch) => mixer.route(&mut mix, ch, frame),
                }
            }
        }
        mix
    }
}

impl Plan {
    /// Set an explicit start inside the Song, overriding position-preserving
    /// replacement. This only changes the initial pass, subsequent wraps use 0.
    pub fn cue_song(&mut self, tick: project_model::Tick) -> Result<()> {
        let song = self.song.as_mut().context("Требуется план Song")?;
        let at = frames_for_tick(tick, song.bpm, song.rate)?;
        ensure!(at < self.frames, "Позиция за пределами Song");
        song.cue = Some(at);
        Ok(())
    }

    /// Resolve all PatternId references anew for each publication. A WAV keeps
    /// its native playback speed and an offset in output-rate PCM frames.
    /// Pattern placements crop the actual one-shots, including tails crossing
    /// the left edge. Muted lanes still contribute to the loop duration.
    pub fn compile_song(
        project: &Project,
        rack: &Rack,
        assets: &BTreeMap<AssetId, Clip>,
        rate: u32,
    ) -> Result<Self> {
        let bpm = project.bpm;
        ensure!(
            bpm.is_finite() && bpm > 0. && rate > 0,
            "Некорректный темп или частота"
        );
        let frame = |tick| frames_for_tick(tick, bpm, rate);
        let mut regions = Vec::new();
        let mut checked = BTreeSet::new();
        let mut frames = 0;
        for lane in &project.playlist.lanes {
            for p in &lane.clips {
                let left = frame(p.start)?;
                let right = frame(p.end().context("Переполнение длины Playlist")?)?;
                ensure!(left < right, "Пустой клип Playlist");
                frames = frames.max(right);
                let mut add = |clip: &Clip,
                               start: u64,
                               skipped: u64,
                               step: u64,
                               gain: f32,
                               source: Source|
                 -> Result<()> {
                    ensure!(
                        clip.rate == rate && !clip.frames.is_empty(),
                        "Неверная частота или пустой WAV"
                    );
                    let limit = (clip.frames.len() as u64)
                        .checked_mul(UNIT)
                        .context("Слишком длинный WAV")?;
                    let Some(phase) = skipped.checked_mul(step).filter(|pos| *pos < limit) else {
                        return Ok(());
                    };
                    let count = (limit - phase).div_ceil(step);
                    let end = right.min(start.saturating_add(count));
                    if !lane.muted && start < end {
                        ensure!(
                            regions.len() < MAX_REGIONS,
                            "Слишком много звуков в Playlist"
                        );
                        regions.push(Region {
                            source,
                            start,
                            end,
                            clip: clip.clone(),
                            phase,
                            step,
                            gain,
                        });
                    }
                    Ok(())
                };
                match p.source {
                    ClipSource::Audio {
                        asset,
                        offset_frames,
                        gain_db,
                        insert,
                    } => {
                        ensure!(
                            insert == MASTER
                                || (insert.0 <= INSERTS as u64
                                    && project.mixer.inserts.contains_key(&insert)),
                            "Не найден Insert"
                        );
                        let clip = assets.get(&asset).context("Не найден WAV в Playlist")?;
                        ensure!(
                            offset_frames < clip.frames().len() as u64,
                            "Смещение за границей WAV"
                        );
                        ensure!((-48..=0).contains(&gain_db), "Уровень клипа от −48 до 0 дБ");
                        let gain = 10f32.powf(gain_db as f32 / 20.);
                        add(
                            clip,
                            left,
                            offset_frames,
                            UNIT,
                            gain,
                            Source::Bus(insert.0 as usize),
                        )?;
                    }
                    ClipSource::Pattern { id, offset } => {
                        let pattern = project
                            .patterns
                            .get(&id)
                            .context("Не найден паттерн Playlist")?;
                        let crop_end = offset
                            .checked_add(p.length)
                            .filter(|&t| t <= pattern.length)
                            .context("Клип выходит за границы паттерна")?;
                        if checked.insert(id) {
                            Plan::compile(pattern, bpm, rate)?;
                        }
                        for note in &pattern.notes {
                            if note.start >= crop_end {
                                continue;
                            }
                            let clip = rack.get(note.channel).context("Не найден семпл канала")?;
                            let step = (2f64.powf((note.key as f64 - 60.) / 12.) * UNIT as f64)
                                .round() as u64;
                            let (start, skipped) = if note.start >= offset {
                                (frame(p.start + (note.start - offset))?, 0)
                            } else {
                                (left, frame(offset)? - frame(note.start)?)
                            };
                            add(
                                clip,
                                start,
                                skipped,
                                step,
                                note.velocity as f32 / 100.,
                                Source::Channel(note.channel),
                            )?;
                        }
                    }
                }
            }
        }
        ensure!(frames > 0, "Добавьте паттерн или WAV в Playlist");
        regions.sort_by_key(|r| r.start);
        let mut streams: Vec<Vec<Region>> = Vec::new();
        for r in regions {
            if let Some(stream) = streams
                .iter_mut()
                .find(|s| s.last().is_none_or(|old| old.end <= r.start))
            {
                stream.push(r);
            } else {
                ensure!(
                    streams.len() < MAX_STREAMS,
                    "В Song одновременно звучит больше {MAX_STREAMS} голосов"
                );
                streams.push(vec![r]);
            }
        }
        Ok(Self {
            frames,
            events: vec![],
            song: Some(Song {
                rate,
                bpm,
                streams,
                cue: None,
            }),
        })
    }
}
