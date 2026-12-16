//! Lightweight monophonic pitch sketch. Unvoiced frames are gaps.
use super::Audio;
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct PitchNote {
    pub key: u8,
    pub start: u64,
    pub length: u64,
    pub velocity: u8,
}

// YIN cumulative mean-normalized difference on a fixed-length overlap.
// Stop at the first deep local minimum, then interpolate fractional periods.
fn pitch(x: &[f32], hz: f32) -> Option<(u8, u8)> {
    let span = (hz / 72.).ceil() as usize + 1;
    let width = x.len() - span;
    let level = (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt();
    if level < 0.003 {
        return None;
    }
    let mut total = 0.;
    let (mut prev, mut here) = (1., 1.);
    for lag in 1..=span {
        let d = x[..width]
            .iter()
            .zip(&x[lag..])
            .map(|(a, b)| (a - b) * (a - b))
            .sum::<f32>();
        total += d;
        let next = if total > 1e-10 {
            d * lag as f32 / total
        } else {
            1.
        };
        if lag > (hz / 850.) as usize && here < 0.16 && here < prev && next >= here {
            let period =
                (lag - 1) as f32 + 0.5 * (prev - next) / (prev + next - 2. * here).max(1e-7);
            let f = hz / period;
            if (72.0..=850.0).contains(&f) {
                let key = (69. + 12. * (f / 440.).log2()).round() as u8;
                let velocity = (110. + 25. * level.log10()).clamp(32., 127.) as u8;
                return Some((key, velocity));
            }
        }
        prev = here;
        here = next;
    }
    None
}

pub(super) fn detect(a: &Audio, bpm: f64) -> Vec<PitchNote> {
    // Limit analysis time, not the duration of a sync edit. Use the louder
    // side so an inverted stereo pair still produces a melody.
    let samples = &a.pcm[..a.pcm.len().min(120 * a.rate as usize * a.channels)];
    let ch = if a.channels == 2
        && samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| p[1].abs() - p[0].abs())
            .sum::<f32>()
            > 0.
    {
        1
    } else {
        0
    };
    let step = (a.rate as usize / 4800).max(1);
    let hz = a.rate as f32 / step as f32;
    let data: Vec<_> = samples
        .chunks_exact(a.channels * step)
        .map(|p| p[ch..].iter().step_by(a.channels).sum::<f32>() / step as f32)
        .collect();
    let hop = (hz * 0.015).round() as usize;
    let ticks =
        |i: usize| (i as f64 * hop as f64 * step as f64 / a.rate as f64 * bpm * 16.).round() as u64;
    let mut notes = Vec::new();
    let mut run: Option<(usize, usize, u8, u8)> = None;
    let mut flush = |start, end, key, velocity| {
        if end >= start + 4 {
            notes.push(PitchNote {
                start: ticks(start),
                length: ticks(end) - ticks(start),
                key,
                velocity,
            });
        }
    };
    for (i, x) in data.windows(3 * hop).step_by(hop).enumerate() {
        let pos = i + 1;
        if let Some((key, v)) = pitch(x, hz) {
            if let Some((start, end, k, velocity)) = run {
                if key == k && pos <= end + 1 {
                    run = Some((start, pos + 1, k, velocity.max(v)));
                    continue;
                }
                flush(start, end, k, velocity);
            }
            run = Some((pos, pos + 1, key, v));
        }
    }
    if let Some((start, end, k, v)) = run {
        flush(start, end, k, v);
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn two_pitches_inverted_stereo_and_silence() {
        for rate in [8000, 44100, 48000, 96000] {
            let mut pcm = Vec::new();
            for i in 0..rate {
                let f = if i < rate / 3 {
                    220.
                } else if i > rate / 2 {
                    493.88
                } else {
                    0.
                };
                let x = (std::f32::consts::TAU * f * i as f32 / rate as f32).sin() * 0.4;
                pcm.extend([x, -x]);
            }
            let notes = detect(
                &Audio {
                    pcm,
                    rate,
                    channels: 2,
                },
                120.,
            );
            assert_eq!(notes.iter().map(|n| n.key).collect::<Vec<_>>(), [57, 71]);
            assert!(notes[1].start.abs_diff(960) < 50);
            assert!(notes[0].length.abs_diff(640) < 80);
        }
    }
}
