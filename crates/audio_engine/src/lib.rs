//! Sample player with a single legacy one-shot voice and a bounded Channel
//! Rack voice pool. Only the renderer runs in CPAL's data callback.
#![forbid(unsafe_code)]

mod fx;
pub mod input;
pub mod mixer;
pub mod plan;
pub mod rack;
mod render;
mod song;
pub mod transport;
mod wav;

pub use rack::Rack;
pub use wav::{Clip, decode as decode_wav, load_wav};

/// Maximum number of sampler channels accepted in one [`Rack`] snapshot.
pub const MAX_RACK_CHANNELS: usize = 8;
/// Fixed number of simultaneous rack voices in the renderer.
///
/// The renderer keeps a fixed-size slot array; when every slot is active a new
/// rack `NoteOn` steals the oldest-started active voice. See
/// [`AudioEngine::start_loop`] and the renderer module for the exact rule.
pub const MAX_VOICES: usize = 16;

use anyhow::{Context, Result, bail, ensure};
use cpal::{
    ErrorKind, FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use render::{Command, Control, Renderer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed},
};

#[derive(Default)]
struct Status {
    position: AtomicUsize,
    looping: AtomicBool,
    loop_position: AtomicU64,
    failed: AtomicBool,
    xruns: AtomicUsize,
    peaks: [[AtomicU32; 2]; mixer::BUSES],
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
        let (control, renderer) = render::at_rate(status.clone(), config.sample_rate);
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
    /// While the active [`Rack`] is empty, each scheduled `NoteOn` frame
    /// retriggers the legacy one-shot voice from frame 0 at its absolute
    /// frame; all `NoteOn`s on one output frame collapse to one retrigger,
    /// exactly as in R2. With a non-empty active rack, each scheduled
    /// `NoteOn` instead starts one rack voice for its `event.channel` from
    /// sample 0 at its absolute output frame; a channel missing from the rack
    /// produces no sound and never falls back to the legacy voice. Scheduled
    /// `NoteOff` events do not gate either kind of one-shot voice. Starting a
    /// loop does not stop an ordinary manual one-shot voice or rack voices
    /// already sounding: voices from an earlier plan finish naturally or are
    /// stolen by the bounded pool.
    pub fn start_loop(&mut self, plan: plan::Plan) -> Result<()> {
        if let Some(song) = &plan.song {
            ensure!(
                song.rate == self.sample_rate(),
                "План Song рассчитан для другого аудиовыхода"
            );
        }
        self.control.send(Command::StartLoop(plan))
    }

    /// Stop the bar loop and return its plan through the retired queue.
    ///
    /// A legacy voice last started by a loop trigger is faded out as before,
    /// and all rack voices begin a 64-frame release fade (their slots become
    /// free afterwards). A legacy voice started with [`AudioEngine::trigger`]
    /// keeps playing, so ordinary WAV listening is not interrupted by stopping
    /// the loop.
    pub fn stop_loop(&mut self) -> Result<()> {
        self.control.send(Command::StopLoop)
    }

    /// Stop all sound: the legacy one-shot voice, every rack voice and any
    /// running loop. Rack voices start a 64-frame release fade. The loop plan,
    /// if any, is returned through the retired queue.
    pub fn stop(&mut self) -> Result<()> {
        self.control.send(Command::Stop)
    }

    /// Replace the active Channel Rack snapshot with `rack`.
    ///
    /// The rack is validated on the calling (control) thread before anything
    /// reaches the callback: it may hold at most [`MAX_RACK_CHANNELS`]
    /// channels, every clip's sample rate must equal [`AudioEngine::sample_rate`]
    /// and every clip must contain at least one frame. A rejected rack is
    /// dropped here and the active rack is left unchanged.
    ///
    /// On success the snapshot is queued as one bounded command (at most 32
    /// pending commands; an error means the queue is full and the active rack
    /// is unchanged). Replacing a rack hands the old rack back through a
    /// dedicated bounded retired-rack queue of capacity 2, with one pending
    /// slot in the renderer; when that queue is full the callback keeps the
    /// old rack (and defers further commands) rather than dropping it, exactly
    /// like PCM and plan returns. Call [`AudioEngine::collect_retired`] to
    /// free retired racks outside the callback.
    ///
    /// Rack voices look up their channel in the current rack on every sample:
    /// a voice whose channel is still present keeps its position in the new
    /// clip, and a voice whose channel disappeared becomes inactive at once.
    /// Replacing a rack never restarts or releases voices by itself.
    pub fn set_rack(&mut self, rack: Rack) -> Result<()> {
        validate_rack(&rack, self.sample_rate())?;
        self.control.send(Command::SetRack(rack))
    }

    /// Publish all routing, fader and switch changes at one block boundary.
    pub fn set_mixer(&mut self, mix: mixer::Mix) -> Result<()> {
        self.control.send(Command::SetMix(mix))
    }

