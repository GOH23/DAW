//! Use the *voice* as the clock. All positions are absolute project frames.
//! Detect on audible slices only, then share a monotone map between instruments.
use super::{Audio, MAX_FRAMES, sync};
use anyhow::{Result, ensure};
use serde::Serialize;

#[derive(Clone, Copy)]
pub struct Region<'a> {
    pub start: usize,
    pub frames: &'a [[f32; 2]],
}

#[derive(Clone, Copy)]
pub struct Settings {
    pub rate: u32,
    pub bpm: f64,
    pub window_ms: f64,
    pub strength: f64,
    pub accents_only: bool,
}

#[derive(Debug, Serialize)]
pub struct Syllable {
    pub ms: f64,
    pub accent: bool,
    pub prominence: f32,
}

#[derive(Debug, Serialize)]
pub struct Move {
    pub tick: u64,
    pub beat_ms: f64,
    pub voice_ms: f64,
    pub shift_ms: f64,
    pub accent: bool,
}

#[derive(Debug, Serialize)]
pub struct Plan {
    pub syllables: Vec<Syllable>,
    pub moves: Vec<Move>,
    pub estimated_bpm: Option<f64>,
    pub hits_ms: Vec<f64>,
    #[serde(skip)]
    rate: u32,
    #[serde(skip)]
    map: Vec<(usize, usize)>,
}

struct Event {
    at: usize,
    level: f32,
    accent: bool,
}

// Compare 12 ms on either side of the rise. Find the strongest candidate
// in a syllable before applying the refractory period. Taking the first one
// instead can select a weak fricative and suppress the vowel that follows.
fn nuclei(rms: &[f32], maximum: f32) -> Vec<(usize, f32)> {
    let mut scores = Vec::with_capacity(rms.len());
    for i in 0..rms.len() {
        let before = rms[i.saturating_sub(6)..i].iter().sum::<f32>() / (6. * maximum);
        let after = rms[i..(i + 6).min(rms.len())].iter().sum::<f32>() / (6. * maximum);
        scores.push((after - before) * after.sqrt() / (before + 0.07));
    }
    let mut peaks = (0..scores.len())
        .filter(|&i| {
            scores[i] >= 0.23
                && (i == 0 || scores[i] > scores[i - 1])
                && (i + 1 == scores.len() || scores[i] >= scores[i + 1])
        })
        .collect::<Vec<_>>();
    peaks.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
    let mut occupied = vec![false; rms.len()];
    let mut result = Vec::new();
    for i in peaks {
        if occupied[i] {
            continue;
        }
        occupied[i.saturating_sub(62)..(i + 63).min(rms.len())].fill(true);
        let level = super::peak(&rms[i..(i + 32).min(rms.len())]);
        result.push((i, level));
    }
    result.sort_unstable_by_key(|p| p.0);
    result
}

fn transients(rms: &[f32], maximum: f32) -> Vec<(usize, f32)> {
    let len = rms.len();
    let env = (0..len)
        .map(|i| (rms[i] + rms[(i + 1).min(len - 1)]) * 0.5)
        .collect::<Vec<_>>();
    let mut candidates = Vec::new();
    let mut i = 0;
    while i < len {
        let base = super::peak(&env[i.saturating_sub(9)..i]);
        let rise = super::peak(&env[i..(i + 6).min(len)]);
        if rise > maximum * 0.048
            && rise > base * 1.64
            && let Some(j) = rms[i..(i + 8).min(len)]
                .iter()
                .position(|v| *v >= base + (rise - base) * 0.18)
        {
            i += j;
            candidates.push((i, super::peak(&env[i..(i + 32).min(len)])));
            i += 31;
        } else {
            i += 1;
        }
    }
    candidates
}

