//! Editable monophonic takes. Units address the immutable recording, while
//! notes describe the performance. Time is clip-local at the capture tempo.
use super::{Audio, MAX_FRAMES, pitch};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    pub start: u64,
    pub length: u64,
    pub key: u8,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub phones: String,
    /// Leading consonant, before the vowel's scored beat.
    #[serde(default)]
    pub pickup_ms: u16,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Note {
    pub unit: usize,
    pub start: u64,
    pub length: u64,
    pub key: u8,
    pub text: String,
    pub phones: String,
    #[serde(default)]
    pub pickup_ms: u16,
    #[serde(default)]
    pub cents: i16,
    #[serde(default)]
    pub vibrato: u16,
    #[serde(default = "default_speed")]
    pub speed: f64,
    #[serde(default)]
    pub breath: u8,
    #[serde(default)]
    pub gain_db: i8,
}
fn default_speed() -> f64 {
    5.4
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Score {
    pub bpm: f64,
    pub units: Vec<Unit>,
    pub notes: Vec<Note>,
}

impl Note {
    pub fn from_unit(index: usize, u: &Unit) -> Self {
        Self {
            unit: index,
            start: u.start,
            length: u.length,
            key: u.key,
            text: u.text.clone(),
            phones: u.phones.clone(),
            pickup_ms: u.pickup_ms,
            cents: 0,
            vibrato: 0,
            speed: default_speed(),
            breath: 0,
            gain_db: 0,
        }
    }
    pub fn use_unit(&mut self, index: usize, u: &Unit) {
        self.unit = index;
        self.text = u.text.clone();
        self.phones = u.phones.clone();
        self.pickup_ms = u.pickup_ms;
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Span {
    head: usize,
    vowel: usize,
    end: usize,
}

impl Score {
    pub fn annotated(bpm: f64, units: Vec<Unit>) -> Self {
        let notes = units
            .iter()
            .enumerate()
            .map(|(i, u)| Note::from_unit(i, u))
            .collect();
        Self { bpm, units, notes }
    }
    /// Pitch sketch only. Never invent words, even for a voiced frame.
    pub fn detect(frames: &[[f32; 2]], rate: u32, bpm: f64) -> Result<Self> {
        ensure!(
            (8000..=384000).contains(&rate)
                && (20.0..=300.).contains(&bpm)
                && (1..=MAX_FRAMES).contains(&frames.len()),
            "Неверные параметры вокала"
        );
        let pcm = frames[..frames.len().min(rate as usize * 120)]
            .as_flattened()
            .to_vec();
        let audio = Audio {
            pcm,
            rate,
            channels: 2,
        };
        let limit = (frames.len() as f64 * bpm * 16. / rate as f64).floor() as u64;
        let mut units = Vec::new();
        for p in pitch::detect(&audio, bpm) {
            let length = p.length.min(limit.saturating_sub(p.start));
            if length > 0 {
                units.push(Unit {
                    start: p.start,
                    length,
                    key: p.key,
                    text: String::new(),
                    phones: String::new(),
                    pickup_ms: 0,
                });
            }
        }
        ensure!(
            !units.is_empty(),
            "Не найдены ноты. Нужен изолированный голос"
        );
        let score = Self::annotated(bpm, units);
        score.validate(frames.len(), rate)?;
        Ok(score)
    }

    pub fn frame(&self, tick: u64, rate: u32) -> usize {
        (tick as f64 * rate as f64 / (16. * self.bpm)).round() as usize
    }

    pub fn validate(&self, len: usize, rate: u32) -> Result<()> {
        ensure!(
            (8000..=384000).contains(&rate)
                && (20.0..=300.).contains(&self.bpm)
                && (1..=MAX_FRAMES).contains(&len)
                && (1..=4096).contains(&self.units.len())
                && self.notes.len() <= 4096,
            "Проверьте темп и число нот"
        );
        let valid_label = |s: &str| s.len() <= 128 && !s.chars().any(char::is_control);
        let mut prev = 0;
        for (start, length, key, pre, text, phones) in self
            .units
            .iter()
            .map(|u| (u.start, u.length, u.key, u.pickup_ms, &u.text, &u.phones))
        {
            ensure!(
                start >= prev
                    && (24..=100).contains(&key)
                    && pre <= 250
                    && valid_label(text)
                    && valid_label(phones),
                "Проверьте исходные слоги"
            );
            prev = start.checked_add(length).context("Длина слога")?;
            ensure!(
                self.frame(prev, rate) <= len + 2
                    && self
                        .frame(prev, rate)
                        .saturating_sub(self.frame(start, rate))
                        >= rate as usize / 100,
                "Слог за границей записи или короче 10 мс"
            );
        }
        prev = 0;
        for n in &self.notes {
            let u = self.units.get(n.unit).context("Нет исходного слога")?;
            ensure!(
                n.pickup_ms == 0 || (u.pickup_ms > 0 && (u.start > 0 || n.start == 0)),
                "В записи нет согласной перед нотой. Укажите её длину и нажмите «Разметить»"
            );
            ensure!(n.start >= prev, "Ноты пересекаются или идут не по порядку");
            prev = n.start.checked_add(n.length).context("Длина ноты")?;
            ensure!(
                self.frame(prev, rate) <= len + 2
                    && self
                        .frame(prev, rate)
                        .saturating_sub(self.frame(n.start, rate))
                        >= rate as usize / 100,
                "Нота за границей записи или короче 10 мс"
            );
            ensure!(
                (24..=100).contains(&n.key)
                    && n.key.abs_diff(u.key) <= 12
                    && (-100..=100).contains(&n.cents)
                    && n.vibrato <= 150
                    && (2.0..=10.).contains(&n.speed)
                    && n.breath <= 100
                    && (-36..=12).contains(&n.gain_db)
                    && n.pickup_ms <= 250
                    && valid_label(&n.text)
                    && valid_label(&n.phones),
                "Проверьте ноту, произношение и экспрессию (перенос до октавы)"
            );
        }
        Ok(())
    }

    fn spans(
        &self,
        events: impl Iterator<Item = (u64, u64, u16)>,
        rate: u32,
        len: usize,
    ) -> Vec<Span> {
        let mut result: Vec<Span> = vec![];
        for (tick, duration, pre) in events {
            let vowel = self.frame(tick, rate).min(len);
            let mut head = vowel.saturating_sub(pre as usize * rate as usize / 1000);
            if let Some(prev) = result.last_mut() {
                head = head.max(prev.vowel + (prev.end - prev.vowel) / 3);
                prev.end = prev.end.min(head);
            }
            result.push(Span {
                head,
                vowel,
                end: self.frame(tick + duration, rate).min(len),
            });
        }
        result
    }

    /// Build a new stereo take from the original once. Never cascade edits on
    /// already shifted syllables. Unchanged intervals stay sample-identical.
    pub fn render(&self, frames: &[[f32; 2]], rate: u32) -> Result<Vec<f32>> {
        let len = frames.len();
        self.validate(len, rate)?;
        let units = self.spans(
            self.units.iter().map(|u| (u.start, u.length, u.pickup_ms)),
            rate,
            len,
        );
        let notes = self.spans(
            self.notes.iter().map(|n| (n.start, n.length, n.pickup_ms)),
            rate,
            len,
        );
        let mut out = frames.to_vec();
        let mut mask = vec![false; len];
        let mut keep = vec![false; units.len()];
        for (n, dst) in self.notes.iter().zip(&notes) {
            let u = &self.units[n.unit];
            if units[n.unit] == *dst
                && n.key == u.key
                && n.cents == 0
                && n.vibrato == 0
                && n.breath == 0
                && n.gain_db == 0
            {
                keep[n.unit] = true;
            }
        }
        for (i, u) in units.iter().enumerate() {
            if !keep[i] {
                out[u.head..u.end].fill([0.; 2]);
                mask[u.head..u.end].fill(true);
            }
        }
        for (n, &dst) in self.notes.iter().zip(&notes) {
            let src = units[n.unit];
            if keep[n.unit] && src == dst {
                continue;
            }
            mask[dst.head..dst.end].fill(true);
            let u = &self.units[n.unit];
            let gain = 10f32.powf(n.gain_db as f32 / 20.);
            let mut rng = 0x9e3779b9u32.wrapping_add(n.unit as u32);
            let mut last = 0.;
            let mut level = 0.;
            let count = dst.end - dst.vowel;
            let source = &frames[src.vowel..src.end];
            let mut body = if n.key == u.key && n.cents == 0 && source.len() == count {
                source.to_vec()
            } else {
                transpose(source, count, rate, u.key, n)
            };
            if n.vibrato > 0 {
                vibrato(&mut body, n, rate);
            }
            for i in dst.head..dst.end {
                let mut sample = if i < dst.vowel {
                    let pre = src.vowel - src.head;
                    if pre == 0 {
                        [0.; 2]
                    } else {
                        frames[src.head + (i - dst.head) * pre / (dst.vowel - dst.head)]
                    }
                } else {
                    body[i - dst.vowel]
                };
                if n.breath > 0 {
                    // Envelope-followed, high-passed aspiration. Identical noise
                    // in both channels keeps the stereo image stable.
                    rng ^= rng << 13;
                    rng ^= rng >> 17;
                    rng ^= rng << 5;
                    let white = rng as i32 as f32 / i32::MAX as f32;
                    let amplitude = sample[0].abs().max(sample[1].abs());
                    level = f32::max(amplitude, level * (1. - 55. / rate as f32));
                    let air = (white - last) * level * n.breath as f32 * 0.00155;
                    last = white;
                    sample[0] += air;
                    sample[1] += air;
                }
                let fade = (rate as usize / 200).min((dst.end - dst.head) / 3).max(1);
                let env = ((i - dst.head).min(dst.end - 1 - i) as f32 / fade as f32).min(1.);
                out[i] = sample.map(|x| x * gain * env);
            }
        }
        // Short crossfades at the outside boundaries of a run of edits only.
        let mut i = 0;
        while i < len {
            if !mask[i] {
                i += 1;
                continue;
            }
            let start = i;
            while i < len && mask[i] {
                i += 1;
            }
            let fade = (rate as usize / 200).min((i - start) / 2);
            for j in 0..fade {
                for k in [start + j, i - 1 - j] {
                    for ch in 0..2 {
                        out[k][ch] += frames[k][ch] * (1. - j as f32 / fade as f32);
                    }
                }
            }
        }
        Ok(out
            .into_iter()
            .flatten()
            .map(|v| v.clamp(-1., 1.))
            .collect())
    }
}

// Pitch-synchronous overlap-add. Track local periods around the marked note,
// choose the nearest recording cycle at each destination pitch mark and use
// exactly the same timing and Hann weights on left and right.
fn transpose(src: &[[f32; 2]], count: usize, rate: u32, key: u8, n: &Note) -> Vec<[f32; 2]> {
    let nominal = rate as f64 / (440. * 2f64.powf((key as f64 - 69.) / 12.));
    let ratio = 2f64.powf((n.key as f64 - key as f64 + n.cents as f64 / 100.) / 12.);
    let mut marks = vec![(0., nominal)];
    let mut pos = 0.;
    let mut period = nominal;
    let stride = (rate as usize / 9000).max(1);
    while pos < src.len() as f64 {
        let at = pos as usize;
        let width = (nominal * 1.35) as usize;
        if at + width + (nominal * 1.2) as usize + 1 < src.len() {
            let mut best = (-2., nominal);
            for lag in ((nominal * 0.86) as usize..=(nominal * 1.14) as usize).step_by(stride) {
                let (mut xy, mut xx, mut yy) = (0f64, 0f64, 0f64);
                for i in (0..width).step_by(stride) {
                    for ch in 0..2 {
                        let x = src[at + i][ch] as f64;
                        let y = src[at + i + lag][ch] as f64;
                        xy += x * y;
                        xx += x * x;
                        yy += y * y;
                    }
                }
                let corr = xy / (xx * yy + 1e-14).sqrt() - 0.12 * (lag as f64 / nominal - 1.).abs();
                if corr > best.0 {
                    best = (corr, lag as f64);
                }
            }
            if best.0 > 0.42 {
                period = 0.55 * period + 0.45 * best.1;
            }
        }
        pos += period;
        marks.push((pos, period));
    }
    let mut out = vec![[0.; 2]; count];
    let mut weight = vec![0.; count];
    let mut dst = 0.;
    while dst < count as f64 + 2. * nominal {
        let want = dst * src.len() as f64 / count as f64;
        let i = marks.partition_point(|(x, _)| *x < want);
        let (mark, period) =
            if i > 0 && (i == marks.len() || want - marks[i - 1].0 < marks[i].0 - want) {
                marks[i - 1]
            } else {
                marks[i]
            };
        let step = period / ratio;
        let width = step.max(period).ceil() as isize;
        for j in -width..=width {
            let dest = (dst.round() as isize + j) as usize;
            let source = (mark.round() as isize + j) as usize;
            if dest >= count || source >= src.len() {
                continue;
            }
            let w = 0.5 + 0.5 * (std::f32::consts::PI * j as f32 / width as f32).cos();
            for ch in 0..2 {
                out[dest][ch] += src[source][ch] * w;
            }
            weight[dest] += w;
        }
        dst += step;
    }
    for (sample, w) in out.iter_mut().zip(weight) {
        for c in sample {
            *c /= w.max(0.1);
        }
    }
    out
}

// A tapered delay curve gives the requested cents modulation while fixing
// both ends of a sustained vowel. It never advances the next consonant.
fn vibrato(data: &mut [[f32; 2]], n: &Note, rate: u32) {
    let original = data.to_vec();
    let hz = rate as f64;
    let omega = std::f64::consts::TAU * n.speed;
    let depth = hz * (2f64.powf(n.vibrato as f64 / 1200.) - 1.) / omega;
    let len = data.len();
    for (i, pair) in data.iter_mut().enumerate() {
        let t = i as f64 / hz;
        let ramp = (t / 0.115).min((len - i) as f64 / hz / 0.065).min(1.);
        let at = (i as f64 + depth * ramp * (omega * t).sin()).clamp(0., (len - 1) as f64);
        let j = at as usize;
        for ch in 0..2 {
            pair[ch] = original[j][ch]
                + (original[(j + 1).min(len - 1)][ch] - original[j][ch]) * at.fract() as f32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const RATE: u32 = 24000;
    fn tone() -> (Score, Vec<[f32; 2]>) {
        let data = (0..48000)
            .map(|i| {
                let x = (std::f32::consts::TAU * 440. * i as f32 / RATE as f32).sin() * 0.5;
                [x, -x * 0.75]
            })
            .collect();
        let units = [480, 2400]
            .into_iter()
            .map(|start| Unit {
                start,
                length: 1440,
                key: 69,
                text: "そ".to_owned(),
                phones: "s o".to_owned(),
                pickup_ms: 80,
            })
            .collect();
        (Score::annotated(120., units), data)
    }

    #[test]
    fn transpose_up_down_and_revert_without_pitch_or_timing_drift() {
        let (mut d, data) = tone();
        let old = d.render(&data, RATE).unwrap();
        assert_eq!(old, data.as_flattened());
        for shift in [-5, 3, 7] {
            d.notes[0].key = (69 + shift) as u8;
            let out = d.render(&data, RATE).unwrap();
            assert_eq!(old.len(), out.len());
            assert_eq!(&old[48000..], &out[48000..]);
            let stereo = out.as_chunks::<2>().0;
            assert!(stereo.iter().all(|p| (p[1] + 0.75 * p[0]).abs() < 1e-5));
            let x = &stereo[9600..21600];
            let crosses = x
                .windows(2)
                .filter(|w| w[0][0] < 0. && w[1][0] >= 0.)
                .count()
                * 2;
            let desired = 440. * 2f64.powf(shift as f64 / 12.);
            assert!(
                (crosses as f64 / desired - 1.).abs() < 0.025,
                "{shift} · {crosses} / {desired}"
            );
        }
        d.notes[0].key = 69;
        d.notes[0].text = "空".to_owned();
        assert_eq!(d.render(&data, RATE).unwrap(), old);
    }
    #[test]
    fn performance_controls_change_only_marked_note_and_are_deterministic() {
        let (mut d, data) = tone();
        let base = d.render(&data, RATE).unwrap();
        d.notes[0].vibrato = 38;
        let vib = d.render(&data, RATE).unwrap();
        assert_ne!(base, vib);
        d.notes[0].breath = 40;
        let air = d.render(&data, RATE).unwrap();
        assert_ne!(air, vib);
        assert_eq!(air, d.render(&data, RATE).unwrap());
        assert_eq!(&air[48000..], &base[48000..]);
        d.notes[0].length = 600;
        let shorter = d.render(&data, RATE).unwrap();
        assert!(shorter[36000..45000].iter().all(|x| *x == 0.));
        d.notes.remove(0);
        let cut = d.render(&data, RATE).unwrap();
        assert!(cut[13000..47000].iter().all(|x| *x == 0.));
        assert_eq!(&cut[48000..], &base[48000..]);
    }
    #[test]
    fn reject_invalid_refs_intersections_and_oversized_input() {
        let (mut d, data) = tone();
        d.notes[0].unit = 2;
        assert!(d.render(&data, RATE).is_err());
        d.notes[0].unit = 1;
        d.notes[1].start = 1700;
        assert!(d.render(&data, RATE).is_err());
        d.notes[1].start = u64::MAX;
        assert!(d.render(&data, RATE).is_err());
        d.notes[1].start = 2300;
        d.notes[1].phones = "あ".repeat(75);
        assert!(d.render(&data, RATE).is_err());
        d.notes[1].phones.clear();
        d.notes[0].speed = f64::NAN;
        assert!(d.render(&data, RATE).is_err());
    }
    #[test]
    fn recorded_syllable_can_be_reused_without_moving_the_original() {
        let (mut d, mut data) = tone();
        let at = d.frame(d.units[1].start, RATE);
        data[at..].fill([0.123, -0.123]);
        let original = d.render(&data, RATE).unwrap();
        d.notes[0].use_unit(1, &d.units[1]);
        let swapped = d.render(&data, RATE).unwrap();
        assert_eq!(swapped[24000], 0.123);
        assert_eq!(&swapped[48000..], &original[48000..]);
        d.units[1].pickup_ms = 0;
        assert!(d.render(&data, RATE).is_err());
    }
    #[test]
    fn detection_preserves_source_and_never_guesses_words() {
        let (_, data) = tone();
        let score = Score::detect(&data, RATE, 150.).unwrap();
        assert!(
            score
                .notes
                .iter()
                .all(|n| n.key.abs_diff(69) <= 1 && n.text.is_empty() && n.phones.is_empty())
        );
        assert_eq!(score.render(&data, RATE).unwrap(), data.as_flattened());
        assert!(Score::detect(&[[0., 0.]; 8000], 8000, 120.).is_err());
    }
}
