//! Allocation-free block cursor over a compiled [`crate::plan::Plan`] schedule.
//!
//! A [`Cursor`] stores only its current position (the start frame of the next
//! block) and the index of the next event it has not yielded yet. It keeps no
//! reference to a plan, so repeated calls over the same immutable plan walk
//! forward without copying events or touching the heap.
//!
//! Each non-empty [`Cursor::block`] covers the half-open interval
//! `[start, start + frames)` and returns a borrowed slice of the plan's events
//! whose absolute frames fall inside that interval. An event exactly on the
//! right boundary is therefore excluded and is yielded once by the next
//! non-empty block. A zero-frame block returns an empty slice and changes
//! nothing.
//!
//! The cursor must be [`Cursor::reset`] before it is used with a different
//! plan. Erroneous reuse without a reset never panics: the next index is
//! clamped to the plan length and events that lie behind the current position
//! are skipped defensively. If `position + frames` would exceed `u64::MAX`, the
//! position saturates at `u64::MAX`; that overflowing block still yields every
//! remaining event (every representable frame lies before the nominal end),
//! and all later non-empty blocks yield nothing. Events are never returned
//! twice.

use crate::plan::{Plan, ScheduledEvent};

/// Forward-only reader over the events of one compiled plan.
///
/// `Cursor::default()` starts at frame 0 with the first event still pending.
#[derive(Clone, Debug, Default)]
pub struct Cursor {
    /// Start frame of the next block. Never exceeds `u64::MAX`.
    position: u64,
    /// Index of the next event in the plan that has not been yielded yet.
    next: usize,
}

impl Cursor {
    /// Rewind to frame 0 so the same plan can be replayed from its first event.
    pub fn reset(&mut self) {
        self.position = 0;
        self.next = 0;
    }

