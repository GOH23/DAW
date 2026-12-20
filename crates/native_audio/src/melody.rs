//! Magenta MusicRNN basic_rnn, two 512-unit TensorFlow BasicLSTMCells.
//! The pinned TF.js manifest stores row-major little-endian f32 tensors.
use anyhow::{Result, ensure};
use std::path::Path;
const N: usize = 512;
const VOCAB: usize = 38;
const WIDTH: usize = 4 * N;

struct Cell<'a> {
    weights: &'a [f32],
    bias: &'a [f32],
    hidden: Vec<f32>,
    memory: Vec<f32>,
    gates: Vec<f32>,
}
fn affine(inputs: impl Iterator<Item = f32>, weights: &[f32], output: &mut [f32]) {
    for (x, row) in inputs.zip(weights.chunks_exact(output.len())) {
        if x != 0.0 {
            for (y, w) in output.iter_mut().zip(row) {
                *y += x * w;
            }
        }
    }
}
impl<'a> Cell<'a> {
    fn new(weights: &'a [f32], bias: &'a [f32]) -> Self {
        Self {
            weights,
            bias,
            hidden: vec![0.; N],
            memory: vec![0.; N],
            gates: vec![0.; WIDTH],
        }
    }
    fn step(&mut self, input: &[f32]) -> &[f32] {
        self.gates.copy_from_slice(self.bias);
        affine(
            input.iter().chain(&self.hidden).copied(),
            self.weights,
            &mut self.gates,
        );
        let sigmoid = |x: f32| 1. / (1. + (-x).exp());
        let g = &self.gates;
        for i in 0..N {
            self.memory[i] =
                sigmoid(g[i]) * g[N + i].tanh() + sigmoid(g[2 * N + i] + 1.) * self.memory[i];
            self.hidden[i] = sigmoid(g[3 * N + i]) * self.memory[i].tanh();
        }
        &self.hidden
    }
}
fn sample(scores: &mut [f32], seed: &mut u64) -> usize {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let max = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    for s in &mut *scores {
        *s = ((*s - max) / 0.95).exp();
    }
    let mut draw = ((*seed >> 32) as f32 / u32::MAX as f32) * scores.iter().sum::<f32>();
    scores
        .iter()
        .position(|&s| {
            draw -= s;
            s > 0. && draw <= 0.
        })
        .unwrap_or(0)
}

pub fn generate(path: &Path, seed: u32, bpm: f64) -> Result<(Vec<f32>, String)> {
    Ok(synthesize(&sequence(path, seed)?, bpm))
}

/// Return sixteenth-note events for the song arranger, without synthesizing a preview.
pub fn motif(home: &Path, seed: u32) -> Result<[Option<u8>; 16]> {
    let path = crate::find("melody")?.verify(home, &mut |_| Ok(()))?;
    Ok(sequence(&path, seed)?.map(|e| (e >= 2).then_some((e + 46) as u8)))
}

pub fn composition(home: &Path, seed: u32, bars: u32) -> Result<Vec<Option<u8>>> {
    ensure!(
        (1..=512).contains(&bars),
        "Неверное число тактов Melody RNN"
    );
    let path = crate::find("melody")?.verify(home, &mut |_| Ok(()))?;
    Ok(events(&path, seed, bars as usize * 16)?
        .into_iter()
        .map(|e| (e >= 2).then_some((e + 46) as u8))
        .collect())
}
fn sequence(path: &Path, seed: u32) -> Result<[usize; 16]> {
    Ok(events(path, seed, 16)?.try_into().unwrap())
}
fn events(path: &Path, seed: u32, count: usize) -> Result<Vec<usize>> {
    let bytes = std::fs::read(path)?;
    ensure!(bytes.len() == 12_988_568, "Ожидался checkpoint basic_rnn");
    let weights: Vec<_> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    let (b1, rest) = weights.split_at(WIDTH);
    let (w0, rest) = rest.split_at((N + VOCAB) * WIDTH);
    let (b0, rest) = rest.split_at(WIDTH);
    let (projection, rest) = rest.split_at(N * VOCAB);
    let (w1, bias) = rest.split_at(2 * N * WIDTH);
    let mut first = Cell::new(w0, b0);
    let mut second = Cell::new(w1, b1);
    // MelodyConverter labels 0 = sustain, 1 = release, 2..37 = MIDI 48..83.
    let mut events = vec![0usize; count];
    events[0] = 14;
    let mut seed = u64::from(seed);
    for step in 1..count {
        let mut input = [0.; VOCAB];
        input[events[step - 1]] = 1.;
        let hidden = second.step(first.step(&input));
        let mut logits = bias.to_vec();
        affine(hidden.iter().copied(), projection, &mut logits);
        // Avoid spending the entire one-bar preview on a single held note
        // or rest. After one beat, sample the next pitch from the network.
        if step >= 4 && events[step - 3..step].iter().all(|&e| e < 2) {
            logits[..2].fill(f32::NEG_INFINITY);
        }
        events[step] = sample(&mut logits, &mut seed);
    }
    Ok(events)
}

fn synthesize(events: &[usize; 16], bpm: f64) -> (Vec<f32>, String) {
    let frame = |step: usize| (step as f64 * 48_000. * 15. / bpm).round() as usize;
    let mut pcm = vec![0.; frame(16)];
    let mut score = "L:1/16\nK:C\n".to_string();
    let mut start = 0;
    while start < 16 {
        let mut end = start + 1;
        while end < 16 && events[end] == 0 {
            end += 1;
        }
        if events[start] < 2 {
            score.push('z');
        } else {
            let key = events[start] + 46;
            score.push_str(
                [
                    "=C", "^C", "=D", "^D", "=E", "=F", "^F", "=G", "^G", "=A", "^A", "=B",
                ][key % 12],
            );
            if key < 60 {
                score.push(',')
            } else if key >= 72 {
                score.push('\'')
            }
            // A short additive keys patch for the preview. MIDI timing and
            // pitches above are inferred, the waveform is synthesized here.
            let freq = 440. * 2f32.powf((key as f32 - 69.) / 12.);
            let len = frame(end) - frame(start);
            for (i, x) in pcm[frame(start)..frame(end)].iter_mut().enumerate() {
                let t = i as f32 / 48000.;
                let phase = t * std::f32::consts::TAU * freq;
                let env =
                    (t * 200.).min(1.) * ((len - 1 - i) as f32 / 600.).min(1.) * (-3. * t).exp();
                *x = 0.46
                    * env
                    * (phase.sin() + 0.26 * (phase * 2.).sin() + 0.12 * (phase * 3.).sin());
            }
        }
        score.push_str(&format!("{} ", end - start));
        start = end;
    }
    score.push('|');
    (pcm, score)
}
#[cfg(test)]
mod tests {
    #[test]
    fn melody_bar_tracks_tempo_and_releases() {
        let mut events = [0; 16];
        events[0] = 14;
        events[4] = 1;
        let (pcm, abc) = super::synthesize(&events, 120.);
        assert_eq!(abc, "L:1/16\nK:C\n=C4 z12 |");
        assert_eq!(pcm.len(), 96000);
        assert!(pcm[..24000].iter().any(|v| v.abs() > 0.1));
        assert!(pcm[24000..].iter().all(|v| *v == 0.));
    }
}
