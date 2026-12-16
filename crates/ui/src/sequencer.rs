//! Shared 1/16 grid constants and the playhead step helper for the studio
//! window (R2 seam, reused by the R3 Channel Rack).
//!
//! The Channel Rack state that owns the rows, steps and plan transport lives in
//! [`crate::rack`]. This module keeps the time grid derived from the model's
//! ticks per quarter note ([`PPQ`]), the studio tempo range and the pure
//! `step_at` mapping used only to highlight the current step in the window.
//! Nothing here draws, and step boundaries use the same absolute formula as
//! `Plan::compile`; scheduling stays in the engine.

use project_model::{PPQ, Tick};

/// Number of 1/16 steps in one 4/4 bar.
pub const STEP_COUNT: usize = 16;
/// Practical tempo range accepted by the studio control.
pub const BPM_MIN: f64 = 20.0;
pub const BPM_MAX: f64 = 300.0;
pub const BPM_DEFAULT: f64 = 120.0;
/// One 1/16 step in ticks, derived from the model's quarter-note resolution.
pub const STEP_TICKS: Tick = PPQ / 4;
/// One 4/4 bar in ticks, derived from the model's quarter-note resolution.
pub const BAR_TICKS: Tick = 4 * PPQ;
/// Initial pattern: steps 1, 5, 9 and 13 (zero-based 0, 4, 8, 12) on.
///
/// The first rack channel auto-created from the startup WAV uses these steps,
/// so a single-channel rack reproduces the R2 default loop.
pub const DEFAULT_STEPS: [bool; STEP_COUNT] = [
    true, false, false, false, true, false, false, false, true, false, false, false, true, false,
    false, false,
];

/// Compile-time checks that the 1/16 grid and the bar are derived from `PPQ`.
const _: () = {
    assert!(PPQ.is_multiple_of(4));
    assert!(STEP_TICKS * STEP_COUNT as Tick == BAR_TICKS);
};

pub fn ticks_for_ms(ms: f64, bpm: f64) -> i64 {
    (ms * bpm * PPQ as f64 / 60_000.).round() as i64
}

/// Absolute sample positions for playlist edits. Keep the order of operations
/// identical to Plan::compile, even when trimming a clip repeatedly.
#[derive(Clone, Copy)]
pub struct ClipClock {
    pub bpm: f64,
    pub rate: u32,
}

impl ClipClock {
    pub fn frames_per_tick(self) -> f64 {
        60. * f64::from(self.rate) / (self.bpm * PPQ as f64)
    }

    pub fn frame(self, tick: Tick) -> u64 {
        (tick as f64 * 60. * f64::from(self.rate) / (self.bpm * PPQ as f64)).round() as u64
    }

    pub fn clip_ticks(self, start: Tick, clip: &audio_engine::Clip, offset: u64) -> Tick {
        if offset == 0 {
            let (frames, rate) = clip.source_length();
            return Self { rate, ..self }.wav_ticks(start, frames);
        }
        self.wav_ticks(start, (clip.frames().len() as u64).saturating_sub(offset))
    }

    /// An exact musical interval can be rendered at zero or at the target
    /// position. The two rounded frame counts can differ by one. Accept both
    /// so duplicates stay on the grid, but cover any genuine trailing audio.
    pub fn wav_ticks(self, start: Tick, frames: u64) -> Tick {
        let ticks = ((frames as f64 / self.frames_per_tick()).round() as Tick).max(1);
        let span = self.frame(start + ticks) - self.frame(start);
        ticks + u64::from(frames > span.max(self.frame(ticks)))
    }
}

