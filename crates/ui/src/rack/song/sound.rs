//! Stereo one-shots. The sampler plays C4 at unity rate, with a two-octave offset for bass.
use super::Style::{self, *};
use anyhow::Result;
use audio_engine::Clip;
use std::f32::consts::TAU;

fn sin(c: f32) -> f32 {
    (c * TAU).sin()
}
fn decay(t: f32, k: f32) -> f32 {
    (-t / k).exp()
}
fn saw(p: f32, harmonics: u8) -> f32 {
    (1..=harmonics)
        .map(|h| sin(p * f32::from(h)) / f32::from(h))
        .sum()
}
pub(super) fn sample(
    i: usize,
    style: Style,
    bpm: u16,
    rate: u32,
    seed: u32,
) -> Result<(&'static str, Clip)> {
    let names = match style {
        CinematicPhonk => [
            "Impact",
            "Arena clap",
            "Shaker",
            "Metal rim",
            "Saturated 808",
            "Horns",
            "Bronze",
            "Strings",
        ],
        LiquidDnb => [
            "Break kick",
            "Tight snare",
            "Ride",
            "Shuffle",
            "Reese",
            "Glass keys",
            "Droplets",
            "Haze",
        ],
        Synthwave => [
            "Pulse",
            "Gated snare",
            "Hi-hat",
            "Tom",
            "Octave bass",
            "Polysynth",
            "Neon",
            "Horizon",
        ],
        Lofi => [
            "Felt kick",
            "Brush",
            "Dust",
            "Wood",
            "Upright",
            "Tines",
            "Nylon",
            "Tape",
        ],
    };
    let beat = 60. / bpm as f32;
    let duration = [
        0.48,
        0.44,
        0.154,
        0.22,
        beat * 1.35,
        if style == CinematicPhonk {
            beat * 0.52
        } else {
            beat * 2.7
        },
        beat * 1.32,
        beat * 5.2,
    ][i];
    let len = (duration * rate as f32).round() as usize;
    let mut pcm = Vec::with_capacity(len * 2);
    let mut rng = seed.wrapping_add(i as u32 * 731);
    let mut last = 0.;
    let mut filtered = 0.;
    for f in 0..len {
        let t = f as f32 / rate as f32;
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let x = (rng >> 8) as f32 / 8388608. - 1.;
        let high = (x - last) * 0.72;
        last = x;
        filtered += 0.29 * (x - filtered);
        let fade = ((len - f) as f32 / (0.024 * rate as f32)).min(1.)
            * (t * if i < 4 { 2200. } else { 260. }).min(1.);
        for side in [-1., 1.] {
            let pitch = 261.62558 * t;
            let p = pitch * (1. + side * 0.003);
            let d = |tau| decay(t, tau);
            let v = match i {
                0 => {
                    let (base, tail) = match style {
                        Lofi => (57., 0.09),
                        CinematicPhonk => (47., 0.153),
                        _ => (53., 0.107),
                    };
                    let body = sin(base * t + 2.23 * (1. - d(0.019)) + 0.46 * (1. - d(0.002)));
                    let click = if style == Lofi { filtered } else { x };
                    if style == CinematicPhonk {
                        let smack = 0.56 * high
                            + 0.38 * sin(167. * t + 1.24 * (1. - d(0.005)))
                            + 0.27 * sin(96. * t);
                        0.88 * (2.08 * (body + 0.21 * sin(94. * t)) * d(0.129) + smack * d(0.026))
                            .tanh()
                    } else {
                        0.72 * (1.63 * body * d(tail) + 0.48 * click * d(0.006)).tanh()
                    }
                }
                1 => {
                    let body = sin(187. * t + 0.93 * (1. - d(0.012))) + 0.45 * sin(328. * t);
                    let noise = if style == Lofi {
                        filtered * 1.4
                    } else {
                        0.6 * x + 0.9 * filtered
                    };
                    let splash = match style {
                        Synthwave => 0.53 * d(0.33) * (1. - ((t - 0.18) * 35.).clamp(0., 1.)),
                        CinematicPhonk => {
                            0.61 * d(0.113)
                                + if t < 0.035 {
                                    0.54 * sin(90. * t).abs()
                                } else {
                                    0.
                                }
                        }
                        LiquidDnb => 0.91 * d(0.069),
                        Lofi => 0.73 * d(0.106),
                    };
                    (0.32 * body * d(0.063) + noise * splash).tanh()
                }
                2 => {
                    0.23 * (high + 0.18 * sin(6644. * t) * sin(9730. * t))
                        * d(if style == LiquidDnb { 0.054 } else { 0.033 })
                }
                3 => match style {
                    CinematicPhonk => {
                        0.62 * (sin(149. * t + 1.9 * (1. - d(0.015)))
                            + 0.4 * sin(238. * t)
                            + high * d(0.012))
                            * d(0.061)
                    }
                    Synthwave => 0.43 * sin(111. * t + 3.1 * (1. - d(0.042))) * d(0.088),
                    LiquidDnb => 0.54 * (filtered + 0.39 * x) * d(0.038),
                    _ => 0.36 * (sin(517. * t) + 0.43 * sin(887. * t) + x) * d(0.032),
                },
                4 => {
                    let b = pitch * 0.25;
                    let env = d(beat * 0.83);
                    match style {
                        CinematicPhonk => {
                            0.46 * ((sin(b) + 0.17 * sin(2. * b)) * env * 2.45).tanh()
                        }
                        LiquidDnb => {
                            0.37 * (sin(b)
                                + 0.26 * saw(2. * b * 1.009, 6)
                                + 0.24 * saw(2. * b * 0.991, 7))
                                * d(beat * 1.7)
                        }
                        Lofi => {
                            0.46 * (sin(b) + 0.31 * sin(b * 2.01) + 0.18 * sin(3. * b) * d(0.13))
                                * env
                        }
                        Synthwave => 0.31 * (sin(b) + 0.51 * saw(2. * b, 6)) * d(beat * 0.54),
                    }
                }
                5 => match style {
                    CinematicPhonk => {
                        let brass = pitch * (1. + 0.005 * side) - 0.25 * (1. - d(0.015));
                        let section = 0.65 * saw(brass, 11)
                            + 0.48 * saw(pitch * 1.993 + side * 0.21, 7)
                            + 0.34 * saw(pitch * 0.503 - side * 0.19, 7)
                            + 0.23 * sin(brass * 3.);
                        let gate = (1. - d(0.009)) * (1. - ((t / beat - 0.28) * 6.).clamp(0., 1.));
                        0.203 * (section * 1.29).tanh() * gate * (0.78 + 0.33 * d(0.058))
                    }
                    Synthwave => 0.084 * (saw(p, 5) + 0.54 * saw(pitch, 4)) * d(beat * 1.24),
                    _ => {
                        0.148
                            * (sin(p + 0.146 * d(0.096) * sin(2.998 * pitch))
                                + 0.21 * sin(2. * pitch))
                            * d(beat * 1.16)
                    }
                },
                6 => match style {
                    CinematicPhonk => {
                        0.20 * (sin(p + 0.27 * sin(1.48 * p) * d(0.11)) + 0.49 * sin(1.49 * p))
                            * d(beat * 0.36)
                    }
                    Synthwave => {
                        0.113
                            * (saw(p, 7) + 0.61 * saw(pitch, 5) + 0.49 * sin(p * 2.))
                            * d(beat * 0.53)
                    }
                    LiquidDnb => {
                        0.19 * (sin(p + 0.22 * sin(2. * pitch) * d(0.06))
                            + 0.41 * sin(pitch * 1.998))
                            * d(beat * 0.67)
                    }
                    Lofi => {
                        0.163
                            * (sin(p)
                                + 0.45 * sin(2. * pitch)
                                + 0.32 * sin(p * 3.01) * d(0.08)
                                + filtered * d(0.018))
                            * d(beat * 0.56)
                    }
                },
                _ => {
                    let slow = 0.11 * sin(t * 0.54 + side * 0.25);
                    let swell = (1. - d(0.19)) * d(beat * 5.);
                    if style == CinematicPhonk {
                        let bow = 0.041 * sin(5.1 * t + side * 0.31);
                        let ensemble = 0.52 * saw(p * 0.5 + slow, 7)
                            + 0.51 * saw(p + bow, 8)
                            + 0.43 * saw(pitch * 0.996 + 0.2 * side, 6)
                            + 0.31 * saw(1.997 * p + bow + 0.23, 5);
                        let pump = (1. - 0.45 * decay(t % beat, 0.077)).max(0.5);
                        0.115 * ensemble * swell * pump
                    } else {
                        0.063
                            * (saw(p * 0.5 + slow, 5)
                                + 0.62 * sin(pitch + slow)
                                + 0.39 * saw(p * 1.003, 4))
                            * swell
                    }
                }
            };
            pcm.push(v * fade);
        }
    }
    Ok((
        names[i],
        Clip::from_stereo(pcm, rate, rate, (len as u64, rate))?,
    ))
}
