//! Pattern-to-frame schedule compiler. Owned by the music workstream during R1.
//!
//! Compilation is an offline step: [`Plan::compile`] validates the tempo, output
//! rate and pattern, converts every MIDI event produced by
//! [`midi_utils::midi_events`] to an absolute frame, and freezes the result in
//! playback order. The audio callback only reads the finished slice through
//! [`Plan::events`].

use anyhow::{Context, Result, ensure};
use midi_utils::{Message, MidiEvent};
use project_model::{PPQ, Pattern, Tick};

/// Exclusive upper bound of frames that fit into `u64`, as an `f64`: `2^64`.
///
/// `u64::MAX as f64` also rounds up to `2^64`; keeping the literal explicit
/// makes the range check independent of integer-to-float saturation.
const FRAME_LIMIT_EXCLUSIVE: f64 = 18_446_744_073_709_551_616.0;

/// A MIDI event scheduled at an absolute output frame.
///
/// Frames are counted from the start of the pattern at the sample rate passed
/// to [`Plan::compile`]. The embedded [`MidiEvent`] keeps its source tick and
/// channel so callers can trace every scheduled event back to the model.
#[derive(Debug, PartialEq, Eq)]
pub struct ScheduledEvent {
    pub frame: u64,
    pub event: MidiEvent,
}

// `midi_utils::MidiEvent` and `Message` do not implement `Clone`, so the
// snapshot is rebuilt from their public, copyable fields. This gives
// `ScheduledEvent` the agreed `Clone` without touching the model crate.
impl Clone for ScheduledEvent {
    fn clone(&self) -> Self {
        let message = match &self.event.message {
            Message::NoteOff(key) => Message::NoteOff(*key),
            Message::NoteOn { key, velocity } => Message::NoteOn {
                key: *key,
                velocity: *velocity,
            },
        };
        Self {
            frame: self.frame,
            event: MidiEvent {
                tick: self.event.tick,
                channel: self.event.channel,
                message,
            },
        }
    }
}

/// Immutable event schedule for one pattern at one tempo and output rate.
///
/// Events are ordered by ascending frame. Within a frame all `NoteOff` events
/// precede all `NoteOn` events, and events with equal frame and message kind
/// keep the deterministic order produced by [`midi_utils::midi_events`].
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub(crate) events: Vec<ScheduledEvent>,
    pub(crate) frames: u64,
    pub(crate) song: Option<crate::song::Song>,
}

