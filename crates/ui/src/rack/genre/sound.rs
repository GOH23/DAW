//! Original stereo one-shots. Generated on the project worker, never in CPAL.
use super::Genre;
use anyhow::Result;
use audio_engine::Clip;
use std::f32::consts::TAU;

#[derive(Clone, Copy)]
pub(super) enum Drum {
    Kick,
    Caixa,
    Hat,
    Tambor,
    Bass,
    Hook,
    Chant,
    Keys,
}
pub(super) const KIT: [Drum; 8] = [
    Drum::Kick,
    Drum::Caixa,
    Drum::Hat,
    Drum::Tambor,
    Drum::Bass,
    Drum::Hook,
    Drum::Chant,
    Drum::Keys,
];

pub(super) fn random(state: &mut u32) -> f32 {
    *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
    (*state >> 8) as f32 / 8388608. - 1.
}

fn wave(cycles: f32) -> f32 {
    (TAU * cycles).sin()
}
fn decay(t: f32, seconds: f32) -> f32 {
    (-t / seconds).exp()
}
// Integral of an exponentially falling instantaneous frequency in cycles.
fn drop(t: f32, amount: f32, time: f32) -> f32 {
    amount * time * (1. - decay(t, time))
}

impl Drum {
    pub fn name(self, g: Genre) -> &'static str {
        match self {
            Self::Kick => "Grave",
            Self::Caixa => "Caixa",
            Self::Hat => "Chocalho",
            Self::Tambor => "Tambor",
            Self::Bass => "Sub 808",
            Self::Chant => match g {
                Genre::Montagem => "Vox · Vai",
                Genre::Funk => "Vox · Ei",
                Genre::Mandelao => "Vox · Uh",
                Genre::Bruxaria => "Vox · Ha",
                Genre::BrazilianPhonk => "Vox · Ya",
            },
            Self::Keys => "Bruma",
            Self::Hook => match g {
                Genre::Funk => "Cuíca",
                Genre::Mandelao => "Sirene",
                Genre::Bruxaria => "Ferro",
                Genre::Montagem => "Cristal",
                Genre::BrazilianPhonk => "Cowbell",
            },
        }
    }

    pub fn sample(self, g: Genre, bpm: u16, rate: u32, seed: u32) -> Result<Clip> {
        use Genre::*;
        // Kit root F. Pitch envelopes and decay follow the chosen tempo.
        let beat = 60. / bpm as f32;
        let hard = matches!(g, Mandelao | Bruxaria | BrazilianPhonk);
        let (duration, peak) = match self {
            Self::Kick => (0.27, 0.74),
            Self::Caixa => (0.19, 0.35),
            Self::Hat => (0.10, 0.14),
            Self::Tambor => (0.18, 0.43),
            Self::Bass => (beat * 1.05, 0.50),
            Self::Hook => (beat * 1.04, 0.28),
            Self::Chant => (beat * 0.64, if g == Montagem { 0.216 } else { 0.175 }),
            Self::Keys => (beat * 3.1, 0.118),
        };
        let frames = (rate as f32 * duration).round() as usize;
        let mut out = Vec::with_capacity(frames * 2);
        let mut state = seed ^ 0x7ed43;
        let mut max = 0.0001f32;
        let mut prev = 0.;
        let mut low = 0.;
        let mut slow = 0.;
        let mut high = 0.;
        let mut last = 0.;
        let coeff = |hz: f32| 1. - (-TAU * hz / rate as f32).exp();
        let (c1, c2, c3) = (coeff(740.), coeff(5200.), coeff(8300.));
        for i in 0..frames {
            let t = i as f32 / rate as f32;
            let u = t / duration;
            let noise = random(&mut state);
            low += c2 * (noise - low);
            slow += c1 * (noise - slow);
            high += c3 * (noise - high);
            let band = low - slow;
            let air = noise - high;
            let (mid, side) = match self {
                Self::Kick => {
                    let phase = 52. * t + drop(t, 112., 0.016) + drop(t, 890., 0.0016);
                    let body = wave(phase)
                        + 0.20 * wave(phase * 2.)
                        + 0.21 * wave(phase * 3.) * decay(t, 0.041);
                    let punch = 1.1 * band * decay(t, 0.006);
                    let drive = if hard { 3.9 } else { 2.7 };
                    (
                        (drive * body + punch).tanh() * decay(t, 0.118) * (1. - u * u),
                        0.,
                    )
                }
                Self::Caixa => {
                    let snap = [0., 0.009, 0.019]
                        .into_iter()
                        .filter(|&x| t >= x)
                        .map(|x| decay(t - x, 0.0048))
                        .sum::<f32>();
                    let body = wave(191. * t + drop(t, 115., 0.013)) * decay(t, 0.042);
                    let brush = band * (0.62 * snap + 0.85 * decay(t, 0.060))
                        + 0.14 * air * decay(t, 0.046);
                    ((body * 0.50 + brush * 1.6).tanh(), brush * 0.15)
                }
                Self::Hat => {
                    let metal =
                        wave(6760. * t) * wave(2520. * t) + wave(4173. * t) * wave(1978. * t);
                    let amp = decay(t, 0.024);
                    ((air + 0.17 * metal) * amp, 0.22 * prev * amp)
                }
                Self::Tambor => {
                    let p = t * 139. + drop(t, 121., 0.019);
                    let head = wave(p) + 0.30 * wave(1.63 * p) + 0.21 * wave(2.34 * p);
                    let hit = (head * 1.54 + band * 0.54 * decay(t, 0.008)).tanh();
                    (hit * decay(t, 0.059), 0.)
                }
                Self::Bass => {
                    let p = t * 43.65353 + drop(t, 14., 0.015);
                    let body =
                        wave(p) + 0.27 * wave(p * 2.) + 0.19 * wave(p * 3.) + 0.05 * wave(p * 6.);
                    let drive = match g {
                        Mandelao => 4.8,
                        Bruxaria => 3.7,
                        BrazilianPhonk => 2.8,
                        _ => 2.25,
                    };
                    let clipped = (body * drive).tanh();
                    let mix = if hard { 0.78 } else { 0.5 };
                    let amp = (1. - decay(t, 0.006)) * decay(u, 1.9) * (1. - u.powi(6));
                    ((mix * clipped + (1. - mix) * body) * amp, 0.)
                }
                Self::Hook => {
                    let p = 349.228 * t;
                    let env =
                        (1. - decay(t, 0.002)) * decay(u, if g == Montagem { 0.56 } else { 0.33 });
                    let (x, y) = match g {
                        Montagem => {
                            // Stereo detuned brass with a transient above the dark octave.
                            let stack = |v: f32| {
                                let q = (p * 0.5 + drop(t, 13., 0.018)) * v;
                                let mut value = 0.;
                                for h in 1..=13 {
                                    let k = h as f32;
                                    let fm = 0.22 * decay(t, 0.06) * wave(q * 2.);
                                    value +=
                                        (TAU * q * k + fm * k).sin() / k.sqrt() * decay(u, 2.4 / k);
                                }
                                (1.27 * value).tanh()
                            };
                            let (l, r) = (stack(0.991), stack(1.009));
                            (
                                0.32 * stack(1.) + 0.34 * (l + r) + 0.34 * wave(p),
                                0.38 * (l - r),
                            )
                        }
                        Funk => {
                            let s = p * 0.5 + drop(t, 153., 0.028) - drop(t, 52., 0.085);
                            (
                                wave(s) + 0.44 * wave(2. * s) + 0.22 * wave(3. * s),
                                0.1 * wave(2.01 * s),
                            )
                        }
                        Mandelao => {
                            let s = p * 1.5 + drop(t, 130., 0.021) + 0.028 * wave(t * 10.);
                            (
                                (2.2 * wave(s) + wave(1.005 * s)).tanh(),
                                0.20 * wave(s * 0.993),
                            )
                        }
                        Bruxaria => {
                            let s = p * (1. + 0.006 * wave(t * 5.));
                            let saw = (TAU * s + 3.4 * wave(s * 1.498) * decay(t, 0.113)).sin();
                            (
                                (1.38 * saw + 0.61 * wave(1.057 * p)).tanh(),
                                0.33 * wave(p * 0.973),
                            )
                        }
                        BrazilianPhonk => {
                            let ring = wave(p)
                                + 0.48 * wave(1.49 * p)
                                + 0.44 * wave(p * 2.99)
                                + 0.16 * wave(p * 4.44);
                            (
                                (ring * 1.65).tanh() + 0.35 * wave(2. * p),
                                0.09 * wave(1.496 * p),
                            )
                        }
                    };
                    (x * env, y * env)
                }
                Self::Chant => {
                    // Short voiced diphthong with frication, pitch fall and
                    // independent formant trajectories. No recorded vocals.
                    let (q, f1, f2, glide1, glide2) = match g {
                        Montagem => (1., 760., 1210., -460., 1100.),
                        Funk => (1.11, 550., 1890., -210., 460.),
                        Mandelao => (0.72, 390., 1010., -90., -170.),
                        Bruxaria => (0.70, 660., 1130., 120., 160.),
                        BrazilianPhonk => (0.75, 370., 2050., 360., -810.),
                    };
                    let glide = (u * 2.35 - 0.64).clamp(0., 1.);
                    let p =
                        q * (168. * t + drop(t, 42., 0.056) - 13. * t * u + 0.013 * wave(26. * t));
                    let mut voice = 0.;
                    let base = q * (168. + 42. * decay(t, 0.056) - 26. * u);
                    let attack = (u * 13. - 0.65).clamp(0., 1.);
                    let fric = band * decay(u, if g == Bruxaria { 0.54 } else { 0.055 });
                    for i in 1..=30 {
                        let h = i as f32;
                        let f = h * base;
                        let res = |hz: f32, bw: f32| 1. / (1. + ((f - hz) / bw).powi(2));
                        let gain = 0.26 / h
                            + res(f1 + glide1 * glide, 100.)
                            + 0.52 * res(f2 + glide2 * glide, 123.)
                            + 0.21 * res(2740., 175.);
                        voice += wave(h * p + 0.08 * h.sin()) * gain;
                    }
                    let env = (1. - u.powi(3)) * (1. - 0.32 * glide);
                    let x = (0.79 * voice * attack + 0.54 * fric + 0.05 * band).tanh() * env;
                    (x, 0.06 * x * wave(t * 5.))
                }
                Self::Keys => {
                    let p = 174.614 * t;
                    let env = decay(u, 0.65) * (1. - u * u) * (1. - decay(t, 0.023));
                    let keys = |d: f32| {
                        wave(p * d)
                            + 0.37 * wave(2. * p * d)
                            + 0.23 * wave(3. * p * d)
                            + 0.08 * wave(6. * p * d)
                    };
                    let (l, r) = (keys(0.997), keys(1.003));
                    ((keys(1.) + 0.36 * (l + r)) * env, (l - r) * 0.31 * env)
                }
            };
            prev = air;
            // Keep the saturated bass centered and free of DC.
            last += 0.0009 * (mid - last);
            let mid = if matches!(self, Self::Bass) {
                mid - last
            } else {
                mid
            };
            let edge = (t * 3000.).min(1.) * ((duration - t) * 130.).clamp(0., 1.);
            for x in [mid + side, mid - side] {
                max = max.max((x * edge).abs());
                out.push(x * edge);
            }
        }
        for x in &mut out {
            *x *= peak / max;
        }
        Clip::from_stereo(out, rate, rate, (frames as u64, rate))
    }
}

