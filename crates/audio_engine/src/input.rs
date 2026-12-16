//! Input is opt-in. The callback never waits on the filesystem or UI.
use super::*;
use cpal::Sample;
use rtrb::{Producer, RingBuffer};
use std::{
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::Duration,
};

#[derive(Default)]
struct State {
    stop: AtomicBool,
    lost: AtomicBool,
    frames: AtomicU64,
    rate: AtomicU32,
    peak: AtomicU32,
}
pub struct Take {
    pub path: PathBuf,
    pub interrupted: bool,
    pub seconds: f64,
}
pub struct Recorder {
    state: Arc<State>,
    worker: Option<JoinHandle<Result<Take>>>,
}
impl Recorder {
    pub fn start(dir: PathBuf) -> Result<Self> {
        let state = Arc::<State>::default();
        let task = state.clone();
        let worker = thread::Builder::new()
            .name("wav-input".into())
            .spawn(move || capture(&dir, task))?;
        Ok(Self {
            state,
            worker: Some(worker),
        })
    }
    pub fn stop(&self) {
        self.state.stop.store(true, Relaxed);
    }
    pub fn meter(&self) -> (f64, f32) {
        (
            self.state.frames.load(Relaxed) as f64 / self.state.rate.load(Relaxed).max(1) as f64,
            f32::from_bits(self.state.peak.swap(0, Relaxed)),
        )
    }
    pub fn poll(&mut self) -> Option<Result<Take>> {
        if !self.worker.as_ref()?.is_finished() {
            return None;
        }
        Some(
            self.worker
                .take()?
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Ошибка потока записи"))),
        )
    }
}
impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn input<T: SizedSample>(
    device: &cpal::Device,
    config: StreamConfig,
    mut tx: Producer<[f32; 2]>,
    state: Arc<State>,
) -> Result<cpal::Stream>
where
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let err = state.clone();
    Ok(device.build_input_stream(
        config,
        move |samples: &[T], _| {
            let mut peak = 0f32;
            for f in samples.chunks_exact(channels) {
                let pair = [
                    f32::from_sample(f[0]),
                    f32::from_sample(f[1.min(channels - 1)]),
                ];
                if !pair.iter().all(|v| v.is_finite()) || tx.push(pair).is_err() {
                    state.lost.store(true, Relaxed);
                    break;
                }
                peak = peak.max(pair[0].abs()).max(pair[1].abs());
            }
            state.peak.fetch_max(peak.to_bits(), Relaxed);
        },
        move |e| {
            if !matches!(e.kind(), ErrorKind::RealtimeDenied) {
                err.lost.store(true, Relaxed)
            }
        },
        None,
    )?)
}
fn capture(dir: &Path, state: Arc<State>) -> Result<Take> {
    let dev = cpal::default_host()
        .default_input_device()
        .context("Нет входного устройства")?;
    let supported = dev.default_input_config()?;
    let cfg = supported.config();
    let rate = cfg.sample_rate;
    let channels = cfg.channels.min(2);
    ensure!(
        (8000..=192000).contains(&rate) && channels > 0,
        "Неподдерживаемый вход"
    );
    state.rate.store(rate, Relaxed);
    let (tx, mut rx) = RingBuffer::new(rate as usize * 2);
    let stream = match supported.sample_format() {
        SampleFormat::I16 => input::<i16>,
        SampleFormat::I24 => input::<cpal::I24>,
        SampleFormat::U16 => input::<u16>,
        SampleFormat::I32 => input::<i32>,
        SampleFormat::F32 => input::<f32>,
        SampleFormat::F64 => input::<f64>,
        f => bail!("Формат входа {f} не поддерживается"),
    }(&dev, cfg, tx, state.clone())?;
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::Builder::new().prefix("REC-").tempfile_in(dir)?;
    let mut writer = hound::WavWriter::new(
        std::io::BufWriter::new(tmp.as_file_mut()),
        hound::WavSpec {
            channels,
            sample_rate: rate,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    stream.play()?;
    let limit = (rate as u64 * 600).min(29_040_000);
    let mut n = 0;
    let mut active = Some(stream);
    loop {
        if state.stop.load(Relaxed) || state.lost.load(Relaxed) {
            drop(active.take());
        }
        for _ in 0..8192 {
            let Ok(pair) = rx.pop() else { break };
            for &v in &pair[..channels as usize] {
                writer.write_sample((v.clamp(-1., 1.) * 8388607.).round() as i32)?;
            }
            n += 1;
            if n == limit {
                break;
            }
        }
        state.frames.store(n, Relaxed);
        if n == limit || (active.is_none() && rx.is_empty()) {
            break;
        }
        if rx.is_empty() {
            thread::sleep(Duration::from_millis(8));
        }
    }
    ensure!(n > 0, "Нет данных со входа");
    writer.finalize()?;
    tmp.as_file().sync_all()?;
    let path = tmp.path().with_extension("wav");
    tmp.persist_noclobber(&path)?;
    Ok(Take {
        path,
        interrupted: state.lost.load(Relaxed),
        seconds: n as f64 / rate as f64,
    })
}