impl Plan {
    /// Compile `pattern` for `bpm` (beats per minute, quarter note = beat) and
    /// `sample_rate` (frames per second).
    ///
    /// Each event is placed independently at
    /// `round(tick * 60 * sample_rate / (bpm * PPQ))` frames, where `PPQ` comes
    /// from [`project_model`] and `round` is [`f64::round`] (halfway cases go
    /// away from zero). Rounded durations are never accumulated, so an event at
    /// tick 960000 lands on the same frame regardless of how earlier notes were
    /// rounded.
    ///
    /// # Errors
    ///
    /// Returns an error, never panics, when:
    /// - `bpm` is not finite or not positive, `sample_rate` is zero, or
    ///   `pattern.length` is zero;
    /// - [`midi_utils::midi_events`] rejects a note (invalid key, velocity or
    ///   length, a note ending past the pattern, or tick addition overflow);
    /// - a converted frame is non-finite or lies outside `0..2^64`, including
    ///   values that round up to `2^64`;
    /// - a note's rounded `NoteOn` and `NoteOff` frames are equal, which would
    ///   make it inaudible (zero duration after rounding);
    /// - the pattern end (the bar length used for looping) is non-finite,
    ///   outside the `u64` frame range, or rounds to zero frames.
    pub fn compile(pattern: &Pattern, bpm: f64, sample_rate: u32) -> Result<Self> {
        ensure!(
            bpm.is_finite() && bpm > 0.0,
            "BPM must be finite and positive, got {bpm}"
        );
        ensure!(sample_rate > 0, "sample rate must be nonzero");
        ensure!(pattern.length > 0, "pattern length must be nonzero");

        // Reuse the model's validation and canonical ordering instead of
        // re-implementing note rules here.
        let midi = midi_utils::midi_events(pattern)
            .map_err(anyhow::Error::msg)
            .context("invalid pattern")?;

        let mut events = Vec::with_capacity(midi.len());
        for event in midi {
            let frame = frames_for_tick(event.tick, bpm, sample_rate)?;
            events.push(ScheduledEvent { frame, event });
        }

        // `midi_events` already rejected tick-addition overflow, zero-length
        // notes and notes past the pattern end. Check the remaining failure
        // mode: positive tick lengths that collapse to one frame after rounding.
        for (index, note) in pattern.notes.iter().enumerate() {
            let end = note
                .start
                .checked_add(note.length)
                .with_context(|| format!("note {index} tick overflow"))?;
            let on = frames_for_tick(note.start, bpm, sample_rate)?;
            let off = frames_for_tick(end, bpm, sample_rate)?;
            ensure!(
                off > on,
                "note {index} (key {}, channel {:?}, ticks {}..{end}) has zero duration after rounding: frames {on}..{off} at {bpm} BPM and {sample_rate} Hz",
                note.key,
                note.channel,
                note.start,
            );
        }

        // Bar length in frames, converted with the same absolute formula as
        // every event. Looping transports wrap at this period; every valid
        // event frame is at or before it (NoteOn strictly before it).
        let frames =
            frames_for_tick(pattern.length, bpm, sample_rate).context("pattern end frame")?;
        ensure!(
            frames > 0,
            "pattern length {} at {bpm} BPM and {sample_rate} Hz is shorter than one output frame",
            pattern.length
        );

        // `sort_by_key` is stable, so equal (frame, kind) events keep the order
        // in which `midi_events` emitted them. `is_note_on` is false for
        // NoteOff, placing note-offs first at a shared frame.
        events.sort_by_key(|scheduled| (scheduled.frame, is_note_on(&scheduled.event)));

        Ok(Self {
            events,
            frames,
            song: None,
        })
    }

    /// MIDI schedule in playback order, with absolute frames. Song plans
    /// instead use precompiled PCM regions and have an empty MIDI slice.
    ///
    /// The slice is immutable and owned by the plan; this call never allocates.
    pub fn events(&self) -> &[ScheduledEvent] {
        &self.events
    }

    /// Bar length in frames: the pattern end tick converted with the same
    /// absolute formula as the events.
    ///
    /// Looping playback wraps at this period. A compiled plan always has a
    /// positive length; every `NoteOn` frame lies strictly before it and every
    /// event frame lies at or before it (`NoteOff` events of notes ending at the
    /// pattern end share the bar boundary). Only a default/empty `Plan` that
    /// never went through [`Plan::compile`] has zero frames.
    pub fn frames(&self) -> u64 {
        self.frames
    }
}

fn is_note_on(event: &MidiEvent) -> bool {
    matches!(event.message, Message::NoteOn { .. })
}

