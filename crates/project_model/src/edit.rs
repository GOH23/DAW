//! Atomic Piano Roll edits and project-wide undo/redo history.
//!
//! Every [`PatternEdit`] is applied to a clone of the target [`Pattern`].
//! [`PatternHistory::apply`] replaces the stored pattern only when the edit is
//! valid and actually changes it, and records exactly one history entry for
//! the whole command. Rejected edits leave the project and both history
//! stacks untouched. [`PatternEdit::ImportChannel`] merges an imported ABC
//! score into an existing pattern for one channel instead of creating a new
//! pattern object.

use crate::{ChannelId, Note, Pattern, PatternId, Project, STEP_COUNT, STEP_TICKS, Tick};
use std::fmt;

/// Error returned when a pattern edit, undo, or redo cannot be applied.
///
/// A rejected operation never mutates the project or the history stacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// No pattern with this ID exists in the project.
    UnknownPattern(PatternId),
    /// No rack channel with this ID exists in the project.
    UnknownChannel(ChannelId),
    /// A note index lies outside `0..len` of the pattern's note list.
    IndexOutOfBounds {
        /// Index that was requested.
        index: usize,
        /// Number of notes currently in the pattern.
        len: usize,
    },
    /// A step is not a 1/16 step completely inside the pattern's length.
    InvalidStep(usize),
    /// A note or chord annotation violates the pattern's constraints.
    InvalidNote(&'static str),
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::UnknownPattern(id) => {
                let id = id.0;
                write!(f, "pattern {id} does not exist")
            }
            EditError::UnknownChannel(id) => {
                let id = id.0;
                write!(f, "channel {id} does not exist")
            }
            EditError::IndexOutOfBounds { index, len } => {
                write!(
                    f,
                    "note index {index} is out of range (pattern has {len} notes)"
                )
            }
            EditError::InvalidStep(step) => {
                write!(f, "step {step} does not fit inside the pattern")
            }
            EditError::InvalidNote(reason) => write!(f, "invalid note: {reason}"),
        }
    }
}

impl std::error::Error for EditError {}

/// One atomic Piano Roll / Channel Rack editing command.
///
/// Variants carry plain values, not handles into the project; the target
/// pattern is chosen by the [`PatternHistory::apply`] call so that undo and
/// redo can replay the same command on any project state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatternEdit {
    /// Validate `Note` (existing channel, positive length, end inside the
    /// pattern, key `0..=127`, velocity `1..=127`) and append it.
    AddNote(Note),
    /// Remove the note at `index`; an index at or past the end is rejected.
    RemoveNote {
        /// Index into the target pattern's `notes`.
        index: usize,
    },
    /// Replace start, length, key and velocity of the note at `index`, keeping
    /// the existing note's `channel`. Covers Piano Roll move, resize and
    /// velocity edits. A command that changes nothing is a no-op.
    UpdateNote {
        /// Index into the target pattern's `notes`.
        index: usize,
        /// New start tick.
        start: Tick,
        /// New length in ticks (must be positive).
        length: Tick,
        /// New MIDI key (`0..=127`).
        key: u8,
        /// New velocity (`1..=127`).
        velocity: u8,
    },
    /// Flip the 1/16 step `step` (ticks `step * STEP_TICKS .. (step + 1) *
    /// STEP_TICKS`) for `channel`. If any notes of that channel **start**
    /// inside the step, every one of them is removed; otherwise a default note
    /// `{ start: step * STEP_TICKS, length: STEP_TICKS, key: 60, velocity:
    /// 100 }` is appended. Notes of other channels, and notes of the same
    /// channel starting outside the step (even when they overlap it), are
    /// left untouched. `step` must be lower than `STEP_COUNT` and the whole
    /// step must fit into the pattern's length, otherwise the edit fails with
    /// [`EditError::InvalidStep`].
    ToggleStep {
        /// Rack channel whose notes are toggled.
        channel: ChannelId,
        /// Zero-based 1/16 step within one 4/4 bar.
        step: usize,
    },
    /// Merge an imported score for `channel` into this same pattern.
    ///
    /// All notes must belong to `channel` and satisfy the ordinary note
    /// constraints against the pattern's length; every chord tick must be at
    /// or before the pattern's end. When everything is valid, all existing
    /// notes of `channel` are removed, `notes` are appended in their given
    /// order (other channels' notes keep their relative order), and every
    /// chord pair not already present in `pattern.chords` is appended once in
    /// first-seen order. Existing chords, other channels' notes, and the
    /// pattern's name and length are preserved. Any invalid entry rejects the
    /// whole command without changing anything.
    ImportChannel {
        /// Rack channel being replaced by the imported score.
        channel: ChannelId,
        /// Imported notes; every `note.channel` must equal `channel`.
        notes: Vec<Note>,
        /// Imported chord annotations `(tick, symbol)`; must lie at or before
        /// the pattern's end.
        chords: Vec<(Tick, String)>,
    },
}

impl PatternEdit {
    /// Applies the command to `candidate`, reading the project only to check
    /// that referenced channels exist. Must be called on a clone so a failure
    /// leaves the project untouched.
    fn apply_to(&self, project: &Project, candidate: &mut Pattern) -> Result<(), EditError> {
        match self {
            PatternEdit::AddNote(note) => {
                ensure_channel(project, note.channel)?;
                validate_note(note, candidate.length)?;
                candidate.notes.push(note.clone());
            }
            PatternEdit::RemoveNote { index } => {
                let len = candidate.notes.len();
                if *index >= len {
                    return Err(EditError::IndexOutOfBounds { index: *index, len });
                }
                candidate.notes.remove(*index);
            }
            PatternEdit::UpdateNote {
                index,
                start,
                length,
                key,
                velocity,
            } => {
                let len = candidate.notes.len();
                let Some(existing) = candidate.notes.get(*index) else {
                    return Err(EditError::IndexOutOfBounds { index: *index, len });
                };
                let channel = existing.channel;
                ensure_channel(project, channel)?;
                let updated = Note {
                    channel,
                    start: *start,
                    length: *length,
                    key: *key,
                    velocity: *velocity,
                };
                validate_note(&updated, candidate.length)?;
                candidate.notes[*index] = updated;
            }
            PatternEdit::ToggleStep { channel, step } => {
                let channel = *channel;
                let step = *step;
                ensure_channel(project, channel)?;
                if step >= STEP_COUNT {
                    return Err(EditError::InvalidStep(step));
                }
                // `step < STEP_COUNT` keeps this multiplication and addition far
                // below `Tick::MAX`.
                let start = (step as Tick) * STEP_TICKS;
                let end = start + STEP_TICKS;
                if end > candidate.length {
                    return Err(EditError::InvalidStep(step));
                }
                let starts_in_step = |note: &Note| {
                    note.channel == channel && note.start >= start && note.start < end
                };
                if candidate.notes.iter().any(starts_in_step) {
                    candidate.notes.retain(|note| !starts_in_step(note));
                } else {
                    candidate.notes.push(Note {
                        channel,
                        start,
                        length: STEP_TICKS,
                        key: 60,
                        velocity: 100,
                    });
                }
            }
            PatternEdit::ImportChannel {
                channel,
                notes,
                chords,
            } => {
                let channel = *channel;
                ensure_channel(project, channel)?;
                for note in notes {
                    if note.channel != channel {
                        return Err(EditError::InvalidNote(
                            "imported note belongs to a different channel",
                        ));
                    }
                    validate_note(note, candidate.length)?;
                }
                for (tick, _) in chords {
                    if *tick > candidate.length {
                        return Err(EditError::InvalidNote(
                            "chord annotation lies past the pattern end",
                        ));
                    }
                }
                // All validation happens before the first mutation below.
                candidate.notes.retain(|note| note.channel != channel);
                candidate.notes.extend(notes.iter().cloned());
                for chord in chords {
                    if !candidate.chords.iter().any(|existing| existing == chord) {
                        candidate.chords.push(chord.clone());
                    }
                }
            }
        }
        Ok(())
    }
}

fn ensure_channel(project: &Project, channel: ChannelId) -> Result<(), EditError> {
    if project.channels.contains_key(&channel) {
        Ok(())
    } else {
        Err(EditError::UnknownChannel(channel))
    }
}

