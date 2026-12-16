//! R4 cross-crate contracts: atomic pattern edits and history drive the same
//! compiled schedule, and supported ABC lands in the existing Pattern.

use audio_engine::plan::Plan;
use midi_utils::{Message, abc_to_pattern};
use project_model::{AssetId, ChannelId, Note, PPQ, PatternEdit, PatternHistory, Project, Tick};

fn note(channel: ChannelId, start: Tick, length: Tick, key: u8, velocity: u8) -> Note {
    Note {
        channel,
        start,
        length,
        key,
        velocity,
    }
}

/// `(frame, source tick, channel, key, velocity, is_note_on)`.
fn summary(plan: &Plan) -> Vec<(u64, Tick, u64, u8, u8, bool)> {
    plan.events()
        .iter()
        .map(|scheduled| {
            let (key, velocity, on) = match &scheduled.event.message {
                Message::NoteOn { key, velocity } => (*key, *velocity, true),
                Message::NoteOff(key) => (*key, 0, false),
            };
            (
                scheduled.frame,
                scheduled.event.tick,
                scheduled.event.channel.0,
                key,
                velocity,
                on,
            )
        })
        .collect()
}

#[test]
fn pattern_history_updates_move_notes_and_redo_replays_exactly() {
    let mut project = Project::new(120.0);
    let piano = project.add_sampler_channel("Piano", AssetId(1));
    let pattern = project.add_pattern("Piano Roll", 4 * PPQ);
    let mut history = PatternHistory::new();

    assert_eq!(
        history.apply(
            &mut project,
            pattern,
            PatternEdit::AddNote(note(piano, 0, 240, 60, 100))
        ),
        Ok(true)
    );
    let original = project.patterns[&pattern].clone();
    let original_plan = Plan::compile(&project.patterns[&pattern], 120.0, 48_000).unwrap();
    assert_eq!(
        summary(&original_plan),
        vec![(0, 0, 1, 60, 100, true), (6_000, 240, 1, 60, 0, false)]
    );

    // Moving, resizing and changing velocity/key are one atomic note edit.
    assert_eq!(
        history.apply(
            &mut project,
            pattern,
            PatternEdit::UpdateNote {
                index: 0,
                start: 960,
                length: 480,
                key: 64,
                velocity: 110,
            }
        ),
        Ok(true)
    );
    let edited_plan = Plan::compile(&project.patterns[&pattern], 120.0, 48_000).unwrap();
    assert_eq!(
        summary(&edited_plan),
        vec![
            (24_000, 960, 1, 64, 110, true),
            (36_000, 1_440, 1, 64, 0, false)
        ]
    );

    // One undo restores the complete pre-drag note and schedule; redo returns
    // to the moved/resized/velocity-edited version.
    assert_eq!(history.undo(&mut project), Ok(true));
    assert_eq!(project.patterns[&pattern], original);
    assert_eq!(
        summary(&Plan::compile(&project.patterns[&pattern], 120.0, 48_000).unwrap()),
        vec![(0, 0, 1, 60, 100, true), (6_000, 240, 1, 60, 0, false)]
    );
    assert!(history.can_redo());
    assert_eq!(history.redo(&mut project), Ok(true));
    assert_eq!(project.patterns[&pattern].notes[0].key, 64);
    assert_eq!(
        summary(&Plan::compile(&project.patterns[&pattern], 120.0, 48_000).unwrap()),
        summary(&edited_plan)
    );

    // A new edit after undo clears the redo branch; identical edits are no-ops.
    assert_eq!(history.undo(&mut project), Ok(true));
    assert_eq!(
        history.apply(
            &mut project,
            pattern,
            PatternEdit::UpdateNote {
                index: 0,
                start: 0,
                length: 240,
                key: 60,
                velocity: 80,
            }
        ),
        Ok(true)
    );
    assert!(!history.can_redo());
    assert_eq!(
        summary(&Plan::compile(&project.patterns[&pattern], 120.0, 48_000).unwrap()),
        vec![(0, 0, 1, 60, 80, true), (6_000, 240, 1, 60, 0, false)]
    );
    assert_eq!(
        history.apply(
            &mut project,
            pattern,
            PatternEdit::UpdateNote {
                index: 0,
                start: 0,
                length: 240,
                key: 60,
                velocity: 80,
            }
        ),
        Ok(false)
    );
}