/// Convert one absolute tick to its frame using the R1 formula.
///
/// The cast to `u64` happens only after both the non-finite check and the
/// explicit `[0, 2^64)` range check, so saturating float-to-int casts never
/// decide whether an input is valid.
pub(crate) fn frames_for_tick(tick: Tick, bpm: f64, sample_rate: u32) -> Result<u64> {
    let raw = tick as f64 * 60.0 * f64::from(sample_rate) / (bpm * PPQ as f64);
    ensure!(
        raw.is_finite(),
        "tick {tick} at {bpm} BPM and {sample_rate} Hz produces a non-finite frame position"
    );
    let rounded = raw.round();
    ensure!(
        (0.0..FRAME_LIMIT_EXCLUSIVE).contains(&rounded),
        "tick {tick} at {bpm} BPM and {sample_rate} Hz maps to frame {rounded}, outside the u64 frame range"
    );
    Ok(rounded as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use project_model::{ChannelId, Note};

    fn note(channel: u64, start: Tick, length: Tick, key: u8, velocity: u8) -> Note {
        Note {
            channel: ChannelId(channel),
            start,
            length,
            key,
            velocity,
        }
    }

    fn pattern(length: Tick, notes: Vec<Note>) -> Pattern {
        Pattern {
            name: "test".to_string(),
            length,
            notes,
            chords: Vec::new(),
        }
    }

    fn scheduled(frame: u64, tick: Tick, channel: u64, message: Message) -> ScheduledEvent {
        ScheduledEvent {
            frame,
            event: MidiEvent {
                tick,
                channel: ChannelId(channel),
                message,
            },
        }
    }

    fn on(frame: u64, tick: Tick, channel: u64, key: u8, velocity: u8) -> ScheduledEvent {
        scheduled(frame, tick, channel, Message::NoteOn { key, velocity })
    }

    fn off(frame: u64, tick: Tick, channel: u64, key: u8) -> ScheduledEvent {
        scheduled(frame, tick, channel, Message::NoteOff(key))
    }

    fn error_mentions(err: &anyhow::Error, needle: &str) -> bool {
        err.chain().any(|cause| cause.to_string().contains(needle))
    }

    #[test]
    fn adjacent_quarters_at_120_bpm_48_khz_play_on_acceptance_frames() {
        let p = pattern(
            2 * PPQ,
            vec![note(1, 0, PPQ, 60, 100), note(1, PPQ, PPQ, 62, 90)],
        );
        let plan = Plan::compile(&p, 120.0, 48_000).unwrap();
        let expected = vec![
            on(0, 0, 1, 60, 100),
            off(24_000, PPQ, 1, 60),
            on(24_000, PPQ, 1, 62, 90),
            off(48_000, 2 * PPQ, 1, 62),
        ];
        assert_eq!(plan.events(), expected.as_slice());
    }

    #[test]
    fn tick_960000_at_123_bpm_44_1_khz_is_frame_21512195() {
        // Literal from round(960000 * 60 * 44100 / (123 * 960)).
        // Adding 1000 rounded quarters gives 1000 * 21512 = 21512000, i.e.
        // 195 frames too early; absolute placement avoids that drift.
        let start = 960_000;
        let p = pattern(start + PPQ, vec![note(1, start, PPQ, 69, 96)]);
        let plan = Plan::compile(&p, 123.0, 44_100).unwrap();
        let expected = vec![
            on(21_512_195, start, 1, 69, 96),
            off(21_533_707, start + PPQ, 1, 69),
        ];
        assert_eq!(plan.events(), expected.as_slice());
        assert_eq!(plan.events()[0].frame, 21_512_195);
        assert_ne!(plan.events()[0].frame, 1000 * 21_512);
        assert_eq!(1000 * 21_512 + 195, 21_512_195);
    }

    #[test]
    fn fractional_tempo_rounds_each_absolute_tick_independently() {
        // 120.5 BPM at 48 kHz: frames = round(tick * 6000 / 241). Ticks 480,
        // 960, 1920, 2400, 2880 and 3840 round down, down, up, down, down and
        // up respectively, so rounding is exercised in both directions.
        let p = pattern(
            3_840,
            vec![
                note(1, 0, 480, 60, 100),
                note(1, 480, 1_440, 62, 90),
                note(2, 2_400, 480, 64, 80),
                note(2, 2_880, 960, 65, 70),
            ],
        );
        let plan = Plan::compile(&p, 120.5, 48_000).unwrap();
        let expected = vec![
            on(0, 0, 1, 60, 100),
            off(11_950, 480, 1, 60),
            on(11_950, 480, 1, 62, 90),
            off(47_801, 1_920, 1, 62),
            on(59_751, 2_400, 2, 64, 80),
            off(71_701, 2_880, 2, 64),
            on(71_701, 2_880, 2, 65, 70),
            off(95_602, 3_840, 2, 65),
        ];
        assert_eq!(plan.events(), expected.as_slice());
    }

    #[test]
    fn pauses_leave_later_events_at_their_absolute_frames() {
        // An eighth note followed by a rest: the second note enters at tick
        // 1920 (quarter 2, frame 48000), not after the rounded duration of the
        // first note.
        let p = pattern(
            3_840,
            vec![note(1, 0, 480, 60, 100), note(1, 1_920, PPQ, 64, 90)],
        );
        let plan = Plan::compile(&p, 120.0, 48_000).unwrap();
        let expected = vec![
            on(0, 0, 1, 60, 100),
            off(12_000, 480, 1, 60),
            on(48_000, 1_920, 1, 64, 90),
            off(72_000, 2_880, 1, 64),
        ];
        assert_eq!(plan.events(), expected.as_slice());
    }

    #[test]
    fn overlapping_notes_across_channels_and_keys_keep_frame_order() {
        // Six overlapping notes on two channels and five keys, including a
        // repeated key (60) that is released and retriggered at frame 48000.
        let p = pattern(
            2_880,
            vec![
                note(1, 0, 1_920, 60, 100),
                note(2, 0, 960, 64, 80),
                note(1, 480, 960, 67, 90),
                note(2, 960, 480, 72, 70),
                note(1, 960, 1_920, 48, 110),
                note(1, 1_920, 480, 60, 95),
            ],
        );
        let plan = Plan::compile(&p, 120.0, 48_000).unwrap();
        let expected = vec![
            on(0, 0, 1, 60, 100),
            on(0, 0, 2, 64, 80),
            on(12_000, 480, 1, 67, 90),
            off(24_000, 960, 2, 64),
            on(24_000, 960, 2, 72, 70),
            on(24_000, 960, 1, 48, 110),
            off(36_000, 1_440, 1, 67),
            off(36_000, 1_440, 2, 72),
            off(48_000, 1_920, 1, 60),
            on(48_000, 1_920, 1, 60, 95),
            off(60_000, 2_400, 1, 60),
            off(72_000, 2_880, 1, 48),
        ];
        assert_eq!(plan.events(), expected.as_slice());

        // Compiling the same pattern again yields the identical snapshot.
        let again = Plan::compile(&p, 120.0, 48_000).unwrap();
        assert_eq!(plan.events(), again.events());
    }

    #[test]
    fn note_off_precedes_note_on_when_different_ticks_share_a_frame() {
        // At 4800 BPM / 48 kHz a tick is exactly 5/8 frame: ticks 1 and 2 both
        // round to frame 1. Note A is released on tick 2 (later in tick order)
        // while note B starts on tick 1; at frame 1 the NoteOff must still come
        // before the NoteOn.
        let p = pattern(
            12,
            vec![
                note(1, 0, 2, 60, 100), // On tick 0 -> 0, Off tick 2 -> round(1.25) = 1
                note(1, 1, 9, 64, 80), // On tick 1 -> round(0.625) = 1, Off tick 10 -> round(6.25) = 6
            ],
        );
        let plan = Plan::compile(&p, 4_800.0, 48_000).unwrap();
        let expected = vec![
            on(0, 0, 1, 60, 100),
            off(1, 2, 1, 60),
            on(1, 1, 1, 64, 80),
            off(6, 10, 1, 64),
        ];
        assert_eq!(plan.events(), expected.as_slice());
    }

    #[test]
    fn equal_priority_events_keep_stable_deterministic_order() {
        // 4800 BPM / 48 kHz again (5/8 frame per tick). NoteOn events at ticks
        // 1, 1 and 2 all land on frame 1, and the NoteOn at tick 3 lands on
        // frame 2. Model order is tick 1 note 1, tick 1 note 3, tick 2 note 2,
        // tick 3 note 4; the stable sort must keep exactly that order.
        let p = pattern(
            10,
            vec![
                note(1, 1, 9, 60, 100), // On tick 1 -> 1, Off tick 10 -> 6
                note(2, 2, 8, 64, 80),  // On tick 2 -> 1, Off tick 10 -> 6
                note(1, 1, 3, 67, 90),  // On tick 1 -> 1, Off tick 4 -> round(2.5) = 3
                note(2, 3, 4, 72, 70), // On tick 3 -> round(1.875) = 2, Off tick 7 -> round(4.375) = 4
            ],
        );
        let plan = Plan::compile(&p, 4_800.0, 48_000).unwrap();
        let expected = vec![
            on(1, 1, 1, 60, 100),
            on(1, 1, 1, 67, 90),
            on(1, 2, 2, 64, 80),
            on(2, 3, 2, 72, 70),
            off(3, 4, 1, 67),
            off(4, 7, 2, 72),
            off(6, 10, 1, 60),
            off(6, 10, 2, 64),
        ];
        assert_eq!(plan.events(), expected.as_slice());

        let again = Plan::compile(&p, 4_800.0, 48_000).unwrap();
        assert_eq!(plan.events(), again.events());
    }

    #[test]
    fn empty_positive_length_pattern_compiles_to_no_events() {
        // Chord annotations are not voiced notes, so they contribute no events.
        let mut p = pattern(4 * PPQ, Vec::new());
        p.chords.push((0, "Am7".to_string()));
        let plan = Plan::compile(&p, 120.0, 48_000).unwrap();
        assert!(plan.events().is_empty());
    }

    #[test]
    fn accepts_boundary_midi_values() {
        let p = pattern(PPQ, vec![note(1, 0, PPQ, 0, 1), note(2, 0, PPQ, 127, 127)]);
        let plan = Plan::compile(&p, 120.0, 48_000).unwrap();
        let expected = vec![
            on(0, 0, 1, 0, 1),
            on(0, 0, 2, 127, 127),
            off(24_000, PPQ, 1, 0),
            off(24_000, PPQ, 2, 127),
        ];
        assert_eq!(plan.events(), expected.as_slice());
    }

    #[test]
    fn clone_preserves_scheduled_events_and_source_fields() {
        let p = pattern(PPQ, vec![note(3, 0, PPQ, 61, 99)]);
        let plan = Plan::compile(&p, 120.0, 48_000).unwrap();
        let events: Vec<ScheduledEvent> = plan.events().to_vec();
        assert_eq!(events.as_slice(), plan.events());
        let cloned_plan = plan.clone();
        assert_eq!(cloned_plan.events(), plan.events());
    }

    #[test]
    fn rejects_non_finite_or_non_positive_bpm() {
        let p = pattern(PPQ, vec![note(1, 0, PPQ, 60, 100)]);
        for bpm in [
            0.0,
            -0.0,
            -120.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let err = Plan::compile(&p, bpm, 48_000).unwrap_err();
            assert!(
                error_mentions(&err, "BPM must be finite and positive"),
                "bpm {bpm:?}: {err:#}"
            );
        }
        // Tempo validation does not depend on the pattern containing notes.
        let empty = pattern(PPQ, Vec::new());
        assert!(Plan::compile(&empty, 0.0, 48_000).is_err());
    }

    #[test]
    fn rejects_zero_sample_rate() {
        let with_note = pattern(PPQ, vec![note(1, 0, PPQ, 60, 100)]);
        let err = Plan::compile(&with_note, 120.0, 0).unwrap_err();
        assert!(
            error_mentions(&err, "sample rate must be nonzero"),
            "{err:#}"
        );
        let empty = pattern(PPQ, Vec::new());
        assert!(Plan::compile(&empty, 120.0, 0).is_err());
    }

    #[test]
    fn rejects_zero_pattern_length() {
        let empty = pattern(0, Vec::new());
        let err = Plan::compile(&empty, 120.0, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "pattern length must be nonzero"),
            "{err:#}"
        );
        let with_note = pattern(0, vec![note(1, 0, 1, 60, 100)]);
        assert!(Plan::compile(&with_note, 120.0, 48_000).is_err());
    }

    #[test]
    fn rejects_invalid_keys_and_velocities() {
        for key in [128, 129, 255] {
            let p = pattern(PPQ, vec![note(1, 0, PPQ, key, 100)]);
            let err = Plan::compile(&p, 120.0, 48_000).unwrap_err();
            assert!(error_mentions(&err, "invalid note"), "key {key}: {err:#}");
        }
        for velocity in [0, 128, 255] {
            let p = pattern(PPQ, vec![note(1, 0, PPQ, 60, velocity)]);
            let err = Plan::compile(&p, 120.0, 48_000).unwrap_err();
            assert!(
                error_mentions(&err, "invalid note"),
                "velocity {velocity}: {err:#}"
            );
        }
    }

    #[test]
    fn rejects_zero_length_notes_and_notes_past_the_pattern_end() {
        let zero_length = pattern(PPQ, vec![note(1, 0, 0, 60, 100)]);
        let err = Plan::compile(&zero_length, 120.0, 48_000).unwrap_err();
        assert!(error_mentions(&err, "invalid note"), "zero length: {err:#}");

        let starts_at_end = pattern(PPQ, vec![note(1, PPQ, 1, 60, 100)]);
        let err = Plan::compile(&starts_at_end, 120.0, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "invalid note"),
            "starts at end: {err:#}"
        );

        let ends_past_end = pattern(PPQ, vec![note(1, 0, PPQ + 1, 60, 100)]);
        let err = Plan::compile(&ends_past_end, 120.0, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "invalid note"),
            "ends past end: {err:#}"
        );
    }

    #[test]
    fn rejects_tick_addition_overflow_from_the_model() {
        for (start, length) in [(u64::MAX, 1), (u64::MAX - 1, 2), (u64::MAX - 5, 10)] {
            let p = pattern(u64::MAX, vec![note(1, start, length, 60, 100)]);
            let err = Plan::compile(&p, 120.0, 48_000).unwrap_err();
            assert!(
                error_mentions(&err, "note overflow"),
                "start {start}, length {length}: {err:#}"
            );
        }
    }

    #[test]
    fn rejects_non_finite_and_out_of_u64_range_frames() {
        // Finite conversion, but far beyond u64::MAX: a saturating `as u64`
        // would silently clamp to u64::MAX instead of reporting the overflow.
        let far_tick = 1_000_000_000_000_000_000u64;
        let far = pattern(far_tick + PPQ, vec![note(1, far_tick, PPQ, 60, 100)]);
        let err = Plan::compile(&far, 120.0, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "outside the u64 frame range"),
            "far tick: {err:#}"
        );

        // Extreme ticks at an ordinary tempo are also finite-but-out-of-range.
        let max_tick = pattern(u64::MAX, vec![note(1, u64::MAX - 1, 1, 60, 100)]);
        let err = Plan::compile(&max_tick, 120.0, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "outside the u64 frame range"),
            "max tick: {err:#}"
        );

        // The smallest positive normal BPM turns the converted frame into +inf.
        let tiny_bpm = pattern(PPQ, vec![note(1, 0, PPQ, 60, 100)]);
        let err = Plan::compile(&tiny_bpm, f64::MIN_POSITIVE, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "non-finite frame position"),
            "tiny bpm: {err:#}"
        );

        // At this BPM a tick of one quarter note maps to exactly 2^64 frames at
        // 48 kHz. The value is finite and integral, yet already outside u64, so
        // the rounded value itself must be rejected (not only raw > 2^64).
        let boundary_bpm = 2_880_000.0 / 18_446_744_073_709_551_616.0;
        let exactly_limit = pattern(2 * PPQ, vec![note(1, PPQ, PPQ, 60, 100)]);
        let err = Plan::compile(&exactly_limit, boundary_bpm, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "outside the u64 frame range"),
            "boundary bpm: {err:#}"
        );
    }

    #[test]
    fn rejects_notes_that_collapse_to_zero_duration_after_rounding() {
        // At 4800 BPM / 48 kHz a tick is exactly 5/8 frame. A one-tick note
        // starting at tick 0 rounds to frames 0..1 (positive), while the same
        // note starting at tick 1 rounds to 1..1 and must be rejected. This
        // checks absolute endpoint frames, not the rounded tick length.
        let positive = pattern(2, vec![note(1, 0, 1, 60, 100)]);
        let plan = Plan::compile(&positive, 4_800.0, 48_000).unwrap();
        let expected = vec![on(0, 0, 1, 60, 100), off(1, 1, 1, 60)];
        assert_eq!(plan.events(), expected.as_slice());

        let collapsed = pattern(2, vec![note(1, 1, 1, 60, 100)]);
        let err = Plan::compile(&collapsed, 4_800.0, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "zero duration after rounding"),
            "collapsed note: {err:#}"
        );

        // At 2,880,000 BPM / 48 kHz one quarter note is exactly one frame.
        // Half a quarter (raw length 0.5 frame) rounds away from zero to frame
        // 1 and stays valid; one tick less rounds both endpoints to frame 0.
        let bpm = 2_880_000.0;
        let half_frame = pattern(PPQ, vec![note(1, 0, PPQ / 2, 60, 100)]);
        let plan = Plan::compile(&half_frame, bpm, 48_000).unwrap();
        let expected = vec![on(0, 0, 1, 60, 100), off(1, PPQ / 2, 1, 60)];
        assert_eq!(plan.events(), expected.as_slice());

        let under_half = pattern(PPQ, vec![note(1, 0, PPQ / 2 - 1, 60, 100)]);
        let err = Plan::compile(&under_half, bpm, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "zero duration after rounding"),
            "under half frame: {err:#}"
        );
    }

    #[test]
    fn frames_is_the_pattern_end_frame_and_bounds_all_events() {
        // A 4/4 bar of 3840 ticks at 120 BPM / 48 kHz lasts 96 000 frames.
        // The sixteen 1/16 notes are 240 ticks each; steps 1, 5, 9, 13 start at
        // frames 0, 24 000, 48 000, 72 000 and release 6 000 frames later.
        let pattern = pattern(
            4 * PPQ,
            (0..16)
                .step_by(4)
                .map(|step| note(1, step * (PPQ / 4), PPQ / 4, 60, 100))
                .collect(),
        );
        let plan = Plan::compile(&pattern, 120.0, 48_000).unwrap();
        assert_eq!(plan.frames(), 96_000);
        let expected = vec![
            on(0, 0, 1, 60, 100),
            off(6_000, PPQ / 4, 1, 60),
            on(24_000, 4 * (PPQ / 4), 1, 60, 100),
            off(30_000, 5 * (PPQ / 4), 1, 60),
            on(48_000, 8 * (PPQ / 4), 1, 60, 100),
            off(54_000, 9 * (PPQ / 4), 1, 60),
            on(72_000, 12 * (PPQ / 4), 1, 60, 100),
            off(78_000, 13 * (PPQ / 4), 1, 60),
        ];
        assert_eq!(plan.events(), expected.as_slice());
        assert!(
            plan.events()
                .iter()
                .all(|event| event.frame <= plan.frames())
        );
        assert!(
            plan.events()
                .iter()
                .filter(|event| is_note_on(&event.event))
                .all(|event| event.frame < plan.frames())
        );
    }

    #[test]
    fn frames_matches_the_final_note_off_and_rejects_unusable_bar_lengths() {
        // Adjacent quarter notes fill the bar; the final NoteOff sits exactly
        // at the pattern end (48 000 frames), on the loop seam.
        let quarters = pattern(
            2 * PPQ,
            vec![note(1, 0, PPQ, 60, 100), note(1, PPQ, PPQ, 60, 100)],
        );
        let plan = Plan::compile(&quarters, 120.0, 48_000).unwrap();
        assert_eq!(plan.frames(), 48_000);
        assert_eq!(plan.events().last().unwrap().frame, plan.frames());

        // An empty pattern still needs its bar length to fit the frame range;
        // the same pattern used to compile before bar lengths were tracked.
        let far = pattern(1_000_000_000_000_000_000, Vec::new());
        let err = Plan::compile(&far, 120.0, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "outside the u64 frame range"),
            "far pattern end: {err:#}"
        );

        // A finite positive pattern length that rounds to zero frames cannot
        // form a loop period (or even one output frame).
        let nothing = pattern(1, Vec::new());
        let err = Plan::compile(&nothing, 1_000_000_000.0, 48_000).unwrap_err();
        assert!(
            error_mentions(&err, "shorter than one output frame"),
            "zero-frame bar: {err:#}"
        );
    }
}
