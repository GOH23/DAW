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
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
};

#[derive(Default)]
struct Status {
    position: AtomicUsize,
    looping: AtomicBool,
    loop_position: AtomicU64,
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

    /// Queue a compiled loop plan and start its 4/4 bar at frame 0.
    ///
    /// The ready `Plan` travels through the bounded command queue; the audio
    /// callback only reads its immutable event slice. The previous plan, if
    /// any, is handed back through the retired queue and is freed outside the
    /// callback — call [`AudioEngine::collect_retired`] regularly, including
    /// while idle. A plan compiled from an empty pattern is a valid silent loop;
    /// a raw default `Plan` without frames is refused and returned.
    ///
    /// Starting a loop does not stop an ordinary one-shot voice by itself:
    /// scheduled `NoteOn` events (re)trigger the current WAV from frame 0 at
    /// their absolute frames, while scheduled `NoteOff` events do not gate the
    /// one-shot voice.
    pub fn start_loop(&mut self, plan: plan::Plan) -> Result<()> {
        self.control.send(Command::StartLoop(plan))
    }

    /// Stop the bar loop and return its plan through the retired queue.
    ///
    /// A voice last started by a loop trigger is faded out. A voice started
    /// with [`AudioEngine::trigger`] keeps playing, so ordinary WAV listening
    /// is not interrupted by stopping the loop.
    pub fn stop_loop(&mut self) -> Result<()> {
        self.control.send(Command::StopLoop)
    }

    /// Stop all sound: the one-shot voice and any running loop. The loop plan,
    /// if any, is returned through the retired queue.
    pub fn stop(&mut self) -> Result<()> {
        self.control.send(Command::Stop)
    }

    /// Call on the control thread, including while playback is idle.
    ///
    /// Frees retired PCM buffers and replaced/stopped loop plans outside the
    /// audio callback.
    pub fn collect_retired(&mut self) {
        self.control.collect_retired();
    }

    /// Approximate render cursor in frames. Zero when idle.
    pub fn position(&self) -> usize {
        self.status.position.load(Relaxed)
    }

    /// Approximate transport position inside the loop bar in frames
    /// (`0..plan.frames()`), or `None` while no loop is active.
    ///
    /// Read from the atomics published once per rendered block; the value is
    /// the bar position after the latest callback block and is intended for UI
    /// highlighting, not for sample-accurate scheduling.
    pub fn loop_position(&self) -> Option<u64> {
        self.status
            .looping
            .load(Relaxed)
            .then(|| self.status.loop_position.load(Relaxed))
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
