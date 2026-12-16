use super::{Clip, MAX_VOICES, Rack, Status};
use crate::mixer::{BUSES, Buses, Mix, MixerDsp};
use crate::plan::Plan;
use crate::song::MAX_STREAMS;
use crate::transport::Cursor;
use anyhow::{Result, anyhow};
use cpal::{FromSample, Sample};
use midi_utils::Message;
use project_model::ChannelId;
use rtrb::{Consumer, Producer, PushError, RingBuffer};
use std::sync::{Arc, atomic::Ordering::Relaxed};

const COMMANDS: usize = 32;
const MAX_PER_BLOCK: usize = 8;
const FADE: usize = 64;
// Bound the old objects waiting for the control thread: PCM, plans and racks.
const RETURNED: usize = 2;
type Frame = [f32; 2];

pub(super) enum Command {
    Load(Clip),
    Trigger,
    Stop,
    /// Install a compiled loop schedule and start the bar at frame 0.
    StartLoop(Plan),
    /// Stop the loop transport; an ordinary one-shot voice keeps playing.
    StopLoop,
    /// Install a Channel Rack snapshot; the replaced snapshot goes back
    /// through the retired-rack queue outside the callback.
    SetRack(Rack),
    SetMix(Mix),
}

pub(super) struct Control {
    commands: Producer<Command>,
    retired: Consumer<Clip>,
    retired_plans: Consumer<Plan>,
    retired_racks: Consumer<Rack>,
}

impl Control {
    pub fn send(&mut self, command: Command) -> Result<()> {
        self.collect_retired();
        self.commands
            .push(command)
            .map_err(|_| anyhow!("Очередь аудиокоманд заполнена"))
    }

    /// Free retired PCM, plans and racks on the control thread, never in the callback.
    pub fn collect_retired(&mut self) {
        while let Ok(clip) = self.retired.pop() {
            drop(clip);
        }
        while let Ok(plan) = self.retired_plans.pop() {
            drop(plan);
        }
        while let Ok(rack) = self.retired_racks.pop() {
            drop(rack);
        }
    }
}

/// Active loop transport state. `plan` owns the schedule; it is moved to the
/// return queue (never dropped) when replaced or stopped.
struct LoopPlayback {
    plan: Plan,
    cursor: Cursor,
    /// Next output frame inside the bar, always in `0..plan.frames()`.
    bar_pos: u64,
    streams: [usize; MAX_STREAMS],
    fade_in: usize,
}

impl LoopPlayback {
    fn song_frame(&mut self, mixer: &MixerDsp) -> Buses {
        let Some(song) = self.plan.song.as_ref() else {
            return Buses::default();
        };
        let mut frame = song.sample(self.bar_pos, &mut self.streams, mixer);
        if self.fade_in < FADE {
            let gain = self.fade_in as f32 / FADE as f32;
            frame = frame.scaled(gain);
            self.fade_in += 1;
        }
        self.bar_pos += 1;
        if self.bar_pos == self.plan.frames() {
            self.bar_pos = 0;
            self.streams.fill(0);
        }
        frame
    }
}

/// One bounded Channel Rack voice.
///
/// The slot owns no `Clip` and no reference to the rack: it holds only the
/// target channel id, the next sample position in that channel's current clip,
/// a trigger order and release state. Every rendered sample looks the channel
/// up in the active [`Rack`], so replacing or removing a clip never drops a
/// PCM buffer in the callback. When the channel is missing from the rack, or
/// its clip is empty or exhausted, the slot becomes free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Voice {
    /// Rack channel whose current clip this voice reads.
    channel: ChannelId,
    /// Next sample frame to read from that clip.
    pos: usize,
    // Source step in unsigned Q32.32, fractional phase, and MIDI velocity.
    step: u64,
    phase: u32,
    velocity: u8,
    /// Trigger order assigned when the voice started. Older voices have
    /// smaller values and are stolen first when every slot is active.
    order: u64,
    /// `None` while playing normally; `Some(played)` once the 64-frame release
    /// fade has started, where `played` frames of the fade were already output.
    release: Option<usize>,
}

