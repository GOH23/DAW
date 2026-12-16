//! Non-destructive vocal timing edits. All offsets are shared by both channels.
//! Landmark neighbourhoods use original samples. Between them we overlap
//! short waveform-matched grains instead of changing the playback rate.
pub use super::pitch::PitchNote;
use super::{Audio, Report, peak, write_audio};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Settings {
    pub bpm: f64,
    pub grid: u32,
    pub strength: f64,
    pub window_ms: f64,
    pub markers: String,
    pub dry_run: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            bpm: 120.,
            grid: 480,
            strength: 0.8,
            window_ms: 85.,
            markers: String::new(),
            dry_run: false,
        }
    }
}
#[derive(Clone, Serialize, Debug)]
pub struct Point {
    pub source_ms: f64,
    pub target_ms: f64,
    pub tick: u64,
    pub delta_ms: f64,
}
#[derive(Serialize, Debug)]
pub struct Outcome {
    pub file: Option<PathBuf>,
    pub points: Vec<Point>,
    pub notes: Vec<PitchNote>,
    pub detected: usize,
    pub before: Report,
    pub after: Option<Report>,
    pub bpm: f64,
    pub reference: bool,
    pub dry_run: bool,
    pub estimated_bpm: Option<f64>,
}

// Compare the attack to both the local trough and the recent level. Resolve
// the attack inside its analysis hop, not at a rounded FFT/block boundary.
fn attacks(a: &Audio, drums: bool) -> Vec<usize> {
    let step = (a.rate as usize / 250).max(1);
    let peaks: Vec<f32> = a.pcm.chunks(step * a.channels).map(peak).collect();
    let max = peak(&peaks);
    if max < 0.000316 {
        return vec![];
    }
    let mut out = vec![];
    let mut i = 0;
    while i < peaks.len() {
        let prev = &peaks[i.saturating_sub(6)..i];
        let floor = peak(prev).max(max * 0.008);
        let rise = peak(&peaks[i..(i + 4).min(peaks.len())]);
        let threshold = if drums { 0.09 } else { 0.045 };
        if rise > max * threshold && rise > floor * if drums { 1.65 } else { 2.1 } {
            let from = i * step;
            let to = ((i + 4) * step).min(a.pcm.len() / a.channels);
            let edge = (max * 0.014).max(floor * 1.6);
            if let Some(pos) = a.pcm[from * a.channels..to * a.channels]
                .chunks_exact(a.channels)
                .position(|f| peak(f) >= edge)
            {
                out.push(from + pos);
                i += if drums { 16 } else { 30 };
                continue;
            }
        }
        i += 1;
    }
    out
}
fn tempo(drum: &[usize], rate: u32) -> Option<f64> {
    if drum.len() < 4 {
        return None;
    }
    let mut bins = [0f64; 211];
    for i in 0..drum.len() - 1 {
        for &other in drum[i + 1..].iter().take(6) {
            let t = (other - drum[i]) as f64 / rate as f64;
            for beats in 1..=4 {
                let b = 60. * beats as f64 / t;
                if (60.0..=208.).contains(&b) {
                    let j = b.round() as usize;
                    bins[j] += 1. / beats as f64;
                }
            }
        }
    }
    let best = (60..=208).max_by(|&a, &b| bins[a].total_cmp(&bins[b]))?;
    (bins[best] >= 2.).then_some(best as f64)
}
type Pair = (usize, usize);
#[derive(Clone, Copy, Default)]
struct Origin {
    vocal_ticks: f64,
    drums_ticks: Option<f64>,
}