/// Validates the note fields shared by every command that creates or rewrites
/// a note. `pattern_length` is the target pattern's length in ticks.
fn validate_note(note: &Note, pattern_length: Tick) -> Result<(), EditError> {
    if note.length == 0 {
        return Err(EditError::InvalidNote("note length must be positive"));
    }
    if note.key > 127 {
        return Err(EditError::InvalidNote("note key must be between 0 and 127"));
    }
    if !(1..=127).contains(&note.velocity) {
        return Err(EditError::InvalidNote(
            "note velocity must be between 1 and 127",
        ));
    }
    let end = note
        .start
        .checked_add(note.length)
        .ok_or(EditError::InvalidNote("note end overflows the tick range"))?;
    if end > pattern_length {
        return Err(EditError::InvalidNote(
            "note must end inside the pattern length",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HistoryEntry {
    pattern: PatternId,
    before: Pattern,
    after: Pattern,
}

/// Project-wide undo/redo history of atomic pattern snapshots.
///
/// Each entry stores the id of the edited pattern plus its complete `before`
/// and `after` snapshots. Entries may target different patterns; undo and redo
/// replay them in reverse/forward chronological order. A single
/// [`PatternHistory::apply`] is one undo step no matter which edit it carries,
/// so e.g. moving, resizing and re-voicing one note through one `UpdateNote`
/// is undone in one step.
///
/// An entry is retained until it is undone or discarded by a new edit after an
/// undo. `clear` drops both stacks (for example when the UI rebuilds its
/// project).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PatternHistory {
    undo: Vec<HistoryEntry>,
    redo: Vec<HistoryEntry>,
}

impl PatternHistory {
    /// Creates an empty history: nothing to undo or redo.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether there is at least one applied edit that can be undone.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// Whether there is at least one undone edit that can be redone.
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Drops all undo and redo entries without touching the project.
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    /// Validates and applies `edit` to pattern `pattern` as one atomic step.
    ///
    /// The edit runs against a clone first. If the pattern is missing this
    /// returns [`EditError::UnknownPattern`]; if the edit is invalid it returns
    /// the corresponding [`EditError`]. In both cases the project and both
    /// history stacks are left exactly as they were. If the edit validates but
    /// produces a pattern equal to the current one, `Ok(false)` is returned and
    /// neither stack changes (in particular a pending redo survives). On a
    /// real change the stored pattern is replaced, one snapshot entry is pushed
    /// to undo, the redo stack is cleared, and `Ok(true)` is returned.
    pub fn apply(
        &mut self,
        project: &mut Project,
        pattern: PatternId,
        edit: PatternEdit,
    ) -> Result<bool, EditError> {
        let before = project
            .patterns
            .get(&pattern)
            .cloned()
            .ok_or(EditError::UnknownPattern(pattern))?;
        let mut after = before.clone();
        // Validation and mutation happen only on the clone; `project` is read
        // just for channel existence checks at this point.
        edit.apply_to(project, &mut after)?;
        if after == before {
            return Ok(false);
        }
        project.patterns.insert(pattern, after.clone());
        self.undo.push(HistoryEntry {
            pattern,
            before,
            after,
        });
        self.redo.clear();
        Ok(true)
    }

    /// Undoes the most recent applied edit, restoring its pattern's `before`
    /// snapshot.
    ///
    /// Returns `Ok(false)` when there is nothing to undo. If the entry's
    /// pattern no longer exists in the project, returns
    /// [`EditError::UnknownPattern`] without consuming the entry or touching
    /// the project, so the history stays consistent and can be retried once
    /// the pattern is restored. On success the restored entry is moved to the
    /// redo stack and `Ok(true)` is returned.
    pub fn undo(&mut self, project: &mut Project) -> Result<bool, EditError> {
        let Some(entry) = self.undo.pop() else {
            return Ok(false);
        };
        let pattern = entry.pattern;
        let Some(slot) = project.patterns.get_mut(&pattern) else {
            // Unknown pattern: keep both stacks and the project consistent.
            self.undo.push(entry);
            return Err(EditError::UnknownPattern(pattern));
        };
        *slot = entry.before.clone();
        self.redo.push(entry);
        Ok(true)
    }

    /// Redoes the most recently undone edit, restoring its pattern's `after`
    /// snapshot.
    ///
    /// Returns `Ok(false)` when there is nothing to redo. If the entry's
    /// pattern no longer exists in the project, returns
    /// [`EditError::UnknownPattern`] without consuming the entry or touching
    /// the project. On success the entry is moved back to the undo stack and
    /// `Ok(true)` is returned.
    pub fn redo(&mut self, project: &mut Project) -> Result<bool, EditError> {
        let Some(entry) = self.redo.pop() else {
            return Ok(false);
        };
        let pattern = entry.pattern;
        let Some(slot) = project.patterns.get_mut(&pattern) else {
            // Unknown pattern: keep both stacks and the project consistent.
            self.redo.push(entry);
            return Err(EditError::UnknownPattern(pattern));
        };
        *slot = entry.after.clone();
        self.undo.push(entry);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AssetId, ClipSource, InsertId, Instrument, Lane, PPQ, Placement};

    type ChannelRow = (ChannelId, String, String, Option<InsertId>);
    type InsertRow = (InsertId, String, u32, u32, bool, bool);
    type ClipRow = (Tick, Tick, String);
    type LaneRow = (String, bool, Vec<ClipRow>);

    /// One 4/4 bar in ticks: 16 steps of 240 ticks.
    const BAR: Tick = 3840;

    /// Comparable copy of every public project field, built directly from the
    /// public fields (not through the edit commands) so rejected operations can
    /// be checked for zero mutation anywhere. `Pattern` implements
    /// `PartialEq`/`Eq`, so the pattern map can be cloned wholesale.
    #[derive(Debug, PartialEq)]
    struct ProjectSnapshot {
        bpm_bits: u64,
        master_db_bits: u32,
        channels: Vec<ChannelRow>,
        inserts: Vec<InsertRow>,
        patterns: Vec<(PatternId, Pattern)>,
        playlist: Vec<LaneRow>,
    }

    fn snapshot(project: &Project) -> ProjectSnapshot {
        let channels = project
            .channels
            .iter()
            .map(|(id, channel)| {
                let instrument = match &channel.instrument {
                    Instrument::Sampler(asset) => {
                        let asset = asset.0;
                        format!("sampler:{asset}")
                    }
                    Instrument::Synth(name) => format!("synth:{name}"),
                };
                (*id, channel.name.clone(), instrument, channel.insert)
            })
            .collect();
        let inserts = project
            .mixer
            .inserts
            .iter()
            .map(|(id, insert)| {
                (
                    *id,
                    insert.name.clone(),
                    insert.gain_db.to_bits(),
                    insert.pan.to_bits(),
                    insert.muted,
                    insert.solo,
                )
            })
            .collect();
        let patterns = project
            .patterns
            .iter()
            .map(|(id, pattern)| (*id, pattern.clone()))
            .collect();
        let playlist = project
            .playlist
            .lanes
            .iter()
            .map(|lane| {
                let clips = lane
                    .clips
                    .iter()
                    .map(|clip| {
                        let source = match &clip.source {
                            ClipSource::Pattern { id, offset } => {
                                let id = id.0;
                                format!("pattern:{id}:{offset}")
                            }
                            ClipSource::Audio {
                                asset,
                                offset_frames,
                                gain_db,
                                insert,
                            } => {
                                let asset = asset.0;
                                let insert = insert.0;
                                format!("audio:{asset}:{offset_frames}:{insert}:{gain_db}")
                            }
                        };
                        (clip.start, clip.length, source)
                    })
                    .collect();
                (lane.name.clone(), lane.muted, clips)
            })
            .collect();
        ProjectSnapshot {
            bpm_bits: project.bpm.to_bits(),
            master_db_bits: project.mixer.master_db.to_bits(),
            channels,
            inserts,
            patterns,
            playlist,
        }
    }

    /// Project with four neutral inserts and `count` sampler channels whose
    /// ids are `ChannelId(1)..=ChannelId(count)`.
    fn project_with_channels(count: u64) -> (Project, Vec<ChannelId>) {
        let mut project = Project::new(124.25);
        for i in 1..=4 {
            project.add_insert(format!("Insert {i}"));
        }
        let mut channels = Vec::new();
        for i in 1..=count {
            channels.push(project.add_sampler_channel(format!("Channel {i}"), AssetId(i)));
        }
        (project, channels)
    }

    fn note(channel: ChannelId, start: Tick, length: Tick, key: u8, velocity: u8) -> Note {
        Note {
            channel,
            start,
            length,
            key,
            velocity,
        }
    }

    /// Asserts that `history.apply(..)` returns an error matching `expected`
    /// and that the complete project and both history stacks are byte-for-byte
    /// unchanged (compared through public fields / derived equality).
    #[track_caller]
    fn assert_rejected(
        project: &mut Project,
        history: &mut PatternHistory,
        pattern: PatternId,
        edit: PatternEdit,
        expected: impl FnOnce(&EditError) -> bool,
    ) {
        let project_before = snapshot(project);
        let history_before = history.clone();
        let error = history
            .apply(project, pattern, edit)
            .expect_err("edit must be rejected");
        assert!(expected(&error), "unexpected error: {error:?}");
        assert_eq!(
            snapshot(project),
            project_before,
            "rejected edit changed the project"
        );
        assert_eq!(
            *history, history_before,
            "rejected edit changed the history stacks"
        );
    }

    #[test]
    fn add_pattern_allocates_smallest_free_positive_ids() {
        let mut project = Project::new(120.0);
        assert!(
            project.patterns.is_empty(),
            "Project::new must not seed patterns"
        );

        assert_eq!(project.add_pattern("Pattern 1", BAR), PatternId(1));
        assert_eq!(project.add_pattern("Pattern 2", 960), PatternId(2));
        assert_eq!(project.add_pattern("Pattern 3", 1920), PatternId(3));
        for (raw_id, name, length) in [
            (1, "Pattern 1", 3840),
            (2, "Pattern 2", 960),
            (3, "Pattern 3", 1920),
        ] {
            let pattern = &project.patterns[&PatternId(raw_id)];
            assert_eq!(pattern.name, name);
            assert_eq!(pattern.length, length);
            assert!(pattern.notes.is_empty());
            assert!(pattern.chords.is_empty());
        }
        // Other project collections and the tempo remain untouched.
        assert!(project.channels.is_empty());
        assert!(project.mixer.inserts.is_empty());
        assert!(project.playlist.lanes.is_empty());
        assert_eq!(project.bpm.to_bits(), 120.0f64.to_bits());
        assert_eq!(project.mixer.master_db.to_bits(), 0.0f32.to_bits());

        // A removed pattern ID is reused before a fresh one is allocated.
        let removed = project
            .patterns
            .remove(&PatternId(1))
            .expect("Pattern 1 exists");
        assert_eq!(removed.name, "Pattern 1");
        assert_eq!(removed.length, BAR);
        assert_eq!(project.add_pattern("Replacement", 480), PatternId(1));
        assert_eq!(project.add_pattern("Pattern 4", 7680), PatternId(4));
        assert_eq!(
            project.patterns.keys().copied().collect::<Vec<_>>(),
            vec![PatternId(1), PatternId(2), PatternId(3), PatternId(4)]
        );
        let replacement = &project.patterns[&PatternId(1)];
        assert_eq!(replacement.name, "Replacement");
        assert_eq!(replacement.length, 480);
        assert!(replacement.notes.is_empty());
        assert!(replacement.chords.is_empty());
        // Patterns 2 and 3 kept their original contents.
        assert_eq!(project.patterns[&PatternId(2)].name, "Pattern 2");
        assert_eq!(project.patterns[&PatternId(3)].length, 1920);
    }

    #[test]
    fn step_constants_pin_a_sixteenth_and_a_four_four_bar() {
        assert_eq!(PPQ, 960);
        assert_eq!(STEP_TICKS, 240);
        assert_eq!(STEP_TICKS, PPQ / 4);
        assert_eq!(STEP_COUNT, 16);
        assert_eq!(STEP_TICKS * STEP_COUNT as Tick, BAR);
        assert_eq!(BAR, 4 * PPQ);
    }

    #[test]
    fn add_note_appends_in_order_and_accepts_boundary_values() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        let mut history = PatternHistory::new();

        let mut expected: Vec<Note> = Vec::new();
        for added in [
            note(ch[0], 0, 240, 60, 100),
            // Ends exactly at the bar end; maximum key and velocity.
            note(ch[1], 3600, 240, 127, 127),
            // Minimum key and velocity are valid too, and notes need not be
            // appended in start order.
            note(ch[0], 240, 240, 0, 1),
        ] {
            assert_eq!(
                history.apply(&mut project, pattern, PatternEdit::AddNote(added.clone())),
                Ok(true)
            );
            expected.push(added);
            assert_eq!(project.patterns[&pattern].notes, expected);
        }
        assert!(history.can_undo());
        assert!(!history.can_redo());

        // Pattern metadata is unchanged by AddNote.
        let stored = &project.patterns[&pattern];
        assert_eq!(stored.name, "Piano");
        assert_eq!(stored.length, 3840);
        assert!(stored.chords.is_empty());

        // The last AddNote was one undo step.
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![
                note(ch[0], 0, 240, 60, 100),
                note(ch[1], 3600, 240, 127, 127),
            ]
        );
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![
                note(ch[0], 0, 240, 60, 100),
                note(ch[1], 3600, 240, 127, 127),
                note(ch[0], 240, 240, 0, 1),
            ]
        );
    }

    #[test]
    fn add_note_rejects_invalid_input_and_preserves_primed_history() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        let mut history = PatternHistory::new();
        // Prime one undo entry and one redo entry so rejections can prove that
        // both stacks survive untouched.
        let first = note(ch[0], 0, 240, 60, 100);
        assert_eq!(
            history.apply(&mut project, pattern, PatternEdit::AddNote(first.clone())),
            Ok(true)
        );
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::AddNote(note(ch[0], 480, 240, 67, 110))
            ),
            Ok(true)
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(history.can_undo() && history.can_redo());
        let untouched = snapshot(&project);
        let history_before = history.clone();

        // Unknown pattern is reported before the note is looked at.
        assert_rejected(
            &mut project,
            &mut history,
            PatternId(99),
            PatternEdit::AddNote(first.clone()),
            |err| matches!(err, EditError::UnknownPattern(id) if *id == PatternId(99)),
        );
        // Unknown channel is reported before the note fields.
        assert_rejected(
            &mut project,
            &mut history,
            pattern,
            PatternEdit::AddNote(note(ChannelId(99), 0, 240, 60, 100)),
            |err| matches!(err, EditError::UnknownChannel(id) if *id == ChannelId(99)),
        );

        for invalid in [
            note(ch[0], 0, 0, 60, 100),                // zero length
            note(ch[0], 0, 240, 128, 100),             // key above 127
            note(ch[0], 0, 240, 255, 100),             // max u8 key
            note(ch[0], 0, 240, 60, 0),                // zero velocity
            note(ch[0], 0, 240, 60, 128),              // velocity above 127
            note(ch[0], 0, 240, 60, 255),              // max u8 velocity
            note(ch[0], 3840, 240, 60, 100),           // starts at the bar end
            note(ch[0], 3600, 241, 60, 100),           // ends one tick after the bar
            note(ch[0], 3839, 2, 60, 100),             // ends one tick after the bar
            note(ch[0], u64::MAX, 1, 60, 100),         // start + length overflow
            note(ch[0], u64::MAX - 1, 3, 60, 100),     // start + length overflow
            note(ch[0], u64::MAX - 240, 241, 60, 100), // near-max end overflow
        ] {
            assert_rejected(
                &mut project,
                &mut history,
                pattern,
                PatternEdit::AddNote(invalid),
                |err| matches!(err, EditError::InvalidNote(_)),
            );
        }

        // Every rejected attempt left the whole project and both stacks alone.
        assert_eq!(snapshot(&project), untouched);
        assert_eq!(history, history_before);
        assert!(history.can_undo() && history.can_redo());
        assert_eq!(project.patterns[&pattern].notes, vec![first]);
        // The primed redo entry is still applicable after the rejections.
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[0], 0, 240, 60, 100), note(ch[0], 480, 240, 67, 110),]
        );
    }

    #[test]
    fn remove_note_removes_exact_index_and_checks_bounds() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .notes = vec![
            note(ch[0], 0, 240, 60, 100),
            note(ch[1], 240, 480, 64, 90),
            note(ch[0], 960, 240, 67, 110),
        ];
        let mut history = PatternHistory::new();

        // Remove the middle note: the first and third survive in order.
        assert_eq!(
            history.apply(&mut project, pattern, PatternEdit::RemoveNote { index: 1 }),
            Ok(true)
        );
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[0], 0, 240, 60, 100), note(ch[0], 960, 240, 67, 110),]
        );
        // Undo restores the exact original (three notes, same order).
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![
                note(ch[0], 0, 240, 60, 100),
                note(ch[1], 240, 480, 64, 90),
                note(ch[0], 960, 240, 67, 110),
            ]
        );
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[0], 0, 240, 60, 100), note(ch[0], 960, 240, 67, 110),]
        );

        // Index == len and larger indices are rejected with the exact index
        // and current length; everything stays as it was.
        for index in [2usize, 3, usize::MAX] {
            assert_rejected(
                &mut project,
                &mut history,
                pattern,
                PatternEdit::RemoveNote { index },
                |err| matches!(err, EditError::IndexOutOfBounds { index: got, len: 2 } if *got == index),
            );
        }
        // An unknown pattern is reported regardless of the index.
        assert_rejected(
            &mut project,
            &mut history,
            PatternId(42),
            PatternEdit::RemoveNote { index: 0 },
            |err| matches!(err, EditError::UnknownPattern(id) if *id == PatternId(42)),
        );
        // Index 0 is still removable from the remaining two notes.
        assert_eq!(
            history.apply(&mut project, pattern, PatternEdit::RemoveNote { index: 0 }),
            Ok(true)
        );
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[0], 960, 240, 67, 110)]
        );
    }

    #[test]
    fn update_note_moves_resizes_and_changes_velocity_as_one_step_each() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .notes = vec![
            note(ch[0], 0, 240, 60, 100),
            note(ch[1], 480, 240, 64, 100),
            note(ch[0], 1920, 960, 67, 90),
        ];
        let mut history = PatternHistory::new();
        let original = project.patterns[&pattern].clone();

        // Move in time and pitch. Note 1 keeps its channel (ch[1]), and notes 0
        // and 2 are untouched.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::UpdateNote {
                    index: 1,
                    start: 960,
                    length: 240,
                    key: 67,
                    velocity: 100,
                }
            ),
            Ok(true)
        );
        let after_move = project.patterns[&pattern].clone();
        assert_eq!(
            after_move.notes,
            vec![
                note(ch[0], 0, 240, 60, 100),
                note(ch[1], 960, 240, 67, 100),
                note(ch[0], 1920, 960, 67, 90),
            ]
        );
        // One UpdateNote is one undo step: undo restores the complete pattern.
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], original);
        assert!(!history.can_undo());
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], after_move);

        // Resize note 2 from 960 to 1920 ticks: still ends exactly at the bar.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::UpdateNote {
                    index: 2,
                    start: 1920,
                    length: 1920,
                    key: 67,
                    velocity: 90,
                }
            ),
            Ok(true)
        );
        let after_resize = project.patterns[&pattern].clone();
        assert_eq!(
            after_resize.notes,
            vec![
                note(ch[0], 0, 240, 60, 100),
                note(ch[1], 960, 240, 67, 100),
                note(ch[0], 1920, 1920, 67, 90),
            ]
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], after_move);
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], after_resize);

        // Velocity-only update of note 0; channel and all other fields stay.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::UpdateNote {
                    index: 0,
                    start: 0,
                    length: 240,
                    key: 60,
                    velocity: 1,
                }
            ),
            Ok(true)
        );
        let after_velocity = project.patterns[&pattern].clone();
        assert_eq!(
            after_velocity.notes,
            vec![
                note(ch[0], 0, 240, 60, 1),
                note(ch[1], 960, 240, 67, 100),
                note(ch[0], 1920, 1920, 67, 90),
            ]
        );

        // Multi-step undo walks the three UpdateNote snapshots backwards, one
        // command per step; redo walks them forward; empty undo/redo are no-ops.
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], after_resize);
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], after_move);
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], original);
        assert_eq!(history.undo(&mut project), Ok(false));
        assert_eq!(project.patterns[&pattern], original);
        assert!(history.can_redo());
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], after_move);
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], after_resize);
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], after_velocity);
        assert_eq!(history.redo(&mut project), Ok(false));
        assert_eq!(project.patterns[&pattern], after_velocity);
    }

    #[test]
    fn update_note_rejects_invalid_targets_and_values_atomically() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .notes = vec![
            note(ch[0], 0, 240, 60, 100),
            note(ch[1], 960, 240, 64, 100),
            // Manually built dangling note: its channel is not in the rack, so
            // an UpdateNote aimed at it must be rejected as UnknownChannel.
            note(ChannelId(99), 480, 240, 62, 100),
        ];
        let mut history = PatternHistory::new();
        // Prime an undo entry (index 0 resize) and a redo entry (index 1 move).
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::UpdateNote {
                    index: 0,
                    start: 0,
                    length: 480,
                    key: 61,
                    velocity: 99,
                }
            ),
            Ok(true)
        );
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::UpdateNote {
                    index: 1,
                    start: 1200,
                    length: 240,
                    key: 64,
                    velocity: 100,
                }
            ),
            Ok(true)
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(history.can_undo() && history.can_redo());
        let untouched = snapshot(&project);
        let history_before = history.clone();

        // Unknown pattern.
        assert_rejected(
            &mut project,
            &mut history,
            PatternId(77),
            PatternEdit::UpdateNote {
                index: 0,
                start: 0,
                length: 240,
                key: 60,
                velocity: 100,
            },
            |err| matches!(err, EditError::UnknownPattern(id) if *id == PatternId(77)),
        );
        // Bounds are checked before values: even invalid fields at a bad index
        // report IndexOutOfBounds with the requested index and current length.
        for index in [3usize, 4, usize::MAX] {
            assert_rejected(
                &mut project,
                &mut history,
                pattern,
                PatternEdit::UpdateNote {
                    index,
                    start: 0,
                    length: 0,
                    key: 200,
                    velocity: 0,
                },
                |err| matches!(err, EditError::IndexOutOfBounds { index: got, len: 3 } if *got == index),
            );
        }
        // The note at index 2 exists, but its channel was never in the rack.
        assert_rejected(
            &mut project,
            &mut history,
            pattern,
            PatternEdit::UpdateNote {
                index: 2,
                start: 480,
                length: 240,
                key: 62,
                velocity: 100,
            },
            |err| matches!(err, EditError::UnknownChannel(id) if *id == ChannelId(99)),
        );

        // Invalid fields on a valid target (index 0, existing channel ch[0]).
        for (start, length, key, velocity) in [
            (0u64, 0u64, 60u8, 100u8),  // zero length
            (0, 240, 128, 100),         // key above 127
            (0, 240, 255, 100),         // max u8 key
            (0, 240, 60, 0),            // zero velocity
            (0, 240, 60, 128),          // velocity above 127
            (0, 240, 60, 255),          // max u8 velocity
            (3600, 241, 60, 100),       // ends one tick after the bar
            (3840, 240, 60, 100),       // starts at the bar end
            (3839, 2, 60, 100),         // ends one tick after the bar
            (u64::MAX, 1, 60, 100),     // start + length overflow
            (u64::MAX - 1, 3, 60, 100), // start + length overflow
        ] {
            assert_rejected(
                &mut project,
                &mut history,
                pattern,
                PatternEdit::UpdateNote {
                    index: 0,
                    start,
                    length,
                    key,
                    velocity,
                },
                |err| matches!(err, EditError::InvalidNote(_)),
            );
        }

        // Rejections changed nothing and both stacks are still primed.
        assert_eq!(snapshot(&project), untouched);
        assert_eq!(history, history_before);
        assert!(history.can_undo() && history.can_redo());
        // The primed redo (index 1, start 1200) still applies to the state after
        // the first UpdateNote; the dangling note and its channel survive.
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![
                note(ch[0], 0, 480, 61, 99),
                note(ch[1], 1200, 240, 64, 100),
                note(ChannelId(99), 480, 240, 62, 100),
            ]
        );
    }

    #[test]
    fn update_note_noop_returns_false_and_preserves_redo() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        let mut history = PatternHistory::new();
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .notes = vec![note(ch[0], 0, 240, 60, 100)];

        // One real edit, then undo: the current fields are 0/240/60/100 again
        // and the redo stack holds the move to 960/480/64/80.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::UpdateNote {
                    index: 0,
                    start: 960,
                    length: 480,
                    key: 64,
                    velocity: 80,
                }
            ),
            Ok(true)
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(!history.can_undo());
        assert!(history.can_redo());
        let state = snapshot(&project);
        let history_before = history.clone();

        // Re-entering the current values changes nothing: Ok(false), no undo
        // entry, and crucially the pending redo is not cleared.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::UpdateNote {
                    index: 0,
                    start: 0,
                    length: 240,
                    key: 60,
                    velocity: 100,
                }
            ),
            Ok(false)
        );
        assert_eq!(snapshot(&project), state);
        assert_eq!(history, history_before);
        assert!(!history.can_undo());
        assert!(history.can_redo());

        // The redo entry survived the no-op and still applies.
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[0], 960, 480, 64, 80)]
        );
        assert!(!history.can_redo());
    }

    #[test]
    fn toggle_step_adds_default_notes_for_steps_zero_four_and_fifteen() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        let mut history = PatternHistory::new();

        // Steps 0, 4 and 15 of an empty pattern become default notes at ticks
        // 0, 960 and 3600 (length 240, key 60, velocity 100), appended in order.
        for (step, start) in [(0usize, 0u64), (4, 960), (15, 3600)] {
            assert_eq!(
                history.apply(
                    &mut project,
                    pattern,
                    PatternEdit::ToggleStep {
                        channel: ch[0],
                        step
                    }
                ),
                Ok(true)
            );
            assert_eq!(
                project.patterns[&pattern].notes.last(),
                Some(&note(ch[0], start, 240, 60, 100))
            );
        }
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![
                note(ch[0], 0, 240, 60, 100),
                note(ch[0], 960, 240, 60, 100),
                note(ch[0], 3600, 240, 60, 100),
            ]
        );

        // Toggling step 4 off removes only its default note.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ToggleStep {
                    channel: ch[0],
                    step: 4
                }
            ),
            Ok(true)
        );
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![
                note(ch[0], 0, 240, 60, 100),
                note(ch[0], 3600, 240, 60, 100),
            ]
        );
        // One toggle is one undo step: undo brings step 4's note back, another
        // undo removes step 15's note; redo restores the three-note state.
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![
                note(ch[0], 0, 240, 60, 100),
                note(ch[0], 960, 240, 60, 100),
                note(ch[0], 3600, 240, 60, 100),
            ]
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[0], 0, 240, 60, 100), note(ch[0], 960, 240, 60, 100),]
        );
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern].notes.len(), 3);
    }

    #[test]
    fn toggle_step_removes_every_note_starting_in_step_and_keeps_overlaps() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        let prior = note(ch[0], 240, 960, 55, 80); // starts in step 1, overlaps step 2
        let in_step_a = note(ch[0], 480, 240, 60, 100); // step 2
        let in_step_b = note(ch[0], 600, 480, 67, 90); // starts in step 2, overlaps step 3
        let edge = note(ch[0], 720, 240, 72, 110); // step 3 starts at 720
        let other_channel = note(ch[1], 480, 240, 48, 70); // other channel in step 2
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .notes = vec![
            prior.clone(),
            in_step_a,
            in_step_b,
            edge.clone(),
            other_channel.clone(),
        ];
        let mut history = PatternHistory::new();
        let initial = snapshot(&project);

        // Toggle step 2 (ticks 480..720): both notes STARTING in the step
        // vanish; the earlier overlapping note, the boundary note at 720 and
        // the other channel's note stay.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ToggleStep {
                    channel: ch[0],
                    step: 2
                }
            ),
            Ok(true)
        );
        let after_removal = vec![prior.clone(), edge.clone(), other_channel.clone()];
        assert_eq!(project.patterns[&pattern].notes, after_removal);

        // Toggle again: no ch[0] note starts inside the step, so the default
        // note is appended after the notes that remain.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ToggleStep {
                    channel: ch[0],
                    step: 2
                }
            ),
            Ok(true)
        );
        let default = note(ch[0], 480, 240, 60, 100);
        let after_second_toggle = vec![
            prior.clone(),
            edge.clone(),
            other_channel.clone(),
            default.clone(),
        ];
        assert_eq!(project.patterns[&pattern].notes, after_second_toggle);

        // Third toggle removes the appended default note again (only that note
        // starts inside the step) and leaves the rest untouched.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ToggleStep {
                    channel: ch[0],
                    step: 2
                }
            ),
            Ok(true)
        );
        assert_eq!(project.patterns[&pattern].notes, after_removal);

        // Undo walks back through the exact intermediate states to the initial
        // one; redo walks forward through the same snapshots.
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern].notes, after_second_toggle);
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern].notes, after_removal);
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(snapshot(&project), initial);
        assert!(!history.can_undo());
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern].notes, after_removal);
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern].notes, after_second_toggle);
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern].notes, after_removal);
        assert!(!history.can_redo());
    }

    #[test]
    fn toggle_step_rejects_invalid_channel_step_and_pattern_bounds() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        let long = project.add_pattern("Two bars", 7680);
        let short = project.add_pattern("Short", 3600);
        let tiny = project.add_pattern("Tiny", 100);
        let exact = project.add_pattern("Exact", 240);
        let mut history = PatternHistory::new();
        // Prime one undo entry and one redo entry on `pattern`.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ToggleStep {
                    channel: ch[0],
                    step: 0
                }
            ),
            Ok(true)
        );
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ToggleStep {
                    channel: ch[0],
                    step: 1
                }
            ),
            Ok(true)
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(history.can_undo() && history.can_redo());
        let untouched = snapshot(&project);
        let history_before = history.clone();

        // Unknown pattern.
        assert_rejected(
            &mut project,
            &mut history,
            PatternId(99),
            PatternEdit::ToggleStep {
                channel: ch[0],
                step: 0,
            },
            |err| matches!(err, EditError::UnknownPattern(id) if *id == PatternId(99)),
        );
        // Unknown channel is reported before any problem with the step.
        assert_rejected(
            &mut project,
            &mut history,
            pattern,
            PatternEdit::ToggleStep {
                channel: ChannelId(99),
                step: 999,
            },
            |err| matches!(err, EditError::UnknownChannel(id) if *id == ChannelId(99)),
        );

        // step must be < STEP_COUNT regardless of how long the pattern is.
        for step in [STEP_COUNT, STEP_COUNT + 1, 32, 1000, usize::MAX] {
            assert_rejected(
                &mut project,
                &mut history,
                pattern,
                PatternEdit::ToggleStep {
                    channel: ch[0],
                    step,
                },
                |err| matches!(err, EditError::InvalidStep(got) if *got == step),
            );
        }
        // Even a two-bar pattern accepts only steps 0..=15 (one 4/4 bar).
        assert_rejected(
            &mut project,
            &mut history,
            long,
            PatternEdit::ToggleStep {
                channel: ch[0],
                step: 16,
            },
            |err| matches!(err, EditError::InvalidStep(got) if *got == 16),
        );

        // A step is valid only when it fits completely into the pattern length:
        // 3600 ticks fit steps 0..=14 (step 14 ends exactly at 3600), not 15;
        // 100 ticks fit no full step; 240 ticks fit exactly step 0.
        assert_rejected(
            &mut project,
            &mut history,
            short,
            PatternEdit::ToggleStep {
                channel: ch[0],
                step: 15,
            },
            |err| matches!(err, EditError::InvalidStep(got) if *got == 15),
        );
        assert_rejected(
            &mut project,
            &mut history,
            tiny,
            PatternEdit::ToggleStep {
                channel: ch[0],
                step: 0,
            },
            |err| matches!(err, EditError::InvalidStep(got) if *got == 0),
        );
        assert_rejected(
            &mut project,
            &mut history,
            tiny,
            PatternEdit::ToggleStep {
                channel: ch[0],
                step: 1,
            },
            |err| matches!(err, EditError::InvalidStep(got) if *got == 1),
        );

        // All rejections left the complete project and both history stacks
        // untouched, and the primed redo entry is still usable.
        assert_eq!(snapshot(&project), untouched);
        assert_eq!(history, history_before);
        assert!(history.can_undo() && history.can_redo());

        // Boundary-valid steps do work on the shorter patterns.
        assert_eq!(
            history.apply(
                &mut project,
                short,
                PatternEdit::ToggleStep {
                    channel: ch[0],
                    step: 14
                }
            ),
            Ok(true)
        );
        assert_eq!(
            project.patterns[&short].notes,
            vec![note(ch[0], 3360, 240, 60, 100)]
        );
        assert_eq!(
            history.apply(
                &mut project,
                exact,
                PatternEdit::ToggleStep {
                    channel: ch[0],
                    step: 0
                }
            ),
            Ok(true)
        );
        assert_eq!(
            project.patterns[&exact].notes,
            vec![note(ch[0], 0, 240, 60, 100)]
        );
        // The primed pattern was not modified by any of the rejected toggles.
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[0], 0, 240, 60, 100)]
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(project.patterns[&exact].notes.is_empty());
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(project.patterns[&short].notes.is_empty());
        assert!(history.can_redo());
    }

    #[test]
    fn import_channel_replaces_only_its_notes_and_merges_unique_chords() {
        let (mut project, ch) = project_with_channels(3);
        let pattern = project.add_pattern("Piano", BAR);
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .notes = vec![
            note(ch[0], 0, 240, 60, 100),    // selected channel: replaced
            note(ch[1], 240, 480, 50, 90),   // other channel: survives
            note(ch[0], 960, 960, 64, 100),  // selected channel: replaced
            note(ch[2], 1920, 240, 70, 110), // other channel: survives
        ];
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .chords = vec![(0, "C".to_string()), (960, "Am".to_string())];
        let before = project.patterns[&pattern].clone();
        let imported_notes = vec![
            note(ch[0], 0, 240, 60, 96),
            note(ch[0], 1920, 960, 72, 96),
            note(ch[0], 1920, 960, 67, 96),
        ];
        let imported_chords = vec![
            (0, "C".to_string()),    // already present: not appended again
            (1920, "F".to_string()), // new: appended once
            (1920, "F".to_string()), // duplicate inside the import: skipped
            (3840, "G".to_string()), // tick == pattern length is allowed
        ];
        let mut history = PatternHistory::new();

        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ImportChannel {
                    channel: ch[0],
                    notes: imported_notes.clone(),
                    chords: imported_chords,
                }
            ),
            Ok(true)
        );
        let after = project.patterns[&pattern].clone();
        // Name and length of the existing pattern object are preserved.
        assert_eq!(after.name, "Piano");
        assert_eq!(after.length, 3840);
        // Other channels' notes keep their relative order; imported notes follow
        // in the given order. Every old note of ch[0] is gone.
        assert_eq!(
            after.notes,
            vec![
                note(ch[1], 240, 480, 50, 90),
                note(ch[2], 1920, 240, 70, 110),
                note(ch[0], 0, 240, 60, 96),
                note(ch[0], 1920, 960, 72, 96),
                note(ch[0], 1920, 960, 67, 96),
            ]
        );
        // Existing chords stay first; new unique pairs are appended in the
        // import's first-seen order.
        assert_eq!(
            after.chords,
            vec![
                (0, "C".to_string()),
                (960, "Am".to_string()),
                (1920, "F".to_string()),
                (3840, "G".to_string()),
            ]
        );

        // The whole import is exactly one undo step: undo restores the exact
        // original pattern and redo reapplies the exact merged result.
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], before);
        assert!(!history.can_undo());
        assert!(history.can_redo());
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], after);
        assert!(!history.can_redo());
    }

    #[test]
    fn import_channel_with_empty_score_clears_only_selected_channel_notes() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .notes = vec![
            note(ch[0], 0, 240, 60, 100),
            note(ch[1], 240, 240, 62, 90),
            note(ch[0], 960, 480, 64, 100),
        ];
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .chords = vec![(0, "C".to_string())];
        let before = project.patterns[&pattern].clone();
        let mut history = PatternHistory::new();

        // An empty import payload removes all of ch[0]'s notes; ch[1], chords,
        // name and length are left alone.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ImportChannel {
                    channel: ch[0],
                    notes: Vec::new(),
                    chords: Vec::new(),
                }
            ),
            Ok(true)
        );
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[1], 240, 240, 62, 90)]
        );
        assert_eq!(
            project.patterns[&pattern].chords,
            vec![(0, "C".to_string())]
        );
        assert_eq!(project.patterns[&pattern].name, "Piano");
        assert_eq!(project.patterns[&pattern].length, 3840);

        // Importing nothing for a channel that already has no notes is a no-op.
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ImportChannel {
                    channel: ch[0],
                    notes: Vec::new(),
                    chords: Vec::new(),
                }
            ),
            Ok(false)
        );
        assert!(history.can_undo());
        assert!(!history.can_redo());

        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern], before);
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[1], 240, 240, 62, 90)]
        );
    }

    #[test]
    fn import_channel_rejects_invalid_data_without_partial_merge() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .notes = vec![note(ch[0], 0, 240, 60, 100), note(ch[1], 960, 240, 64, 100)];
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .chords = vec![(0, "C".to_string())];
        let mut history = PatternHistory::new();
        // Prime both stacks: one undo entry (AddNote) and one redo entry
        // (UpdateNote index 2, 480 -> 720).
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::AddNote(note(ch[0], 480, 240, 62, 96))
            ),
            Ok(true)
        );
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::UpdateNote {
                    index: 2,
                    start: 720,
                    length: 240,
                    key: 62,
                    velocity: 96,
                }
            ),
            Ok(true)
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(history.can_undo() && history.can_redo());
        let untouched = snapshot(&project);
        let history_before = history.clone();
        let good = note(ch[0], 0, 240, 60, 96);

        // Unknown pattern.
        assert_rejected(
            &mut project,
            &mut history,
            PatternId(99),
            PatternEdit::ImportChannel {
                channel: ch[0],
                notes: vec![good.clone()],
                chords: Vec::new(),
            },
            |err| matches!(err, EditError::UnknownPattern(id) if *id == PatternId(99)),
        );
        // Unknown channel: the payload itself is valid, yet nothing is merged.
        assert_rejected(
            &mut project,
            &mut history,
            pattern,
            PatternEdit::ImportChannel {
                channel: ChannelId(99),
                notes: Vec::new(),
                chords: vec![(0, "F".to_string())],
            },
            |err| matches!(err, EditError::UnknownChannel(id) if *id == ChannelId(99)),
        );
        // Every imported note must belong to the selected channel; a mismatch
        // after a valid first note still rejects the whole payload.
        assert_rejected(
            &mut project,
            &mut history,
            pattern,
            PatternEdit::ImportChannel {
                channel: ch[0],
                notes: vec![good.clone(), note(ch[1], 240, 240, 60, 96)],
                chords: Vec::new(),
            },
            |err| matches!(err, EditError::InvalidNote(_)),
        );
        // Invalid notes: the valid `good` note and the new chord would both
        // have been merged if validation were not atomic.
        for invalid in [
            note(ch[0], 0, 0, 60, 96),                // zero length
            note(ch[0], 0, 240, 128, 96),             // key above 127
            note(ch[0], 0, 240, 255, 96),             // max u8 key
            note(ch[0], 0, 240, 60, 0),               // zero velocity
            note(ch[0], 0, 240, 60, 128),             // velocity above 127
            note(ch[0], 0, 240, 60, 255),             // max u8 velocity
            note(ch[0], 3840, 240, 60, 96),           // starts at the bar end
            note(ch[0], 3600, 241, 60, 96),           // ends one tick after the bar
            note(ch[0], 3839, 2, 60, 96),             // ends one tick after the bar
            note(ch[0], u64::MAX, 1, 60, 96),         // start + length overflow
            note(ch[0], u64::MAX - 1, 3, 60, 96),     // start + length overflow
            note(ch[0], u64::MAX - 240, 241, 60, 96), // near-max end overflow
        ] {
            assert_rejected(
                &mut project,
                &mut history,
                pattern,
                PatternEdit::ImportChannel {
                    channel: ch[0],
                    notes: vec![good.clone(), invalid],
                    chords: vec![(0, "F".to_string())],
                },
                |err| matches!(err, EditError::InvalidNote(_)),
            );
        }
        // Valid notes but a chord annotation past the pattern end (3841, 7680,
        // u64::MAX) reject the import before any note is replaced.
        for bad_tick in [3841u64, 7680, u64::MAX] {
            assert_rejected(
                &mut project,
                &mut history,
                pattern,
                PatternEdit::ImportChannel {
                    channel: ch[0],
                    notes: vec![good.clone()],
                    chords: vec![(0, "F".to_string()), (bad_tick, "X".to_string())],
                },
                |err| matches!(err, EditError::InvalidNote(_)),
            );
        }

        // Nothing was replaced or merged by any rejected import.
        assert_eq!(snapshot(&project), untouched);
        assert_eq!(history, history_before);
        assert!(history.can_undo() && history.can_redo());
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![
                note(ch[0], 0, 240, 60, 100),
                note(ch[1], 960, 240, 64, 100),
                note(ch[0], 480, 240, 62, 96),
            ]
        );
        assert_eq!(
            project.patterns[&pattern].chords,
            vec![(0, "C".to_string())]
        );
        // Redo still applies the primed UpdateNote: note 2 moves 480 -> 720.
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes[2],
            note(ch[0], 720, 240, 62, 96)
        );
    }

    #[test]
    fn import_channel_noop_returns_false_and_preserves_redo() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        let mut history = PatternHistory::new();
        // The other channel's note precedes the selected channel's note, so
        // importing the same selected-channel content in the same order would
        // rebuild the identical list: that must be a no-op.
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .notes = vec![note(ch[1], 240, 240, 62, 90), note(ch[0], 0, 240, 60, 100)];
        project
            .patterns
            .get_mut(&pattern)
            .expect("pattern exists")
            .chords = vec![(0, "C".to_string()), (960, "Am".to_string())];
        let extra = note(ch[0], 960, 240, 64, 80);

        assert_eq!(
            history.apply(&mut project, pattern, PatternEdit::AddNote(extra.clone())),
            Ok(true)
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(!history.can_undo());
        assert!(history.can_redo());
        let state = snapshot(&project);
        let history_before = history.clone();

        // Same selected-channel notes in the same order and only chords that
        // already exist: the resulting pattern equals `before`, so Ok(false).
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::ImportChannel {
                    channel: ch[0],
                    notes: vec![note(ch[0], 0, 240, 60, 100)],
                    chords: vec![(0, "C".to_string()), (960, "Am".to_string())],
                }
            ),
            Ok(false)
        );
        assert_eq!(snapshot(&project), state);
        assert_eq!(history, history_before);
        assert!(!history.can_undo());
        assert!(history.can_redo());

        // The pending redo was not cleared by the no-op and still applies.
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![
                note(ch[1], 240, 240, 62, 90),
                note(ch[0], 0, 240, 60, 100),
                extra,
            ]
        );
        assert!(!history.can_redo());
    }

    #[test]
    fn remove_channel_strips_its_notes_from_every_pattern_and_keeps_the_rest() {
        let (mut project, ch) = project_with_channels(3);
        assert_eq!(project.route_to_free_insert(ch[0]), Ok(InsertId(1)));
        assert_eq!(project.route_to_free_insert(ch[1]), Ok(InsertId(2)));
        project.playlist.lanes.push(Lane {
            name: "Audio".into(),
            muted: false,
            clips: vec![Placement {
                start: 0,
                length: 960,
                source: ClipSource::Audio {
                    asset: AssetId(7),
                    offset_frames: 12,
                    gain_db: 0,
                    insert: InsertId(3),
                },
            }],
        });

        let p1 = project.add_pattern("One", 3840);
        let p2 = project.add_pattern("Two", 1920);
        let p3 = project.add_pattern("Only removed", 960);
        let p4 = project.add_pattern("Untouched", 3840);
        project.patterns.get_mut(&p1).expect("pattern exists").notes = vec![
            note(ch[0], 0, 240, 60, 100),
            note(ch[1], 240, 240, 62, 100),
            note(ch[0], 480, 480, 64, 100),
            note(ch[2], 960, 240, 67, 100),
        ];
        project
            .patterns
            .get_mut(&p1)
            .expect("pattern exists")
            .chords = vec![(0, "C".to_string()), (960, "Am".to_string())];
        project.patterns.get_mut(&p2).expect("pattern exists").notes =
            vec![note(ch[1], 0, 240, 50, 80), note(ch[0], 240, 240, 52, 80)];
        project
            .patterns
            .get_mut(&p2)
            .expect("pattern exists")
            .chords = vec![(0, "Dm".to_string())];
        project.patterns.get_mut(&p3).expect("pattern exists").notes =
            vec![note(ch[0], 0, 960, 48, 70)];
        project
            .patterns
            .get_mut(&p3)
            .expect("pattern exists")
            .chords = vec![(0, "G".to_string())];
        project.patterns.get_mut(&p4).expect("pattern exists").notes =
            vec![note(ch[1], 0, 960, 60, 90), note(ch[2], 960, 960, 64, 90)];
        let p4_before = project.patterns[&p4].clone();
        let removed_before = project.patterns[&p3].clone();
        let channels_before = snapshot(&project).channels;

        // Remove the first channel: all of its notes disappear from every
        // pattern, including the pattern that contained only its notes.
        let removed = project
            .remove_channel(ch[0])
            .expect("Channel 1 is in the rack");
        assert_eq!(removed.name, "Channel 1");
        assert_eq!(removed.insert, Some(InsertId(1)));
        matches!(removed.instrument, Instrument::Sampler(AssetId(1)));

        // Channels: only the removed one is gone; the other assignments stay.
        assert_eq!(
            project.channels.keys().copied().collect::<Vec<_>>(),
            vec![ch[1], ch[2]]
        );
        assert_eq!(project.channels[&ch[1]].insert, Some(InsertId(2)));
        assert_eq!(project.channels[&ch[2]].insert, None);
        // p1: ch[1] and ch[2] notes survive in their relative order.
        assert_eq!(
            project.patterns[&p1].notes,
            vec![
                note(ch[1], 240, 240, 62, 100),
                note(ch[2], 960, 240, 67, 100),
            ]
        );
        assert_eq!(project.patterns[&p1].name, "One");
        assert_eq!(project.patterns[&p1].length, 3840);
        assert_eq!(
            project.patterns[&p1].chords,
            vec![(0, "C".to_string()), (960, "Am".to_string())]
        );
        // p2: only ch[1]'s note remains; metadata and chords are kept.
        assert_eq!(
            project.patterns[&p2].notes,
            vec![note(ch[1], 0, 240, 50, 80)]
        );
        assert_eq!(project.patterns[&p2].name, "Two");
        assert_eq!(project.patterns[&p2].length, 1920);
        assert_eq!(project.patterns[&p2].chords, vec![(0, "Dm".to_string())]);
        // p3 keeps existing with the same name/length/chords but no notes.
        assert_eq!(
            project.patterns[&p3],
            Pattern {
                notes: Vec::new(),
                ..removed_before.clone()
            }
        );
        assert_eq!(project.patterns[&p3].name, "Only removed");
        assert_eq!(project.patterns[&p3].length, 960);
        assert_eq!(project.patterns[&p3].chords, vec![(0, "G".to_string())]);
        assert!(project.patterns[&p3].notes.is_empty());
        // p4 never referenced ch[0]: byte-identical besides the key.
        assert_eq!(project.patterns[&p4], p4_before);
        // Pattern map keys, mixer, playlist and tempo are otherwise unchanged.
        assert_eq!(
            project.patterns.keys().copied().collect::<Vec<_>>(),
            vec![p1, p2, p3, p4]
        );
        assert_eq!(project.mixer.inserts.len(), 4);
        assert_eq!(project.mixer.inserts[&InsertId(3)].name, "Insert 3");
        assert_eq!(project.playlist.lanes.len(), 1);
        assert_eq!(project.playlist.lanes[0].name, "Audio");
        assert!(!project.playlist.lanes[0].muted);
        assert!(matches!(
            &project.playlist.lanes[0].clips[0].source,
            ClipSource::Audio {
                asset: AssetId(7),
                offset_frames: 12,
                gain_db: 0,
                insert: InsertId(3),
            }
        ));
        assert_eq!(project.bpm.to_bits(), 124.25f64.to_bits());
        // Only the removed channel's row and the stripped notes differ.
        assert_eq!(snapshot(&project).channels.len(), 2);
        assert_ne!(snapshot(&project).channels, channels_before);

        // Unknown channels (never present or already removed) return None and
        // leave every field untouched.
        let after_removal = snapshot(&project);
        assert!(project.remove_channel(ChannelId(99)).is_none());
        assert!(project.remove_channel(ch[0]).is_none());
        assert_eq!(snapshot(&project), after_removal);

        // Re-adding a sampler channel reuses ChannelId(1), but the stripped
        // notes are gone for good: nothing was merely hidden.
        assert_eq!(
            project.add_sampler_channel("Channel 1 again", AssetId(11)),
            ChannelId(1)
        );
        assert_eq!(
            project.patterns[&p1].notes,
            vec![
                note(ch[1], 240, 240, 62, 100),
                note(ch[2], 960, 240, 67, 100),
            ]
        );
        assert!(project.patterns[&p3].notes.is_empty());
    }

    #[test]
    fn history_is_project_wide_and_undoes_in_reverse_chronological_order() {
        let (mut project, ch) = project_with_channels(2);
        let first = project.add_pattern("First", 3840);
        let second = project.add_pattern("Second", 1920);
        let mut history = PatternHistory::new();
        let a = note(ch[0], 0, 240, 60, 100);
        let b = note(ch[1], 0, 240, 62, 100);
        let updated_b = note(ch[1], 480, 240, 64, 90);

        // Three entries interleaved across two patterns: second, first, second.
        assert_eq!(
            history.apply(&mut project, second, PatternEdit::AddNote(b.clone())),
            Ok(true)
        );
        assert_eq!(
            history.apply(&mut project, first, PatternEdit::AddNote(a.clone())),
            Ok(true)
        );
        assert_eq!(
            history.apply(
                &mut project,
                second,
                PatternEdit::UpdateNote {
                    index: 0,
                    start: 480,
                    length: 240,
                    key: 64,
                    velocity: 90,
                }
            ),
            Ok(true)
        );
        assert_eq!(project.patterns[&first].notes, vec![a.clone()]);
        assert_eq!(project.patterns[&second].notes, vec![updated_b.clone()]);

        // Undo in reverse chronological order: second's update, first's add,
        // second's add. Untouched patterns never change.
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&first].notes, vec![a.clone()]);
        assert_eq!(project.patterns[&second].notes, vec![b.clone()]);
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(project.patterns[&first].notes.is_empty());
        assert_eq!(project.patterns[&second].notes, vec![b.clone()]);
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(project.patterns[&first].notes.is_empty());
        assert!(project.patterns[&second].notes.is_empty());
        assert!(!history.can_undo());
        assert_eq!(history.undo(&mut project), Ok(false));
        assert!(project.patterns[&first].notes.is_empty());
        assert!(project.patterns[&second].notes.is_empty());

        // Redo replays in the original chronological order.
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&second].notes, vec![b.clone()]);
        assert!(project.patterns[&first].notes.is_empty());
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&first].notes, vec![a.clone()]);
        assert_eq!(project.patterns[&second].notes, vec![b.clone()]);
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&first].notes, vec![a]);
        assert_eq!(project.patterns[&second].notes, vec![updated_b]);
        assert_eq!(history.redo(&mut project), Ok(false));

        // Pattern metadata is untouched by history traffic on other patterns.
        assert_eq!(project.patterns[&first].name, "First");
        assert_eq!(project.patterns[&first].length, 3840);
        assert_eq!(project.patterns[&second].name, "Second");
        assert_eq!(project.patterns[&second].length, 1920);
    }

    #[test]
    fn apply_after_undo_clears_redo_and_discards_the_abandoned_branch() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        let mut history = PatternHistory::new();
        let a = note(ch[0], 0, 240, 60, 100);
        let b = note(ch[0], 960, 240, 62, 100);
        let c = note(ch[0], 1920, 480, 64, 110);

        assert_eq!(
            history.apply(&mut project, pattern, PatternEdit::AddNote(a.clone())),
            Ok(true)
        );
        assert_eq!(
            history.apply(&mut project, pattern, PatternEdit::AddNote(b.clone())),
            Ok(true)
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(history.can_undo() && history.can_redo());
        assert_eq!(project.patterns[&pattern].notes, vec![a.clone()]);

        // A new Apply after Undo drops the redo branch (note b) permanently.
        assert_eq!(
            history.apply(&mut project, pattern, PatternEdit::AddNote(c.clone())),
            Ok(true)
        );
        assert!(!history.can_redo());
        assert_eq!(history.redo(&mut project), Ok(false));
        assert_eq!(project.patterns[&pattern].notes, vec![a.clone(), c.clone()]);

        // Undo now walks only the kept branch: [a, c] -> [a] -> [].
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern].notes, vec![a.clone()]);
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(project.patterns[&pattern].notes.is_empty());
        assert_eq!(history.undo(&mut project), Ok(false));
        assert!(!history.can_undo());
        assert!(history.can_redo());

        // Redo replays the kept branch only; the discarded note never returns.
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(project.patterns[&pattern].notes, vec![a]);
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[0], 0, 240, 60, 100), c]
        );
        assert_eq!(history.redo(&mut project), Ok(false));
        assert!(!history.can_redo());
    }

    #[test]
    fn undo_and_redo_report_missing_patterns_without_consuming_entries() {
        let (mut project, ch) = project_with_channels(2);
        let first = project.add_pattern("First", 3840);
        let second = project.add_pattern("Second", 3840);
        let mut history = PatternHistory::new();
        let a = note(ch[0], 0, 240, 60, 100);
        assert_eq!(
            history.apply(&mut project, first, PatternEdit::AddNote(a.clone())),
            Ok(true)
        );
        assert_eq!(
            history.apply(&mut project, second, PatternEdit::AddNote(a.clone())),
            Ok(true)
        );

        // Remove the pattern targeted by the top undo entry through the public
        // map: the undo must report it, not panic or lose the entry.
        let second_before = project
            .patterns
            .remove(&second)
            .expect("Second exists before removal");
        assert_eq!(second_before.notes, vec![a.clone()]);
        let state = snapshot(&project);
        let history_before = history.clone();
        assert_eq!(
            history.undo(&mut project),
            Err(EditError::UnknownPattern(second))
        );
        assert_eq!(snapshot(&project), state);
        assert_eq!(history, history_before);
        assert!(history.can_undo());
        assert!(!history.can_redo());

        // Restoring the pattern makes the same undo entry work again, which
        // proves the failed undo neither consumed nor reordered the stack.
        project.patterns.insert(second, second_before);
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(project.patterns[&second].notes.is_empty());
        assert_eq!(project.patterns[&first].notes, vec![a.clone()]);
        assert!(history.can_redo());
        assert!(history.can_undo());

        // The redo entry targets `second`; removing the pattern again makes redo
        // fail while leaving the redo stack and the project consistent.
        project
            .patterns
            .remove(&second)
            .expect("Second exists once more");
        let state = snapshot(&project);
        let history_before = history.clone();
        assert_eq!(
            history.redo(&mut project),
            Err(EditError::UnknownPattern(second))
        );
        assert_eq!(snapshot(&project), state);
        assert_eq!(history, history_before);
        assert!(history.can_redo());
        assert!(history.can_undo());
        assert_eq!(project.patterns[&first].notes, vec![a]);

        // Restoring the pattern lets the pending redo run to completion.
        project.patterns.insert(
            second,
            Pattern {
                name: "Second".into(),
                length: 3840,
                ..Pattern::default()
            },
        );
        assert_eq!(history.redo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&second].notes,
            vec![note(ch[0], 0, 240, 60, 100)]
        );
        assert!(!history.can_redo());
        assert!(history.can_undo());
    }

    #[test]
    fn clear_drops_both_stacks_without_touching_the_project() {
        let (mut project, ch) = project_with_channels(2);
        let pattern = project.add_pattern("Piano", BAR);
        let mut history = PatternHistory::new();
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::AddNote(note(ch[0], 0, 240, 60, 100))
            ),
            Ok(true)
        );
        assert_eq!(
            history.apply(
                &mut project,
                pattern,
                PatternEdit::AddNote(note(ch[0], 480, 240, 62, 100))
            ),
            Ok(true)
        );
        assert_eq!(history.undo(&mut project), Ok(true));
        assert!(history.can_undo() && history.can_redo());
        let state = snapshot(&project);

        history.clear();
        assert!(!history.can_undo());
        assert!(!history.can_redo());
        assert_eq!(snapshot(&project), state);
        assert_eq!(history.undo(&mut project), Ok(false));
        assert_eq!(history.redo(&mut project), Ok(false));
        assert_eq!(snapshot(&project), state);

        // A fresh history after clear records new edits normally.
        assert_eq!(
            history.apply(&mut project, pattern, PatternEdit::RemoveNote { index: 0 }),
            Ok(true)
        );
        assert!(project.patterns[&pattern].notes.is_empty());
        assert!(history.can_undo());
        assert!(!history.can_redo());
        assert_eq!(history.undo(&mut project), Ok(true));
        assert_eq!(
            project.patterns[&pattern].notes,
            vec![note(ch[0], 0, 240, 60, 100)]
        );

        // Default is the same empty history as new(): nothing to undo or redo.
        let mut fresh = PatternHistory::default();
        assert_eq!(fresh, PatternHistory::new());
        assert!(!fresh.can_undo());
        assert!(!fresh.can_redo());
        assert_eq!(fresh.undo(&mut project), Ok(false));
        assert_eq!(fresh.redo(&mut project), Ok(false));
        assert_eq!(snapshot(&project), state);
    }

    #[test]
    fn edit_error_display_is_human_readable_and_implements_std_error() {
        assert_eq!(
            EditError::UnknownPattern(PatternId(7)).to_string(),
            "pattern 7 does not exist"
        );
        assert_eq!(
            EditError::UnknownChannel(ChannelId(3)).to_string(),
            "channel 3 does not exist"
        );
        assert_eq!(
            EditError::IndexOutOfBounds { index: 4, len: 2 }.to_string(),
            "note index 4 is out of range (pattern has 2 notes)"
        );
        assert_eq!(
            EditError::InvalidStep(16).to_string(),
            "step 16 does not fit inside the pattern"
        );
        assert_eq!(
            EditError::InvalidNote("note length must be positive").to_string(),
            "invalid note: note length must be positive"
        );
        // Usable as a boxed/std error by callers that need the trait object.
        let boxed: Box<dyn std::error::Error> =
            Box::new(EditError::IndexOutOfBounds { index: 1, len: 1 });
        assert!(boxed.to_string().contains("note index 1"));
    }
}