pub(super) struct Renderer {
    commands: Consumer<Command>,
    retired: Producer<Clip>,
    pending_return: Option<Clip>,
    retired_plans: Producer<Plan>,
    pending_plan: Option<Plan>,
    retired_racks: Producer<Rack>,
    pending_rack: Option<Rack>,
    looping: Option<LoopPlayback>,
    /// True while the current voice was last (re)started by a loop NoteOn.
    voice_from_loop: bool,
    status: Arc<Status>,
    clip: Option<Clip>,
    cursor: Option<usize>,
    tail: [Frame; FADE],
    tail_pos: usize,
    song_tail: [Buses; FADE],
    song_tail_pos: usize,
    /// Active Channel Rack snapshot. Empty selects the R2 legacy loop path.
    rack: Rack,
    /// Fixed bounded voice pool. A `None` slot is free; releasing voices keep
    /// occupying their slot until their 64-frame fade completes.
    voices: [Option<Voice>; MAX_VOICES],
    /// Next trigger order handed to a newly started rack voice.
    next_order: u64,
    pitch_steps: [u64; 128],
    mixer: MixerDsp,
}

#[cfg(test)]
pub(super) fn pair(status: Arc<Status>) -> (Control, Renderer) {
    at_rate(status, 48000)
}
pub(super) fn at_rate(status: Arc<Status>, rate: u32) -> (Control, Renderer) {
    let (tx, rx) = RingBuffer::new(COMMANDS);
    let (back, returned) = RingBuffer::new(RETURNED);
    let (back_plans, returned_plans) = RingBuffer::new(RETURNED);
    let (back_racks, returned_racks) = RingBuffer::new(RETURNED);
    (
        Control {
            commands: tx,
            retired: returned,
            retired_plans: returned_plans,
            retired_racks: returned_racks,
        },
        Renderer {
            commands: rx,
            retired: back,
            pending_return: None,
            retired_plans: back_plans,
            pending_plan: None,
            retired_racks: back_racks,
            pending_rack: None,
            looping: None,
            voice_from_loop: false,
            status,
            clip: None,
            cursor: None,
            tail: [[0.0; 2]; FADE],
            tail_pos: FADE,
            song_tail: [Buses::default(); FADE],
            song_tail_pos: FADE,
            rack: Rack::new(),
            voices: [None; MAX_VOICES],
            next_order: 0,
            mixer: MixerDsp::new(rate),
            pitch_steps: std::array::from_fn(|key| {
                (2f64.powf((key as f64 - 60.) / 12.) * 4294967296.).round() as u64
            }),
        },
    )
}

impl Renderer {
    // Save a short fade of the outgoing legacy voice before it is replaced,
    // stopped or retriggered. No-op while the voice is idle; fixed-size array,
    // no heap. Rack voices are not dual-sampled here: they keep playing in
    // their own slots unless a command explicitly releases them.
    fn fade_out_voice(&mut self) {
        if self.cursor.is_none() {
            return;
        }
        self.tail = std::array::from_fn(|j| {
            let gain = (FADE - j) as f32 / FADE as f32;
            // Legacy R2 captured the clamped legacy+tail frame; keep that for
            // the empty-rack path even though `next_legacy_frame` is raw so
            // rack voices can be mixed before the single final clamp.
            self.next_legacy_frame().map(|x| x.clamp(-1.0, 1.0) * gain)
        });
        self.tail_pos = 0;
    }

    // A batch fades the old voice at most once, before the first command that
    // actually touches the voice. Commands that only install/stop the loop do
    // not disturb a voice that keeps playing.
    fn fade_once(&mut self, faded: &mut bool) {
        if *faded {
            return;
        }
        *faded = true;
        self.fade_out_voice();
    }

    // Detach the active loop and hand its plan to the return path without
    // dropping it in the callback. The next loop iteration/block flushes
    // `pending_plan` into the retired plan queue.
    fn retire_loop(&mut self) {
        if let Some(mut playback) = self.looping.take() {
            // Keep only a fixed-size fade before releasing a Song snapshot.
            if playback.plan.song.is_some() {
                for (i, dst) in self.song_tail.iter_mut().enumerate() {
                    let gain = (FADE - i) as f32 / FADE as f32;
                    *dst = playback.song_frame(&self.mixer).scaled(gain);
                }
                self.song_tail_pos = 0;
            }
            // `pending_plan` is empty whenever a command body runs: every
            // iteration flushes it before popping a command and breaks if the
            // return queue is full.
            debug_assert!(self.pending_plan.is_none());
            self.pending_plan = Some(playback.plan);
        }
    }