#[cfg(test)]
fn anchors(
    a: &Audio,
    reference: Option<&Audio>,
    s: &Settings,
) -> Result<(Vec<Pair>, usize, Option<f64>)> {
    placed_anchors(a, reference, s, Origin::default())
}
fn placed_anchors(
    a: &Audio,
    reference: Option<&Audio>,
    s: &Settings,
    origin: Origin,
) -> Result<(Vec<Pair>, usize, Option<f64>)> {
    ensure!(
        (20.0..=300.).contains(&s.bpm)
            && [120, 240, 480, 960, 1920, 3840].contains(&s.grid)
            && (0.0..=1.).contains(&s.strength)
            && (1.0..=250.).contains(&s.window_ms),
        "Проверьте темп, сетку, силу и окно привязки"
    );
    let scale = a.rate as f64 / 1000.;
    let per_tick = a.rate as f64 * 60. / (s.bpm * 960.);
    let n = a.pcm.len() / a.channels;
    let manual = !s.markers.trim().is_empty();
    ensure!(
        !manual || reference.is_none(),
        "Выберите ручные точки или дорожку ритма"
    );
    let hits = reference.map(|r| attacks(r, true)).unwrap_or_default();
    let estimate = reference.and_then(|r| tempo(&hits, r.rate)).map(|raw| {
        // Resolve half/double time only with a close project-tempo match.
        [raw * 2., raw / 2.]
            .into_iter()
            .find(|b| (b / s.bpm - 1.).abs() < 0.025)
            .unwrap_or(raw)
    });
    let mut candidates = vec![];
    let detected;
    if manual {
        for token in s
            .markers
            .split([',', '\n'])
            .map(str::trim)
            .filter(|x| !x.is_empty())
        {
            let (time, tick) = token.split_once('=').context("Формат точки · мс=тик")?;
            let ms = time.trim().parse::<f64>()?;
            let tick = tick.trim().parse::<u64>()?;
            ensure!(
                ms.is_finite() && ms >= 0. && candidates.len() < 4096,
                "Проверьте время и число точек"
            );
            candidates.push((
                (ms * scale).round() as usize,
                (tick as f64 * per_tick).round() as usize,
            ));
        }
        detected = candidates.len();
    } else {
        let onsets = attacks(a, false);
        detected = onsets.len();
        let grid = per_tick * s.grid as f64;
        for x in onsets {
            let target = if let Some(r) = reference {
                let delta = origin
                    .drums_ticks
                    .map_or(0., |drums| (drums - origin.vocal_ticks) * per_tick);
                let at = ((x as f64 - delta) * r.rate as f64 / a.rate as f64).round() as usize;
                let k = hits.partition_point(|h| *h < at);
                let Some(t) = hits[k.saturating_sub(1)..(k + 1).min(hits.len())]
                    .iter()
                    .min_by_key(|h| h.abs_diff(at))
                else {
                    continue;
                };
                let local = (*t as f64 * a.rate as f64 / r.rate as f64 + delta).round();
                if local < 0. {
                    continue;
                }
                local as usize
            } else {
                let phase = origin.vocal_ticks.rem_euclid(s.grid as f64) * per_tick;
                let local = (((x as f64 + phase) / grid).round() * grid - phase).round();
                if local < 0. {
                    continue;
                }
                local as usize
            };
            if target < n && target.abs_diff(x) as f64 <= scale * s.window_ms {
                candidates.push((x, target));
            }
        }
    }
    let mut kept: Vec<Pair> = vec![];
    let gap = (scale * 55.) as usize;
    for (x, target) in candidates {
        ensure!(x < n && target < n, "Точка за пределами записи");
        let y = (x as f64 + (target as f64 - x as f64) * s.strength).round() as usize;
        if let Some(&(px, py)) = kept.last() {
            let dx = x.saturating_sub(px);
            let dy = y.saturating_sub(py);
            if dx.min(dy) < gap || dx > 2 * dy || dy > 2 * dx {
                ensure!(
                    !manual,
                    "Точки должны идти по порядку, не ближе 55 мс. Допустимое растяжение от 0,5 до 2"
                );
                continue;
            }
        }
        kept.push((x, y));
    }
    ensure!(
        !kept.is_empty(),
        "Нет подходящих атак. Измените окно или задайте ручные точки."
    );
    Ok((kept, detected, estimate))
}