// Band-limit the vocal envelope so a breath or an early "s" does not pull the
// drums forward. On the guide, retain the broadband attack of a stick or pick.
fn detect(region: Region<'_>, rate: u32, voice: bool) -> Vec<Event> {
    let hop = rate as usize / 500;
    let pole = |hz: f32| 1. - (-std::f32::consts::TAU * hz / rate as f32).exp();
    let (bass, top) = (pole(105.), pole(if voice { 1600. } else { 350. }));
    let mut lo = [0.; 2];
    let mut hi = [0.; 2];
    let mut band = [0.; 2];
    let mut rms = Vec::new();
    for block in region.frames.chunks(hop) {
        let mut energy = 0.;
        for frame in block {
            for c in 0..2 {
                let x = frame[c].clamp(-4., 4.);
                lo[c] += bass * (x - lo[c]);
                hi[c] += top * (x - hi[c]);
                band[c] += top * (hi[c] - band[c]);
                let v = if voice {
                    band[c] - lo[c]
                } else {
                    x * 0.62 + hi[c] * 0.38
                };
                energy += v * v;
            }
        }
        rms.push((energy / (2 * block.len()) as f32).sqrt());
    }
    let maximum = super::peak(&rms);
    if maximum < 0.000316 {
        return vec![];
    }
    let candidates = if voice {
        nuclei(&rms, maximum)
    } else {
        transients(&rms, maximum)
    };
    let mut events = Vec::new();
    for (j, &(block, level)) in candidates.iter().enumerate() {
        let at = block * hop;
        let local = candidates[j.saturating_sub(4)..(j + 5).min(candidates.len())]
            .iter()
            .map(|(_, v)| *v)
            .fold(maximum * 0.26, f32::max);
        let first = j == 0 || at - candidates[j - 1].0 * hop > rate as usize * 42 / 100;
        let prominence = level / local;
        if prominence >= (if voice { 0.33 } else { 0.12 }) {
            events.push(Event {
                at: region.start + at,
                level: prominence,
                accent: prominence >= 0.87 || (first && prominence >= 0.55),
            });
        }
    }
    events
}

// Accumulate support from several beats, including the intervening eighth
// notes. A single loud dotted quarter must not dictate the tempo. The project
// clock breaks close half/double-time ties but never replaces missing evidence.
fn pulse(beats: &[Event], rate: u32, project: f64) -> Option<f64> {
    if beats.len() < 4 {
        return None;
    }
    let mut scores = [0f64; 209];
    for (i, beat) in beats.iter().enumerate() {
        for next in beats[i + 1..].iter().take(16) {
            let time = (next.at - beat.at) as f64 / rate as f64;
            if time > 4.05 {
                break;
            }
            if time < 0.11 {
                continue;
            }
            let weight = f64::from(beat.level * next.level).sqrt();
            for (multiple, importance) in [
                (0.5, 0.55),
                (1., 1.),
                (1.5, 0.32),
                (2., 0.83),
                (3., 0.4),
                (4., 0.65),
            ] {
                let center = 60. * multiple / time;
                let tolerance = (0.018 + time * 0.008) / time * center;
                let lo = ((center - tolerance).ceil() as usize).max(60);
                let hi = ((center + tolerance).floor() as usize).min(208);
                if lo > hi {
                    continue;
                }
                for (offset, score) in scores[lo..=hi].iter_mut().enumerate() {
                    let distance = ((lo + offset) as f64 - center) / tolerance;
                    *score += importance * weight * (1. - distance * distance).max(0.);
                }
            }
        }
    }
    let best = (60..=208).max_by(|&a, &b| scores[a].total_cmp(&scores[b]))?;
    if scores[best] < 1.8 {
        return None;
    }
    for n in [best * 2, best / 2] {
        if (60..=208).contains(&n)
            && (n as f64 / project).log2().abs() + 0.12 < (best as f64 / project).log2().abs()
            && scores[n] >= scores[best] * 0.79
        {
            return Some(n as f64);
        }
    }
    Some(best as f64)
}