    fn retrigger_voice(&mut self) {
        if self.clip.is_none() {
            return;
        }
        self.fade_out_voice();
        self.cursor = Some(0);
        self.voice_from_loop = true;
    }

    /// Start one bounded rack voice for `channel` from sample 0 at the current
    /// output frame. The render loop calls this once per scheduled `NoteOn`
    /// while the active rack is non-empty.
    ///
    /// - A channel that is not in the rack, or whose clip has no frames,
    ///   starts nothing: no slot is consumed, no trigger order is assigned and
    ///   there is no fallback to the legacy one-shot voice.
    /// - Otherwise the lowest-index free slot is used. If every slot is active
    ///   (a releasing voice still counts as active until its fade ends), the
    ///   oldest-started active voice is stolen: the smallest trigger order,
    ///   with ties favouring the lowest slot index. Orders advance with
    ///   wrapping arithmetic, so even a theoretical wrap stays deterministic.
    /// - Two `NoteOn`s of the same channel on one frame each start a voice;
    ///   distinct channels on one frame start together. At most one voice is
    ///   started per `NoteOn`.
    fn trigger_rack_voice(&mut self, channel: ChannelId, key: u8, velocity: u8) {
        let Some(clip) = self.rack.get(channel) else {
            return;
        };
        if clip.frames.is_empty() || self.voices.is_empty() {
            return;
        }
        let order = self.next_order;
        self.next_order = self.next_order.wrapping_add(1);
        let voice = Voice {
            channel,
            pos: 0,
            step: self.pitch_steps[key.min(127) as usize],
            phase: 0,
            velocity,
            order,
            release: None,
        };
        if let Some(slot) = self.voices.iter().position(|slot| slot.is_none()) {
            self.voices[slot] = Some(voice);
            return;
        }
        // Every slot is active. Strict `<` keeps the lower slot when orders
        // tie; starting from slot 0 also covers an all-`u64::MAX` tie.
        let mut victim = 0usize;
        let mut oldest = u64::MAX;
        for (slot, candidate) in self.voices.iter().enumerate() {
            if let Some(candidate) = candidate
                && candidate.order < oldest
            {
                oldest = candidate.order;
                victim = slot;
            }
        }
        self.voices[victim] = Some(voice);
    }

    /// Begin the 64-frame release fade of every active rack voice. A voice
    /// already releasing keeps its accumulated progress; after at most 64
    /// further output frames its slot is free.
    fn release_rack_voices(&mut self) {
        for slot in self.voices.iter_mut() {
            if let Some(voice) = slot.as_mut()
                && voice.release.is_none()
            {
                voice.release = Some(0);
            }
        }
    }

    // Mix every active rack voice into `frame` (one sample per voice). The
    // per-sample lookup in the active rack keeps replaced/removed clips out of
    // the voices; the gain is the legacy natural fade multiplied by a linear
    // 64-frame release ramp once releasing. No allocation, drop or panic:
    // missing channels, empty clips and exhausted positions just free the slot.
    fn add_rack_voices(&mut self, frame: &mut Buses) {
        let rack = &self.rack;
        for slot in self.voices.iter_mut() {
            let Some(mut voice) = *slot else {
                continue;
            };
            let Some(clip) = rack.get(voice.channel) else {
                *slot = None;
                continue;
            };
            let len = clip.frames.len();
            if voice.pos >= len {
                *slot = None;
                continue;
            }
            let ramp = (len / 2).clamp(1, FADE);
            let natural = if len < 3 {
                1.0
            } else {
                voice.pos.min(len - 1 - voice.pos).min(ramp) as f32 / ramp as f32
            };
            let release = match voice.release {
                None => 1.0,
                Some(played) => (FADE - played.min(FADE)) as f32 / FADE as f32,
            };
            let gain = natural * release * (voice.velocity as f32 / 100.);
            let a = clip.frames[voice.pos];
            let b = clip.frames[(voice.pos + 1).min(len - 1)];
            let f = voice.phase as f32 / 4294967296.;
            self.mixer.route(
                frame,
                voice.channel,
                std::array::from_fn(|ch| (a[ch] + f * (b[ch] - a[ch])) * gain),
            );
            let next = voice.step + u64::from(voice.phase);
            voice.pos += (next >> 32) as usize;
            voice.phase = next as u32;
            let mut finished = voice.pos >= len;
            if let Some(played) = voice.release.as_mut() {
                *played = played.saturating_add(1);
                if *played >= FADE {
                    finished = true;
                }
            }
            *slot = if finished { None } else { Some(voice) };
        }
    }