// Normalized cross-correlation with a small penalty for moving off the warp
// curve. A coarse search followed by sample-accurate refinement bounds CPU cost.
fn matched(a: &Audio, from: isize, want: isize, width: usize) -> isize {
    let n = (a.pcm.len() / a.channels) as isize;
    let radius = (a.rate / 160) as isize;
    if from < 0
        || from + width as isize >= n
        || want < radius
        || want + radius + width as isize >= n
    {
        return want;
    }
    let stride = (a.rate as usize / 10000).max(1);
    let score = |offset: isize| {
        let mut ab = 0f64;
        let mut aa = 0f64;
        let mut bb = 0f64;
        for i in (0..width).step_by(stride) {
            for ch in 0..a.channels {
                let x = a.pcm[(from as usize + i) * a.channels + ch] as f64;
                let y = a.pcm[((want + offset) as usize + i) * a.channels + ch] as f64;
                aa += x * x;
                bb += y * y;
                ab += x * y;
            }
        }
        ab / (aa * bb + 1e-14).sqrt() - 0.05 * (offset as f64 / radius as f64).powi(2)
    };
    let mut best = (0, score(0));
    for d in (-radius..=radius).step_by(stride * 2) {
        let s = score(d);
        if s > best.1 {
            best = (d, s)
        }
    }
    let span = stride as isize * 2;
    for d in (best.0 - span).max(-radius)..=(best.0 + span).min(radius) {
        let s = score(d);
        if s > best.1 {
            best = (d, s)
        }
    }
    want + best.0
}
pub(super) fn warp(a: &Audio, points: &[Pair]) -> Vec<f32> {
    let n = a.pcm.len() / a.channels;
    let rate = a.rate as usize;
    let mut shifts = Vec::new();
    let shift = |(x, y): Pair| x as isize - y as isize;
    let mut current = shift(points[0]);
    let first = current;
    for adjacent in points.windows(2) {
        let (x0, y0) = adjacent[0];
        let (x1, y1) = adjacent[1];
        let next = shift((x1, y1));
        if next == current {
            continue;
        }
        let guard = (rate * 30 / 1000).min((x1 - x0).min(y1 - y0) / 4);
        let start = y0 + guard;
        let end = y1 - guard;
        let span = end - start;
        let width = (rate / 100).min(span / 2).max(1);
        let count = (span / (rate / 45)).max(1);
        for i in 1..=count {
            let at = start + (span - width) * i / count;
            let new = if i == count {
                next
            } else {
                let ideal = shift((x0, y0)) as f64
                    + (next - shift((x0, y0))) as f64 * i as f64 / count as f64;
                matched(
                    a,
                    at as isize + current,
                    at as isize + ideal.round() as isize,
                    width,
                ) - at as isize
            };
            if new != current {
                shifts.push((at, width, new));
                current = new;
            }
        }
    }
    let mut pcm = vec![0.; a.pcm.len()];
    let mut prev = first;
    let mut transitions = shifts.into_iter().peekable();
    for i in 0..n {
        while transitions
            .peek()
            .is_some_and(|(at, width, _)| i >= at + width)
        {
            prev = transitions.next().unwrap().2;
        }
        for ch in 0..a.channels {
            let sample = |d: isize| {
                let j = i as isize + d;
                if j < 0 || j >= n as isize {
                    0.
                } else {
                    a.pcm[j as usize * a.channels + ch]
                }
            };
            let mut x = sample(prev);
            if let Some(&(at, width, new)) = transitions.peek()
                && i >= at
            {
                let t = (i - at) as f32 / width as f32;
                x += (sample(new) - x) * t * t * (3. - 2. * t);
            }
            pcm[i * a.channels + ch] = x;
        }
    }
    pcm
}
pub enum Source<'a> {
    File(&'a Path),
    Stereo {
        frames: &'a [[f32; 2]],
        rate: u32,
        start: u64,
        offset_frames: u64,
    },
}

