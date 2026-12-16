//! Offline PCM inspection and non-destructive edits. All time estimates use
//! original file frames, never resampled or clipped playback buffers.
pub mod follow;
mod pitch;
pub mod singing;
pub mod sync;
use crate::write_audio;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::path::{Path, PathBuf};

const MAX_FRAMES: usize = 48_000 * 605;
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub rate: u32,
    pub channels: u16,
    pub frames: usize,
    pub duration_seconds: f64,
    pub peak_dbfs: f64,
    pub rms_dbfs: f64,
    pub full_scale_frames: usize,
    pub dc: f64,
    pub onset_ms: Option<f64>,
    pub tail_ms: Option<f64>,
    pub warnings: Vec<&'static str>,
}

struct Audio {
    pcm: Vec<f32>,
    rate: u32,
    channels: usize,
}

fn db(x: f64) -> f64 {
    (20. * x.max(1e-6).log10() * 100.).round() / 100.
}

fn peak(pcm: &[f32]) -> f32 {
    pcm.iter().fold(0f32, |p, x| p.max(x.abs()))
}

impl Audio {
    fn read(path: &Path) -> Result<Self> {
        let mut wav = hound::WavReader::open(path)?;
        let spec = wav.spec();
        let channels = spec.channels as usize;
        ensure!(
            (1..=2).contains(&channels)
                && (8000..=384000).contains(&spec.sample_rate)
                && (1..=MAX_FRAMES).contains(&(wav.duration() as usize)),
            "Нужен непустой WAV моно или стерео до 29 млн кадров"
        );
        let pcm = match spec.sample_format {
            hound::SampleFormat::Float => {
                wav.samples::<f32>().collect::<hound::Result<Vec<_>>>()?
            }
            hound::SampleFormat::Int => {
                let scale = 2f32.powi(i32::from(spec.bits_per_sample) - 1);
                wav.samples::<i32>()
                    .map(|x| x.map(|v| v as f32 / scale))
                    .collect::<hound::Result<Vec<_>>>()?
            }
        };
        ensure!(
            !pcm.is_empty()
                && pcm.len().is_multiple_of(channels)
                && pcm.iter().all(|x| x.is_finite()),
            "Повреждённые или неполные данные WAV"
        );
        Ok(Self {
            pcm,
            rate: spec.sample_rate,
            channels,
        })
    }

    fn bounds(&self, threshold: f32) -> Option<(usize, usize)> {
        let mut blocks = self.pcm.chunks_exact(self.channels);
        let first = blocks.position(|f| peak(f) >= threshold)?;
        let last = self
            .pcm
            .chunks_exact(self.channels)
            .rposition(|f| peak(f) >= threshold)?;
        Some((first, last + 1))
    }

    fn report(&self) -> Report {
        let frames = self.pcm.len() / self.channels;
        let mut total = 0.;
        let mut dc = [0f64; 2];
        let mut full_scale_frames = 0;
        for frame in self.pcm.chunks_exact(self.channels) {
            full_scale_frames += usize::from(peak(frame) >= 0.9999);
            for (sum, &v) in dc.iter_mut().zip(frame) {
                let x = f64::from(v);
                *sum += x;
                total += x * x;
            }
        }
        let dc = dc[0].abs().max(dc[1].abs()) / frames as f64;
        let level = peak(&self.pcm);
        // Relative -36 dB onset, with an absolute -70 dB floor.
        let span = self.bounds((level * 0.01585).max(0.000316));
        let ms = |n: usize| (n as f64 * 100_000. / self.rate as f64).round() / 100.;
        let mut warnings = Vec::new();
        if span.is_none() {
            warnings.push("near_silence");
        }
        if full_scale_frames > 0 {
            warnings.push("near_full_scale");
        }
        if dc > 0.01 {
            warnings.push("dc_offset");
        }
        Report {
            frames,
            channels: self.channels as u16,
            rate: self.rate,
            duration_seconds: frames as f64 / self.rate as f64,
            peak_dbfs: db(level.into()),
            rms_dbfs: db((total / self.pcm.len() as f64).sqrt()),
            full_scale_frames,
            dc,
            onset_ms: span.map(|s| ms(s.0)),
            tail_ms: span.map(|s| ms(frames - s.1)),
            warnings,
        }
    }

    fn taper(&mut self, in_ms: usize, out_ms: usize) {
        let frames = self.pcm.len() / self.channels;
        let fade_in = (self.rate as usize * in_ms / 1000).min(frames / 3);
        let fade_out = (self.rate as usize * out_ms / 1000).min(frames / 3);
        for (i, f) in self.pcm.chunks_exact_mut(self.channels).enumerate() {
            let from_end = frames - i - 1;
            let gain = if i < fade_in {
                i as f32 / fade_in as f32
            } else if from_end < fade_out {
                from_end as f32 / fade_out as f32
            } else {
                continue;
            };
            for x in f {
                *x *= gain;
            }
        }
    }

