use super::{Clip, Status};
use anyhow::{Result, anyhow};
use cpal::{FromSample, Sample};
use rtrb::{Consumer, Producer, PushError, RingBuffer};
use std::sync::{Arc, atomic::Ordering::Relaxed};

const COMMANDS: usize = 32;
const MAX_PER_BLOCK: usize = 8;
const FADE: usize = 64;
type Frame = [f32; 2];

pub(super) enum Command {
    Load(Clip),
    Trigger,
    Stop,
}

pub(super) struct Control {
    commands: Producer<Command>,
    retired: Consumer<Clip>,
}

impl Control {
    pub fn send(&mut self, command: Command) -> Result<()> {
        self.collect_retired();
        self.commands
            .push(command)
            .map_err(|_| anyhow!("Очередь аудиокоманд заполнена"))
    }

    pub fn collect_retired(&mut self) {
        while let Ok(clip) = self.retired.pop() {
            drop(clip);
        }
    }
}

pub(super) struct Renderer {
    commands: Consumer<Command>,
    retired: Producer<Clip>,
    pending_return: Option<Clip>,
    status: Arc<Status>,
    clip: Option<Clip>,
    cursor: Option<usize>,
    tail: [Frame; FADE],
    tail_pos: usize,
}

pub(super) fn pair(status: Arc<Status>) -> (Control, Renderer) {
    let (tx, rx) = RingBuffer::new(COMMANDS);
    let (back, returned) = RingBuffer::new(2);
    (
        Control {
            commands: tx,
            retired: returned,
        },
        Renderer {
            commands: rx,
            retired: back,
            pending_return: None,
            status,
            clip: None,
            cursor: None,
            tail: [[0.0; 2]; FADE],
            tail_pos: FADE,
        },
    )
}

impl Renderer {
    // All commands in this batch take effect at the same sample boundary.
    // Save a short fade of the outgoing voice before relinquishing its PCM.
    fn apply_commands(&mut self) {
        for i in 0..MAX_PER_BLOCK {
            if let Some(old) = self.pending_return.take()
                && let Err(PushError::Full(old)) = self.retired.push(old)
            {
                // Preserve ownership and try next block. Never drop PCM in render.
                self.pending_return = Some(old);
                break;
            }
            let Ok(command) = self.commands.pop() else {
                break;
            };
            if i == 0 && self.cursor.is_some() {
                self.tail = std::array::from_fn(|j| {
                    let gain = (FADE - j) as f32 / FADE as f32;
                    self.next_frame().map(|x| x * gain)
                });
                self.tail_pos = 0;
            }
            self.cursor = match command {
                Command::Load(clip) => {
                    self.pending_return = self.clip.replace(clip);
                    None
                }
                Command::Trigger => self.clip.as_ref().map(|_| 0),
                Command::Stop => None,
            };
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

    // CPAL provides complete interleaved frames. Extra device channels stay silent.
    pub fn render<T: Sample + FromSample<f32>>(&mut self, output: &mut [T], channels: usize) {
        self.apply_commands();
        for frame in output.chunks_mut(channels) {
            let [l, r] = self.next_frame();
            if frame.len() == 1 {
                frame[0] = T::from_sample((l + r) * 0.5);
            } else {
                frame[0] = T::from_sample(l);
                frame[1] = T::from_sample(r);
                frame[2..].fill(T::EQUILIBRIUM);
            }
        }
        self.status
            .position
            .store(self.cursor.unwrap_or(0), Relaxed);
    }
}

#[cfg(test)]
mod tests;
