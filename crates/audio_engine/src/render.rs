use super::{Clip, Status};
use crate::plan::Plan;
use crate::transport::Cursor;
use anyhow::{Result, anyhow};
use cpal::{FromSample, Sample};
use midi_utils::Message;
use rtrb::{Consumer, Producer, PushError, RingBuffer};
use std::sync::{Arc, atomic::Ordering::Relaxed};

const COMMANDS: usize = 32;
const MAX_PER_BLOCK: usize = 8;
const FADE: usize = 64;
// Bound the old objects waiting for the control thread, for PCM and plans alike.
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
}

pub(super) struct Control {
    commands: Producer<Command>,
    retired: Consumer<Clip>,
    retired_plans: Consumer<Plan>,
}

impl Control {
    pub fn send(&mut self, command: Command) -> Result<()> {
        self.collect_retired();
        self.commands
            .push(command)
            .map_err(|_| anyhow!("Очередь аудиокоманд заполнена"))
    }

    /// Free retired PCM and plans on the control thread, never in the callback.
    pub fn collect_retired(&mut self) {
        while let Ok(clip) = self.retired.pop() {
            drop(clip);
        }
        while let Ok(plan) = self.retired_plans.pop() {
            drop(plan);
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
}

pub(super) struct Renderer {
    commands: Consumer<Command>,
    retired: Producer<Clip>,
    pending_return: Option<Clip>,
    retired_plans: Producer<Plan>,
    pending_plan: Option<Plan>,
    looping: Option<LoopPlayback>,
    /// True while the current voice was last (re)started by a loop NoteOn.
    voice_from_loop: bool,
    status: Arc<Status>,
    clip: Option<Clip>,
    cursor: Option<usize>,
    tail: [Frame; FADE],
    tail_pos: usize,
}

pub(super) fn pair(status: Arc<Status>) -> (Control, Renderer) {
    let (tx, rx) = RingBuffer::new(COMMANDS);
    let (back, returned) = RingBuffer::new(RETURNED);
    let (back_plans, returned_plans) = RingBuffer::new(RETURNED);
    (
        Control {
            commands: tx,
            retired: returned,
            retired_plans: returned_plans,
        },
        Renderer {
            commands: rx,
            retired: back,
            pending_return: None,
            retired_plans: back_plans,
            pending_plan: None,
            looping: None,
            voice_from_loop: false,
            status,
            clip: None,
            cursor: None,
            tail: [[0.0; 2]; FADE],
            tail_pos: FADE,
        },
    )
}

impl Renderer {
    // Save a short fade of the outgoing voice before it is replaced, stopped or
    // retriggered. No-op while the voice is idle; fixed-size array, no heap.
    fn fade_out_voice(&mut self) {
        if self.cursor.is_none() {
            return;
        }
        self.tail = std::array::from_fn(|j| {
            let gain = (FADE - j) as f32 / FADE as f32;
            self.next_frame().map(|x| x * gain)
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
        if let Some(playback) = self.looping.take() {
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

    // All commands in this batch take effect at the same sample boundary.
    // Save a short fade of the outgoing voice before relinquishing its PCM.
    fn apply_commands(&mut self) {
        let mut faded = false;
        for _ in 0..MAX_PER_BLOCK {
            // Return old objects before accepting a new command. If the return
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
                    self.fade_once(&mut faded);
                    self.cursor = None;
                    self.voice_from_loop = false;
                    self.retire_loop();
                }
                Command::StartLoop(plan) => {
                    if plan.frames() == 0 {
                        // Compiled plans always span at least one frame. A raw
                        // default Plan is refused defensively: give it back
                        // through the return path and leave any loop untouched.
                        self.pending_plan = Some(plan);
                    } else {
                        let previous = self.looping.take();
                        debug_assert!(self.pending_plan.is_none());
                        if let Some(previous) = previous {
                            self.pending_plan = Some(previous.plan);
                        }
                        self.looping = Some(LoopPlayback {
                            plan,
                            cursor: Cursor::default(),
                            bar_pos: 0,
                        });
                    }
                }
                Command::StopLoop => {
                    if self.voice_from_loop {
                        self.fade_once(&mut faded);
                        self.cursor = None;
                        self.voice_from_loop = false;
                    }
                    self.retire_loop();
                }
            }
        }
    }

    fn next_frame(&mut self) -> Frame {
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
        frame.map(|v| v.clamp(-1.0, 1.0))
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
            let [l, r] = self.next_frame();
            if frame.len() == 1 {
                frame[0] = T::from_sample((l + r) * 0.5);
            } else {
                frame[0] = T::from_sample(l);
                frame[1] = T::from_sample(r);
                frame[2..].fill(T::EQUILIBRIUM);
            }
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
    // bar segment at a time; a NoteOn triggers the single voice at its absolute
    // offset and all NoteOns at one frame collapse to one retrigger. NoteOff
    // events release notes in the schedule; the one-shot WAV voice plays its
    // natural tail and is not gated by them. At the bar end `bar_pos` wraps to
    // zero, the cursor resets, and the following bar's frame-0 events are
    // yielded once by the next segment/block, so the seam has no double hit.
    fn render_loop<T: Sample + FromSample<f32>>(
        &mut self,
        playback: &mut LoopPlayback,
        output: &mut [T],
        channels: usize,
        total_frames: usize,
    ) {
        let bar_len = playback.plan.frames();
        if bar_len == 0 {
            self.render_voice(output, channels, total_frames);
            return;
        }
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
                // Every NoteOn on this frame retriggers the single voice once.
                let trigger_frame = scheduled.frame;
                while event_index < events.len() && events[event_index].frame == trigger_frame {
                    event_index += 1;
                }
                self.retrigger_voice();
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