impl Source<'_> {
    fn read(self, bpm: f64) -> Result<(Audio, Option<f64>)> {
        match self {
            Self::File(p) => Ok((Audio::read(p)?, None)),
            Self::Stereo {
                frames,
                rate,
                start,
                offset_frames,
            } => {
                ensure!(
                    (8000..=384000).contains(&rate)
                        && frames.len() <= super::MAX_FRAMES
                        && offset_frames < (frames.len() as u64)
                        && frames.iter().flatten().all(|v| v.is_finite()),
                    "Некорректный звук Playlist"
                );
                let origin = start as f64 - offset_frames as f64 * bpm * 16. / rate as f64;
                Ok((
                    Audio {
                        rate,
                        channels: 2,
                        pcm: frames.as_flattened().to_vec(),
                    },
                    Some(origin),
                ))
            }
        }
    }
}

pub fn run(home: &Path, input: &Path, reference: Option<&Path>, s: &Settings) -> Result<Outcome> {
    run_sources(home, Source::File(input), reference.map(Source::File), s)
}
pub fn run_sources(
    home: &Path,
    input: Source<'_>,
    reference: Option<Source<'_>>,
    s: &Settings,
) -> Result<Outcome> {
    let (mut a, vocal) = input.read(s.bpm)?;
    let before = a.report();
    ensure!(before.onset_ms.is_some(), "Вокал почти не слышен");
    let rhythm = reference.map(|r| r.read(s.bpm)).transpose()?;
    let origin = Origin {
        vocal_ticks: vocal.unwrap_or_default(),
        drums_ticks: vocal.and_then(|_| rhythm.as_ref()?.1),
    };
    let has_reference = rhythm.is_some();
    let (pairs, detected, estimated_bpm) =
        placed_anchors(&a, rhythm.as_ref().map(|(r, _)| r), s, origin)?;
    drop(rhythm);
    let ms = |i: usize| (i as f64 * 100_000. / a.rate as f64).round() / 100.;
    let points = pairs
        .iter()
        .map(|&(x, y)| Point {
            source_ms: ms(x),
            target_ms: ms(y),
            tick: (y as f64 * s.bpm * 16. / a.rate as f64).round() as u64,
            delta_ms: ((ms(y) - ms(x)) * 100.).round() / 100.,
        })
        .collect();
    let mut out = Outcome {
        file: None,
        notes: vec![],
        points,
        detected,
        before,
        after: None,
        bpm: s.bpm,
        reference: has_reference,
        dry_run: s.dry_run,
        estimated_bpm,
    };
    if !s.dry_run {
        a.pcm = warp(&a, &pairs);
        let max = peak(&a.pcm).max(1.);
        if max > 1. {
            for v in &mut a.pcm {
                *v /= max;
            }
        }
        let report = a.report();
        ensure!(report.onset_ms.is_some(), "Все звуки за пределами записи");
        let dir = home.join("audio");
        std::fs::create_dir_all(&dir)?;
        let temp = tempfile::Builder::new().prefix("sync-").tempdir_in(&dir)?;
        let file = temp.path().join("vocal.wav");
        write_audio(&file, &a.pcm, a.rate, a.channels as u16)?;
        let path = dir.join(format!(
            "{}-vocal.wav",
            temp.path().file_name().unwrap().to_string_lossy()
        ));
        std::fs::hard_link(file, &path)?;
        out.file = Some(path);
        out.after = Some(report);
    }
    out.notes = super::pitch::detect(&a, s.bpm);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pulses(rate: usize, times: &[usize]) -> Audio {
        let mut pcm = vec![0.; rate * 6];
        for &t in times {
            for i in 0..rate / 4 {
                let pos = 2 * (t * rate / 1000 + i);
                let x = (std::f32::consts::TAU * 220. * i as f32 / rate as f32).cos() * 0.55;
                pcm[pos] = x;
                pcm[pos + 1] = x * (-0.5);
            }
        }
        Audio {
            pcm,
            channels: 2,
            rate: rate as u32,
        }
    }
    #[test]
    fn playlist_grid_and_drum_reference_compensate_different_clip_origins() {
        let a = pulses(48000, &[410, 870]);
        let drums = pulses(44100, &[250, 750]);
        let settings = Settings {
            strength: 1.,
            ..Default::default()
        };
        // Vocal starts 125 ms after the grid. Drums start 250 ms after it.
        let origin = Origin {
            vocal_ticks: 240.,
            drums_ticks: Some(480.),
        };
        for r in [None, Some(&drums)] {
            let (pairs, _, _) = placed_anchors(&a, r, &settings, origin).unwrap();
            assert_eq!(pairs, vec![(19680, 18000), (41760, 42000)]);
        }
    }
    #[test]
    fn correct_independent_early_and_late_attacks_without_retuning_or_stereo_drift() {
        let a = pulses(48000, &[560, 960, 1520, 1960]);
        let r = pulses(44100, &[500, 1000, 1500, 2000]);
        let settings = Settings {
            strength: 1.,
            ..Default::default()
        };
        let (points, _, tempo) = anchors(&a, Some(&r), &settings).unwrap();
        assert_eq!(tempo, Some(120.));
        assert_eq!(points, anchors(&a, None, &settings).unwrap().0);
        let y = warp(&a, &points);
        assert_eq!(a.pcm.len(), y.len());
        let out = Audio {
            pcm: y,
            channels: 2,
            rate: 48000,
        };
        assert_eq!(attacks(&out, false), vec![24000, 48000, 72000, 96000]);
        for f in out.pcm.as_chunks::<2>().0 {
            assert!((f[1] + f[0] * 0.5).abs() < 1e-6);
        }
        // Count positive-going zero crossings across the stretched region.
        for &(_, y) in &points {
            let cycles = (y..y + 9600)
                .filter(|i| out.pcm[i * 2] < 0. && out.pcm[i * 2 + 2] >= 0.)
                .count();
            assert!((43..=45).contains(&cycles), "{cycles}");
        }
    }
    #[test]
    fn markers_must_be_in_range_and_monotonic_and_zero_strength_is_identity() {
        let a = pulses(48000, &[560, 960, 1520, 1960]);
        let mut s = Settings {
            markers: "560=960,960=1920,1520=2880".into(),
            strength: 0.,
            ..Default::default()
        };
        let (map, _, _) = anchors(&a, None, &s).unwrap();
        assert!(warp(&a, &map) == a.pcm);
        s.strength = 1.;
        for m in [
            "99999=0",
            "560=1920,960=960",
            "0=9999999",
            "NaN=0",
            "-12=0",
            "500=960,510=961",
        ] {
            s.markers = m.into();
            assert!(anchors(&a, None, &s).is_err());
        }
    }
    #[test]
    fn analysis_does_not_write_and_applied_take_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let a = pulses(44100, &[450, 1020, 1500]);
        let input = dir.path().join("v.wav");
        write_audio(&input, &a.pcm, a.rate, 2).unwrap();
        let src = std::fs::read(&input).unwrap();
        let mut s = Settings {
            dry_run: true,
            ..Default::default()
        };
        let out = run(dir.path(), &input, None, &s).unwrap();
        assert!(out.file.is_none() && !dir.path().join("audio").exists());
        s.dry_run = false;
        let result = run(dir.path(), &input, None, &s).unwrap();
        assert!(result.file.unwrap().is_file());
        assert_eq!(result.before.frames, result.after.unwrap().frames);
        assert!(src == std::fs::read(input).unwrap());
    }
}