    // All commands in this batch take effect at the same sample boundary.
    // Save a short fade of the outgoing voice before relinquishing its PCM.
    fn apply_commands(&mut self) {
        let mut faded = false;
        for _ in 0..MAX_PER_BLOCK {
            // Return old objects before accepting a new command. If any return
            // queue is full, keep ownership here and defer the rest of the
            // batch; nothing is ever dropped in the audio callback.
            if let Some(old) = self.pending_return.take()
                && let Err(PushError::Full(old)) = self.retired.push(old)
            {
                self.pending_return = Some(old);
                break;
            }
            if let Some(old) = self.pending_plan.take()
                && let Err(PushError::Full(old)) = self.retired_plans.push(old)
            {
                self.pending_plan = Some(old);
                break;
            }
            if let Some(old) = self.pending_rack.take()
                && let Err(PushError::Full(old)) = self.retired_racks.push(old)
            {
                self.pending_rack = Some(old);
                break;
            }
            let Ok(command) = self.commands.pop() else {
                break;
            };
            match command {
                Command::Load(clip) => {
                    self.fade_once(&mut faded);
                    self.pending_return = self.clip.replace(clip);
                    self.cursor = None;
                    self.voice_from_loop = false;
                }
                Command::Trigger => {
                    self.fade_once(&mut faded);
                    self.cursor = self.clip.as_ref().map(|_| 0);
                    self.voice_from_loop = false;
                }
                Command::Stop => {
                    self.mixer.reset_fx();
                    self.fade_once(&mut faded);
                    self.cursor = None;
                    self.voice_from_loop = false;
                    self.retire_loop();
                    self.release_rack_voices();
                }
                Command::StartLoop(plan) => {
                    if plan.frames() == 0 {
                        // Compiled plans always span at least one frame. A raw
                        // default Plan is refused defensively: give it back
                        // through the return path and leave any loop untouched.
                        self.pending_plan = Some(plan);
                    } else {
                        // Plan replacement leaves sounding rack voices alone:
                        // they finish naturally, are stolen, or are released
                        // by a later Stop/StopLoop.
                        // Preserve the musical position during live Song edits,
                        // even when tempo or loop length changes.
                        let resume = plan.song.as_ref().and_then(|s| s.cue).or_else(|| {
                            self.looping.as_ref().and_then(|old| {
                                let old_song = old.plan.song.as_ref()?;
                                let new_song = plan.song.as_ref()?;
                                let frame = (old.bar_pos as f64 * old_song.bpm / new_song.bpm)
                                    .round() as u64;
                                Some(frame % plan.frames())
                            })
                        });
                        if plan.song.is_some() {
                            self.release_rack_voices();
                        }
                        self.retire_loop();
                        let bar_pos = resume.unwrap_or(0);
                        let streams = plan
                            .song
                            .as_ref()
                            .map_or([0; MAX_STREAMS], |song| song.seek(bar_pos));
                        self.looping = Some(LoopPlayback {
                            plan,
                            cursor: Cursor::default(),
                            bar_pos,
                            streams,
                            // At frame zero the first region already has its
                            // natural attack. Only crossfade a replacement or
                            // a jump into the middle of an existing region.
                            fade_in: if bar_pos > 0 || self.song_tail_pos < FADE {
                                0
                            } else {
                                FADE
                            },
                        });
                    }
                }
                Command::StopLoop => {
                    self.mixer.reset_fx();
                    if self.voice_from_loop {
                        self.fade_once(&mut faded);
                        self.cursor = None;
                        self.voice_from_loop = false;
                    }
                    self.retire_loop();
                    self.release_rack_voices();
                }
                Command::SetMix(mix) => self.update_mix(mix),
                Command::SetRack(mut rack) => {
                    self.mixer.reset_fx();
                    if let Some(mix) = rack.mix.take() {
                        self.update_mix(mix);
                    }
                    // Flushed to the retired-rack queue before the next
                    // command is popped; never dropped in the callback.
                    debug_assert!(self.pending_rack.is_none());
                    let old = std::mem::replace(&mut self.rack, rack);
                    self.pending_rack = Some(old);
                }
            }
        }
    }