    fn one_shot(&mut self) -> Result<()> {
        let (first, last) = self
            .bounds((peak(&self.pcm) * 0.004).max(0.00025))
            .context("Нет слышимого сигнала")?;
        let pre = self.rate as usize * 3 / 1000;
        let post = self.rate as usize * 35 / 1000;
        self.pcm.truncate((last + post) * self.channels);
        self.pcm.drain(..first.saturating_sub(pre) * self.channels);
        // Never soften an attack that already starts at the first sample.
        self.taper(usize::from(first >= pre), 6);
        Ok(())
    }

    fn vocal(&mut self) {
        // 65 Hz high-pass followed by a stereo-linked 2.5:1 compressor.
        // No lookahead, no gating and no removal of a vocal pickup.
        let rate = self.rate as f32;
        let decay = (-std::f32::consts::TAU * 65. / rate).exp();
        let mut low = [0f32; 2];
        for frame in self.pcm.chunks_exact_mut(self.channels) {
            for (x, state) in frame.iter_mut().zip(&mut low) {
                *state += (1. - decay) * (*x - *state);
                *x -= *state;
            }
        }
        let threshold = (0.25 * peak(&self.pcm)).max(1e-5);
        let attack = (-1. / (rate * 0.006)).exp();
        let release = (-1. / (rate * 0.085)).exp();
        let mut env = 0.;
        for frame in self.pcm.chunks_exact_mut(self.channels) {
            let level = peak(frame);
            let slope = if level > env { attack } else { release };
            env = slope * env + (1. - slope) * level;
            if env > threshold {
                let gain = (threshold / env).powf(0.6);
                for x in frame {
                    *x *= gain;
                }
            }
        }
    }

    fn align(&mut self, anchor_ms: Option<f64>, tick: u32, bpm: f64) -> Result<()> {
        ensure!((20.0..=300.).contains(&bpm), "Неверный темп");
        let frames = self.pcm.len() / self.channels;
        let anchor = if let Some(ms) = anchor_ms {
            ensure!(ms.is_finite() && ms >= 0., "Проверьте время опорной точки");
            (ms * self.rate as f64 / 1000.).round() as usize
        } else {
            self.bounds((peak(&self.pcm) * 0.01585).max(0.000316))
                .context("Нет слышимого входа")?
                .0
        };
        ensure!(anchor < frames, "Опорная точка за пределами файла");
        let target = (tick as f64 * 60. * self.rate as f64 / (bpm * 960.)).round() as usize;
        if target > anchor {
            let pad = target - anchor;
            ensure!(
                pad <= MAX_FRAMES - frames,
                "Сдвиг превышает предел длительности WAV"
            );
            let count = pad * self.channels;
            self.pcm.resize(self.pcm.len() + count, 0.);
            self.pcm.rotate_right(count);
        } else if target < anchor {
            let skip = (anchor - target) * self.channels;
            self.pcm.copy_within(skip.., 0);
            let end = self.pcm.len() - skip;
            self.pcm[end..].fill(0.);
        }
        Ok(())
    }

    fn loop_to(&mut self, bars: u32, bpm: f64) -> Result<()> {
        ensure!(
            bars > 0 && (20.0..=300.).contains(&bpm),
            "Проверьте темп и число тактов"
        );
        let target = (bars as f64 * 240. * self.rate as f64 / bpm).round() as usize;
        ensure!(target <= MAX_FRAMES, "Слишком длинный луп");
        let size = target * self.channels;
        if self.pcm.len() < size {
            self.taper(2, 4);
            let period = self.pcm.len();
            self.pcm.reserve(size - period);
            while self.pcm.len() < size {
                let count = self.pcm.len().min(size - self.pcm.len());
                self.pcm.extend_from_within(..count);
            }
        } else {
            self.pcm.truncate(size);
        }
        self.taper(2, 4);
        Ok(())
    }
}

pub fn inspect(path: &Path) -> Result<Report> {
    Ok(Audio::read(path)?.report())
}

#[derive(Clone, Copy)]
pub enum Edit {
    Align {
        anchor_ms: Option<f64>,
        tick: u32,
        bpm: f64,
    },
    Normalize,
    OneShot,
    Vocal,
    Loop {
        bars: u32,
        bpm: f64,
    },
}