    /// Call on the control thread, including while playback is idle.
    ///
    /// Frees retired PCM buffers, replaced/stopped loop plans and replaced
    /// rack snapshots outside the audio callback.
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

    /// Post-fader peaks before output clipping. Index 0 is Master, then Inserts.
    pub fn take_mixer_peaks(&self) -> [[f32; 2]; mixer::BUSES] {
        std::array::from_fn(|b| {
            std::array::from_fn(|i| f32::from_bits(self.status.peaks[b][i].swap(0, Relaxed)))
        })
    }

    /// Stereo bus peaks since the last UI update. The two independent peak
    /// holds are approximate across a simultaneous render and meter refresh.
    pub fn take_peaks(&self) -> [f32; 2] {
        std::array::from_fn(|i| f32::from_bits(self.status.peaks[0][i].swap(0, Relaxed)))
    }

    pub fn xruns(&self) -> usize {
        self.status.xruns.load(Relaxed)
    }
}

/// Validate a rack snapshot before it is sent to the audio callback.
fn validate_rack(rack: &Rack, sample_rate: u32) -> Result<()> {
    ensure!(
        rack.len() <= MAX_RACK_CHANNELS,
        "В стойке {} каналов, допустимо не более {MAX_RACK_CHANNELS}",
        rack.len()
    );
    for (channel, clip) in rack.clips() {
        ensure!(
            clip.rate == sample_rate,
            "Частота семпла канала {} ({}) не совпадает с частотой выхода ({sample_rate})",
            channel.0,
            clip.rate
        );
        ensure!(
            !clip.frames().is_empty(),
            "Пустой клип канала {} в стойке",
            channel.0
        );
    }
    Ok(())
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

/// Render exactly one cycle through the device renderer, without opening CPAL.
pub fn bounce(
    rack: Rack,
    plan: plan::Plan,
    mut block: impl FnMut(&[f32]) -> Result<()>,
) -> Result<()> {
    let mut left = plan.frames();
    ensure!(left > 0, "Нет материала для экспорта");
    let rate = plan
        .song
        .as_ref()
        .map(|song| song.rate)
        .or_else(|| rack.clips().next().map(|(_, c)| c.rate()))
        .unwrap_or(48000);
    let (mut control, mut renderer) = render::at_rate(Arc::default(), rate);
    control.send(Command::SetRack(rack))?;
    control.send(Command::StartLoop(plan))?;
    let mut pcm = [0f32; 8192];
    while left > 0 {
        let n = left.min(4096);
        let chunk = &mut pcm[..2 * n as usize];
        renderer.render(chunk, 2);
        block(chunk)?;
        left -= n;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(rate: u32, frames: usize) -> Clip {
        Clip {
            original: None,
            frames: vec![[0.25, -0.25]; frames].into(),
            rate,
        }
    }

    fn rack(channels: &[(u64, u32, usize)]) -> Rack {
        let mut rack = Rack::new();
        for &(channel, rate, frames) in channels {
            rack.insert(project_model::ChannelId(channel), clip(rate, frames));
        }
        rack
    }

    #[test]
    fn rack_validation_accepts_up_to_eight_nonempty_matching_clips() {
        let channels: Vec<(u64, u32, usize)> = (1..=MAX_RACK_CHANNELS as u64)
            .map(|id| (id, 48_000, 1))
            .collect();
        let full = rack(&channels);
        assert_eq!(full.len(), MAX_RACK_CHANNELS);
        assert!(validate_rack(&full, 48_000).is_ok());
        assert!(validate_rack(&Rack::new(), 48_000).is_ok());
    }

    #[test]
    fn rack_validation_rejects_more_than_eight_channels() {
        let channels: Vec<(u64, u32, usize)> = (1..=(MAX_RACK_CHANNELS as u64 + 1))
            .map(|id| (id, 48_000, 1))
            .collect();
        let oversized = rack(&channels);
        assert_eq!(oversized.len(), 9);
        let err = validate_rack(&oversized, 48_000).unwrap_err();
        assert!(err.to_string().contains("не более 8"), "{err:#}");
    }

    #[test]
    fn rack_validation_rejects_mismatched_sample_rate() {
        let bad = rack(&[(1, 48_000, 4), (2, 44_100, 4)]);
        let err = validate_rack(&bad, 48_000).unwrap_err();
        assert!(
            err.to_string().contains("не совпадает с частотой выхода"),
            "{err:#}"
        );
        // The same rack is valid when the output really runs at 44.1 kHz only
        // if every clip matches; channel 1 still requires 48 kHz.
        assert!(validate_rack(&bad, 44_100).is_err());
    }

    #[test]
    fn rack_validation_rejects_empty_clip() {
        let bad = rack(&[(1, 48_000, 4), (2, 48_000, 0)]);
        let err = validate_rack(&bad, 48_000).unwrap_err();
        assert!(err.to_string().contains("Пустой клип канала 2"), "{err:#}");
    }
}