#[test]
fn supported_abc_imports_into_the_same_pattern_and_keeps_other_channels() {
    let mut project = Project::new(120.0);
    let piano = project.add_sampler_channel("Piano", AssetId(1));
    let bass = project.add_sampler_channel("Bass", AssetId(2));
    let pattern = project.add_pattern("Piano Roll", 4 * PPQ);
    let mut history = PatternHistory::new();

    history
        .apply(
            &mut project,
            pattern,
            PatternEdit::AddNote(note(bass, 0, 960, 36, 80)),
        )
        .unwrap();
    history
        .apply(
            &mut project,
            pattern,
            PatternEdit::AddNote(note(piano, 0, 240, 72, 100)),
        )
        .unwrap();
    let before_import = project.patterns[&pattern].clone();

    let imported = abc_to_pattern(
        "X:1\nM:4/4\nL:1/8\nK:C\n\"C\"[CEG]2 z2 c/2 c3/2 G2 |",
        piano,
    )
    .unwrap();
    assert_eq!(imported.length, 4 * PPQ);
    assert_eq!(imported.chords, [(0, "C".to_string())]);

    assert_eq!(
        history.apply(
            &mut project,
            pattern,
            PatternEdit::ImportChannel {
                channel: piano,
                notes: imported.notes.clone(),
                chords: imported.chords.clone(),
            }
        ),
        Ok(true)
    );
    assert_eq!(
        project.patterns.keys().copied().collect::<Vec<_>>(),
        vec![pattern],
        "ABC is merged into the existing Pattern object"
    );
    let merged = &project.patterns[&pattern];
    assert_eq!(merged.name, "Piano Roll");
    assert_eq!(merged.length, 4 * PPQ);
    assert_eq!(merged.chords, imported.chords);
    let piano_notes: Vec<Note> = merged
        .notes
        .iter()
        .filter(|note| note.channel == piano)
        .cloned()
        .collect();
    assert_eq!(piano_notes, imported.notes);
    assert!(!piano_notes.contains(&note(piano, 0, 240, 72, 100)));
    assert_eq!(
        merged
            .notes
            .iter()
            .filter(|note| note.channel == bass)
            .cloned()
            .collect::<Vec<_>>(),
        vec![note(bass, 0, 960, 36, 80)]
    );

    let imported_plan = Plan::compile(merged, 120.0, 48_000).unwrap();
    assert_eq!(
        summary(&imported_plan),
        vec![
            (0, 0, 2, 36, 80, true),
            (0, 0, 1, 60, 96, true),
            (0, 0, 1, 64, 96, true),
            (0, 0, 1, 67, 96, true),
            (24_000, 960, 2, 36, 0, false),
            (24_000, 960, 1, 60, 0, false),
            (24_000, 960, 1, 64, 0, false),
            (24_000, 960, 1, 67, 0, false),
            (48_000, 1_920, 1, 72, 96, true),
            (54_000, 2_160, 1, 72, 0, false),
            (54_000, 2_160, 1, 72, 96, true),
            (72_000, 2_880, 1, 72, 0, false),
            (72_000, 2_880, 1, 67, 96, true),
            (96_000, 3_840, 1, 67, 0, false),
        ]
    );
    let merged_expected = project.patterns[&pattern].clone();

    // Import is one undoable command; undo restores the old selected-channel
    // note and chord state while keeping the other channel's note.
    assert_eq!(history.undo(&mut project), Ok(true));
    assert_eq!(project.patterns[&pattern], before_import);
    assert!(project.patterns[&pattern].chords.is_empty());
    assert_eq!(
        summary(&Plan::compile(&project.patterns[&pattern], 120.0, 48_000).unwrap()),
        vec![
            (0, 0, 2, 36, 80, true),
            (0, 0, 1, 72, 100, true),
            (6_000, 240, 1, 72, 0, false),
            (24_000, 960, 2, 36, 0, false),
        ]
    );
    assert_eq!(history.redo(&mut project), Ok(true));
    assert_eq!(project.patterns[&pattern], merged_expected);
}
