use audio_engine::plan::{Plan, ScheduledEvent};
use audio_engine::transport::Cursor;
use midi_utils::{Message, MidiEvent};
use project_model::{ChannelId, Note, PPQ, Pattern, Tick};

fn pattern(length: Tick, notes: Vec<Note>) -> Pattern {
    Pattern {
        name: "R1 test pattern".into(),
        length,
        notes,
        chords: Vec::new(),
    }
}

fn note(channel: u64, start: Tick, length: Tick, key: u8, velocity: u8) -> Note {
    Note {
        channel: ChannelId(channel),
        start,
        length,
        key,
        velocity,
    }
}

fn on(frame: u64, tick: Tick, channel: u64, key: u8, velocity: u8) -> ScheduledEvent {
    ScheduledEvent {
        frame,
        event: MidiEvent {
            tick,
            channel: ChannelId(channel),
            message: Message::NoteOn { key, velocity },
        },
    }
}

fn off(frame: u64, tick: Tick, channel: u64, key: u8) -> ScheduledEvent {
    ScheduledEvent {
        frame,
        event: MidiEvent {
            tick,
            channel: ChannelId(channel),
            message: Message::NoteOff(key),
        },
    }
}

fn adjacent_quarters() -> Pattern {
    pattern(
        PPQ * 2,
        vec![note(3, 0, PPQ, 60, 96), note(3, PPQ, PPQ, 64, 100)],
    )
}

fn adjacent_expected() -> Vec<ScheduledEvent> {
    vec![
        on(0, 0, 3, 60, 96),
        off(24_000, 960, 3, 60),
        on(24_000, 960, 3, 64, 100),
        off(48_000, 1_920, 3, 64),
    ]
}

fn collect_until(plan: &Plan, sizes: &[usize], through_frame: u64) -> Vec<ScheduledEvent> {
    let mut cursor = Cursor::default();
    let mut events = Vec::new();
    let mut elapsed = 0u64;
    let mut block_index = 0usize;
    while elapsed <= through_frame {
        let frames = sizes[block_index % sizes.len()];
        events.extend_from_slice(cursor.block(plan, frames));
        elapsed += frames as u64;
        block_index += 1;
    }
    events
}

#[test]
fn adjacent_quarters_match_absolute_frame_schedule() {
    let plan = Plan::compile(&adjacent_quarters(), 120.0, 48_000).unwrap();
    assert_eq!(plan.events(), adjacent_expected().as_slice());
}

#[test]
fn block_partitions_yield_identical_full_sequence() {
    let plan = Plan::compile(&adjacent_quarters(), 120.0, 48_000).unwrap();
    let expected = adjacent_expected();
    for sizes in [
        &[1usize][..],
        &[64][..],
        &[257][..],
        &[512][..],
        &[13, 512, 1, 257, 64, 7][..],
    ] {
        assert_eq!(
            collect_until(&plan, sizes, 48_000),
            expected,
            "partition {sizes:?}"
        );
    }
}

#[test]
fn absolute_frame_at_fractional_tempo_does_not_accumulate_error() {
    let p = pattern(960_960, vec![note(1, 960_000, 960, 69, 110)]);
    let plan = Plan::compile(&p, 123.0, 44_100).unwrap();
    assert_eq!(
        plan.events(),
        [
            on(21_512_195, 960_000, 1, 69, 110),
            off(21_533_707, 960_960, 1, 69),
        ]
    );
    assert_ne!(plan.events()[0].frame, 1_000 * 21_512);
    assert_eq!(plan.events()[0].frame - 1_000 * 21_512, 195);
}

#[test]
fn empty_positive_pattern_compiles_and_yields_nothing() {
    let plan = Plan::compile(&pattern(1, Vec::new()), 120.0, 48_000).unwrap();
    assert!(plan.events().is_empty());

    let mut cursor = Cursor::default();
    for frames in [0usize, 1, 64, 257, 512, 0] {
        assert!(cursor.block(&plan, frames).is_empty());
    }
}