/// Write a new library asset. Never mutate or replace the source file.
pub fn prepare(
    home: &Path,
    source: &Path,
    edit: Edit,
    peak_db: f32,
) -> Result<(PathBuf, Report, Report)> {
    ensure!(
        (-24.0..=0.).contains(&peak_db),
        "Целевой пик от −24 до 0 дБ"
    );
    let mut audio = Audio::read(source)?;
    let before = audio.report();
    ensure!(before.onset_ms.is_some(), "Почти тишина. Усиление отменено");
    let label = match edit {
        Edit::Align {
            anchor_ms,
            tick,
            bpm,
        } => {
            audio.align(anchor_ms, tick, bpm)?;
            "aligned"
        }
        Edit::Normalize => "level",
        Edit::OneShot => {
            audio.one_shot()?;
            "oneshot"
        }
        Edit::Vocal => {
            audio.vocal();
            "voice"
        }
        Edit::Loop { bars, bpm } => {
            audio.loop_to(bars, bpm)?;
            "loop"
        }
    };
    let level = peak(&audio.pcm);
    ensure!(
        level.is_finite() && level >= 0.000316,
        "В выбранной области нет сигнала"
    );
    let gain = if matches!(edit, Edit::Align { .. }) {
        1. / level.max(1.)
    } else {
        10f32.powf(peak_db / 20.) / level
    };
    for x in &mut audio.pcm {
        *x *= gain;
    }
    let dir = home.join("audio");
    std::fs::create_dir_all(&dir)?;
    let temp = tempfile::Builder::new().prefix("edit-").tempdir_in(&dir)?;
    let staged = temp.path().join("audio.wav");
    write_audio(&staged, &audio.pcm, audio.rate, audio.channels as u16)?;
    let name = temp.path().file_name().unwrap().to_string_lossy();
    let dest = dir.join(format!("{name}-{label}.wav"));
    let after = audio.report();
    std::fs::hard_link(staged, &dest)?;
    Ok((dest, before, after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn inspect_reports_real_stereo_frames_and_quiet_edges() {
        let mut pcm = vec![0.; 2000];
        pcm[201] = -1.;
        pcm[1798] = 0.5;
        let signal = Audio {
            pcm,
            channels: 2,
            rate: 10000,
        };
        let r = signal.report();
        assert_eq!((r.frames, r.full_scale_frames), (1000, 1));
        assert_eq!((r.onset_ms, r.tail_ms), (Some(10.), Some(10.)));
        assert_eq!(r.peak_dbfs, 0.);
        assert!(r.warnings.contains(&"near_full_scale"));
    }

    #[test]
    fn edits_keep_sources_and_stereo_timing_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("take.wav");
        let mut samples = vec![0.; 48000 * 2];
        for i in 12000..24000 {
            samples[i * 2] = (i as f32 * 0.077).sin() * 0.3;
            samples[i * 2 + 1] = -samples[i * 2] * 0.5;
        }
        write_audio(&path, &samples, 48000, 2).unwrap();
        let original = fs::read(&path).unwrap();
        for edit in [
            Edit::Normalize,
            Edit::Vocal,
            Edit::OneShot,
            Edit::Loop {
                bars: 1,
                bpm: 174.2,
            },
        ] {
            let (new, before, after) = prepare(dir.path(), &path, edit, -6.).unwrap();
            assert_eq!(fs::read(&path).unwrap(), original);
            assert_eq!(after.peak_dbfs, -6.);
            assert_eq!(after.full_scale_frames, 0);
            let audio = Audio::read(&new).unwrap();
            assert!(
                audio
                    .pcm
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|s| (s[1] + 0.5 * s[0]).abs() < 0.00001)
            );
            match edit {
                Edit::Loop { .. } => {
                    assert_eq!(after.frames, 66131);
                    assert_eq!(audio.pcm.last(), Some(&0.));
                }
                Edit::OneShot => {
                    assert!(after.frames < 15000);
                    assert!((after.onset_ms.unwrap() - 3.).abs() < 0.1);
                }
                _ => {
                    assert_eq!(after.frames, before.frames);
                    assert_eq!(after.onset_ms, before.onset_ms);
                }
            }
        }
    }

    #[test]
    fn anchor_alignment_moves_both_channels_without_pitch_or_gain_changes() {
        let mut a = Audio {
            pcm: vec![0.; 96000],
            rate: 48000,
            channels: 2,
        };
        a.pcm[48000] = 0.5;
        a.pcm[48001] = -0.75;
        a.align(None, 480, 120.).unwrap();
        assert_eq!(&a.pcm[24000..24002], &[0.5, -0.75]);
        assert_eq!(a.pcm.len(), 96000);
        a.align(Some(250.), 960, 120.).unwrap();
        assert_eq!(&a.pcm[48000..48002], &[0.5, -0.75]);
        assert_eq!(a.pcm.len(), 120000);
        assert!(a.align(Some(1600.), 0, 120.).is_err());
        assert!(a.align(None, u32::MAX, 20.).is_err());
    }

    #[test]
    fn silence_is_reported_but_never_amplified_or_published() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.wav");
        write_audio(&path, &[0.; 1024], 44100, 1).unwrap();
        let r = inspect(&path).unwrap();
        assert_eq!(r.onset_ms, None);
        assert!(r.warnings.contains(&"near_silence"));
        assert!(prepare(dir.path(), &path, Edit::Normalize, -1.).is_err());
        assert!(!dir.path().join("audio").exists());
    }
}