impl Plan {
    /// The first target lane supplies the guide. Edges of *all* selected
    /// instrument clips are fixed landmarks, including crop boundaries.
    pub fn analyze(
        voice: &[Region<'_>],
        guide: &[Region<'_>],
        others: &[Region<'_>],
        s: Settings,
    ) -> Result<Self> {
        ensure!(
            (8000..=384000).contains(&s.rate)
                && (20.0..=300.).contains(&s.bpm)
                && (1.0..=250.).contains(&s.window_ms)
                && (0.0..=1.).contains(&s.strength),
            "Проверьте темп, частоту, силу и окно привязки"
        );
        for r in voice.iter().chain(guide).chain(others) {
            ensure!(
                (1..=MAX_FRAMES).contains(&r.frames.len())
                    && r.start <= usize::MAX / 4
                    && r.frames.iter().flatten().all(|x| x.is_finite()),
                "Некорректный звук Playlist"
            );
        }
        let events = |lane: &[Region<'_>], vocal| {
            let mut list = lane
                .iter()
                .flat_map(|r| detect(*r, s.rate, vocal))
                .collect::<Vec<_>>();
            list.sort_by_key(|e| e.at);
            list
        };
        let vowels = events(voice, true);
        let beats = events(guide, false);
        ensure!(
            !vowels.is_empty(),
            "Нет различимых слогов на дорожке вокала"
        );
        ensure!(!beats.is_empty(), "Нет различимых атак на дорожке ритма");
        let hits = beats.iter().map(|b| b.at).collect::<Vec<_>>();
        let estimated_bpm = pulse(&beats, s.rate, s.bpm);
        let ms = |x: usize| (x as f64 * 100000. / s.rate as f64).round() / 100.;
        let syllables = vowels
            .iter()
            .map(|v| Syllable {
                ms: ms(v.at),
                accent: v.accent,
                prominence: (v.level * 100.).round() / 100.,
            })
            .collect();
        let mut edges = guide
            .iter()
            .chain(others)
            .flat_map(|r| [r.start, r.start + r.frames.len() - 1])
            .collect::<Vec<_>>();
        edges.sort_unstable();
        let mut locks = edges.clone();
        locks.extend_from_slice(&hits);
        locks.sort_unstable();
        locks.dedup();

        // Resolve competing syllables and ghost notes once per group. Prefer
        // close pairs, with a small bonus for strong beats and stressed vowels.
        let window = (s.window_ms * s.rate as f64 / 1000.).round() as usize;
        let mut possible = Vec::new();
        for (i, v) in vowels.iter().enumerate() {
            if s.accents_only && !v.accent {
                continue;
            }
            let first = hits.partition_point(|&x| x < v.at.saturating_sub(window));
            for (j, b) in beats
                .iter()
                .enumerate()
                .skip(first)
                .take_while(|(_, b)| b.at <= v.at + window)
            {
                let distance = b.at.abs_diff(v.at) as f32 / window as f32;
                let cost = distance - 0.16 * b.level - 0.08 * v.level;
                possible.push((cost, i, j));
            }
        }
        possible.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut used = vec![false; vowels.len()];
        let mut matched = vec![None; hits.len()];
        for (_, v, b) in possible {
            if !used[v] && matched[b].is_none() {
                used[v] = true;
                matched[b] = Some(v);
            }
        }
        let mut map: Vec<(usize, usize)> = Vec::new();
        let mut moves = Vec::new();
        let guard = s.rate as usize * 36 / 1000;
        let mut previous_voice = None;
        for (k, &x) in locks.iter().enumerate() {
            let mut y = x;
            if k > 0
                && k + 1 < locks.len()
                && edges.binary_search(&x).is_err()
                && let Ok(b) = hits.binary_search(&x)
                && let Some(i) = matched[b]
                && previous_voice.is_none_or(|p| p < i)
            {
                let v = &vowels[i];
                let (px, py) = map[k - 1];
                let next = locks[k + 1];
                let left = x - px;
                let right = next - x;
                // Bound both the slope and the protected attack region. Treat
                // the next onset as fixed until we know it can also move.
                let lower = (py + (left / 2).max(guard)).max(x.saturating_sub(right));
                let upper = (py + left * 2).min(next.saturating_sub((right / 2).max(guard)));
                if lower <= x && x <= upper {
                    let want = (x as f64 + (v.at as f64 - x as f64) * s.strength).round() as usize;
                    y = want.clamp(lower, upper);
                    if y.abs_diff(x) < s.rate as usize * 4 / 1000 {
                        y = x;
                    }
                    previous_voice = Some(i);
                    moves.push(Move {
                        tick: (x as f64 * 16. * s.bpm / s.rate as f64).round() as u64,
                        beat_ms: ms(x),
                        voice_ms: ms(v.at),
                        shift_ms: ((ms(y) - ms(x)) * 100.).round() / 100.,
                        accent: v.accent,
                    });
                }
            }
            map.push((x, y));
        }
        // Return to the original clock across rests rather than stretching an
        // entire intro, tail or unrelated section between sparse landmarks.
        let reach = s.rate as usize * 32 / 100;
        let mut bounded = Vec::new();
        for pair in map.windows(2) {
            let (x, y) = pair[0];
            let (nx, ny) = pair[1];
            bounded.push((x, y));
            if nx - x > 2 * reach {
                if x != y {
                    bounded.push((x + reach, x + reach));
                }
                if nx != ny {
                    bounded.push((nx - reach, nx - reach));
                }
            }
        }
        if let Some(last) = map.last() {
            bounded.push(*last);
        }
        Ok(Self {
            syllables,
            moves,
            estimated_bpm,
            hits_ms: hits.into_iter().map(ms).collect(),
            map: bounded,
            rate: s.rate,
        })
    }

    /// Re-detect the rendered guide. Do not select a convenient new match
    /// elsewhere in the window if the expected transient was lost.
    pub fn measure(&self, guide: &[Region<'_>]) -> (usize, Option<f64>) {
        let mut hits = guide
            .iter()
            .flat_map(|r| detect(*r, self.rate, false))
            .map(|hit| hit.at as f64 * 1000. / self.rate as f64)
            .collect::<Vec<_>>();
        hits.sort_by(f64::total_cmp);
        let mut verified = 0;
        let mut sum = 0.;
        for m in &self.moves {
            let at = m.beat_ms + m.shift_ms;
            let k = hits.partition_point(|t| *t < at - 16.);
            if let Some(t) = hits.get(k)
                && *t <= at + 16.
            {
                verified += 1;
                sum += (t - m.voice_ms).abs();
            }
        }
        let mean = (verified > 0 && verified == self.moves.len())
            .then(|| (sum * 10. / verified as f64).round() / 10.);
        (verified, mean)
    }

    /// Interleaved stereo for the visible region only. No replacement is
    /// needed for a clip outside the edit, or with strength zero.
    pub fn render(&self, clip: Region<'_>) -> Result<Option<Vec<f32>>> {
        ensure!(
            (1..=MAX_FRAMES).contains(&clip.frames.len()) && clip.start <= usize::MAX / 4,
            "Пустой клип"
        );
        let end = clip.start + clip.frames.len() - 1;
        let a = self.map.partition_point(|p| p.0 < clip.start);
        let b = self.map.partition_point(|p| p.0 <= end);
        let points = &self.map[a..b];
        ensure!(
            points.first() == Some(&(clip.start, clip.start)) && points.last() == Some(&(end, end)),
            "Границы клипа не совпадают с анализом"
        );
        if points.iter().all(|(x, y)| x == y) {
            return Ok(None);
        }
        let local = points
            .iter()
            .map(|(x, y)| (x - clip.start, y - clip.start))
            .collect::<Vec<_>>();
        let audio = Audio {
            pcm: clip.frames.as_flattened().to_vec(),
            rate: self.rate,
            channels: 2,
        };
        Ok(Some(sync::warp(&audio, &local)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const RATE: u32 = 16000;
    fn settings() -> Settings {
        Settings {
            rate: RATE,
            bpm: 120.,
            window_ms: 120.,
            strength: 1.,
            accents_only: false,
        }
    }
    fn pulses(at: &[usize]) -> Vec<[f32; 2]> {
        let mut frames = vec![[0.; 2]; RATE as usize * 4];
        for &time in at {
            for j in 0..960 {
                let v = ((j as f32) * 0.18).cos() * (1. - j as f32 / 960.);
                frames[time * 16 + j] = [v, -v * 0.5];
            }
        }
        frames
    }
    fn region(frames: &[[f32; 2]]) -> Region<'_> {
        Region { frames, start: 0 }
    }
    #[test]
    fn only_move_the_band_and_hold_unmatched_beats_and_edges() {
        let drum = pulses(&[500, 1000, 1500, 2000, 2500, 3000, 3500]);
        let vocal = pulses(&[1100, 1440, 2080, 2499]);
        let r = region(&drum);
        let plan = Plan::analyze(&[region(&vocal)], &[r], &[], settings()).unwrap();
        assert_eq!(plan.syllables.len(), 4);
        assert_eq!(plan.estimated_bpm, Some(120.));
        assert_eq!(plan.moves.len(), 4);
        let out = plan.render(r).unwrap().unwrap();
        let (n, mean) = plan.measure(&[region(out.as_chunks::<2>().0)]);
        assert_eq!(n, 4);
        assert!(mean.unwrap() <= 1.);
        assert_eq!(plan.measure(&[]), (0, None));
        for (src, want) in [
            (500, 500),
            (1000, 1100),
            (1500, 1440),
            (2000, 2080),
            (2500, 2500),
            (3500, 3500),
        ] {
            assert_eq!(out[want * 32], 1.);
            if want != src {
                assert!(out[src * 32].abs() < 0.1);
            }
        }
        assert!(out.as_chunks::<2>().0.iter().all(|x| x[1] == -x[0] * 0.5));
        assert_eq!(drum, pulses(&[500, 1000, 1500, 2000, 2500, 3000, 3500]));
    }
    #[test]
    fn fast_eighth_notes_and_dotted_quarters_do_not_set_the_clock() {
        let b = (0usize..32)
            .flat_map(|i| {
                [0, 300, 600, 800, 1000, 1200, 1400].map(|ms| Event {
                    at: (i * 1600 + ms) * 16,
                    level: if ms % 400 == 0 { 1. } else { 0.65 },
                    accent: false,
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(pulse(&b, RATE, 128.), Some(150.));
        assert_eq!(pulse(&b[..3], RATE, 120.), None);
    }

    #[test]
    fn weak_preceding_consonant_does_not_replace_the_main_nucleus() {
        let mut env = vec![0.; 164];
        env[40..63].fill(0.39);
        env[70..120].fill(0.92);
        assert_eq!(nuclei(&env, 0.92), [(70, 0.92)]);
    }
    #[test]
    fn respect_offsets_trims_silence_and_shared_cuts() {
        let a = pulses(&[100, 1160, 1680]);
        let b = pulses(&[500, 1000, 1500, 2000, 2500, 3000]);
        let voice = Region {
            start: 8000,
            frames: &a[1600..],
        };
        let beat = region(&b);
        let other = Region {
            start: 24000,
            frames: &b[24000..],
        };
        let plan = Plan::analyze(&[voice], &[beat], &[other], settings()).unwrap();
        let data = plan.render(other).unwrap().unwrap();
        assert_eq!(data[0], 1.);
        assert!(data[580 * 32] > 0.95);
        assert!(plan.render(region(&b[0..3])).is_err());
        let silence = vec![[0.; 2]; 1000];
        assert!(Plan::analyze(&[region(&silence)], &[beat], &[], settings()).is_err());
        let mut s = settings();
        s.strength = 0.;
        let no_op = Plan::analyze(&[voice], &[beat], &[], s).unwrap();
        assert!(no_op.render(beat).unwrap().is_none());
        s.window_ms = f64::NAN;
        assert!(Plan::analyze(&[voice], &[beat], &[], s).is_err());
    }
}