    // Sample the legacy one-shot voice and its outgoing tail without rack
    // voices and without the final clamp. Legacy R2 output is this frame
    // clamped; `next_frame` adds rack voices before the single final clamp.
    fn next_legacy_frame(&mut self) -> Frame {
        let mut frame = [0.0; 2];
        if let (Some(clip), Some(pos)) = (&self.clip, self.cursor) {
            let len = clip.frames.len();
            let ramp = (len / 2).clamp(1, FADE);
            let gain = if len < 3 {
                1.0
            } else {
                pos.min(len - 1 - pos).min(ramp) as f32 / ramp as f32
            };
            frame = clip.frames[pos].map(|x| x * gain);
            self.cursor = (pos + 1 < len).then_some(pos + 1);
        }
        if let Some(tail) = self.tail.get(self.tail_pos) {
            frame[0] += tail[0];
            frame[1] += tail[1];
            self.tail_pos += 1;
        }
        frame
    }

    fn update_mix(&mut self, mix: Mix) {
        let idle = self.looping.is_none()
            && self.cursor.is_none()
            && self.tail_pos >= FADE
            && self.song_tail_pos >= FADE
            && self.voices.iter().all(Option::is_none);
        self.mixer.set(mix, idle);
    }

    fn mix_frame(&mut self, mut buses: Buses) -> Frame {
        let preview = self.next_legacy_frame();
        self.add_rack_voices(&mut buses);
        if let Some(tail) = self.song_tail.get(self.song_tail_pos) {
            buses.combine(*tail);
            self.song_tail_pos += 1;
        }
        self.mixer.process(buses, preview)
    }

    fn next_frame(&mut self) -> Frame {
        self.mix_frame(Buses::default())
    }

    // Write frames `first..last` (inclusive first, exclusive last) of this
    // interleaved output. Extra device channels stay silent. No allocation.
    fn render_span<T: Sample + FromSample<f32>>(
        &mut self,
        output: &mut [T],
        first: usize,
        last: usize,
        channels: usize,
    ) {
        for frame in output
            .chunks_mut(channels)
            .skip(first)
            .take(last.saturating_sub(first))
        {
            let mixed = self.next_frame();
            self.write_frame(frame, mixed);
        }
    }

    fn write_frame<T: Sample + FromSample<f32>>(&mut self, frame: &mut [T], [l, r]: Frame) {
        if frame.len() == 1 {
            frame[0] = T::from_sample((l + r) * 0.5);
        } else {
            frame[0] = T::from_sample(l);
            frame[1] = T::from_sample(r);
            frame[2..].fill(T::EQUILIBRIUM);
        }
    }

    fn render_voice<T: Sample + FromSample<f32>>(
        &mut self,
        output: &mut [T],
        channels: usize,
        total_frames: usize,
    ) {
        self.render_span(output, 0, total_frames, channels);
    }