    /// Absolute frame at which the next non-empty block starts.
    ///
    /// Rewinding via [`Cursor::reset`] returns this to 0. After an overflowing
    /// block it stays clamped at `u64::MAX`.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Yield the plan's events in the half-open interval `[start, start + frames)`.
    ///
    /// The returned slice borrows directly from `plan` and holds events with
    /// their absolute frames, sorted in plan order. Events exactly at the left
    /// boundary are included; events exactly at the right boundary are left for
    /// the next non-empty block. `frames == 0` returns an empty slice and
    /// leaves the cursor untouched.
    ///
    /// In normal forward use the cursor advances `next` past the returned
    /// events and never rescans earlier events: the work is proportional to the
    /// number of returned events plus one boundary check, with no allocation,
    /// copying or deallocation. When `start + frames` overflows `u64`, the
    /// position saturates at `u64::MAX` and the block yields all remaining
    /// events; subsequent non-empty blocks are empty. The method never panics,
    /// even if the cursor is reused with a different or shorter plan without
    /// [`Cursor::reset`]: the index is clamped and events behind the current
    /// position are skipped.
    pub fn block<'a>(&mut self, plan: &'a Plan, frames: usize) -> &'a [ScheduledEvent] {
        if frames == 0 {
            return &[];
        }

        let events = plan.events();
        let len = events.len();
        let start = self.position;

        // Exact end when representable; `None` means the nominal end exceeds
        // u64::MAX (either `start + frames` overflows or `frames` does not fit
        // in u64), so the position clamps and every remaining representable
        // frame belongs to this block.
        let exact_end = u64::try_from(frames)
            .ok()
            .and_then(|step| start.checked_add(step));
        let (end, saturated) = match exact_end {
            Some(end) => (end, false),
            None => (u64::MAX, true),
        };

        // The plan is sorted by frame, so everything behind the cursor forms a
        // prefix. Skipping it keeps erroneous reuse (a changed plan without a
        // reset) from surfacing stale events or indexing out of bounds.
        let mut index = self.next.min(len);
        while index < len && events[index].frame < start {
            index += 1;
        }
        let first = index;

        if saturated {
            // The nominal interval extends past u64::MAX, so all remaining
            // events (including one at u64::MAX itself) are inside it.
            index = len;
        } else {
            // Include events with frame < end; the first event at or past `end`
            // is the boundary that the next non-empty block will see.
            while index < len && events[index].frame < end {
                index += 1;
            }
        }

        self.next = index;
        self.position = end;
        &events[first..index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use midi_utils::Message;
    use project_model::{ChannelId, Note, PPQ, Pattern};

    const BPM: f64 = 120.0;
    const RATE: u32 = 48_000;
    const CHANNEL: ChannelId = ChannelId(1);

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Kind {
        On { key: u8, velocity: u8 },
        Off(u8),
    }

    fn on(key: u8, velocity: u8) -> Kind {
        Kind::On { key, velocity }
    }

    fn off(key: u8) -> Kind {
        Kind::Off(key)
    }

    /// `(absolute frame, channel id, message)` extracted independently of the
    /// `ScheduledEvent` comparison traits.
    type Seen = (u64, u64, Kind);

    fn digest(events: &[ScheduledEvent]) -> Vec<Seen> {
        events
            .iter()
            .map(|scheduled| {
                let kind = match &scheduled.event.message {
                    Message::NoteOn { key, velocity } => Kind::On {
                        key: *key,
                        velocity: *velocity,
                    },
                    Message::NoteOff(key) => Kind::Off(*key),
                };
                (scheduled.frame, scheduled.event.channel.0, kind)
            })
            .collect()
    }

    fn note(start: u64, length: u64, key: u8, velocity: u8) -> Note {
        Note {
            channel: CHANNEL,
            start,
            length,
            key,
            velocity,
        }
    }

    fn pattern(length: u64, notes: Vec<Note>) -> Pattern {
        Pattern {
            name: "cursor test".into(),
            length,
            notes,
            chords: Vec::new(),
        }
    }

    /// Two adjacent quarter notes on one channel at 120 BPM, 48 kHz, PPQ 960.
    fn quarters_pattern() -> Pattern {
        pattern(
            2 * PPQ,
            vec![note(0, PPQ, 60, 100), note(PPQ, PPQ, 60, 100)],
        )
    }

    fn compile(pattern: &Pattern, bpm: f64, sample_rate: u32) -> Plan {
        Plan::compile(pattern, bpm, sample_rate).expect("valid test plan")
    }

    /// Expected complete sequence at 120 BPM / 48 kHz: 0.5 s = 24 000 frames per
    /// quarter note, so ticks 0, 960, 960, 1920 land on frames 0, 24 000,
    /// 24 000 and 48 000; the coincident NoteOff precedes the NoteOn.
    fn expected_quarters() -> Vec<Seen> {
        vec![
            (0, 1, on(60, 100)),
            (24_000, 1, off(60)),
            (24_000, 1, on(60, 100)),
            (48_000, 1, off(60)),
        ]
    }

    /// Walk non-empty blocks while the block start is `<= last_frame`, so the
    /// block that starts at `last_frame` is processed. Collects events for
    /// correctness assertions only; this helper is never called from inside an
    /// allocation measurement.
    fn traverse_with(
        cursor: &mut Cursor,
        plan: &Plan,
        mut next_size: impl FnMut(usize) -> usize,
        last_frame: u64,
    ) -> Vec<Seen> {
        let mut collected = Vec::new();
        let mut blocks = 0usize;
        while cursor.position() <= last_frame {
            let before = cursor.position();
            let frames = next_size(blocks);
            assert!(frames > 0, "traversal must use non-empty blocks");
            let events = cursor.block(plan, frames);
            let after = cursor.position();
            let expected_after = before.saturating_add(u64::try_from(frames).unwrap());
            assert_eq!(after, expected_after, "position advances by the block size");
            for event in events {
                assert!(
                    event.frame >= before && event.frame < after,
                    "event at {} outside block [{before}, {after})",
                    event.frame
                );
            }
            collected.extend(digest(events));
            blocks += 1;
            assert!(blocks < 200_000, "block sequence did not terminate");
        }
        collected
    }

    #[test]
    fn adjacent_quarters_are_identical_for_fixed_and_alternating_block_sizes() {
        let plan = compile(&quarters_pattern(), BPM, RATE);
        let expected = expected_quarters();
        assert_eq!(digest(plan.events()), expected);

        // Process every block whose start is <= 48_000, including frame 48_000.
        for size in [1usize, 64, 257, 512] {
            let mut cursor = Cursor::default();
            let got = traverse_with(&mut cursor, &plan, |_| size, 48_000);
            assert_eq!(got, expected, "fixed block size {size}");
            assert!(cursor.position() > 48_000);
        }

        let cycles: [&[usize]; 4] = [
            &[1, 64, 257, 512, 3, 24_000, 7, 511],
            &[512, 1, 257, 64],
            &[257, 512],
            &[3, 1],
        ];
        for cycle in cycles {
            let mut cursor = Cursor::default();
            let got = traverse_with(&mut cursor, &plan, |i| cycle[i % cycle.len()], 48_000);
            assert_eq!(got, expected, "alternating block sizes {cycle:?}");
            assert!(cursor.position() > 48_000);
        }
    }

    #[test]
    fn empty_positive_length_plan_yields_only_empty_slices() {
        let plan = compile(&pattern(4 * PPQ, Vec::new()), BPM, RATE);
        assert!(plan.events().is_empty());

        for size in [1usize, 64, 257, 512] {
            let mut cursor = Cursor::default();
            let got = traverse_with(&mut cursor, &plan, |_| size, 48_000);
            assert!(got.is_empty(), "block size {size}");
            assert!(cursor.position() > 48_000);
        }

        // Single blocks, including a zero block and one that overruns the
        // pattern, stay empty while the position advances by the block size.
        let mut cursor = Cursor::default();
        for frames in [0usize, 1, 64, 257, 512, 48_000, 100_000] {
            let before = cursor.position();
            assert!(cursor.block(&plan, frames).is_empty());
            assert_eq!(cursor.position(), before + u64::try_from(frames).unwrap());
        }
    }

    #[test]
    fn zero_frame_block_is_empty_and_keeps_position_and_pending_events() {
        let plan = compile(&quarters_pattern(), BPM, RATE);
        let mut cursor = Cursor::default();
        assert_eq!(cursor.position(), 0);

        // Zero blocks at frame 0 must not consume the event at frame 0.
        for _ in 0..3 {
            assert!(cursor.block(&plan, 0).is_empty());
            assert_eq!(cursor.position(), 0);
        }
        let first = digest(cursor.block(&plan, 64));
        assert_eq!(first, vec![(0, 1, on(60, 100))]);
        assert_eq!(cursor.position(), 64);

        // A zero block in the middle of a gap changes nothing.
        let p = cursor.position();
        assert!(cursor.block(&plan, 0).is_empty());
        assert_eq!(cursor.position(), p);
        assert!(cursor.block(&plan, 24_000 - 64).is_empty());
        assert_eq!(cursor.position(), 24_000);

        // A zero block exactly on a frame boundary must not consume the events
        // waiting at 24_000; the next single-frame block returns both at once.
        for _ in 0..2 {
            assert!(cursor.block(&plan, 0).is_empty());
            assert_eq!(cursor.position(), 24_000);
        }
        let boundary = digest(cursor.block(&plan, 1));
        assert_eq!(
            boundary,
            vec![(24_000, 1, off(60)), (24_000, 1, on(60, 100))]
        );
        assert_eq!(cursor.position(), 24_001);
    }

    #[test]
    fn right_boundary_events_are_exclusive_and_appear_once_in_the_next_block() {
        let plan = compile(&quarters_pattern(), BPM, RATE);
        let mut cursor = Cursor::default();

        // [0, 24_000): Off@24_000 and On@24_000 sit on the right boundary.
        assert_eq!(
            digest(cursor.block(&plan, 24_000)),
            vec![(0, 1, on(60, 100))]
        );
        assert_eq!(cursor.position(), 24_000);

        // [24_000, 48_000): both events at 24_000 now appear, once; Off@48_000
        // is exactly on the right boundary and waits for the next block.
        assert_eq!(
            digest(cursor.block(&plan, 24_000)),
            vec![(24_000, 1, off(60)), (24_000, 1, on(60, 100))]
        );
        assert_eq!(cursor.position(), 48_000);

        // [48_000, 72_000): the final NoteOff at the left boundary appears once.
        assert_eq!(
            digest(cursor.block(&plan, 24_000)),
            vec![(48_000, 1, off(60))]
        );
        assert_eq!(cursor.position(), 72_000);

        // Nothing is left for later blocks.
        assert!(cursor.block(&plan, 24_000).is_empty());
        assert_eq!(cursor.position(), 96_000);
    }

    #[test]
    fn reset_rewinds_and_replays_the_same_complete_sequence() {
        let plan = compile(&quarters_pattern(), BPM, RATE);
        let expected = expected_quarters();
        let mut cursor = Cursor::default();

        let first_pass = traverse_with(&mut cursor, &plan, |_| 257, 48_000);
        assert_eq!(first_pass, expected);
        assert!(cursor.position() > 48_000);

        cursor.reset();
        assert_eq!(cursor.position(), 0);
        let second_pass = traverse_with(&mut cursor, &plan, |_| 1, 48_000);
        assert_eq!(second_pass, expected);

        // Rewinding mid-stream replays the earlier events without gaps or duplicates.
        cursor.reset();
        assert_eq!(cursor.position(), 0);
        let partial = digest(cursor.block(&plan, 24_001));
        assert_eq!(partial, expected[..3].to_vec());
        assert_eq!(cursor.position(), 24_001);

        cursor.reset();
        assert_eq!(cursor.position(), 0);
        let sizes = [64usize, 257];
        let third_pass = traverse_with(&mut cursor, &plan, |i| sizes[i % sizes.len()], 48_000);
        assert_eq!(third_pass, expected);

        // Rewinding after exhaustion replays the final event as well.
        cursor.reset();
        assert_eq!(cursor.position(), 0);
        assert_eq!(digest(cursor.block(&plan, 48_001)), expected);
    }

    #[test]
    fn multiple_events_in_one_frame_are_returned_together_in_order() {
        // Note A ends where notes B and C begin, and B and C end together:
        // frames 0, 24_000 and 48_000 each carry more than one event.
        let chord = pattern(
            2 * PPQ,
            vec![
                note(0, PPQ, 60, 100),
                note(PPQ, PPQ, 64, 90),
                note(PPQ, PPQ, 67, 110),
            ],
        );
        let plan = compile(&chord, BPM, RATE);
        let expected = vec![
            (0, 1, on(60, 100)),
            (24_000, 1, off(60)),
            (24_000, 1, on(64, 90)),
            (24_000, 1, on(67, 110)),
            (48_000, 1, off(64)),
            (48_000, 1, off(67)),
        ];
        assert_eq!(digest(plan.events()), expected);

        for size in [1usize, 64, 257, 512] {
            let mut cursor = Cursor::default();
            let got = traverse_with(&mut cursor, &plan, |_| size, 48_000);
            assert_eq!(got, expected, "block size {size}");
        }

        let mut cursor = Cursor::default();
        assert_eq!(digest(cursor.block(&plan, 24_000)), expected[..1].to_vec());
        assert_eq!(cursor.position(), 24_000);

        // All three events at frame 24_000 arrive together in the frame that starts there.
        let together = cursor.block(&plan, 1);
        assert_eq!(digest(together), expected[1..4].to_vec());
        assert_eq!(cursor.position(), 24_001);
        assert!(cursor.block(&plan, 1).is_empty());
        assert_eq!(cursor.position(), 24_002);

        // Advance to the 48_000 boundary; both final NoteOffs arrive together there.
        assert!(cursor.block(&plan, 23_998).is_empty());
        assert_eq!(cursor.position(), 48_000);
        let final_pair = cursor.block(&plan, 1);
        assert_eq!(digest(final_pair), expected[4..].to_vec());
        assert_eq!(cursor.position(), 48_001);
        assert!(cursor.block(&plan, 1).is_empty());
    }

    #[test]
    fn final_note_and_overrun_past_plan_end_are_handled_once() {
        let plan = compile(&quarters_pattern(), BPM, RATE);
        let expected = expected_quarters();

        // A block that starts before the final note and overruns the plan end
        // still returns the final NoteOff exactly once and advances past the end.
        let mut cursor = Cursor::default();
        assert_eq!(digest(cursor.block(&plan, 100_000)), expected);
        assert_eq!(cursor.position(), 100_000);
        for frames in [1usize, 64, 257, 512, 48_000, 100_000] {
            assert!(cursor.block(&plan, frames).is_empty());
        }

        // A block ending exactly at the final event's frame excludes it; the
        // next block yields it and then nothing more.
        let mut cursor = Cursor::default();
        assert_eq!(digest(cursor.block(&plan, 48_000)), expected[..3].to_vec());
        assert_eq!(cursor.position(), 48_000);
        assert_eq!(digest(cursor.block(&plan, 1)), expected[3..].to_vec());
        assert_eq!(cursor.position(), 48_001);
        assert!(cursor.block(&plan, 1024).is_empty());
        assert_eq!(cursor.position(), 48_001 + 1024);

        // Tiny blocks keep working far past the plan end without duplicates.
        let mut cursor = Cursor::default();
        let got = traverse_with(&mut cursor, &plan, |_| 7, 60_000);
        assert_eq!(got, expected);
        assert!(cursor.position() > 60_000);
        let end = cursor.position();
        assert!(cursor.block(&plan, 13).is_empty());
        assert_eq!(cursor.position(), end + 13);
    }

    #[test]
    fn reuse_with_a_different_plan_without_reset_never_panics() {
        let quarters = compile(&quarters_pattern(), BPM, RATE);
        let chord_pattern = pattern(PPQ, vec![note(0, PPQ, 60, 100), note(0, PPQ, 67, 100)]);
        let chord = compile(&chord_pattern, BPM, RATE);
        let empty = compile(&pattern(PPQ, Vec::new()), BPM, RATE);
        let chord_expected = vec![
            (0, 1, on(60, 100)),
            (0, 1, on(67, 100)),
            (24_000, 1, off(60)),
            (24_000, 1, off(67)),
        ];
        assert_eq!(digest(chord.events()), chord_expected);

        // The longer plan is fully consumed; a shorter and an empty plan are
        // then passed without reset. Nothing may panic or replay old events.
        let mut cursor = Cursor::default();
        assert_eq!(digest(cursor.block(&quarters, 50_000)), expected_quarters());
        assert_eq!(cursor.position(), 50_000);
        for frames in [1usize, 64, 257, 512, 48_000] {
            assert!(cursor.block(&chord, frames).is_empty());
            assert!(cursor.block(&empty, frames).is_empty());
        }
        cursor.reset();
        assert_eq!(cursor.position(), 0);
        assert_eq!(
            traverse_with(&mut cursor, &chord, |_| 64, 48_000),
            chord_expected
        );

        // A plan advanced only partway is then swapped for a longer plan
        // without reset: no panic, and events are only ever ahead of the cursor.
        let mut cursor = Cursor::default();
        let taken = cursor.block(&chord, 100);
        assert_eq!(digest(taken), chord_expected[..2].to_vec());
        assert_eq!(cursor.position(), 100);
        let mut seen = 0usize;
        for _ in 0..200 {
            let before = cursor.position();
            let events = cursor.block(&quarters, 512);
            assert!(events.iter().all(|event| event.frame >= before));
            assert!(events.iter().all(|event| event.frame < before + 512));
            seen += events.len();
        }
        assert_eq!(seen, 2, "only the two remaining quarter events may appear");
        cursor.reset();
        assert_eq!(
            traverse_with(&mut cursor, &quarters, |_| 257, 48_000),
            expected_quarters()
        );

        // Switching between empty and non-empty plans mid-stream never panics.
        let mut cursor = Cursor::default();
        let _ = cursor.block(&chord, 24_000);
        assert!(cursor.block(&empty, 128).is_empty());
        assert!(cursor.block(&quarters, 64).is_empty());
        assert!(cursor.block(&chord, usize::MAX).is_empty());
        assert!(cursor.block(&quarters, 1).is_empty());
    }

    #[test]
    fn out_of_range_or_behind_indexes_are_clamped_or_skipped_defensively() {
        let plan = compile(&quarters_pattern(), BPM, RATE);
        let expected = expected_quarters();

        // An index past the end of the plan is clamped to its length: no panic,
        // the position still advances, and no out-of-bounds event is read.
        let mut cursor = Cursor {
            position: 24_000,
            next: usize::MAX,
        };
        assert!(cursor.block(&plan, 24_000).is_empty());
        assert_eq!(cursor.position(), 48_000);
        cursor.reset();
        assert_eq!(traverse_with(&mut cursor, &plan, |_| 64, 48_000), expected);

        // A next index that is behind the position skips events already behind
        // the current start, then yields the boundary events once.
        let mut cursor = Cursor {
            position: 24_000,
            next: 0,
        };
        let boundary = digest(cursor.block(&plan, 1));
        assert_eq!(
            boundary,
            vec![(24_000, 1, off(60)), (24_000, 1, on(60, 100))]
        );
        assert_eq!(cursor.position(), 24_001);
        cursor.reset();
        assert_eq!(traverse_with(&mut cursor, &plan, |_| 512, 48_000), expected);
    }

    #[test]
    fn overflowing_blocks_clamp_position_and_yield_remaining_events_once() {
        // 60 * 1024 / (2 * 960) = 32 frames per tick. Ticks 2^57 and 2^58 are
        // exact powers of two, so the plan compiler's f64 formula lands exactly
        // on frames 2^62 and 2^63 (both valid u64 frames below u64::MAX).
        let tick = 1u64 << 57;
        let plan = compile(
            &pattern(1u64 << 58, vec![note(tick, tick, 60, 100)]),
            2.0,
            1024,
        );
        let expected = vec![(1u64 << 62, 1, on(60, 100)), (1u64 << 63, 1, off(60))];
        assert_eq!(digest(plan.events()), expected);

        // First block ends exactly on On@2^62, which stays pending at the boundary.
        let mut cursor = Cursor::default();
        let first_frames = usize::try_from(1u64 << 62).expect("test requires 64-bit usize");
        assert!(cursor.block(&plan, first_frames).is_empty());
        assert_eq!(cursor.position(), 1u64 << 62);

        // A block whose nominal end overflows u64 clamps at u64::MAX and yields
        // every remaining event, including the one at its left boundary, once.
        let rest = cursor.block(&plan, usize::MAX);
        assert_eq!(digest(rest), expected);
        assert_eq!(cursor.position(), u64::MAX);

        // Later non-empty blocks are empty, never duplicate events and never panic;
        // the position stays clamped at u64::MAX.
        for frames in [1usize, 64, 257, 512, 48_000, usize::MAX] {
            assert!(cursor.block(&plan, frames).is_empty());
            assert_eq!(cursor.position(), u64::MAX);
        }
        // A zero-frame block at the clamped position changes nothing.
        assert!(cursor.block(&plan, 0).is_empty());
        assert_eq!(cursor.position(), u64::MAX);

        // Starting at frame 0 again with usize::MAX frames ends exactly at
        // u64::MAX (no saturation), yields both events, and a replay after reset
        // is identical.
        cursor.reset();
        assert_eq!(cursor.position(), 0);
        let replay = cursor.block(&plan, usize::MAX);
        assert_eq!(digest(replay), expected);
        assert_eq!(cursor.position(), u64::MAX);
        assert!(cursor.block(&plan, 1).is_empty());
    }

    #[test]
    fn allocation_counter_sees_no_heap_activity_during_prepared_traversal() {
        // Prepare every input before measuring: plan, cursor, block size and the
        // loop bound. Only `Cursor::block` and stack integers are used inside
        // the measured closure; no result vector is built there.
        let plan = compile(&quarters_pattern(), BPM, RATE);
        let expected = expected_quarters();
        let mut cursor = Cursor::default();
        let block_frames = 257usize;
        let blocks = 400usize; // 400 * 257 = 102_800 frames, past the last event at 48_000
        let mut seen_events = 0usize;

        let counts = allocation_counter::measure(|| {
            for _ in 0..blocks {
                let events = cursor.block(&plan, block_frames);
                seen_events += events.len();
            }
        });

        assert_eq!(counts.count_total, 0, "Cursor::block touched the allocator");
        assert_eq!(counts.count_current, 0, "Cursor::block released memory");
        // The traversal actually visited every event, and the cursor ended at
        // 400 * 257 frames (the sum is checked outside the measured closure).
        assert_eq!(seen_events, expected.len());
        assert_eq!(cursor.position(), 102_800);
    }
}