/// Zero-based 1/16 step containing `position` frames into the bar for `bpm` and
/// `sample_rate`.
///
/// Step boundaries use the same absolute formula as [`audio_engine::plan::Plan::compile`]:
/// `frame(i) = round(i * STEP_TICKS * 60 * sample_rate / (bpm * PPQ))`. The
/// result is only for highlighting in the window; scheduling stays in the
/// engine. Out-of-range tempo/rate values are clamped to step 0.
pub fn step_at(position: u64, bpm: f64, sample_rate: u32) -> usize {
    if !(bpm.is_finite() && bpm > 0.0) || sample_rate == 0 {
        return 0;
    }
    let mut step = 0usize;
    for index in 1..STEP_COUNT {
        let tick = index as Tick * STEP_TICKS;
        // Keep the same operation order as `Plan::compile`: precomputing
        // frames-per-tick and multiplying can round one frame differently.
        let boundary = (tick as f64 * 60.0 * f64::from(sample_rate) / (bpm * PPQ as f64)).round();
        // A bar boundary beyond u64 cannot be reached by a u64 position.
        if !boundary.is_finite() || boundary >= 18_446_744_073_709_551_616.0 {
            break;
        }
        if position >= boundary as u64 {
            step = index;
        } else {
            break;
        }
    }
    step
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wavs_rounded_to_whole_samples_repeat_on_the_grid() {
        for rate in [44_100, 48_000] {
            for bpm in [89.75, 120., 174.2, 300.] {
                let clock = ClipClock { bpm, rate };
                let frames = clock.frame(BAR_TICKS);
                for bar in 0..1024 {
                    let start = bar * BAR_TICKS;
                    let span = clock.frame(start + BAR_TICKS) - clock.frame(start);
                    assert_eq!(clock.wav_ticks(start, frames), BAR_TICKS);
                    assert_eq!(clock.wav_ticks(start, span), BAR_TICKS);
                    assert_eq!(clock.wav_ticks(start, frames.max(span) + 1), BAR_TICKS + 1);
                }
                assert_eq!(clock.wav_ticks(0, 1), 1);
            }
        }
    }

    #[test]
    fn grid_and_defaults_derive_from_ppq() {
        assert_eq!(PPQ, 960);
        assert_eq!(STEP_COUNT, 16);
        assert_eq!(STEP_TICKS, PPQ / 4);
        assert_eq!(STEP_TICKS, 240);
        assert_eq!(BAR_TICKS, 4 * PPQ);
        assert_eq!(BAR_TICKS, 3_840);
        assert_eq!(STEP_TICKS * STEP_COUNT as Tick, BAR_TICKS);
        assert_eq!(BPM_DEFAULT, 120.0);
        assert_eq!(BPM_MIN, 20.0);
        assert_eq!(BPM_MAX, 300.0);

        let enabled: Vec<usize> = (0..STEP_COUNT)
            .filter(|&index| DEFAULT_STEPS[index])
            .collect();
        assert_eq!(enabled, vec![0, 4, 8, 12], "steps 1, 5, 9, 13");
        assert_eq!(DEFAULT_STEPS.len(), STEP_COUNT);
    }

    #[test]
    fn step_at_matches_sixteenth_frame_boundaries() {
        // 120 BPM, 48 kHz: boundaries every 6 000 frames (steps 1..16).
        assert_eq!(step_at(0, 120.0, 48_000), 0);
        assert_eq!(step_at(5_999, 120.0, 48_000), 0);
        assert_eq!(step_at(6_000, 120.0, 48_000), 1);
        assert_eq!(step_at(23_999, 120.0, 48_000), 3);
        assert_eq!(step_at(24_000, 120.0, 48_000), 4);
        assert_eq!(step_at(47_999, 120.0, 48_000), 7);
        assert_eq!(step_at(48_000, 120.0, 48_000), 8);
        assert_eq!(step_at(71_999, 120.0, 48_000), 11);
        assert_eq!(step_at(72_000, 120.0, 48_000), 12);
        assert_eq!(step_at(95_999, 120.0, 48_000), 15);

        // 123 BPM, 44.1 kHz: independent literals from
        // round(i * 240 * 60 * 44100 / (123 * 960)) = round(i * 5378.04878...).
        assert_eq!(step_at(5_377, 123.0, 44_100), 0);
        assert_eq!(step_at(5_378, 123.0, 44_100), 1);
        assert_eq!(step_at(21_511, 123.0, 44_100), 3);
        assert_eq!(step_at(21_512, 123.0, 44_100), 4);
        assert_eq!(step_at(26_889, 123.0, 44_100), 4);
        assert_eq!(step_at(26_890, 123.0, 44_100), 5);
        assert_eq!(step_at(80_670, 123.0, 44_100), 14);
        assert_eq!(step_at(80_671, 123.0, 44_100), 15);
    }

    #[test]
    fn step_at_clamps_late_positions_and_rejects_invalid_tempo_or_rate() {
        // Far beyond the bar boundary stays on the last step instead of
        // panicking or wrapping.
        assert_eq!(step_at(u64::MAX, 120.0, 48_000), 15);
        assert_eq!(step_at(u64::MAX, 20.0, 384_000), 15);

        // Invalid inputs highlight step 0 rather than panicking.
        assert_eq!(step_at(24_000, 0.0, 48_000), 0);
        assert_eq!(step_at(24_000, -120.0, 48_000), 0);
        assert_eq!(step_at(24_000, f64::NAN, 48_000), 0);
        assert_eq!(step_at(24_000, f64::INFINITY, 48_000), 0);
        assert_eq!(step_at(24_000, 120.0, 0), 0);
    }
}
