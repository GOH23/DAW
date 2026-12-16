//! Single-voice sample player. Only the renderer runs in CPAL's data callback.
#![forbid(unsafe_code)]

pub mod plan;
mod render;
pub mod transport;
mod wav;

pub use wav::{Clip, decode as decode_wav, load_wav};

use anyhow::{Context, Result, bail, ensure};
use cpal::{
    ErrorKind, FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use render::{Command, Control, Renderer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

#[derive(Default)]
struct Status {
    position: AtomicUsize,
    failed: AtomicBool,
    xruns: AtomicUsize,
}

/// Owned by the GUI. Drop the stream before the queues.
pub struct AudioEngine {
    _stream: cpal::Stream,
    control: Control,
    status: Arc<Status>,
    config: StreamConfig,
}

impl AudioEngine {
    pub fn open() -> Result<Self> {
        let device = cpal::default_host()
            .default_output_device()
            .context("Нет устройства вывода по умолчанию")?;
        let supported = device.default_output_config()?;
        let config = supported.config();
        ensure!(
            config.channels > 0 && config.sample_rate > 0,
            "Некорректная конфигурация устройства"
        );

        let status = Arc::new(Status::default());
        let (control, renderer) = render::pair(status.clone());
        let stream = match supported.sample_format() {
            SampleFormat::F32 => connect::<f32>,
            SampleFormat::F64 => connect::<f64>,
            SampleFormat::I16 => connect::<i16>,
            SampleFormat::I24 => connect::<cpal::I24>,
            SampleFormat::I32 => connect::<i32>,
            SampleFormat::U16 => connect::<u16>,
            other => bail!("Формат выхода {other} не поддерживается"),
        }(&device, config, renderer, status.clone())?;
        stream.play()?;
        Ok(Self {
            _stream: stream,
            control,
            status,
            config,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.config.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.config.channels
    }

    /// Enqueue a prepared clip. Loading does not start playback.
    pub fn install(&mut self, clip: Clip) -> Result<()> {
        ensure!(
            clip.rate == self.sample_rate(),
            "Частота семпла не совпадает с частотой выхода"
        );
        self.control.send(Command::Load(clip))
    }

    pub fn trigger(&mut self) -> Result<()> {
        self.control.send(Command::Trigger)
    }

    pub fn stop(&mut self) -> Result<()> {
        self.control.send(Command::Stop)
    }

    /// Call on the control thread, including while playback is idle.
    pub fn collect_retired(&mut self) {
        self.control.collect_retired();
    }

    /// Approximate render cursor in frames. Zero when idle.
    pub fn position(&self) -> usize {
        self.status.position.load(Relaxed)
    }

    pub fn failed(&self) -> bool {
        self.status.failed.load(Relaxed)
    }

    pub fn xruns(&self) -> usize {
        self.status.xruns.load(Relaxed)
    }
}

fn connect<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: StreamConfig,
    mut renderer: Renderer,
    status: Arc<Status>,
) -> Result<cpal::Stream> {
    let channels = usize::from(config.channels);
    Ok(device.build_output_stream(
        config,
        move |output: &mut [T], _| renderer.render(output, channels),
        move |err| match err.kind() {
            ErrorKind::Xrun => {
                status.xruns.fetch_add(1, Relaxed);
            }
            ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied => {}
            _ => status.failed.store(true, Relaxed),
        },
        None,
    )?)
}