    // Render the loop transport over the output block. The cursor is read one
    // bar segment at a time; a NoteOn starts sound at its absolute offset. At
    // the bar end `bar_pos` wraps to zero, the cursor resets, and the following
    // bar's frame-0 events are yielded once by the next segment/block, so the
    // seam has no double hit.
    //
    // While the active rack is empty, R2 semantics are preserved exactly: all
    // NoteOns on one output frame collapse to one retrigger of the legacy voice.
    // With a non-empty rack, each NoteOn starts one bounded rack voice for its
    // channel at that exact frame instead; the legacy loop retrigger is not
    // used, and a channel absent from the rack stays silent. NoteOff events
    // release notes in the schedule; one-shot voices are not gated by them.
    fn render_loop<T: Sample + FromSample<f32>>(
        &mut self,
        playback: &mut LoopPlayback,
        output: &mut [T],
        channels: usize,
        total_frames: usize,
    ) {
        if playback.plan.song.is_some() {
            for frame in output.chunks_mut(channels) {
                let buses = playback.song_frame(&self.mixer);
                let mixed = self.mix_frame(buses);
                self.write_frame(frame, mixed);
            }
            return;
        }
        let bar_len = playback.plan.frames();
        if bar_len == 0 {
            self.render_voice(output, channels, total_frames);
            return;
        }
        let rack_voices = !self.rack.is_empty();
        let mut frame_index = 0usize;
        while frame_index < total_frames {
            let start = playback.bar_pos;
            let remaining = total_frames - frame_index;
            let until_wrap = bar_len - start;
            // Never cross the wrap point inside one cursor segment, so a
            // right-boundary event stays pending for the next bar; a large
            // output block simply loops and renders several bars.
            let chunk = usize::try_from(until_wrap).map_or(remaining, |left| left.min(remaining));
            let events = playback.cursor.block(&playback.plan, chunk);
            let mut event_index = 0usize;
            let mut local = 0usize;
            while event_index < events.len() {
                let scheduled = &events[event_index];
                if !matches!(&scheduled.event.message, Message::NoteOn { .. }) {
                    event_index += 1;
                    continue;
                }
                // A NoteOn fires at its frame offset inside this chunk. Checked
                // conversion cannot panic on an unexpected schedule position.
                let Some(offset) = scheduled
                    .frame
                    .checked_sub(start)
                    .and_then(|delta| usize::try_from(delta).ok())
                    .filter(|&offset| offset >= local && offset < chunk)
                else {
                    event_index += 1;
                    continue;
                };
                if local < offset {
                    self.render_span(output, frame_index + local, frame_index + offset, channels);
                    local = offset;
                }
                // Every event on this output frame is handled at the same
                // sample boundary, before the frame at `offset` is rendered.
                let trigger_frame = scheduled.frame;
                if rack_voices {
                    // One voice per NoteOn, including two NoteOns of the same
                    // channel on this frame; distinct channels start together.
                    while event_index < events.len() && events[event_index].frame == trigger_frame {
                        if let Message::NoteOn { key, velocity } = events[event_index].event.message
                        {
                            self.trigger_rack_voice(
                                events[event_index].event.channel,
                                key,
                                velocity,
                            );
                        }
                        event_index += 1;
                    }
                } else {
                    // R2 legacy: every NoteOn on this frame retriggers the
                    // single legacy voice once.
                    while event_index < events.len() && events[event_index].frame == trigger_frame {
                        event_index += 1;
                    }
                    self.retrigger_voice();
                }
            }
            if local < chunk {
                self.render_span(output, frame_index + local, frame_index + chunk, channels);
            }
            frame_index += chunk;

            // Advance within the bar. Reaching the bar length wraps and resets
            // the cursor so the next segment starts at frame 0 of a fresh bar.
            let next = start.saturating_add(u64::try_from(chunk).unwrap_or(u64::MAX));
            if next >= bar_len {
                playback.bar_pos = 0;
                playback.cursor.reset();
            } else {
                playback.bar_pos = next;
            }
        }
    }

    fn publish_status(&self) {
        // One writer, no retry loop on the realtime thread. Concurrent UI
        // resets may retain the last peak for one additional refresh.
        for (hold, peak) in self
            .status
            .peaks
            .iter()
            .flatten()
            .zip(self.mixer.peaks.into_iter().flatten())
        {
            if peak > f32::from_bits(hold.load(Relaxed)) {
                hold.store(peak.to_bits(), Relaxed);
            }
        }
        self.status
            .position
            .store(self.cursor.unwrap_or(0), Relaxed);
        match &self.looping {
            Some(playback) => {
                self.status.loop_position.store(playback.bar_pos, Relaxed);
                self.status.looping.store(true, Relaxed);
            }
            None => {
                self.status.looping.store(false, Relaxed);
                self.status.loop_position.store(0, Relaxed);
            }
        }
    }

    // CPAL provides complete interleaved frames. Extra device channels stay silent.
    pub fn render<T: Sample + FromSample<f32>>(&mut self, output: &mut [T], channels: usize) {
        self.mixer.peaks = [[0.; 2]; BUSES];
        self.apply_commands();
        if channels == 0 {
            self.publish_status();
            return;
        }
        let total_frames = output.len().div_ceil(channels);
        if let Some(mut playback) = self.looping.take() {
            self.render_loop(&mut playback, output, channels, total_frames);
            self.looping = Some(playback);
        } else {
            self.render_voice(output, channels, total_frames);
        }
        self.publish_status();
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod song_tests;
