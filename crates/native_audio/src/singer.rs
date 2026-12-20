//! Local CHiAKi 1.8.1 DiffSinger inference. One session set per song, on a worker.
//! The authored timeline is the time of the vowel, not the start of the consonant.
use crate::audio::singing::Score;
use anyhow::{Context, Result, ensure};
use audio_engine::Clip;
use ort::{inputs, session::Session, value::Tensor};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

const RATE: u32 = 44100;
const HOP: usize = 512;
const FPS: f64 = RATE as f64 / HOP as f64;
type Dictionary = HashMap<String, i64>;

pub fn runtime() -> Result<PathBuf> {
    let name = format!(
        "{}onnxruntime{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    Ok(std::env::current_exe()?.with_file_name(name))
}
fn root(home: &Path) -> PathBuf {
    home.join("models/Chiaki")
}
mod bank;
pub use bank::{available, install, verify};
pub struct Singer {
    phones: Dictionary,
    languages: Dictionary,
    embeddings: [Vec<f32>; 3],
    pitch_text: Session,
    pitch: Session,
    variance_text: Session,
    variance: Session,
    acoustic: Session,
    vocoder: Session,
}
fn embedding(path: PathBuf) -> Result<Vec<f32>> {
    let b = fs::read(path)?;
    ensure!(b.len() == 384 * 4, "Некорректный вектор голоса");
    Ok(b.as_chunks::<4>()
        .0
        .iter()
        .map(|x| f32::from_le_bytes(*x))
        .collect())
}

pub fn pickup(symbol: &str, language: &str) -> Result<(usize, u16)> {
    let mut vowel = None;
    let mut ms = 0;
    for (i, p) in symbol.split('-').enumerate() {
        ensure!(
            !p.is_empty() && p.len() <= 5 && i < 6,
            "Неверная фонема в {symbol}"
        );
        if (p == "y" && language == "ru")
            || matches!(
                p,
                "a" | "e"
                    | "i"
                    | "o"
                    | "u"
                    | "aa"
                    | "ae"
                    | "ah"
                    | "ao"
                    | "ax"
                    | "aw"
                    | "ay"
                    | "eh"
                    | "er"
                    | "ey"
                    | "ih"
                    | "iy"
                    | "ow"
                    | "oy"
                    | "uh"
                    | "uw"
                    | "A"
                    | "E"
                    | "Y"
                    | "M"
            )
        {
            ensure!(vowel.is_none(), "Разделите {symbol} на слоги");
            vowel = Some(i);
        } else if vowel.is_none() {
            ms += match p {
                "s" | "sh" | "ch" | "ts" | "th" => 92,
                "r" | "y" | "w" | "j" | "rj" => 36,
                "f" | "k" | "h" | "v" => 72,
                _ => 57,
            };
        }
    }
    let i = vowel.with_context(|| format!("Добавьте гласную в {symbol}"))?;
    Ok((i, if i > 1 { (ms * 3 / 4).min(155) } else { ms }))
}

/// Run the same frame allocation on the preview, without loading model weights.
pub fn validate_timing(score: &Score, language: &str) -> Result<()> {
    let mut phones = Dictionary::from([("SP".to_owned(), 1), ("AP".to_owned(), 2)]);
    for note in &score.notes {
        for p in note.phones.split('-') {
            let key = if matches!(p, "hh" | "cl") {
                p.to_owned()
            } else {
                format!("{language}/{p}")
            };
            phones.insert(key, 3);
        }
    }
    Timeline::new(
        score,
        language,
        &phones,
        &Dictionary::from([(language.to_owned(), 1)]),
    )?;
    Ok(())
}

struct Timeline {
    tokens: Vec<i64>,
    languages: Vec<i64>,
    durations: Vec<i64>,
    pitches: Vec<f32>,
    lengths: Vec<i64>,
    anchors: Vec<usize>,
    frames: usize,
}
impl Timeline {
    fn new(score: &Score, language: &str, phones: &Dictionary, langs: &Dictionary) -> Result<Self> {
        let lang = *langs.get(language).context("Нет языка в голосовом банке")?;
        ensure!(
            (1..=16).contains(&score.notes.len()) && (80.0..=200.0).contains(&score.bpm),
            "Некорректная вокальная фраза"
        );
        let at = |tick: u64| (tick as f64 * FPS / (score.bpm * 16.)).round() as usize;
        let mut tokens = Vec::new();
        let mut languages = Vec::new();
        let mut durations = Vec::new();
        let mut push = |p: &str, d: usize| -> Result<()> {
            let silence = matches!(p, "AP" | "SP" | "hh" | "cl");
            let id = if silence {
                p.to_owned()
            } else {
                format!("{language}/{p}")
            };
            tokens.push(
                *phones
                    .get(&id)
                    .with_context(|| format!("Нет фонемы {id}"))?,
            );
            languages.push(if silence { 0 } else { lang });
            ensure!(d > 0, "Для фонемы {id} нет времени");
            durations.push(d as i64);
            Ok(())
        };
        let mut anchors = Vec::new();
        let mut pitches = vec![score.notes[0].key as f32];
        let mut boundaries = vec![0];
        let mut starts = Vec::new();
        let mut earliest = 2;
        for n in &score.notes {
            ensure!(
                n.start <= 8 * 960
                    && n.length <= 8 * 960
                    && n.start + n.length <= 8 * 960
                    && (42..=84).contains(&n.key),
                "Нота вне фразы"
            );
            let anchor = at(n.start).saturating_sub(1);
            let (idx, pre) = pickup(&n.phones, language)?;
            let consonants = ((pre as f64 * FPS / 1000.).round() as usize).max(idx * 2);
            // At high BPM shorten the lead-in instead of stealing the preceding vowel.
            let consonants = consonants.min(anchor.saturating_sub(earliest));
            ensure!(
                anchor >= earliest && consonants >= idx,
                "Слишком мало времени перед слогом {}",
                n.text
            );
            let ending = n.phones.split('-').count() - idx - 1;
            earliest = anchor + 4 + 2 * ending;
            anchors.push(anchor);
            starts.push((anchor - consonants, idx));
            boundaries.push(anchor - consonants.min(3));
            pitches.push(n.key as f32);
        }
        let first = starts[0].0;
        if first >= 14 {
            push("SP", first - 10)?;
            push("AP", 10)?;
        } else {
            push("SP", first)?;
        }
        for (i, n) in score.notes.iter().enumerate() {
            let (start, idx) = starts[i];
            let end = at(n.start + n.length);
            let next = starts.get(i + 1).map_or(end, |v| v.0);
            let symbols: Vec<_> = n.phones.split('-').collect();
            let after = symbols.len() - idx - 1;
            let pre = anchors[i] - start;
            let span = end.min(next).saturating_sub(anchors[i]);
            ensure!(span >= 4 + 2 * after, "Слишком короткий слог {}", n.text);
            let tail = (span / 3).clamp(2 * after, 6 * after);
            for (j, p) in symbols.iter().enumerate() {
                let divide = |total: usize, n: usize, k: usize| total * (k + 1) / n - total * k / n;
                let d = if j < idx {
                    divide(pre, idx, j)
                } else if j == idx {
                    span - tail
                } else {
                    divide(tail, after, j - idx - 1)
                };
                push(p, d)?;
            }
            if next > end {
                push("SP", next - end)?;
            }
        }
        let n = score.notes.last().unwrap();
        let end = at(n.start + n.length);
        push("SP", 23)?;
        boundaries.push(end);
        boundaries.push(end + 23);
        pitches.push(n.key as f32);
        ensure!(
            boundaries.windows(2).all(|p| p[1] > p[0]),
            "Ноты перекрываются"
        );
        let lengths = boundaries
            .windows(2)
            .map(|p| (p[1] - p[0]) as i64)
            .collect();
        let frames = end + 23;
        ensure!(
            durations.iter().sum::<i64>() == frames as i64,
            "Ошибка длины фонем"
        );
        Ok(Self {
            tokens,
            languages,
            durations,
            pitches,
            lengths,
            anchors,
            frames,
        })
    }
}

// Use the model's micro-intonation inside each vowel. Constrain large scoops
// only near the attack, and introduce vibrato after the tone has settled.
fn contour(t: &Timeline, raw: &mut [f32], express: f32, seed: u32) -> Vec<f32> {
    let mut shape = vec![0.; t.frames];
    for (j, &anchor) in t.anchors.iter().enumerate() {
        let end = t.anchors.get(j + 1).copied().unwrap_or(t.frames - 23);
        let key = t.pitches[j + 1];
        for i in anchor..end {
            let sec = (i - anchor) as f32 / FPS as f32;
            let u = (i - anchor) as f32 / (end - anchor) as f32;
            let phase = (seed % 43) as f32 * 0.19 + j as f32 * 1.53;
            let edge = (sec / 0.119).min(1.).min((end - i) as f32 / 4.);
            let weight = (0.38 + 0.6 * edge) * (0.55 + 0.69 * express);
            let depth = ((sec - 0.15 - 0.05 * phase.cos()) / 0.26).clamp(0., 1.);
            let tail = (u - 0.74).max(0.) / 0.26;
            let glide = if j + 1 < t.anchors.len() {
                let next = t.pitches[j + 2];
                (next - key).clamp(-2., 2.) * 0.24 * tail * tail
            } else {
                -0.32 * tail * tail
            };
            let vib = (sec * (33.2 + phase.sin() * 1.7) + phase).sin() * depth;
            let delta = (raw[i] - key).clamp(-1.72, 1.58) * weight;
            raw[i] = key
                + delta
                + express
                    * (0.208 * vib + glide + 0.13 * (u * 5.7).sin() - 0.31 * (-sec / 0.033).exp());
            let arc = (std::f32::consts::PI * (j as f32 + u) / t.anchors.len() as f32).sin();
            shape[i] = express * ((3.87 * u + 0.22).sin() - 0.5 + 0.21 * phase.sin() + 0.52 * arc);
        }
    }
    for _ in 0..2 {
        let mut prev = raw[0];
        for i in 1..raw.len() - 1 {
            let here = raw[i];
            raw[i] = (prev + here * 2. + raw[i + 1]) * 0.25;
            prev = here;
        }
    }
    shape
}

impl Singer {
    pub fn load(home: &Path) -> Result<Self> {
        let dir = root(home);
        ensure!(
            available(home),
            "Нужны CHiAKi 1.8.1 в {} и ONNX Runtime рядом с DAW",
            dir.display()
        );
        verify(home)?;
        ort::init_from(runtime()?)?.commit();
        let session = |file: &str| -> Result<Session> {
            let mut builder = Session::builder()?
                .with_intra_threads(3)
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .with_intra_op_spinning(false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            builder
                .commit_from_file(dir.join(file))
                .with_context(|| format!("Модель {file}"))
        };
        Ok(Self {
            phones: serde_json::from_slice(&fs::read(dir.join("files/phonemes.json"))?)?,
            languages: serde_json::from_slice(&fs::read(dir.join("files/languages.json"))?)?,
            embeddings: [
                embedding(dir.join("dspitch/embeds/chiaki.emb"))?,
                embedding(dir.join("dsvariance/embeds/chiaki.emb"))?,
                embedding(dir.join("embeds/chiaki.emb"))?,
            ],
            pitch_text: session("files/linguistic-pitch.onnx")?,
            pitch: session("files/pitch.onnx")?,
            variance_text: session("files/linguistic-variance.onnx")?,
            variance: session("files/variance.onnx")?,
            acoustic: session("files/acoustic.onnx")?,
            vocoder: session("dsvocoder/chiaki_vocoder_2026.12.1.onnx")?,
        })
    }

    /// Reject a malformed final line before spending time synthesizing earlier lines.
    pub fn preflight(&self, scores: &[Score], lang: &str) -> Result<()> {
        for (i, s) in scores.iter().enumerate() {
            Timeline::new(s, lang, &self.phones, &self.languages)
                .with_context(|| format!("Вокальная строка {}", i + 1))?;
        }
        Ok(())
    }
    pub fn sing(
        &mut self,
        score: &Score,
        lang: &str,
        expression: u8,
        seed: u32,
        rate: u32,
    ) -> Result<Clip> {
        let t = Timeline::new(score, lang, &self.phones, &self.languages)?;
        let frames = t.frames;
        let row = |v: &Vec<i64>| Tensor::from_array(([1, v.len()], v.clone()));
        let frow = |v: Vec<f32>| Tensor::from_array(([1, v.len()], v));
        let flat = |v: f32| frow(vec![v; frames]);
        let steps = |n: i64| Tensor::from_array(((), vec![n]));
        let embed =
            |i: usize| Tensor::from_array(([1, frames, 384], self.embeddings[i].repeat(frames)));
        let tok = row(&t.tokens)?;
        let ids = row(&t.languages)?;
        let dur = row(&t.durations)?;
        let pe = self.pitch_text.run(inputs![&tok, &ids, &dur])?;
        let pred = self.pitch.run(inputs![
            &pe[0],
            &dur,
            frow(t.pitches.clone())?,
            row(&t.lengths)?,
            flat(0.)?,
            flat(1.)?,
            Tensor::from_array(([1, frames], vec![true; frames]))?,
            embed(0)?,
            steps(14)?
        ])?;
        let mut pitch = pred[0].try_extract_tensor::<f32>()?.1.to_vec();
        ensure!(
            pitch.len() == frames && pitch.iter().all(|p| p.is_finite()),
            "Ошибка модели высоты"
        );
        let shape = contour(&t, &mut pitch, expression.min(100) as f32 / 100., seed);
        let f0 = frow(
            pitch
                .iter()
                .map(|m| 440. * 2f32.powf((m - 69.) / 12.))
                .collect(),
        )?;
        let ve = self.variance_text.run(inputs![&tok, &ids, &dur])?;
        let control = self.variance.run(inputs![
            &ve[0],
            &dur,
            frow(pitch)?,
            flat(0.)?,
            flat(0.)?,
            Tensor::from_array(([1, frames, 2], vec![true; 2 * frames]))?,
            embed(1)?,
            steps(30)?
        ])?;
        let adjust = |index: usize, gain: f32, bias: f32| -> Result<_> {
            let values = control[index].try_extract_tensor::<f32>()?.1;
            ensure!(values.len() == frames, "Ошибка экспрессии");
            Ok(frow(
                values
                    .iter()
                    .zip(&shape)
                    .map(|(x, q)| x + q * gain + bias)
                    .collect(),
            )?)
        };
        let mel = self.acoustic.run(inputs![
            &tok,
            &ids,
            &dur,
            &f0,
            adjust(1, 1.1, 0.42)?,
            adjust(0, -1.7, 3.8)?,
            flat(0.)?,
            flat(1.)?,
            embed(2)?,
            Tensor::from_array(((), vec![0.3f32]))?,
            steps(25)?
        ])?;
        let signal = self.vocoder.run(inputs![&mel[0], &f0])?;
        let audio = signal[0].try_extract_tensor::<f32>()?.1;
        ensure!(
            audio.len() == frames * HOP && audio.iter().all(|v| v.is_finite()),
            "Нет звука вокодера"
        );
        let peak = audio.iter().fold(0f32, |a, b| a.max(b.abs()));
        ensure!(peak > 0.001, "Пустой дубль");
        let mut pcm = Vec::with_capacity(audio.len() * 2);
        for (i, x) in audio.iter().enumerate() {
            let fade = (i.min(audio.len() - 1 - i) as f32 / 384.).min(1.);
            let gain = 1. + 0.127 * shape[i / HOP];
            let v = x * (0.76 / peak) * fade * gain;
            pcm.extend([v, v]);
        }
        Clip::from_stereo(pcm, RATE, rate, (audio.len() as u64, RATE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::singing::Unit;
    fn fake(bpm: f64) -> Score {
        let units = [(2, "s-a"), (4, "sh-i"), (8, "a"), (19, "k-i")]
            .into_iter()
            .map(|(step, phones)| Unit {
                start: step * 240,
                length: 480,
                key: 62,
                text: "a".into(),
                phones: phones.into(),
                pickup_ms: 0,
            })
            .collect();
        Score::annotated(bpm, units)
    }
    fn timeline(score: &Score) -> Result<Timeline> {
        let phones = ["SP", "AP", "ja/s", "ja/sh", "ja/k", "ja/a", "ja/i"]
            .into_iter()
            .enumerate()
            .map(|(i, p)| (p.into(), i as i64))
            .collect();
        Timeline::new(
            score,
            "ja",
            &phones,
            &Dictionary::from([("ja".to_owned(), 7)]),
        )
    }
    #[test]
    fn vowels_use_absolute_time_at_slow_and_fast_tempos() {
        for bpm in [80., 90., 108., 172., 190.] {
            let score = fake(bpm);
            let t = timeline(&score).unwrap();
            let mut cursor = 0;
            let mut vowels = vec![];
            for (&token, &n) in t.tokens.iter().zip(&t.durations) {
                assert!(n > 0);
                if token == 5 || token == 6 {
                    vowels.push(cursor);
                }
                cursor += n as usize;
            }
            assert_eq!(vowels, t.anchors);
            for (note, f) in score.notes.iter().zip(&vowels) {
                let target = note.start as f64 * 60. / (960. * bpm);
                assert!(((f + 1) as f64 / FPS - target).abs() <= 0.5 / FPS);
            }
            assert_eq!(cursor, t.frames);
            assert_eq!(t.lengths.iter().sum::<i64>(), cursor as i64);
            let mut p = vec![62.; t.frames];
            let plain = contour(&t, &mut p, 0., 10);
            assert!(plain.iter().all(|v| *v == 0.));
            let dynamic = contour(&t, &mut p, 0.86, 10);
            assert!(dynamic.iter().any(|v| *v > 0.3));
            assert!(p.iter().all(|v| (61.0..63.0).contains(v)));
        }
    }
    #[test]
    fn reject_invalid_phones_and_missing_time() {
        assert_eq!(pickup("d-y-sh", "ru").unwrap().0, 1);
        assert_eq!(pickup("y-o", "ja").unwrap().0, 1);
        assert!(pickup("s-t", "en").is_err());
        assert!(pickup("s-a-o", "ja").is_err());
        let mut bad = fake(190.);
        bad.notes[1].start = bad.notes[0].start + 1;
        assert!(timeline(&bad).is_err());
        assert!(timeline(&fake(f64::NAN)).is_err());
        let mut bad = fake(94.);
        bad.notes[3].phones = "none-a".into();
        assert!(timeline(&bad).is_err());
    }
}