#[test]
fn zero_frame_block_and_exact_boundaries() {
    let plan = Plan::compile(&adjacent_quarters(), 120.0, 48_000).unwrap();
    let expected = adjacent_expected();
    let mut cursor = Cursor::default();

    assert!(cursor.block(&plan, 0).is_empty());
    assert_eq!(cursor.block(&plan, 1), &expected[..1]);
    assert!(cursor.block(&plan, 0).is_empty());

    // [1, 24000) excludes the events exactly on the right boundary.
    assert!(cursor.block(&plan, 23_999).is_empty());
    // [24000, 24001) contains NoteOff followed by NoteOn, then no repeat.
    assert_eq!(cursor.block(&plan, 1), &expected[1..3]);
    assert!(cursor.block(&plan, 0).is_empty());

    // [24001, 48000) excludes the final NoteOff on frame 48000.
    assert!(cursor.block(&plan, 23_999).is_empty());
    assert_eq!(cursor.block(&plan, 1), &expected[3..]);
    assert!(cursor.block(&plan, 1).is_empty());
    assert!(cursor.block(&plan, 512).is_empty());
}

#[test]
fn reset_replays_the_same_events() {
    let plan = Plan::compile(&adjacent_quarters(), 120.0, 48_000).unwrap();
    let expected = adjacent_expected();
    let mut cursor = Cursor::default();
    let mut first = Vec::new();
    let mut elapsed = 0u64;
    while elapsed <= 48_000 {
        first.extend_from_slice(cursor.block(&plan, 257));
        elapsed += 257;
    }
    assert_eq!(first, expected);

    cursor.reset();
    let mut replay = Vec::new();
    let mut elapsed = 0u64;
    while elapsed <= 48_000 {
        replay.extend_from_slice(cursor.block(&plan, 512));
        elapsed += 512;
    }
    assert_eq!(replay, expected);
}

#[test]
fn coincident_frame_note_off_precedes_note_on_across_ticks() {
    // At 1 Hz and 1 BPM, frame(tick) = round(tick / 16).
    let p = pattern(24, vec![note(2, 1, 8, 60, 90), note(2, 8, 16, 64, 100)]);
    let plan = Plan::compile(&p, 1.0, 1).unwrap();
    assert_eq!(
        plan.events(),
        [
            on(0, 1, 2, 60, 90),
            off(1, 9, 2, 60),
            on(1, 8, 2, 64, 100),
            off(2, 24, 2, 64),
        ]
    );
}

#[test]
fn equal_priority_events_keep_deterministic_order() {
    // Frame(tick) = round(tick / 16): all three NoteOffs round onto frame 1.
    let p = pattern(
        10,
        vec![
            note(4, 0, 10, 67, 100),
            note(4, 0, 8, 60, 100),
            note(4, 0, 9, 64, 100),
        ],
    );
    let expected = [
        on(0, 0, 4, 67, 100),
        on(0, 0, 4, 60, 100),
        on(0, 0, 4, 64, 100),
        off(1, 8, 4, 60),
        off(1, 9, 4, 64),
        off(1, 10, 4, 67),
    ];
    let first = Plan::compile(&p, 1.0, 1).unwrap();
    let second = Plan::compile(&p, 1.0, 1).unwrap();
    assert_eq!(first.events(), expected);
    assert_eq!(second.events(), first.events());
}

#[test]
fn overlapping_notes_schedule_each_on_and_off_once() {
    let p = pattern(
        1_920,
        vec![
            note(7, 0, 1_920, 60, 96),
            note(7, 480, 960, 64, 100),
            note(7, 480, 1_440, 67, 105),
        ],
    );
    let plan = Plan::compile(&p, 120.0, 48_000).unwrap();
    assert_eq!(
        plan.events(),
        [
            on(0, 0, 7, 60, 96),
            on(12_000, 480, 7, 64, 100),
            on(12_000, 480, 7, 67, 105),
            off(36_000, 1_440, 7, 64),
            off(48_000, 1_920, 7, 60),
            off(48_000, 1_920, 7, 67),
        ]
    );
}