/// A bar of rising filtered noise, a short breath before the downbeat,
/// then a stereo crash and descending pitch sweep. Kept off the kick bus.
pub(in crate::rack) fn sweep(rate: u32, bpm: u16, mut seed: u32) -> Result<Clip> {
    let bar = 240. / bpm as f32;
    let n = (rate as f32 * bar * 2.).round() as usize;
    let mut samples = Vec::with_capacity(n * 2);
    let mut lo = [0.; 2];
    let mut hi = [0.; 2];
    for i in 0..n {
        let time = i as f32 / rate as f32;
        let t = time - bar;
        let u = time / bar;
        let (hz, tone, gain) = if t < 0. {
            let open = (1. - (u - 0.87).max(0.) * 20.).max(0.);
            let pitch = 174.614 * bar * (2f32.powf(2. * u) - 1.) / (2. * std::f32::consts::LN_2);
            (
                340. + 6900. * u.powi(3),
                0.042 * wave(pitch) * u * u * open,
                0.18 * u.powi(2) * open,
            )
        } else {
            let end = (2. - u).clamp(0., 1.);
            let pitch = t * 43.65353 + drop(t, 139., 0.054);
            (
                1200. + 8700. * decay(t, 0.32),
                0.14 * wave(pitch) * decay(t, 0.16) * end,
                0.20 * decay(t, 0.46) * end,
            )
        };
        let a = 1. - (-TAU * hz / rate as f32).exp();
        let b = 1. - (-TAU * hz * 0.23 / rate as f32).exp();
        for ch in 0..2 {
            let noise = random(&mut seed);
            lo[ch] += a * (noise - lo[ch]);
            hi[ch] += b * (noise - hi[ch]);
            samples.push((lo[ch] - hi[ch]) * gain + tone);
        }
    }
    Clip::from_stereo(samples, rate, rate, (n as u64, rate))
}