#[test]
fn invalid_inputs_are_rejected_without_panics() {
    let valid = || pattern(PPQ, vec![note(1, 0, PPQ, 60, 96)]);
    for (bpm, sample_rate) in [
        (0.0, 48_000),
        (-120.0, 48_000),
        (f64::NAN, 48_000),
        (f64::INFINITY, 48_000),
        (f64::NEG_INFINITY, 48_000),
        (120.0, 0),
    ] {
        assert!(
            Plan::compile(&valid(), bpm, sample_rate).is_err(),
            "bpm {bpm}, sample rate {sample_rate}"
        );
    }

    let invalid_patterns = [
        pattern(0, Vec::new()),
        pattern(PPQ, vec![note(1, 0, PPQ, 60, 96), note(1, 1, PPQ, 64, 96)]),
        pattern(PPQ, vec![note(1, 0, 0, 60, 96)]),
        pattern(PPQ, vec![note(1, 0, PPQ, 128, 96)]),
        pattern(PPQ, vec![note(1, 0, PPQ, 60, 0)]),
        pattern(PPQ, vec![note(1, 0, PPQ, 60, 128)]),
        pattern(u64::MAX, vec![note(1, u64::MAX, 1, 60, 96)]),
        pattern(u64::MAX, vec![note(1, u64::MAX - 1, 5, 60, 96)]),
    ];
    for (index, p) in invalid_patterns.iter().enumerate() {
        assert!(
            Plan::compile(p, 120.0, 48_000).is_err(),
            "invalid pattern index {index}"
        );
    }

    // Positive tick length that rounds to a zero-length note at 48 kHz.
    let sub_frame_note = pattern(PPQ, vec![note(1, 0, 1, 60, 96)]);
    assert!(Plan::compile(&sub_frame_note, 1_000_000_000.0, 48_000).is_err());

    // Finite but out-of-u64 frame range at the last valid tick.
    let huge = pattern(u64::MAX, vec![note(1, 0, u64::MAX, 60, 96)]);
    assert!(Plan::compile(&huge, 1.0, 48_000).is_err());
    // The same tick becomes non-finite for a tiny positive tempo.
    assert!(Plan::compile(&huge, 1e-300, 48_000).is_err());
}

#[test]
fn cursor_overflow_and_erroneous_reuse_do_not_panic_or_duplicate() {
    let plan = Plan::compile(&adjacent_quarters(), 120.0, 48_000).unwrap();
    let expected = adjacent_expected();
    let mut cursor = Cursor::default();
    assert_eq!(cursor.block(&plan, usize::MAX), expected.as_slice());
    assert!(cursor.block(&plan, 1).is_empty());
    assert!(cursor.block(&plan, usize::MAX).is_empty());
    assert!(cursor.block(&plan, 0).is_empty());

    // Reusing a cursor with a different plan without reset is a contract
    // violation, but it still must not panic.
    let empty = Plan::compile(&pattern(1, Vec::new()), 120.0, 48_000).unwrap();
    let mut reused = Cursor::default();
    let _ = reused.block(&plan, 257);
    assert!(reused.block(&empty, 64).is_empty());
    assert!(reused.block(&empty, 0).is_empty());
}

#[test]
fn cursor_traversal_does_not_allocate() {
    let plan = Plan::compile(&adjacent_quarters(), 120.0, 48_000).unwrap();
    let mut cursor = Cursor::default();
    let mut seen = 0usize;
    let mut final_frame = 0u64;
    let counts = allocation_counter::measure(|| {
        for _ in 0..200 {
            let events = cursor.block(&plan, 257);
            seen += events.len();
            if let Some(last) = events.last() {
                final_frame = last.frame;
            }
        }
    });
    assert_eq!(seen, 4);
    assert_eq!(final_frame, 48_000);
    assert_eq!(counts.count_total, 0, "traversal allocated");
    assert_eq!(counts.count_current, 0, "traversal retained allocations");
}
