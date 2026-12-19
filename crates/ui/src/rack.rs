//! Channel Rack, per-pattern editing and Playlist transport.
//!
//! The rack owns the project channels that map to WAV sampler rows and the
//! selected one-bar [`Pattern`] in `Project.patterns`. Each row keeps a 16-step cache derived from the
//! notes of its channel; a step is on iff that channel has a note STARTING in
//! the step's `[i * STEP_TICKS, (i + 1) * STEP_TICKS)` interval. Step toggles,
//! Piano Roll add/remove/move/resize/velocity edits and ABC import all edit
//! that same Pattern through `PatternHistory`, as atomic undoable commands. On
//! start/edits/BPM/undo/redo/import the Pattern is compiled into an immutable
//! engine [`Plan`] on the control thread; nothing here draws or touches the
//! audio callback. State edits go through [`RackTransport`], which the studio
//! implements with the real engine (`Option<AudioEngine>`) and the tests with
//! a recording double.
//!
//! Membership changes (adding/removing rows) are refused while the loop is
//! marked active, so the engine rack and the plan stay consistent: stop the
//! loop first. A row's insert button always calls
//! `Project::route_to_free_insert`; the project seeds four inserts while
//! [`audio_engine::MAX_RACK_CHANNELS`] allows eight channels, so the
//! `NoFreeInsert` path is reachable from the UI and is shown without changing
//! the project.
//!
//! # Transaction rollback
//!
//! Every pattern edit and undo/redo runs through [`ChannelRack::run_pattern_change`].
//! It snapshots the active Pattern, the whole `PatternHistory`, the row step
//! cache, the selected channel and the selected note index first. When the
//! loop is active the updated Pattern is compiled and sent as a replacement
//! `StartLoop`; if the transport refuses it (queue full, no output), the
//! snapshot is restored exactly and the previously accepted plan keeps
//! running. While stopped, edits stay local until [`ChannelRack::start`]
//! compiles the updated Pattern.

mod arrangement;
pub mod genre;
mod mix;
pub mod session;
pub mod song;
pub use arrangement::Mode;
use audio_engine::mixer::Mix;

use crate::piano_roll::{self, DragMode, DragState, GridPos, PianoRollState};
use crate::sequencer::{
    BAR_TICKS, BPM_DEFAULT, BPM_MAX, BPM_MIN, DEFAULT_STEPS, STEP_COUNT, STEP_TICKS,
};
use audio_engine::plan::Plan;
use audio_engine::{AudioEngine, Clip, MAX_RACK_CHANNELS, Rack};
use project_model::{
    AssetId, ChannelId, EditError, InsertId, Note, Pattern, PatternEdit, PatternHistory, PatternId,
    Project, RouteError,
};

/// How many neutral mixer inserts the studio seeds at startup.
///
/// Four inserts keep the one-click assignment flow small while allowing up to
/// `MAX_RACK_CHANNELS` (8) rack rows: adding a fifth channel and pressing its
/// insert button reaches `RouteError::NoFreeInsert` in the real product UI.
pub const SEEDED_INSERTS: usize = audio_engine::mixer::INSERTS;

/// Name of the initial one-bar Pattern created with the rack. Steps, the Piano
/// Roll and ABC import all edit this Pattern object in place.
pub const PATTERN_NAME: &str = "Паттерн 1";

/// Key/velocity used by the R3 row-step helper [`build_pattern`] (test-only
/// since R4; the model's `PatternEdit::ToggleStep` owns the real defaults).
#[cfg(test)]
const STEP_KEY: u8 = 60;
#[cfg(test)]
const STEP_VELOCITY: u8 = 100;

/// Sink for Channel Rack state changes: implemented by the real studio engine
/// (`Option<AudioEngine>`) and by test doubles.
///
/// Errors are user-visible text. Every method must leave the previous engine
/// state untouched on `Err`; the bounded engine queues keep a refused `Plan`
/// or `Rack` on the sender side, and the studio only mirrors a change once the
/// call returns `Ok`.
pub trait RackTransport {
    /// Output sample rate of a usable engine, or `None` when there is no
    /// output device (or the device failed). Edits while stopped do not need
    /// it; starting the loop and editing while active do.
    fn sample_rate(&self) -> Option<u32>;

    fn set_mix(&mut self, mix: Mix) -> Result<(), String>;

    /// Replace the engine's Channel Rack snapshot with `rack`.
    fn set_rack(&mut self, rack: Rack) -> Result<(), String>;

    /// Queue a compiled loop plan, starting from frame 0 or replacing the
    /// plan the engine is running.
    fn start_loop(&mut self, plan: Plan) -> Result<(), String>;

    /// Stop the loop; the engine releases its rack voices.
    fn stop_loop(&mut self) -> Result<(), String>;
}

/// The studio's engine handle, or no output device yet.
///
/// A failed device reports `None` from [`RackTransport::sample_rate`] and
/// refuses rack commands; the window clears its local running flag when it
/// observes `AudioEngine::failed` and starts a fresh rack on reconnect, so a
/// stale-rate snapshot is never installed.
impl RackTransport for Option<AudioEngine> {
    fn set_mix(&mut self, mix: Mix) -> Result<(), String> {
        match self {
            Some(engine) if !engine.failed() => engine.set_mixer(mix).map_err(|e| e.to_string()),
            Some(_) => Err("Потеряно соединение с аудиоустройством".into()),
            None => Ok(()),
        }
    }

    fn sample_rate(&self) -> Option<u32> {
        self.as_ref()
            .filter(|engine| !engine.failed())
            .map(AudioEngine::sample_rate)
    }

    fn set_rack(&mut self, rack: Rack) -> Result<(), String> {
        match self {
            Some(engine) if !engine.failed() => {
                engine.set_rack(rack).map_err(|err| err.to_string())
            }
            Some(_) => Err("Потеряно соединение с аудиоустройством".into()),
            None => Ok(()),
        }
    }

    fn start_loop(&mut self, plan: Plan) -> Result<(), String> {
        match self {
            Some(engine) if !engine.failed() => {
                engine.start_loop(plan).map_err(|err| err.to_string())
            }
            Some(_) => Err("Потеряно соединение с аудиоустройством".into()),
            None => Err("Нет аудиовыхода".into()),
        }
    }

    fn stop_loop(&mut self) -> Result<(), String> {
        match self {
            Some(engine) if !engine.failed() => engine.stop_loop().map_err(|err| err.to_string()),
            Some(_) => Err("Потеряно соединение с аудиоустройством".into()),
            None => Err("Нет аудиовыхода".into()),
        }
    }
}

/// One WAV sampler channel in the rack.
///
/// `channel` is the stable `Project` [`ChannelId`] referenced by the pattern's
/// notes; `asset` identifies the sampler instrument and is unique among live
/// rows. `clip` is a cheap handle: cloning it shares the PCM buffer with the
/// snapshot sent to the engine. `steps` is a cache derived from the Pattern
/// notes of `channel` (see [`steps_for_channel`]); it is re-synchronised after
/// every pattern edit, undo, redo, import and removal.
pub struct RackRow {
    channel: ChannelId,
    asset: AssetId,
    name: String,
    source: String,
    clip: Clip,
    steps: [bool; STEP_COUNT],
}

impl RackRow {
    pub fn channel(&self) -> ChannelId {
        self.channel
    }

    pub fn asset(&self) -> AssetId {
        self.asset
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn steps(&self) -> &[bool; STEP_COUNT] {
        &self.steps
    }
}

/// Studio-side Channel Rack: the project channels, their derived 16-step rows,
/// the selected one-bar Pattern, its undo/redo history, the Piano Roll editor
/// state, the global loop tempo (kept in `Project::bpm`) and the local running
/// flag.
///
/// `active` tracks the loop the last accepted command asked the engine to run;
/// a refused command leaves it unchanged. It is cleared without a command
/// when playback was stopped elsewhere (global Stop, Esc, MCP/CLI stop, lost
/// audio device or reconnect).
pub struct ChannelRack {
    project: Project,
    arrangement: arrangement::Arrangement,
    mix_history: mix::History,
    rows: Vec<RackRow>,
    active: bool,
    /// Monotonic serial used for the unique sampler `AssetId` and the row's
    /// display/project name. It only advances when a row is appended, so a
    /// refused add leaves no gap and ids stay unique among live rows.
    next_serial: u64,
    /// The active one-bar Pattern in `project.patterns`: the single source of
    /// truth for step caches, Piano Roll notes and ABC import.
    pattern_id: PatternId,
    /// Undo/redo history of atomic edits to the active Pattern.
    history: PatternHistory,
    /// Channel whose notes the Piano Roll shows and edits.
    selected: Option<ChannelId>,
    /// Transient Piano Roll editor state (selected note, drag preview, import).
    piano: PianoRollState,
}

impl Default for ChannelRack {
    fn default() -> Self {
        let mut project = Project::new(BPM_DEFAULT);
        for index in 1..=SEEDED_INSERTS {
            project.add_insert(format!("Insert {index}"));
        }
        // The one-bar Pattern exists from the start, so step toggles, the
        // Piano Roll and ABC import all edit the same Pattern object. No notes
        // and no history are seeded here; the first/default channel adds its
        // 1/5/9/13 notes through ToggleStep and clears history afterwards.
        let pattern_id = project.add_pattern(PATTERN_NAME, BAR_TICKS);
        for lane in ["Основа", "Ритм", "Мелодия", "Аудио"] {
            project.playlist.add_lane(lane);
        }
        Self {
            project,
            arrangement: arrangement::Arrangement::default(),
            mix_history: Default::default(),
            rows: Vec::new(),
            active: false,
            next_serial: 1,
            pattern_id,
            history: PatternHistory::default(),
            selected: None,
            piano: PianoRollState::default(),
        }
    }
}

impl ChannelRack {
    pub fn rows(&self) -> &[RackRow] {
        &self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Global loop tempo in BPM, stored in the project (`Project::bpm`).
    pub fn bpm(&self) -> f64 {
        self.project.bpm
    }

    /// The active Pattern (source of truth for steps, Piano Roll and plans), or
    /// `None` only if the pattern was removed externally from the project.
    pub fn pattern(&self) -> Option<&Pattern> {
        self.project.patterns.get(&self.pattern_id)
    }

    /// Channel whose notes the Piano Roll shows and edits.
    pub fn selected_channel(&self) -> Option<ChannelId> {
        self.selected
    }

    /// Display label of the selected channel, e.g. `"1. Orbit.wav"`.
    pub fn selected_label(&self) -> Option<String> {
        let channel = self.selected?;
        let index = self.rows.iter().position(|row| row.channel == channel)?;
        Some(format!("{}. {}", index + 1, self.rows[index].source))
    }

    /// Whether the Pattern history has an edit to undo.
    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    /// Whether the Pattern history has an undone edit to redo.
    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    /// Transient Piano Roll editor state (read-only for drawing).
    pub fn piano(&self) -> &PianoRollState {
        &self.piano
    }

    pub(crate) fn piano_mut(&mut self) -> &mut PianoRollState {
        &mut self.piano
    }

    /// Number of enabled steps across every rack row.
    pub fn enabled_steps(&self) -> usize {
        self.rows
            .iter()
            .map(|row| row.steps.iter().filter(|&&on| on).count())
            .sum()
    }

    /// `(assigned, total)` mixer inserts for the footer summary.
    pub fn insert_usage(&self) -> (usize, usize) {
        let used = self
            .project
            .mixer
            .inserts
            .keys()
            .filter(|&&id| self.project.insert_in_use(id))
            .count();
        (used, self.project.mixer.inserts.len())
    }

    /// Insert currently assigned to `channel`, read from the project, or
    /// `None` while the channel is unassigned (or unknown).
    pub fn insert_label(&self, channel: ChannelId) -> Option<String> {
        let id = self.project.channels.get(&channel)?.insert?;
        Some(
            self.project
                .mixer
                .inserts
                .get(&id)
                .map_or_else(|| format!("Insert {}", id.0), |insert| insert.name.clone()),
        )
    }

    /// Clear only the local running flag without sending a command. Never
    /// alters steps, tempo, rows or insert assignments.
    pub fn stop_without_command(&mut self) {
        self.active = false;
    }

    pub fn starter(
        &mut self,
        clips: Vec<Clip>,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        // Stage everything locally and publish just one complete rack.
        let mut candidate = ChannelRack::default();
        candidate.project.bpm = self.bpm();
        let mut offline: Option<audio_engine::AudioEngine> = None;
        let beats: [&[usize]; 4] = [&[], &[0, 4, 8, 11, 12], &[4, 12], &[2, 6, 9, 10, 14, 15]];
        if clips.len() != beats.len() {
            return Err("Неполный набор стартовых семплов".into());
        }
        for (i, clip) in clips.into_iter().enumerate() {
            let steps = std::array::from_fn(|s| beats[i].contains(&s));
            let id = candidate.add_row(
                format!("{}.wav", crate::factory::SOUNDS[i].0),
                clip,
                steps,
                None,
            )?;
            candidate.assign_insert(id)?;
        }
        candidate.apply_abc("L:1/16\nK:C\nC2 z E G2 E2 D2 z C E2 D2 |", &mut offline)?;
        candidate.history.clear();
        candidate.seed_song()?;
        candidate.piano.clear_note_state();
        transport.set_rack(
            candidate
                .prospective_rack(None)
                .with_mix(Mix::compile(&candidate.project).map_err(|e| e.to_string())?),
        )?;
        *self = candidate;
        Ok(())
    }

    /// Add the first/only channel with the R2 default steps (1, 5, 9, 13).
    pub fn add_default_channel(
        &mut self,
        source: String,
        clip: Clip,
        transport: &mut dyn RackTransport,
    ) -> Result<ChannelId, String> {
        self.add_row(source, clip, DEFAULT_STEPS, Some(transport))
    }

    /// Add another WAV sampler channel with all 16 steps off.
    pub fn add_channel(
        &mut self,
        source: String,
        clip: Clip,
        transport: &mut dyn RackTransport,
    ) -> Result<ChannelId, String> {
        self.add_row(source, clip, [false; STEP_COUNT], Some(transport))
    }

    fn add_row(
        &mut self,
        source: String,
        clip: Clip,
        steps: [bool; STEP_COUNT],
        transport: Option<&mut dyn RackTransport>,
    ) -> Result<ChannelId, String> {
        if self.rows.len() >= MAX_RACK_CHANNELS {
            return Err(format!(
                "В стойке уже максимум {MAX_RACK_CHANNELS} каналов — удалите канал, чтобы добавить новый"
            ));
        }
        if self.active {
            return Err("Остановите цикл, чтобы изменить состав стойки".into());
        }
        let serial = self.next_serial;
        let name = format!("Канал {serial}");
        let channel = self
            .project
            .add_sampler_channel(name.clone(), AssetId(serial));
        // Build the prospective snapshot from the current rows plus the new
        // clip. Cloning a Clip only shares its PCM buffer.
        let mut rack = self.prospective_rack(None);
        let _ = rack.insert(channel, clip.clone());
        match transport.map_or(Ok(()), |out| {
            out.set_rack(rack.with_mix(Mix::compile(&self.project).map_err(|e| e.to_string())?))
        }) {
            Ok(()) => {
                self.mix_history = Default::default();
                self.rows.push(RackRow {
                    channel,
                    asset: AssetId(serial),
                    name,
                    source,
                    clip,
                    steps: [false; STEP_COUNT],
                });
                self.next_serial += 1;
                // Default steps (1/5/9/13 for the first/default channel) are
                // real `PatternEdit::ToggleStep` edits on the new channel in the
                // active Pattern. A structural change starts with an empty
                // history: the bootstrap and any earlier edits never become
                // "undo a membership change", so the default four notes are not
                // undoable.
                let pattern_id = self.pattern_id;
                for (index, on) in steps.iter().enumerate() {
                    if *on {
                        let _ = self.history.apply(
                            &mut self.project,
                            pattern_id,
                            PatternEdit::ToggleStep {
                                channel,
                                step: index,
                            },
                        );
                    }
                }
                self.history.clear();
                self.arrangement.other_histories.clear();
                self.resync_steps();
                self.piano.clear_note_state();
                if self.selected.is_none() {
                    self.selected = Some(channel);
                    self.piano.scroll_to_note = true;
                }
                Ok(channel)
            }
            Err(err) => {
                // Leave the project, rows, history, selection and Piano Roll
                // state exactly as they were; the engine keeps the previously
                // accepted rack. The new channel had no notes yet, and adding
                // it never touched the Pattern or the history.
                let _ = self.project.remove_channel(channel);
                Err(err)
            }
        }
    }

    /// Remove a rack row: send the rack without it first, and only on `Ok`
    /// drop the project channel (freeing its insert for routing) and the row.
    /// `Project::remove_channel` also strips the removed channel's notes from
    /// every Pattern, so no dangling notes remain; the Pattern object, its
    /// length/name and other channels' notes are kept. Because this is a
    /// structural change, the undo/redo history and note selection/drag are
    /// cleared. Removing the selected channel selects the first remaining row
    /// (or none); with no channel left the Piano Roll state is reset/closed.
    /// A refused `set_rack` leaves rows, project, selection, history and Piano
    /// Roll state untouched. The last channel may be removed; starting the loop
    /// then reports that a channel is required until one is added again.
    pub fn remove_channel(
        &mut self,
        channel: ChannelId,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        if self.active {
            return Err("Остановите цикл, чтобы изменить состав стойки".into());
        }
        let Some(index) = self.rows.iter().position(|row| row.channel == channel) else {
            return Err("Канал не найден в стойке".into());
        };
        transport.set_rack(self.prospective_rack(Some(channel)))?;
        self.rows.remove(index);
        self.mix_history = Default::default();
        let _ = self.project.remove_channel(channel);
        self.history.clear();
        self.arrangement.other_histories.clear();
        self.piano.clear_note_state();
        if self.selected == Some(channel) {
            self.selected = self.rows.first().map(|row| row.channel);
            self.piano.scroll_to_note = true;
            if self.selected.is_none() {
                // No channel left: the Piano Roll closes and its import buffer
                // is cleared too.
                self.piano.reset();
            }
        }
        self.resync_steps();
        Ok(())
    }

    /// Assign a free mixer insert to `channel` by calling
    /// `Project::route_to_free_insert` every time.
    ///
    /// Pressing the button on an already assigned channel returns that same
    /// insert and consumes no other; `NoFreeInsert`/`UnknownChannel` are
    /// reported without touching the project or the displayed assignment.
    pub fn assign_insert(&mut self, channel: ChannelId) -> Result<InsertId, String> {
        let total = self.project.mixer.inserts.len();
        match self.project.route_to_free_insert(channel) {
            Ok(insert) => Ok(insert),
            Err(RouteError::NoFreeInsert) => Err(format!(
                "Нет свободного Insert: свободных входов не осталось (всего {total})"
            )),
            Err(RouteError::UnknownChannel) => Err("Канал не найден в проекте".into()),
        }
    }

    /// Flip one 1/16 step of `channel` as one `PatternEdit::ToggleStep` history
    /// command and resynchronise the row step cache from the Pattern.
    ///
    /// While stopped this only edits the model and records one undo step
    /// (nothing is sent). While active the updated Pattern is recompiled and
    /// sent as a replacement; a refused command restores the exact previous
    /// pattern, history, step cache and selection, and the accepted plan keeps
    /// running. The ToggleStep model rule applies: if the channel has any notes
    /// starting inside the step, all of them are removed; otherwise a default
    /// note (`start = step * 240`, `length = 240`, `key = 60`, `velocity = 100`)
    /// is appended. Notes starting outside the step (even overlapping it) and
    /// other channels' notes stay.
    pub fn toggle_step(
        &mut self,
        channel: ChannelId,
        index: usize,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        if index >= STEP_COUNT {
            return Err(format!("Шаг вне диапазона 1–{STEP_COUNT}"));
        }
        if !self.rows.iter().any(|row| row.channel == channel) {
            return Err("Канал не найден в стойке".into());
        }
        let pattern_id = self.pattern_id;
        let edit = PatternEdit::ToggleStep {
            channel,
            step: index,
        };
        self.piano.drag = None;
        let changed = self.run_pattern_change(transport, move |history, project| {
            history.apply(project, pattern_id, edit)
        })?;
        if changed {
            self.piano.clear_note_state();
        }
        Ok(())
    }

    /// Set the global tempo. Accepts only finite values in `BPM_MIN..=BPM_MAX`.
    /// While active a replacement plan is compiled; if it is refused, only the
    /// tempo change is rolled back and the accepted plan keeps running. The
    /// same value is a no-op and sends nothing.
    pub fn set_bpm(&mut self, bpm: f64, transport: &mut dyn RackTransport) -> Result<(), String> {
        if !bpm.is_finite() || !(BPM_MIN..=BPM_MAX).contains(&bpm) {
            return Err(format!("BPM должен быть от {BPM_MIN} до {BPM_MAX}"));
        }
        if bpm == self.project.bpm {
            return Ok(());
        }
        let previous = self.project.bpm;
        self.project.bpm = bpm;
        if !self.active {
            return Ok(());
        }
        match self.try_send_current(transport) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.project.bpm = previous;
                Err(err)
            }
        }
    }

    /// Compile the selected Pattern or the full Song and loop from the start.
    ///
    /// Pattern requires a rack channel. A WAV-only Song needs no rack. On any
    /// error the rack stays stopped and no plan is sent.
    pub fn start(&mut self, transport: &mut dyn RackTransport) -> Result<(), String> {
        if self.rows.is_empty() && self.mode() == Mode::Pattern {
            return Err("Добавьте хотя бы один канал в стойку".into());
        }
        let Some(sample_rate) = transport.sample_rate() else {
            return Err("Нет аудиовыхода".into());
        };
        let plan = self.current_plan(sample_rate)?;
        transport.start_loop(plan)?;
        self.active = true;
        Ok(())
    }

    /// Stop the running loop. If the command is refused the rack stays marked
    /// active, matching the engine which keeps playing. Stopping while already
    /// stopped sends nothing.
    pub fn stop(&mut self, transport: &mut dyn RackTransport) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        transport.stop_loop()?;
        self.active = false;
        Ok(())
    }

    /// Snapshot the current rows, optionally leaving one channel out. Used for
    /// adding and removing members with a single rack command.
    fn prospective_rack(&self, skip: Option<ChannelId>) -> Rack {
        let mut rack = Rack::new();
        for row in &self.rows {
            if skip == Some(row.channel) {
                continue;
            }
            let _ = rack.insert(row.channel, row.clip.clone());
        }
        rack
    }

    /// Compile the active project Pattern at the project tempo. Every
    /// production path (start, live edits, undo/redo, ABC import, BPM change)
    /// goes through this, so arbitrary Piano Roll notes and imported ABC are
    /// audible on the next loop replacement.
    fn current_plan(&self, sample_rate: u32) -> Result<Plan, String> {
        if self.mode() == Mode::Song {
            return Plan::compile_song(
                &self.project,
                &self.prospective_rack(None),
                &self.arrangement.assets,
                sample_rate,
            )
            .map_err(|e| format!("Playlist · {e:#}"));
        }
        let pattern = self
            .project
            .patterns
            .get(&self.pattern_id)
            .ok_or_else(|| "Паттерн не найден".to_string())?;
        Plan::compile(pattern, self.project.bpm, sample_rate)
            .map_err(|err| format!("Ошибка плана цикла · {err:#}"))
    }

    fn try_send_current(&self, transport: &mut dyn RackTransport) -> Result<(), String> {
        let Some(sample_rate) = transport.sample_rate() else {
            return Err("Нет аудиовыхода".into());
        };
        transport.start_loop(self.current_plan(sample_rate)?)
    }

    // ------------------------------------------------------------------
    // R4: Piano Roll controller and atomic pattern transactions
    // ------------------------------------------------------------------

    /// Notes of the selected channel as `(index_in_pattern, note)` pairs in
    /// `Pattern::notes` order. Notes of other channels are never returned,
    /// drawn or edited by the Piano Roll.
    pub fn selected_channel_notes(&self) -> Vec<(usize, Note)> {
        let Some(channel) = self.selected else {
            return Vec::new();
        };
        let Some(pattern) = self.pattern() else {
            return Vec::new();
        };
        pattern
            .notes
            .iter()
            .enumerate()
            .filter(|(_, note)| note.channel == channel)
            .map(|(index, note)| (index, note.clone()))
            .collect()
    }

    /// The selected note as `(pattern index, note)` when the selection is
    /// valid, belongs to the selected channel and still exists in the Pattern.
    pub fn selected_note(&self) -> Option<(usize, Note)> {
        self.selected_note_at(self.piano.selected_note?)
    }

    /// Like [`ChannelRack::selected_note`] for an explicit pattern index; does
    /// not require the note to be the selected one.
    fn selected_note_at(&self, index: usize) -> Option<(usize, Note)> {
        let channel = self.selected?;
        let note = self.pattern()?.notes.get(index)?;
        (note.channel == channel).then(|| (index, note.clone()))
    }

    /// Select the Piano Roll channel. Unknown channels are ignored (`false`).
    /// Changing the channel forgets the previous note selection, drag, velocity
    /// draft and import message, and asks the grid to bring the new channel's
    /// first note (or middle C) into view.
    pub fn select_channel(&mut self, channel: ChannelId) -> bool {
        if !self.rows.iter().any(|row| row.channel == channel) {
            return false;
        }
        if self.selected != Some(channel) {
            self.selected = Some(channel);
            self.piano.clear_note_state();
            self.piano.scroll_to_note = true;
        }
        true
    }

    /// Select the note at pattern index `index` when it belongs to the selected
    /// channel. Returns whether it is now selected; an out-of-range index or a
    /// note of another channel clears the selection instead of panicking.
    pub fn select_note(&mut self, index: usize) -> bool {
        let valid = self.selected_note_at(index).is_some();
        self.piano.selected_note = valid.then_some(index);
        self.piano.velocity_draft = None;
        if self
            .piano
            .drag
            .as_ref()
            .is_some_and(|drag| drag.index != index)
        {
            self.piano.drag = None;
        }
        valid
    }

    /// Add a default note (`length = STEP_TICKS`, `velocity = 100`) at the
    /// clicked 1/16 `column` and MIDI `key` on the selected channel as one
    /// `PatternEdit::AddNote` history step. Returns the new note's index in
    /// `Pattern::notes` and selects it. While active the updated Pattern is
    /// sent as a replacement; a refused send restores pattern, history, step
    /// cache and the previous selection.
    pub fn add_note(
        &mut self,
        column: usize,
        key: u8,
        transport: &mut dyn RackTransport,
    ) -> Result<usize, String> {
        let Some(channel) = self.selected else {
            return Err("Сначала выберите канал в Channel Rack".into());
        };
        if !self.rows.iter().any(|row| row.channel == channel) {
            return Err("Канал не найден в стойке".into());
        }
        let Some(note) = piano_roll::default_note(channel, column, key) else {
            return Err(format!(
                "Клетка вне сетки Piano Roll: колонка 1–{}, клавиша 0–127",
                piano_roll::GRID_COLUMNS
            ));
        };
        let pattern_id = self.pattern_id;
        let edit = PatternEdit::AddNote(note);
        self.piano.drag = None;
        let changed = self.run_pattern_change(transport, move |history, project| {
            history.apply(project, pattern_id, edit)
        })?;
        if !changed {
            return Err("Нота не добавлена".into());
        }
        let index = self
            .pattern()
            .map_or(0, |pattern| pattern.notes.len().saturating_sub(1));
        self.piano.selected_note = Some(index);
        self.piano.velocity_draft = None;
        self.piano.import_message = None;
        Ok(index)
    }

    /// Remove the selected note as one `PatternEdit::RemoveNote` history step.
    /// Returns `Ok(false)` when nothing valid is selected (invalid index or a
    /// note of another channel clears the stale selection). While active the
    /// updated Pattern is sent as a replacement; a refused send restores the
    /// pattern, history, step cache and selection (the note stays selected).
    pub fn remove_selected_note(
        &mut self,
        transport: &mut dyn RackTransport,
    ) -> Result<bool, String> {
        let Some((index, _note)) = self.selected_note() else {
            self.piano.selected_note = None;
            self.piano.velocity_draft = None;
            return Ok(false);
        };
        let pattern_id = self.pattern_id;
        let edit = PatternEdit::RemoveNote { index };
        self.piano.drag = None;
        let changed = self.run_pattern_change(transport, move |history, project| {
            history.apply(project, pattern_id, edit)
        })?;
        if changed {
            self.piano.clear_note_state();
        }
        Ok(changed)
    }

    /// Commit `velocity` (`1..=127`) for the selected note as one
    /// `PatternEdit::UpdateNote` history step, preserving start, length, key
    /// and channel. Returns `Ok(false)` when nothing is selected or the value
    /// is unchanged (no history entry, nothing sent). Invalid values are
    /// rejected before any mutation. While active the updated Pattern is sent
    /// as a replacement; a refused send rolls back and clears the draft.
    pub fn set_selected_velocity(
        &mut self,
        velocity: u8,
        transport: &mut dyn RackTransport,
    ) -> Result<bool, String> {
        if !(1..=127).contains(&velocity) {
            self.piano.velocity_draft = None;
            return Err("Velocity должна быть от 1 до 127".into());
        }
        let Some((index, note)) = self.selected_note() else {
            self.piano.selected_note = None;
            self.piano.velocity_draft = None;
            return Ok(false);
        };
        if note.velocity == velocity {
            self.piano.velocity_draft = None;
            return Ok(false);
        }
        let edit = PatternEdit::UpdateNote {
            index,
            start: note.start,
            length: note.length,
            key: note.key,
            velocity,
        };
        let pattern_id = self.pattern_id;
        self.piano.drag = None;
        let result = self.run_pattern_change(transport, move |history, project| {
            history.apply(project, pattern_id, edit)
        });
        self.piano.velocity_draft = None;
        let changed = result?;
        if changed {
            self.piano.import_message = None;
        }
        Ok(changed)
    }

    /// Begin a move gesture on note `index` (which must belong to the selected
    /// channel). Only validates, selects and remembers the press cell; the
    /// Pattern and history stay untouched until [`ChannelRack::finish_drag`].
    pub fn begin_move(&mut self, index: usize, pointer: GridPos) -> bool {
        self.begin_drag(index, pointer, DragMode::Move)
    }

    /// Begin a resize gesture from the note's right-edge grip.
    pub fn begin_resize(&mut self, index: usize, pointer: GridPos) -> bool {
        self.begin_drag(index, pointer, DragMode::Resize)
    }

    fn begin_drag(&mut self, index: usize, pointer: GridPos, mode: DragMode) -> bool {
        let Some((valid_index, note)) = self.selected_note_at(index) else {
            return false;
        };
        if valid_index != index {
            return false;
        }
        self.piano.selected_note = Some(index);
        self.piano.velocity_draft = None;
        self.piano.drag = Some(DragState::new(index, mode, pointer, note));
        true
    }

    /// Preview the active gesture at `pointer`. Never edits the project,
    /// history or step cache and never sends a plan: only the candidate note
    /// (`PianoRollState::drag_preview`) changes. `None` without an active drag.
    pub fn drag_to(&mut self, pointer: GridPos) -> Option<Note> {
        let pattern_length = self.pattern()?.length;
        let drag = self.piano.drag.as_mut()?;
        drag.update(pointer, pattern_length);
        Some(drag.preview.clone())
    }

    /// Abandon the active gesture without committing anything. Returns whether
    /// a gesture was active; the note stays selected and history is unchanged.
    pub fn cancel_drag(&mut self) -> bool {
        self.piano.drag.take().is_some()
    }

    /// Finish the active gesture. A no-op gesture (`preview == original`)
    /// returns `Ok(false)` and touches neither the Pattern, history nor the
    /// transport. A real gesture commits exactly ONE
    /// `PatternEdit::UpdateNote` (start, length, key, velocity) — one undo
    /// step — so a move, a resize and a velocity edit are each a single undo.
    ///
    /// While the loop is active the updated Pattern is compiled and sent as a
    /// replacement `StartLoop`; if the transport refuses it, the previous
    /// Pattern, history, step cache and selection are restored exactly and the
    /// transport error is returned (the drag itself always ends).
    pub fn finish_drag(&mut self, transport: &mut dyn RackTransport) -> Result<bool, String> {
        let Some(drag) = self.piano.drag.take() else {
            return Ok(false);
        };
        if !drag.changed() {
            return Ok(false);
        }
        let Some((index, _note)) = self.selected_note_at(drag.index) else {
            return Err("Нота для перемещения не найдена".into());
        };
        let edit = PatternEdit::UpdateNote {
            index,
            start: drag.preview.start,
            length: drag.preview.length,
            key: drag.preview.key,
            velocity: drag.preview.velocity,
        };
        let pattern_id = self.pattern_id;
        let result = self.run_pattern_change(transport, move |history, project| {
            history.apply(project, pattern_id, edit)
        });
        if matches!(result, Ok(true)) {
            self.piano.selected_note = Some(index);
            self.piano.import_message = None;
        }
        // On Err the checkpoint already restored the previous Pattern, history,
        // step cache, selected channel and note selection; the drag was taken
        // above, so the editor is not left mid-gesture.
        result
    }

    /// Undo the most recent pattern edit as one `PatternHistory::undo` step.
    /// Returns `Ok(false)` when nothing can be undone. The note selection and
    /// drag are cleared on success (indices may have moved); while active the
    /// restored Pattern is compiled and sent as a replacement. If the send is
    /// refused, nothing is undone: pattern, history, step cache and selection
    /// are restored exactly and the transport error is returned.
    pub fn undo(&mut self, transport: &mut dyn RackTransport) -> Result<bool, String> {
        if !self.history.can_undo() {
            return Ok(false);
        }
        self.piano.drag = None;
        let changed =
            self.run_pattern_change(transport, |history, project| history.undo(project))?;
        if changed {
            self.piano.clear_note_state();
        }
        Ok(changed)
    }

    /// Redo the most recently undone edit; mirror of [`ChannelRack::undo`].
    pub fn redo(&mut self, transport: &mut dyn RackTransport) -> Result<bool, String> {
        if !self.history.can_redo() {
            return Ok(false);
        }
        self.piano.drag = None;
        let changed =
            self.run_pattern_change(transport, |history, project| history.redo(project))?;
        if changed {
            self.piano.clear_note_state();
        }
        Ok(changed)
    }

    /// Parse supported ABC with `midi_utils::abc_to_pattern(&text, selected)`
    /// and merge it into the SAME Pattern through one
    /// `PatternEdit::ImportChannel` history step.
    ///
    /// * Parse errors (`K:G`, trioles, malformed or empty scores), a score
    ///   longer than the current Pattern (`imported.length > pattern.length`),
    ///   a missing selected channel or any model validation error leave the
    ///   Pattern, chords, history, step cache, plan and selection untouched; a
    ///   clear message is returned and stored in `PianoRollState::import_message`.
    /// * A shorter supported score is allowed: only the selected channel's
    ///   notes are replaced; other channels' notes, Pattern name/length and
    ///   existing chords are preserved, new unique chords are appended, row
    ///   step caches are resynchronised and the new notes are selected for
    ///   scrolling. The same `PatternId` object is kept — no new Pattern.
    /// * One undo restores the previous notes/chords; redo replays the import.
    /// * While the loop is active a replacement Plan is compiled from the
    ///   updated Pattern; a refused send rolls the whole import back.
    pub fn apply_abc(
        &mut self,
        text: &str,
        transport: &mut dyn RackTransport,
    ) -> Result<bool, String> {
        let Some(channel) = self
            .selected
            .filter(|channel| self.rows.iter().any(|row| row.channel == *channel))
        else {
            let message = "Импорт ABC: сначала выберите канал в Channel Rack".to_string();
            self.piano.import_message = Some(message.clone());
            return Err(message);
        };
        let Some(pattern_length) = self.pattern().map(|pattern| pattern.length) else {
            let message = "Импорт ABC: паттерн не найден".to_string();
            self.piano.import_message = Some(message.clone());
            return Err(message);
        };
        let imported = match midi_utils::abc_to_pattern(text, channel) {
            Ok(pattern) => pattern,
            Err(err) => {
                let message = format!("ABC не поддерживается: {err}");
                self.piano.import_message = Some(message.clone());
                return Err(message);
            }
        };
        if imported.length > pattern_length {
            let message = format!(
                "ABC не помещается в паттерн: {} тиков > {pattern_length} тиков",
                imported.length
            );
            self.piano.import_message = Some(message.clone());
            return Err(message);
        }
        let notes_count = imported.notes.len();
        let chords_count = imported.chords.len();
        let pattern_id = self.pattern_id;
        let edit = PatternEdit::ImportChannel {
            channel,
            notes: imported.notes,
            chords: imported.chords,
        };
        self.piano.drag = None;
        let result = self.run_pattern_change(transport, move |history, project| {
            history.apply(project, pattern_id, edit)
        });
        match result {
            Ok(true) => {
                self.piano.clear_note_state();
                self.piano.scroll_to_note = true;
                self.piano.import_message = Some(format!(
                    "Импортировано в тот же паттерн: нот {notes_count}, аккордов {chords_count}"
                ));
                Ok(true)
            }
            Ok(false) => {
                self.piano.import_message =
                    Some("ABC не изменил паттерн: ноты и аккорды уже совпадают".into());
                Ok(false)
            }
            Err(err) => {
                // The checkpoint restored Pattern, history, steps and selection;
                // the already-validated import simply was not accepted.
                self.piano.import_message = Some(err.clone());
                Err(err)
            }
        }
    }

    pub fn import_voice(
        &mut self,
        notes: &[native_audio::audio::sync::PitchNote],
        bar: u64,
        transport: &mut dyn RackTransport,
    ) -> Result<bool, String> {
        let channel = self.selected_channel().ok_or("Выберите канал")?;
        let from = bar * BAR_TICKS;
        let notes: Vec<Note> = notes
            .iter()
            .filter_map(|n| {
                let lo = n.start.max(from);
                let hi = (n.start + n.length).min(from + BAR_TICKS);
                (lo < hi).then(|| Note {
                    channel,
                    start: lo - from,
                    length: hi - lo,
                    key: n.key,
                    velocity: n.velocity,
                })
            })
            .collect();
        if notes.is_empty() {
            return Err("В этом такте нет устойчивых нот".into());
        }
        self.import_notes(channel, notes, transport)
    }
    pub fn import_notes(
        &mut self,
        channel: ChannelId,
        notes: Vec<Note>,
        transport: &mut dyn RackTransport,
    ) -> Result<bool, String> {
        let pattern = self.pattern_id;
        self.piano.drag = None;
        let edit = PatternEdit::ImportChannel {
            channel,
            notes,
            chords: vec![],
        };
        let changed = self.run_pattern_change(transport, move |history, project| {
            history.apply(project, pattern, edit)
        })?;
        self.piano.clear_note_state();
        self.piano.scroll_to_note = true;
        Ok(changed)
    }

    /// Snapshot everything a pattern edit can change, so a refused active
    /// replacement (or a model error) can restore the exact prior state. Drag,
    /// velocity draft and the import text/panel are transient editor state and
    /// deliberately not part of the musical rollback.
    fn checkpoint(&self) -> Option<PatternCheckpoint> {
        Some(PatternCheckpoint {
            pattern: self.pattern()?.clone(),
            history: self.history.clone(),
            steps: self.rows.iter().map(|row| row.steps).collect(),
            selected: self.selected,
            selected_note: self.piano.selected_note,
        })
    }

    fn restore(&mut self, checkpoint: PatternCheckpoint) {
        self.project
            .patterns
            .insert(self.pattern_id, checkpoint.pattern);
        self.history = checkpoint.history;
        for (row, steps) in self.rows.iter_mut().zip(checkpoint.steps) {
            row.steps = steps;
        }
        self.selected = checkpoint.selected;
        self.piano.selected_note = checkpoint.selected_note;
    }

    /// Run one atomic model change on the active Pattern. `change` is either a
    /// single `PatternHistory::apply` or `undo`/`redo`. `Ok(false)` means the
    /// edit was a no-op (nothing to send). On `Ok(true)` the row step cache is
    /// derived from the updated Pattern and, when the loop is active, the
    /// Pattern is compiled and sent as a replacement `StartLoop`; a refused
    /// send restores the exact checkpoint (Pattern, history, step cache,
    /// selected channel, selected note) and returns the transport error. Model
    /// errors are formatted and likewise rolled back (the model already
    /// guarantees no mutation on `Err`; restoring is defensive).
    fn run_pattern_change(
        &mut self,
        transport: &mut dyn RackTransport,
        change: impl FnOnce(&mut PatternHistory, &mut Project) -> Result<bool, EditError>,
    ) -> Result<bool, String> {
        let Some(checkpoint) = self.checkpoint() else {
            return Err("Паттерн не найден".into());
        };
        match change(&mut self.history, &mut self.project) {
            Ok(false) => Ok(false),
            Ok(true) => {
                self.resync_steps();
                if self.active
                    && let Err(err) = self.try_send_current(transport)
                {
                    self.restore(checkpoint);
                    return Err(err);
                }
                Ok(true)
            }
            Err(err) => {
                self.restore(checkpoint);
                Err(format!("Правка отклонена: {err}"))
            }
        }
    }

    /// Recompute every row's step cache from the Pattern: step `i` is on iff
    /// the row's channel has a note STARTING in
    /// `[i * STEP_TICKS, (i + 1) * STEP_TICKS)`.
    fn resync_steps(&mut self) {
        let Some(pattern) = self.project.patterns.get(&self.pattern_id) else {
            return;
        };
        let derived: Vec<[bool; STEP_COUNT]> = self
            .rows
            .iter()
            .map(|row| steps_for_channel(pattern, row.channel))
            .collect();
        for (row, steps) in self.rows.iter_mut().zip(derived) {
            row.steps = steps;
        }
    }
}

/// Everything a pattern edit can change, used to roll back a refused live
/// replacement or a model error without disturbing the accepted plan.
struct PatternCheckpoint {
    pattern: Pattern,
    history: PatternHistory,
    steps: Vec<[bool; STEP_COUNT]>,
    selected: Option<ChannelId>,
    selected_note: Option<usize>,
}

/// Derive one row's 16 step switches from the Pattern: step `i` is on iff
/// `channel` has any note whose START lies in
/// `[i * STEP_TICKS, (i + 1) * STEP_TICKS)`.
///
/// This is the same rule as `PatternEdit::ToggleStep`: a longer note starting
/// in step `i` lights only step `i`, and notes of other channels are ignored.
fn steps_for_channel(pattern: &Pattern, channel: ChannelId) -> [bool; STEP_COUNT] {
    let mut steps = [false; STEP_COUNT];
    for note in &pattern.notes {
        if note.channel == channel {
            let column = usize::try_from(note.start / STEP_TICKS).unwrap_or(usize::MAX);
            if column < STEP_COUNT {
                steps[column] = true;
            }
        }
    }
    steps
}

/// Build a one-bar [`Pattern`] from row step caches.
///
/// Compatibility/test helper for R3-style row definitions only: since R4 the
/// production source of truth is the single Pattern in `Project.patterns`
/// (edited through `PatternHistory`), and start/edit/BPM/undo/redo/import all
/// compile that Pattern via [`Plan::compile`] rather than this helper. The
/// helper still converts the row step cache (which is derived from the Pattern
/// notes after every edit) into the same default notes: for each row in row
/// order and each enabled step `i`, a `STEP_TICKS`-long note on that row's
/// `ChannelId` at tick `i * STEP_TICKS`, key 60 and velocity 100. With no
/// enabled steps the result is a positive-length silent bar (`BAR_TICKS`).
///
/// Test-only since R4: production code never rebuilds a Pattern from row
/// caches; it edits and compiles the Pattern held in `Project.patterns`.
#[cfg(test)]
pub fn build_pattern(rows: &[RackRow]) -> Pattern {
    let mut notes = Vec::new();
    for row in rows {
        for (index, on) in row.steps.iter().enumerate() {
            if *on {
                notes.push(Note {
                    channel: row.channel,
                    start: index as project_model::Tick * STEP_TICKS,
                    length: STEP_TICKS,
                    key: STEP_KEY,
                    velocity: STEP_VELOCITY,
                });
            }
        }
    }
    Pattern {
        name: "Channel Rack · 4/4".into(),
        length: BAR_TICKS,
        notes,
        chords: Vec::new(),
    }
}

/// Compile the row-derived compatibility pattern (see [`build_pattern`]) at
/// `bpm` and `sample_rate` on the control thread. Production transport paths do
/// not call this: they compile `Project.patterns[&pattern_id]` directly, so
/// arbitrary Piano Roll notes and imported ABC are included. The audio callback
/// only ever receives the finished immutable [`Plan`]. Test-only since R4.
#[cfg(test)]
pub fn compile_plan(rows: &[RackRow], bpm: f64, sample_rate: u32) -> Result<Plan, String> {
    let pattern = build_pattern(rows);
    Plan::compile(&pattern, bpm, sample_rate).map_err(|err| format!("Ошибка плана цикла · {err:#}"))
}

/// Whether a freshly generated WAV may be auto-loaded into the sampler without
/// interrupting the musician.
///
/// `rack_active` covers the window between an accepted "Запустить цикл" and
/// the first engine callback publishing `loop_position`: a locally active rack
/// loop must suppress the automatic load even while `loop_position` is still
/// `None` (R2 lead fix). Loading, a manual voice (`position > 0`), an engine
/// loop position and missing/failed output also suppress it.
pub fn may_autoload_generated(
    loading: bool,
    rack_active: bool,
    output_ok: bool,
    position: usize,
    loop_position: Option<u64>,
) -> bool {
    !loading && !rack_active && output_ok && position == 0 && loop_position.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sequencer::step_at;
    use midi_utils::Message;
    use project_model::{Instrument, Tick};
    use std::io::Cursor;

    const QUEUE_FULL: &str = "Очередь аудиокоманд заполнена";
    const DEFAULT_FRAMES_120: [u64; 8] = [0, 6_000, 24_000, 30_000, 48_000, 54_000, 72_000, 78_000];

    /// Test double: records accepted racks/plans/stops and can refuse commands
    /// with the same error the real bounded command queue reports when full.
    struct FakeTransport {
        rate: Option<u32>,
        fail_set_rack: bool,
        fail_start: bool,
        fail_stop: bool,
        racks: Vec<Rack>,
        starts: Vec<Plan>,
        stops: usize,
    }

    impl FakeTransport {
        fn new(rate: u32) -> Self {
            Self {
                rate: Some(rate),
                fail_set_rack: false,
                fail_start: false,
                fail_stop: false,
                racks: Vec::new(),
                starts: Vec::new(),
                stops: 0,
            }
        }

        fn last_rack(&self) -> &Rack {
            self.racks.last().expect("an accepted rack")
        }
    }

    impl RackTransport for FakeTransport {
        fn set_mix(&mut self, _: Mix) -> Result<(), String> {
            if self.fail_set_rack {
                Err(QUEUE_FULL.to_string())
            } else {
                Ok(())
            }
        }
        fn sample_rate(&self) -> Option<u32> {
            self.rate
        }

        fn set_rack(&mut self, rack: Rack) -> Result<(), String> {
            if self.fail_set_rack {
                return Err(QUEUE_FULL.to_string());
            }
            self.racks.push(rack);
            Ok(())
        }

        fn start_loop(&mut self, plan: Plan) -> Result<(), String> {
            if self.fail_start {
                return Err(QUEUE_FULL.to_string());
            }
            self.starts.push(plan);
            Ok(())
        }

        fn stop_loop(&mut self) -> Result<(), String> {
            if self.fail_stop {
                return Err(QUEUE_FULL.to_string());
            }
            self.stops += 1;
            Ok(())
        }
    }

    #[test]
    fn song_rejected_edits_and_undo_preserve_snapshot_and_histories() {
        use project_model::{ClipSource, Placement, Slot};
        let (mut rack, mut tx, channel) = single_channel_rack();
        let original = rack.pattern_id();
        rack.toggle_step(channel, 0, &mut tx).unwrap();
        rack.history.clear();
        let baseline = rack.pattern().unwrap().clone();
        let s = Slot { lane: 0, index: 0 };
        rack.place(
            None,
            0,
            Placement {
                start: 0,
                length: BAR_TICKS,
                source: ClipSource::Pattern {
                    id: original,
                    offset: 0,
                },
            },
            &mut tx,
        )
        .unwrap();
        rack.set_mode(Mode::Song, &mut tx).unwrap();
        rack.start(&mut tx).unwrap();
        let song = rack.playlist().clone();
        tx.fail_start = true;
        assert!(rack.mute_lane(0, &mut tx).is_err());
        assert!(rack.make_unique(s, &mut tx).is_err());
        assert!(rack.set_mode(Mode::Pattern, &mut tx).is_err());
        assert_eq!(rack.mode(), Mode::Song);
        assert_eq!(&song, rack.playlist());
        assert_eq!(rack.patterns().len(), 1);
        assert!(!rack.history_available(true));
        tx.fail_start = false;
        rack.make_unique(s, &mut tx).unwrap();
        let unique = rack.pattern_id();
        assert_ne!(original, unique);
        let before = rack.pattern().unwrap().clone();
        rack.toggle_step(channel, 1, &mut tx).unwrap();
        assert_ne!(rack.pattern().unwrap(), &before);
        rack.switch_pattern(original, &mut tx).unwrap();
        assert!(!rack.can_undo());
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(baseline.notes, before.notes);
        rack.switch_pattern(unique, &mut tx).unwrap();
        assert!(rack.undo(&mut tx).unwrap());
        assert_eq!(rack.pattern().unwrap(), &before);
        let independent = rack.playlist().clone();
        tx.fail_start = true;
        assert!(rack.playlist_history(false, &mut tx).is_err());
        assert_eq!(rack.playlist(), &independent);
        tx.fail_start = false;
        rack.playlist_history(false, &mut tx).unwrap();
        assert_eq!(rack.playlist(), &song);
        rack.playlist_history(true, &mut tx).unwrap();
        assert_eq!(rack.playlist(), &independent);
        tx.fail_stop = true;
        assert!(rack.delete_clip(s, &mut tx).is_err());
        assert_eq!(rack.playlist(), &independent);
        assert!(rack.is_active());
        tx.fail_stop = false;
        rack.delete_clip(s, &mut tx).unwrap();
        assert!(!rack.is_active());
    }

    #[test]
    fn wav_survives_sampler_changes_and_song_works_without_rack() {
        use project_model::{ClipSource, MASTER, Placement};
        let mut rack = ChannelRack::default();
        let mut tx = FakeTransport::new(48000);
        let clip = crate::factory::kit(48000).unwrap().remove(0);
        let asset = rack.keep_audio("original".into(), crate::Waveform::new(&clip, 48000), clip);
        let p = Placement {
            start: BAR_TICKS,
            length: BAR_TICKS,
            source: ClipSource::Audio {
                asset,
                offset_frames: 100,
                gain_db: 0,
                insert: MASTER,
            },
        };
        rack.place(None, 2, p, &mut tx).unwrap();
        rack.set_mode(Mode::Song, &mut tx).unwrap();
        rack.start(&mut tx).unwrap();
        assert_eq!(tx.starts[0].frames(), 192000);
        rack.stop(&mut tx).unwrap();
        rack.playlist_history(false, &mut tx).unwrap();
        assert!(rack.asset(asset).is_some());
        rack.playlist_history(true, &mut tx).unwrap();
        rack.start(&mut tx).unwrap();
    }

    #[test]
    fn starter_installs_one_snapshot_and_plays_all_four_parts() {
        let mut transport = FakeTransport::new(48000);
        let mut rack = ChannelRack::default();
        let kit = crate::factory::kit(48000).unwrap();
        transport.fail_set_rack = true;
        assert!(rack.starter(kit.clone(), &mut transport).is_err());
        assert!(rack.is_empty());
        transport.fail_set_rack = false;
        rack.set_bpm(174.2, &mut transport).unwrap();
        rack.starter(kit, &mut transport).unwrap();
        assert_eq!(rack.bpm(), 174.2);
        assert_eq!(transport.racks.len(), 1);
        assert_eq!(transport.last_rack().len(), 4);
        assert_eq!(rack.insert_usage(), (4, 4));
        for (i, row) in rack.rows().iter().enumerate() {
            assert_eq!(rack.bus(row.channel()), i as u8 + 1);
        }
        assert_eq!(rack.enabled_steps(), 21);
        assert!(!rack.can_undo());
        rack.start(&mut transport).unwrap();
        let events = note_ons(&transport.starts[0]);
        assert_eq!(events.len(), 21);
        assert!(events.iter().any(|entry| entry.2 == 67));
        for row in rack.rows() {
            assert!(events.iter().any(|entry| entry.1 == row.channel()));
        }
    }

    #[test]
    fn mixer_rejection_and_history_preserve_the_running_pattern() {
        use studio_control::MixEdit;
        let (mut rack, mut tx, ch) = single_channel_rack();
        rack.start(&mut tx).unwrap();
        let initial = rack.mixer().clone();
        let mut edit = MixEdit {
            insert: 2,
            channel: Some(ch.0),
            pan: Some(-0.2),
            solo: Some(true),
            ..Default::default()
        };
        tx.fail_set_rack = true;
        assert_eq!(
            rack.edit_mix(&edit, false, &mut tx).unwrap_err(),
            QUEUE_FULL
        );
        assert!(rack.connect_free(ch, &mut tx).is_err());
        assert_eq!(rack.bus(ch), 0);
        assert_eq!(&initial, rack.mixer());
        assert!(!rack.mix_available(false));
        tx.fail_set_rack = false;
        for db in [-5., -12., -4.] {
            edit.gain_db = Some(db);
            rack.edit_mix(&edit, true, &mut tx).unwrap();
        }
        rack.end_mix_gesture();
        let mixed = rack.mixer().clone();
        assert_eq!(rack.bus(ch), 2);
        assert!(mixed.inserts[&InsertId(2)].solo);
        assert_eq!(mixed.inserts[&InsertId(2)].gain_db, -4.);
        tx.fail_set_rack = true;
        assert_eq!(rack.recall_mix(false, &mut tx).unwrap_err(), QUEUE_FULL);
        assert_eq!(rack.mixer(), &mixed);
        assert!(!rack.mix_available(true));
        tx.fail_set_rack = false;
        rack.recall_mix(false, &mut tx).unwrap();
        assert!(!rack.mix_available(false));
        assert_eq!(rack.bus(ch), 0);
        assert_eq!(rack.mixer(), &initial);
        rack.recall_mix(true, &mut tx).unwrap();
        assert_eq!(rack.bus(ch), 2);
        assert_eq!(rack.mixer(), &mixed);
        rack.clear_solo(&mut tx).unwrap();
        assert!(rack.mixer().inserts.values().all(|b| !b.solo));
        assert!(rack.is_active());
        assert_eq!(tx.starts.len(), 1);
        assert!(!rack.can_undo());
    }

    #[test]
    fn shared_bus_history_and_reused_channel_ids_are_safe() {
        use studio_control::MixEdit;
        let (mut rack, mut tx, ch) = single_channel_rack();
        let two = rack
            .add_channel("two".into(), tone_clip(1000), &mut tx)
            .unwrap();
        for channel in [ch, two] {
            rack.edit_mix(
                &MixEdit {
                    insert: 3,
                    channel: Some(channel.0),
                    ..Default::default()
                },
                false,
                &mut tx,
            )
            .unwrap();
        }
        assert_eq!(rack.insert_usage(), (1, 4));
        rack.remove_channel(two, &mut tx).unwrap();
        assert!(!rack.mix_available(false));
        let new = rack
            .add_channel("new".into(), tone_clip(1000), &mut tx)
            .unwrap();
        assert_eq!(rack.bus(new), 0);
        assert_eq!(rack.bus(ch), 3);
        assert!(!rack.mix_available(true));
        let before = rack.mixer().clone();
        for value in [
            serde_json::json!({"insert":3,"pan":1.1,"gain_db":2}),
            serde_json::json!({"insert":3,"gain_db":7,"channel":new.0}),
            serde_json::json!({"insert":3,"channel":999,"solo":true}),
            serde_json::json!({"insert":5,"mute":true}),
            serde_json::json!({"insert":0,"pan":0}),
            serde_json::json!({"insert":0,"solo":true}),
        ] {
            let edit = serde_json::from_value(value).unwrap();
            assert!(rack.edit_mix(&edit, false, &mut tx).is_err());
            assert_eq!(rack.mixer(), &before);
            assert_eq!(rack.bus(new), 0);
            assert!(!rack.mix_available(false));
        }
    }

    fn plan_frames(plan: &Plan) -> Vec<u64> {
        plan.events().iter().map(|event| event.frame).collect()
    }

    /// Channels of the `NoteOn` events at `frame` (filtering only; expected
    /// frames are independent literals in each test).
    fn note_on_channels_at(plan: &Plan, frame: u64) -> Vec<ChannelId> {
        plan.events()
            .iter()
            .filter(|event| {
                event.frame == frame && matches!(event.event.message, Message::NoteOn { .. })
            })
            .map(|event| event.event.channel)
            .collect()
    }

    /// `(frame, channel, key, velocity)` of every `NoteOn` in `plan`, in plan
    /// order. Used to verify audible effects of Piano Roll edits on the
    /// compiled schedule.
    fn note_ons(plan: &Plan) -> Vec<(u64, ChannelId, u8, u8)> {
        plan.events()
            .iter()
            .filter_map(|event| match event.event.message {
                Message::NoteOn { key, velocity } => {
                    Some((event.frame, event.event.channel, key, velocity))
                }
                Message::NoteOff(_) => None,
            })
            .collect()
    }

    /// `(frame, channel, key, velocity)` of `NoteOn`s on one channel.
    fn channel_ons(plan: &Plan, channel: ChannelId) -> Vec<(u64, u8, u8)> {
        note_ons(plan)
            .into_iter()
            .filter(|(_, found, _, _)| *found == channel)
            .map(|(frame, _, key, velocity)| (frame, key, velocity))
            .collect()
    }

    /// `(frame, channel, key)` of every `NoteOff` in `plan`, in plan order.
    fn note_offs(plan: &Plan) -> Vec<(u64, ChannelId, u8)> {
        plan.events()
            .iter()
            .filter_map(|event| match event.event.message {
                Message::NoteOff(key) => Some((event.frame, event.event.channel, key)),
                Message::NoteOn { .. } => None,
            })
            .collect()
    }

    /// Test note constructor.
    fn note(channel: ChannelId, start: Tick, length: Tick, key: u8, velocity: u8) -> Note {
        Note {
            channel,
            start,
            length,
            key,
            velocity,
        }
    }

    /// Step cache with exactly the given zero-based indices on.
    fn steps_with(indices: &[usize]) -> [bool; STEP_COUNT] {
        let mut steps = [false; STEP_COUNT];
        for &index in indices {
            steps[index] = true;
        }
        steps
    }

    /// `(channel, start, length, key, velocity)` for every Pattern note, so
    /// equality failures print readable rows.
    fn pattern_rows(pattern: &Pattern) -> Vec<(ChannelId, Tick, Tick, u8, u8)> {
        pattern
            .notes
            .iter()
            .map(|note| {
                (
                    note.channel,
                    note.start,
                    note.length,
                    note.key,
                    note.velocity,
                )
            })
            .collect()
    }

    /// Comparable snapshot of everything one pattern transaction may touch:
    /// full project view, the active Pattern, the complete undo/redo history,
    /// every row step cache, the selected channel and the selected note index.
    /// Transient editor state (drag preview, velocity draft, ABC text) is not
    /// musical rollback state and is checked separately where relevant.
    #[derive(Debug, PartialEq)]
    struct EditState {
        project: ProjectView,
        pattern: Pattern,
        history: PatternHistory,
        steps: Vec<(u64, [bool; STEP_COUNT])>,
        selected: Option<ChannelId>,
        selected_note: Option<usize>,
    }

    fn edit_state(rack: &ChannelRack) -> EditState {
        EditState {
            project: project_view(&rack.project),
            pattern: rack.pattern().expect("active pattern exists").clone(),
            history: rack.history.clone(),
            steps: rack
                .rows
                .iter()
                .map(|row| (row.channel.0, row.steps))
                .collect(),
            selected: rack.selected,
            selected_note: rack.piano.selected_note,
        }
    }

    /// `(frame, key)` of `NoteOff`s on one channel.
    fn channel_offs(plan: &Plan, channel: ChannelId) -> Vec<(u64, u8)> {
        note_offs(plan)
            .into_iter()
            .filter(|(_, found, _)| *found == channel)
            .map(|(frame, _, key)| (frame, key))
            .collect()
    }

    /// `NoteOn`s of the R2/R3 default loop (steps 1/5/9/13, key 60, velocity
    /// 100) at 120 BPM / 48 kHz as `(frame, key, velocity)` rows; callers pair
    /// them with the expected channel via `channel_ons`.
    fn default_ons() -> Vec<(u64, u8, u8)> {
        vec![
            (0, 60, 100),
            (24_000, 60, 100),
            (48_000, 60, 100),
            (72_000, 60, 100),
        ]
    }

    /// Supported ABC example from `docs/architecture.md`: C major, 4/4, L:1/8,
    /// three-note "C" chord, pause, c/2, c3/2, G2 -> 3840 ticks, six notes
    /// (velocity 96) and one chord annotation `(0, "C")`.
    const ARCH_ABC: &str = "X:1\nM:4/4\nL:1/8\nK:C\n\"C\"[CEG]2 z2 c/2 c3/2 G2 |";

    /// One channel named `Lead.wav`, selected, all steps off, clean history.
    fn single_channel_rack() -> (ChannelRack, FakeTransport, ChannelId) {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let channel = rack
            .add_channel("Lead.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        assert_eq!(rack.selected_channel(), Some(channel));
        (rack, transport, channel)
    }

    /// Minimal mono 16-bit PCM WAV bytes, used only to obtain real `Clip`
    /// handles through the public decoder (the UI crate cannot construct Clip
    /// fields directly).
    fn wav_bytes(count: usize, sample: i16, rate: u32) -> Vec<u8> {
        let channels: u16 = 1;
        let bytes = (count * 2) as u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0");
        wav.extend(channels.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * u32::from(channels) * 2).to_le_bytes());
        wav.extend((channels * 2).to_le_bytes());
        wav.extend(b"\x10\0data");
        wav.extend(bytes.to_le_bytes());
        wav.extend((0..count).flat_map(|_| sample.to_le_bytes()));
        wav
    }

    fn tone_clip(sample: i16) -> Clip {
        audio_engine::decode_wav(Box::new(Cursor::new(wav_bytes(8, sample, 48_000))), 48_000)
            .expect("test WAV decodes at 48 kHz")
    }

    /// Comparable copy of every public project field relevant to the rack
    /// flows, so a failed operation can be shown to change nothing.
    #[derive(Debug, PartialEq)]
    struct ProjectView {
        bpm_bits: u64,
        channels: Vec<(u64, String, Option<u64>, String)>,
        inserts: Vec<(u64, String, u32, u32, bool, bool)>,
        patterns: usize,
        lanes: usize,
        master_db_bits: u32,
    }

    fn project_view(project: &Project) -> ProjectView {
        ProjectView {
            bpm_bits: project.bpm.to_bits(),
            channels: project
                .channels
                .iter()
                .map(|(id, channel)| {
                    let instrument = match &channel.instrument {
                        Instrument::Sampler(asset) => format!("sampler:{}", asset.0),
                        Instrument::Synth(name) => format!("synth:{name}"),
                    };
                    (
                        id.0,
                        channel.name.clone(),
                        channel.insert.map(|insert| insert.0),
                        instrument,
                    )
                })
                .collect(),
            inserts: project
                .mixer
                .inserts
                .iter()
                .map(|(id, insert)| {
                    (
                        id.0,
                        insert.name.clone(),
                        insert.gain_db.to_bits(),
                        insert.pan.to_bits(),
                        insert.muted,
                        insert.solo,
                    )
                })
                .collect(),
            patterns: project.patterns.len(),
            lanes: project.playlist.lanes.len(),
            master_db_bits: project.mixer.master_db.to_bits(),
        }
    }

    #[test]
    fn seeded_rack_starts_empty_with_four_inserts_and_the_first_channel_keeps_r2_defaults() {
        let mut rack = ChannelRack::default();
        assert_eq!(SEEDED_INSERTS, 4);
        assert_eq!(MAX_RACK_CHANNELS, 8);
        assert!(rack.is_empty());
        assert_eq!(rack.len(), 0);
        assert!(!rack.is_active());
        assert_eq!(rack.bpm(), 120.0);
        assert_eq!(rack.bpm(), BPM_DEFAULT);
        assert_eq!(rack.project.bpm, 120.0);
        assert!(rack.project.channels.is_empty());
        // R4: the single one-bar Pattern already exists in the project as the
        // source of truth; it starts empty, with no notes, chords or history.
        assert_eq!(rack.project.patterns.len(), 1);
        assert_eq!(rack.pattern_id, PatternId(1));
        assert_eq!(
            rack.project.patterns.keys().copied().collect::<Vec<_>>(),
            vec![PatternId(1)]
        );
        let pattern = rack.pattern().expect("default pattern exists");
        assert_eq!(pattern.name, PATTERN_NAME);
        assert_eq!(pattern.name, "Паттерн 1");
        assert_eq!(pattern.length, BAR_TICKS);
        assert_eq!(pattern.length, 3_840);
        assert!(pattern.notes.is_empty());
        assert!(pattern.chords.is_empty());
        assert_eq!(rack.selected_channel(), None);
        assert!(!rack.can_undo());
        assert!(!rack.can_redo());
        assert!(rack.piano().drag().is_none());
        let inserts: Vec<(u64, &str)> = rack
            .project
            .mixer
            .inserts
            .iter()
            .map(|(id, insert)| (id.0, insert.name.as_str()))
            .collect();
        assert_eq!(
            inserts,
            vec![
                (1, "Insert 1"),
                (2, "Insert 2"),
                (3, "Insert 3"),
                (4, "Insert 4")
            ]
        );
        for insert in rack.project.mixer.inserts.values() {
            assert_eq!(insert.gain_db, 0.0);
            assert_eq!(insert.pan, 0.0);
            assert!(!insert.muted);
            assert!(!insert.solo);
        }
        assert_eq!(rack.insert_usage(), (0, 4));

        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        // The first channel is the project's first ChannelId, so the combined
        // plan is the same event schedule as the R2 single-channel loop.
        assert_eq!(first, ChannelId(1));
        assert_eq!(rack.len(), 1);
        assert_eq!(rack.rows[0].asset, AssetId(1));
        assert_eq!(rack.rows[0].name, "Канал 1");
        assert_eq!(rack.rows[0].source, "Orbit.wav");
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(rack.enabled_steps(), 4);
        // The default steps are real notes in the same Pattern, written via
        // ToggleStep: ticks 0/960/1920/2880 (steps 1/5/9/13), key 60, velocity
        // 100, length 240. The bootstrap is not undo history.
        let pattern = rack.pattern().expect("default pattern exists");
        assert_eq!(
            pattern.notes,
            vec![
                note(first, 0, 240, 60, 100),
                note(first, 960, 240, 60, 100),
                note(first, 1_920, 240, 60, 100),
                note(first, 2_880, 240, 60, 100),
            ]
        );
        assert_eq!(pattern.name, "Паттерн 1");
        assert_eq!(pattern.length, 3_840);
        assert_eq!(
            rack.project.patterns.len(),
            1,
            "no extra Pattern was created"
        );
        assert_eq!(
            rack.selected_channel(),
            Some(first),
            "the first channel is selected"
        );
        assert!(
            !rack.can_undo(),
            "default steps are bootstrap, not undo history"
        );
        assert!(!rack.can_redo());
        assert!(
            rack.insert_label(first).is_none(),
            "new channels are unassigned"
        );
        let channel = rack.project.channels.get(&first).unwrap();
        assert_eq!(channel.name, "Канал 1");
        assert!(channel.insert.is_none());
        assert!(matches!(
            &channel.instrument,
            Instrument::Sampler(AssetId(1))
        ));
        assert_eq!(rack.insert_usage(), (0, 4));
        assert_eq!(
            transport.racks.len(),
            1,
            "the first channel installs one rack snapshot"
        );
        assert_eq!(transport.last_rack().len(), 1);
        assert!(
            transport.starts.is_empty(),
            "adding a row never starts the loop"
        );

        rack.start(&mut transport).unwrap();
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 1);
        let plan = &transport.starts[0];
        assert_eq!(plan.frames(), 96_000, "one 4/4 bar = 4 * 24 000 frames");
        assert_eq!(plan_frames(plan), DEFAULT_FRAMES_120);
        assert_eq!(
            plan.events().len(),
            8,
            "four notes = four NoteOn + four NoteOff"
        );
        for frame in [0, 24_000, 48_000, 72_000] {
            assert_eq!(
                note_on_channels_at(plan, frame),
                vec![ChannelId(1)],
                "default step trigger at {frame}"
            );
        }
        for frame in [6_000, 30_000, 54_000, 78_000] {
            assert!(
                note_on_channels_at(plan, frame).is_empty(),
                "only NoteOff at {frame}"
            );
        }
        // Production start compiled the project Pattern itself (not a row cache).
        assert_eq!(
            plan.events(),
            Plan::compile(rack.pattern().unwrap(), 120.0, 48_000)
                .unwrap()
                .events(),
            "start compiles Project.patterns[&pattern_id]"
        );
        assert_eq!(
            note_ons(plan),
            vec![
                (0, first, 60, 100),
                (24_000, first, 60, 100),
                (48_000, first, 60, 100),
                (72_000, first, 60, 100),
            ]
        );
    }

    #[test]
    fn combined_pattern_uses_row_channel_ids_and_sixteenth_notes() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_channel("One.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Two.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert_ne!(first, second);

        // No enabled steps: the project Pattern is a positive-length silent bar
        // and the R3 row helper still derives the same silent bar.
        let silent = build_pattern(rack.rows());
        assert_eq!(silent.name, "Channel Rack · 4/4");
        assert_eq!(silent.length, BAR_TICKS);
        assert_eq!(silent.length, 3_840);
        assert!(silent.notes.is_empty());
        assert!(silent.chords.is_empty());
        let pattern = rack.pattern().expect("project pattern");
        assert_eq!(pattern.name, PATTERN_NAME);
        assert_eq!(pattern.length, BAR_TICKS);
        assert!(pattern.notes.is_empty());
        assert!(pattern.chords.is_empty());
        let silent_plan = Plan::compile(pattern, 120.0, 48_000).unwrap();
        assert_eq!(silent_plan.frames(), 96_000);
        assert!(silent_plan.events().is_empty());
        assert_eq!(
            compile_plan(rack.rows(), 120.0, 48_000).unwrap().frames(),
            96_000
        );

        // Steps are toggled through PatternEdit::ToggleStep on the shared
        // Pattern; notes are appended in toggle order and the row caches are
        // re-derived from the Pattern notes.
        rack.toggle_step(first, 0, &mut transport).unwrap();
        rack.toggle_step(first, 15, &mut transport).unwrap();
        rack.toggle_step(second, 3, &mut transport).unwrap();
        let pattern = rack.pattern().expect("project pattern");
        assert_eq!(
            pattern_rows(pattern),
            vec![
                (first, 0, 240, 60, 100),
                (first, 3_600, 240, 60, 100),
                (second, 720, 240, 60, 100),
            ],
            "each enabled step is a 1/16 note at i * 240 ticks on its row's channel"
        );
        assert_eq!(
            steps_with(&[0, 15]),
            rack.rows[0].steps,
            "first row cache derived from its Pattern notes"
        );
        assert_eq!(rack.rows[1].steps, steps_with(&[3]));
        assert_eq!(rack.enabled_steps(), 3);
        // The R3 compatibility helper still derives the same notes from rows.
        assert_eq!(build_pattern(rack.rows()).notes, pattern.notes);
        assert!(
            transport.starts.is_empty(),
            "stopped toggles stay local in the Pattern"
        );
    }

    #[test]
    fn two_channels_on_the_same_step_both_fire_at_frames_zero_24000_48000_and_72000() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("Drums.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert_ne!(first, second);

        // The second row starts all off; enabling its steps while stopped must
        // not send a plan or alter the first row.
        assert_eq!(rack.rows[1].steps, [false; STEP_COUNT]);
        for index in [0, 4, 8, 12] {
            rack.toggle_step(second, index, &mut transport).unwrap();
        }
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(rack.rows[1].steps, DEFAULT_STEPS);
        assert_eq!(rack.enabled_steps(), 8);
        assert!(
            transport.starts.is_empty(),
            "edits while stopped stay local"
        );

        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);
        let plan = &transport.starts[0];
        assert_eq!(plan.frames(), 96_000);
        assert_eq!(
            plan_frames(plan),
            vec![
                0, 0, 6_000, 6_000, 24_000, 24_000, 30_000, 30_000, 48_000, 48_000, 54_000, 54_000,
                72_000, 72_000, 78_000, 78_000
            ]
        );
        assert_eq!(plan.events().len(), 16, "eight notes = sixteen events");
        for frame in [0, 24_000, 48_000, 72_000] {
            // No note ends on these frames, so every event there is a NoteOn.
            assert_eq!(
                note_on_channels_at(plan, frame),
                vec![first, second],
                "both channels fire at {frame}"
            );
        }
        for frame in [6_000, 30_000, 54_000, 78_000] {
            assert!(
                note_on_channels_at(plan, frame).is_empty(),
                "no trigger at {frame}"
            );
            let channels: Vec<ChannelId> = plan
                .events()
                .iter()
                .filter(|event| event.frame == frame)
                .map(|event| event.event.channel)
                .collect();
            assert_eq!(
                channels,
                vec![first, second],
                "both rows release at {frame}"
            );
        }
    }

    #[test]
    fn adding_a_second_channel_sends_a_prospective_rack_that_shares_clip_buffers() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first_clip = tone_clip(1_000);
        let first_ptr = first_clip.frames().as_ptr();
        let first = rack
            .add_default_channel("First.wav".into(), first_clip, &mut transport)
            .unwrap();
        let second_clip = tone_clip(2_000);
        let second_ptr = second_clip.frames().as_ptr();
        let second = rack
            .add_channel("Second.wav".into(), second_clip, &mut transport)
            .unwrap();
        assert_eq!(first, ChannelId(1));
        assert_eq!(second, ChannelId(2));
        assert_eq!(transport.racks.len(), 2);
        let accepted = transport.last_rack();
        assert_eq!(accepted.len(), 2);
        assert!(accepted.contains(first) && accepted.contains(second));
        // The row and the engine snapshot share one PCM allocation per channel.
        assert!(std::ptr::eq(
            accepted.get(first).unwrap().frames().as_ptr(),
            first_ptr
        ));
        assert!(std::ptr::eq(
            accepted.get(second).unwrap().frames().as_ptr(),
            second_ptr
        ));
        assert!(std::ptr::eq(
            rack.rows[1].clip.frames().as_ptr(),
            second_ptr
        ));

        assert_eq!(rack.len(), 2);
        assert_eq!(rack.rows[1].asset, AssetId(2));
        assert_eq!(rack.rows[1].name, "Канал 2");
        assert_eq!(rack.rows[1].source, "Second.wav");
        assert_eq!(rack.rows[1].steps, [false; STEP_COUNT]);
        let channel = rack.project.channels.get(&second).unwrap();
        assert_eq!(channel.name, "Канал 2");
        assert!(matches!(
            &channel.instrument,
            Instrument::Sampler(AssetId(2))
        ));
        assert!(channel.insert.is_none());
        assert!(rack.insert_label(second).is_none());
        assert_eq!(rack.project.channels.len(), 2);
        assert_eq!(rack.project.channels[&first].name, "Канал 1");
        assert!(matches!(
            &rack.project.channels[&first].instrument,
            Instrument::Sampler(AssetId(1))
        ));
    }

    #[test]
    fn failed_rack_install_rolls_back_the_project_channel_and_keeps_rows_unchanged() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_channel("First.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let before = project_view(&rack.project);
        transport.fail_set_rack = true;

        let err = rack
            .add_channel("Second.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert_eq!(rack.len(), 1, "a refused add leaves the rows unchanged");
        assert_eq!(rack.rows[0].channel, first);
        assert_eq!(
            project_view(&rack.project),
            before,
            "project channel rolled back"
        );
        assert!(!rack.project.channels.contains_key(&ChannelId(2)));
        assert_eq!(transport.racks.len(), 1, "no new rack reached the engine");
        assert_eq!(
            transport.last_rack().len(),
            1,
            "the old accepted rack is intact"
        );
        assert_eq!(rack.insert_usage(), (0, 4));

        // Retry after the queue drains: the refused attempt consumed no serial,
        // so the new channel still gets ChannelId(2)/AssetId(2).
        transport.fail_set_rack = false;
        let second = rack
            .add_channel("Second.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert_eq!(second, ChannelId(2));
        assert_eq!(rack.rows[1].asset, AssetId(2));
        assert_eq!(rack.rows[1].name, "Канал 2");
        assert_eq!(rack.len(), 2);
        assert_eq!(transport.racks.len(), 2);
        assert_eq!(transport.last_rack().len(), 2);
        assert!(transport.last_rack().contains(first) && transport.last_rack().contains(second));
    }

    #[test]
    fn max_channels_are_rejected_without_touching_project_rows_or_engine_rack() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        for index in 0..MAX_RACK_CHANNELS {
            let source = format!("Clip {}.wav", index + 1);
            let sample = 1_000 + index as i16;
            if index == 0 {
                rack.add_default_channel(source, tone_clip(sample), &mut transport)
                    .unwrap();
            } else {
                rack.add_channel(source, tone_clip(sample), &mut transport)
                    .unwrap();
            }
        }
        assert_eq!(MAX_RACK_CHANNELS, 8);
        assert_eq!(rack.len(), 8);
        assert_eq!(rack.project.channels.len(), 8);
        assert_eq!(transport.racks.len(), 8);
        assert_eq!(transport.last_rack().len(), 8);
        let before = project_view(&rack.project);

        let err = rack
            .add_channel("Ninth.wav".into(), tone_clip(9_000), &mut transport)
            .unwrap_err();
        assert!(err.contains("максимум 8"), "unexpected error: {err}");
        assert_eq!(rack.len(), 8, "the ninth channel is not appended");
        assert_eq!(
            project_view(&rack.project),
            before,
            "no project channel was added"
        );
        assert_eq!(
            transport.racks.len(),
            8,
            "no rack was sent for the refused ninth channel"
        );
        assert_eq!(transport.last_rack().len(), 8);

        // Removing a row frees its ChannelId (project reuses lowest free id);
        // the serial/AssetId keeps increasing so assets stay unique.
        let removed = rack.rows[0].channel;
        rack.remove_channel(removed, &mut transport).unwrap();
        assert_eq!(rack.len(), 7);
        let ninth = rack
            .add_channel("Ninth.wav".into(), tone_clip(9_000), &mut transport)
            .unwrap();
        assert_eq!(ninth, removed);
        assert_eq!(rack.len(), 8);
        let last = rack.rows.last().unwrap();
        assert_eq!(
            last.asset,
            AssetId(9),
            "asset ids are never reused by a new row"
        );
        assert_eq!(last.name, "Канал 9");
    }

    #[test]
    fn removing_a_channel_sends_the_smaller_rack_and_frees_channel_and_insert() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("One.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Two.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert_eq!(rack.assign_insert(first), Ok(InsertId(1)));
        assert_eq!(rack.assign_insert(second), Ok(InsertId(2)));
        assert_eq!(rack.insert_usage(), (2, 4));
        let accepted_before = transport.racks.len();

        rack.remove_channel(first, &mut transport).unwrap();
        assert_eq!(transport.racks.len(), accepted_before + 1);
        let accepted = transport.last_rack();
        assert_eq!(
            accepted.len(),
            1,
            "the rack without the removed row is installed first"
        );
        assert!(!accepted.contains(first));
        assert!(accepted.contains(second));
        assert_eq!(rack.len(), 1);
        assert_eq!(rack.rows[0].channel, second);
        assert!(!rack.project.channels.contains_key(&first));
        assert_eq!(rack.project.channels[&second].insert, Some(InsertId(2)));
        assert!(rack.insert_label(first).is_none());
        assert_eq!(rack.insert_usage(), (1, 4));

        // A new channel reuses the freed lowest ChannelId, gets a fresh unique
        // AssetId, and its insert assignment reuses the freed lowest InsertId.
        let third = rack
            .add_channel("Three.wav".into(), tone_clip(3_000), &mut transport)
            .unwrap();
        assert_eq!(third, ChannelId(1), "ChannelId 1 is free again");
        assert_eq!(rack.rows[1].asset, AssetId(3));
        assert_eq!(rack.rows[1].name, "Канал 3");
        assert_eq!(rack.rows[1].source, "Three.wav");
        assert_eq!(rack.assign_insert(third), Ok(InsertId(1)));
        assert_eq!(rack.project.channels[&third].insert, Some(InsertId(1)));
        assert_eq!(rack.insert_usage(), (2, 4));
        assert_eq!(transport.last_rack().len(), 2);
        assert!(transport.last_rack().contains(second) && transport.last_rack().contains(third));
    }

    #[test]
    fn refused_or_unknown_remove_leaves_rows_project_and_engine_rack_unchanged() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("One.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Two.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert_eq!(rack.assign_insert(first), Ok(InsertId(1)));
        let before = project_view(&rack.project);
        let racks_before = transport.racks.len();

        transport.fail_set_rack = true;
        let err = rack.remove_channel(first, &mut transport).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert_eq!(rack.len(), 2, "a refused remove keeps the row");
        assert_eq!(rack.rows[0].channel, first);
        assert_eq!(rack.rows[1].channel, second);
        assert_eq!(project_view(&rack.project), before);
        assert_eq!(rack.insert_label(first).as_deref(), Some("Insert 1"));
        assert_eq!(rack.insert_usage(), (1, 4));
        assert_eq!(
            transport.racks.len(),
            racks_before,
            "no accepted rack was sent"
        );

        let err = rack
            .remove_channel(ChannelId(999), &mut transport)
            .unwrap_err();
        assert!(err.contains("не найден"), "unexpected error: {err}");
        assert_eq!(rack.len(), 2);
        assert_eq!(project_view(&rack.project), before);
        assert_eq!(transport.racks.len(), racks_before);

        transport.fail_set_rack = false;
        rack.remove_channel(first, &mut transport).unwrap();
        assert_eq!(rack.len(), 1);
        assert_eq!(rack.rows[0].channel, second);
        assert_eq!(transport.racks.len(), racks_before + 1);
        assert_eq!(transport.last_rack().len(), 1);
        assert!(transport.last_rack().contains(second));
    }

    #[test]
    fn membership_changes_are_rejected_while_the_loop_is_active() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("One.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        rack.start(&mut transport).unwrap();
        let before = project_view(&rack.project);
        let racks_before = transport.racks.len();

        let err = rack
            .add_channel("Two.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap_err();
        assert!(err.contains("Остановите цикл"), "unexpected error: {err}");
        assert_eq!(rack.len(), 1);
        assert_eq!(project_view(&rack.project), before);
        assert_eq!(transport.racks.len(), racks_before);
        assert_eq!(transport.starts.len(), 1, "the refused add sent no plan");

        let err = rack.remove_channel(first, &mut transport).unwrap_err();
        assert!(err.contains("Остановите цикл"), "unexpected error: {err}");
        assert_eq!(rack.len(), 1);
        assert_eq!(project_view(&rack.project), before);
        assert_eq!(transport.racks.len(), racks_before);
        assert!(
            rack.is_active(),
            "the running loop is untouched by the refused edits"
        );
        assert_eq!(transport.starts.len(), 1);

        // After stopping, both membership changes are accepted.
        rack.stop(&mut transport).unwrap();
        let added = rack
            .add_channel("Two.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert_eq!(added, ChannelId(2));
        assert_eq!(rack.len(), 2);
        assert_eq!(transport.racks.len(), racks_before + 1);
        assert_eq!(transport.last_rack().len(), 2);
    }

    #[test]
    fn insert_assignment_is_idempotent_and_repeated_clicks_keep_the_same_insert() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("One.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Two.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert!(rack.insert_label(first).is_none());
        assert!(rack.insert_label(second).is_none());
        let before = project_view(&rack.project);

        assert_eq!(rack.assign_insert(first), Ok(InsertId(1)));
        assert_eq!(
            rack.assign_insert(first),
            Ok(InsertId(1)),
            "repeated click keeps the already assigned insert"
        );
        assert_eq!(rack.insert_label(first).as_deref(), Some("Insert 1"));
        assert_eq!(
            rack.insert_label(second),
            None,
            "other rows stay unassigned"
        );
        assert_eq!(rack.insert_usage(), (1, 4));

        assert_eq!(rack.assign_insert(second), Ok(InsertId(2)));
        assert_eq!(rack.assign_insert(first), Ok(InsertId(1)));
        assert_eq!(rack.assign_insert(second), Ok(InsertId(2)));
        assert_eq!(rack.insert_label(first).as_deref(), Some("Insert 1"));
        assert_eq!(rack.insert_label(second).as_deref(), Some("Insert 2"));
        assert_eq!(rack.insert_usage(), (2, 4));
        assert_eq!(rack.project.channels[&first].insert, Some(InsertId(1)));
        assert_eq!(rack.project.channels[&second].insert, Some(InsertId(2)));

        // The insert pool itself (names, levels, count) is unchanged, and
        // assigning never recompiles a plan or touches the engine rack.
        let after = project_view(&rack.project);
        assert_eq!(after.inserts, before.inserts);
        assert_eq!(after.channels[0].2, Some(1));
        assert_eq!(after.channels[1].2, Some(2));
        assert!(transport.starts.is_empty());
        assert_eq!(transport.racks.len(), 2);
        assert!(!rack.is_active());
    }

    #[test]
    fn four_inserts_exhaust_and_no_free_insert_leaves_project_rows_and_display_unchanged() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let mut channels = Vec::new();
        for index in 0..5 {
            let source = format!("Clip {}.wav", index + 1);
            let sample = 1_000 + index as i16;
            let channel = if index == 0 {
                rack.add_default_channel(source, tone_clip(sample), &mut transport)
                    .unwrap()
            } else {
                rack.add_channel(source, tone_clip(sample), &mut transport)
                    .unwrap()
            };
            channels.push(channel);
        }
        assert_eq!(
            channels,
            vec![
                ChannelId(1),
                ChannelId(2),
                ChannelId(3),
                ChannelId(4),
                ChannelId(5)
            ]
        );
        for (index, channel) in channels.iter().take(4).enumerate() {
            assert_eq!(rack.assign_insert(*channel), Ok(InsertId(index as u64 + 1)));
        }
        assert_eq!(rack.insert_usage(), (4, 4));
        assert!(rack.insert_label(channels[4]).is_none());
        let before = project_view(&rack.project);
        let rows_before: Vec<(u64, [bool; STEP_COUNT])> = rack
            .rows
            .iter()
            .map(|row| (row.channel.0, row.steps))
            .collect();
        let racks_before = transport.racks.len();

        // Fifth channel: the 4-insert pool is exhausted. NoFreeInsert must leave
        // the project, the rows and the displayed assignment untouched.
        let err = rack.assign_insert(channels[4]).unwrap_err();
        assert!(
            err.contains("Нет свободного Insert"),
            "unexpected error: {err}"
        );
        assert_eq!(
            project_view(&rack.project),
            before,
            "NoFreeInsert must not mutate the project"
        );
        assert_eq!(rack.project.channels[&channels[4]].insert, None);
        assert!(
            rack.insert_label(channels[4]).is_none(),
            "the displayed assignment stays empty"
        );
        let rows_after: Vec<(u64, [bool; STEP_COUNT])> = rack
            .rows
            .iter()
            .map(|row| (row.channel.0, row.steps))
            .collect();
        assert_eq!(rows_after, rows_before);
        assert_eq!(rack.insert_usage(), (4, 4));
        assert_eq!(transport.racks.len(), racks_before);
        assert!(transport.starts.is_empty());

        // Clicking an already assigned channel still returns its own insert,
        // even while the pool is full, and changes nothing.
        assert_eq!(rack.assign_insert(channels[0]), Ok(InsertId(1)));
        assert_eq!(rack.assign_insert(channels[3]), Ok(InsertId(4)));
        assert_eq!(project_view(&rack.project), before);
        // Unknown channels are rejected without touching anything.
        let err = rack.assign_insert(ChannelId(999)).unwrap_err();
        assert!(err.contains("не найден"), "unexpected error: {err}");
        assert_eq!(project_view(&rack.project), before);

        // Removing the row that owns Insert 2 frees it for the unassigned
        // fifth channel; the lowest free insert wins.
        rack.remove_channel(channels[1], &mut transport).unwrap();
        assert_eq!(rack.assign_insert(channels[4]), Ok(InsertId(2)));
        assert_eq!(rack.insert_label(channels[4]).as_deref(), Some("Insert 2"));
        assert_eq!(
            rack.project.channels[&channels[4]].insert,
            Some(InsertId(2))
        );
        assert_eq!(rack.insert_usage(), (4, 4));
        assert_eq!(rack.assign_insert(channels[4]), Ok(InsertId(2)));
    }

    #[test]
    fn active_toggle_on_a_second_row_recompiles_the_plan_and_rolls_back_on_refusal() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("Drums.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(plan_frames(&transport.starts[0]), DEFAULT_FRAMES_120);

        // Enabling step 2 on the second row while active sends a combined plan:
        // second row's NoteOn at 6 000 (after the first row's NoteOff there).
        rack.toggle_step(second, 1, &mut transport).unwrap();
        assert!(rack.rows[1].steps[1]);
        assert_eq!(
            rack.rows[0].steps, DEFAULT_STEPS,
            "only the second row changes"
        );
        assert_eq!(transport.starts.len(), 2);
        let replacement = &transport.starts[1];
        assert_eq!(replacement.frames(), 96_000);
        assert_eq!(
            plan_frames(replacement),
            vec![
                0, 6_000, 6_000, 12_000, 24_000, 30_000, 48_000, 54_000, 72_000, 78_000
            ]
        );
        assert_eq!(note_on_channels_at(replacement, 0), vec![first]);
        assert_eq!(note_on_channels_at(replacement, 6_000), vec![second]);
        assert_eq!(note_on_channels_at(replacement, 24_000), vec![first]);
        assert!(rack.is_active());
        assert_eq!(transport.stops, 0);

        // Refused replacement: the toggle on the second row is rolled back and
        // the previously accepted plan keeps playing.
        transport.fail_start = true;
        let err = rack.toggle_step(second, 2, &mut transport).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert!(!rack.rows[1].steps[2], "refused toggle is rolled back");
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert!(rack.is_active(), "the accepted plan keeps running");
        assert_eq!(transport.starts.len(), 2);
        let err = rack.toggle_step(first, 0, &mut transport).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert!(
            rack.rows[0].steps[0],
            "refused toggle on the first row is rolled back"
        );
        assert_eq!(transport.starts.len(), 2);
        assert_eq!(transport.stops, 0);

        // After the queue drains, the same toggle succeeds. Step 3 on the
        // second row starts at tick 480 = frame 12 000 and releases at 18 000.
        transport.fail_start = false;
        rack.toggle_step(second, 2, &mut transport).unwrap();
        assert!(rack.rows[1].steps[2]);
        assert_eq!(transport.starts.len(), 3);
        let accepted = &transport.starts[2];
        assert_eq!(note_on_channels_at(accepted, 12_000), vec![second]);
        assert!(note_on_channels_at(accepted, 18_000).is_empty());
        assert_eq!(transport.stops, 0);
    }

    #[test]
    fn active_bpm_change_replaces_the_plan_and_refused_or_invalid_edits_roll_back() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        rack.add_default_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts[0].frames(), 96_000);
        assert_eq!(transport.starts.len(), 1);

        // 60 BPM: one 1/16 step is 12 000 frames, the bar is 192 000 frames.
        rack.set_bpm(60.0, &mut transport).unwrap();
        assert_eq!(rack.bpm(), 60.0);
        assert_eq!(
            rack.project.bpm, 60.0,
            "the project stores the global tempo"
        );
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 2);
        assert_eq!(transport.starts[1].frames(), 192_000);
        assert_eq!(
            plan_frames(&transport.starts[1]),
            vec![0, 12_000, 48_000, 60_000, 96_000, 108_000, 144_000, 156_000]
        );

        // Same value: no duplicate plan.
        rack.set_bpm(60.0, &mut transport).unwrap();
        assert_eq!(transport.starts.len(), 2);

        // Refused replacement: only the tempo rolls back to the running plan.
        transport.fail_start = true;
        let err = rack.set_bpm(90.0, &mut transport).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert_eq!(rack.bpm(), 60.0, "tempo rolled back to the accepted plan");
        assert_eq!(rack.project.bpm, 60.0);
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 2);

        transport.fail_start = false;
        rack.set_bpm(90.0, &mut transport).unwrap();
        assert_eq!(rack.bpm(), 90.0);
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(transport.starts[2].frames(), 128_000);

        // Invalid tempos are rejected before any state or plan change.
        for bpm in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            BPM_MIN - 0.1,
            BPM_MAX + 0.1,
        ] {
            assert!(rack.set_bpm(bpm, &mut transport).is_err(), "bpm {bpm}");
            assert_eq!(rack.bpm(), 90.0);
            assert_eq!(rack.project.bpm, 90.0);
        }
        assert_eq!(transport.starts.len(), 3, "invalid tempos sent no plan");
        assert!(rack.is_active());

        // Inclusive boundaries are accepted and recompile the bar: 20 BPM ->
        // 576 000 frames, 300 BPM -> 38 400 frames.
        rack.set_bpm(BPM_MIN, &mut transport).unwrap();
        assert_eq!(transport.starts.last().unwrap().frames(), 576_000);
        rack.set_bpm(BPM_MAX, &mut transport).unwrap();
        assert_eq!(transport.starts.last().unwrap().frames(), 38_400);
        assert_eq!(rack.bpm(), BPM_MAX);
    }

    #[test]
    fn edits_before_start_stay_local_and_start_uses_the_edited_bar() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let channel = rack
            .add_default_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();

        // Edits while stopped only change the model.
        rack.toggle_step(channel, 1, &mut transport).unwrap();
        rack.set_bpm(90.0, &mut transport).unwrap();
        assert!(rack.rows[0].steps[1]);
        assert_eq!(rack.bpm(), 90.0);
        assert_eq!(rack.project.bpm, 90.0);
        assert!(transport.starts.is_empty());
        assert_eq!(transport.stops, 0);

        // Starting compiles the edited bar: 90 BPM, 48 kHz -> 1/16 = 8 000
        // frames; steps 1, 2, 5, 9, 13 are enabled.
        rack.start(&mut transport).unwrap();
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(transport.starts[0].frames(), 128_000);
        assert_eq!(
            plan_frames(&transport.starts[0]),
            vec![
                0, 8_000, 8_000, 16_000, 32_000, 40_000, 64_000, 72_000, 96_000, 104_000
            ]
        );
        rack.stop(&mut transport).unwrap();
        assert!(!rack.is_active());
        assert_eq!(transport.stops, 1);
    }

    #[test]
    fn refused_start_keeps_stopped_and_can_be_retried() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        rack.add_default_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        transport.fail_start = true;
        let err = rack.start(&mut transport).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert!(
            !rack.is_active(),
            "refused start must not mark the loop running"
        );
        assert!(transport.starts.is_empty());

        transport.fail_start = false;
        rack.start(&mut transport).unwrap();
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 1);
    }

    #[test]
    fn start_requires_a_channel_and_usable_output_and_stays_stopped_on_error() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);

        // No channels yet: clear error, no plan, still stopped.
        let err = rack.start(&mut transport).unwrap_err();
        assert!(
            err.contains("хотя бы один канал"),
            "unexpected error: {err}"
        );
        assert!(!rack.is_active());
        assert!(transport.starts.is_empty());

        rack.add_default_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        // No usable output: the state reports it and sends nothing.
        transport.rate = None;
        let err = rack.start(&mut transport).unwrap_err();
        assert!(err.contains("Нет аудиовыхода"), "unexpected error: {err}");
        assert!(!rack.is_active(), "failed start stays stopped");
        assert!(transport.starts.is_empty());

        transport.rate = Some(48_000);
        rack.start(&mut transport).unwrap();
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(transport.stops, 0);

        // Removing the last row leaves an empty rack that cannot start again.
        rack.stop(&mut transport).unwrap();
        let last = rack.rows[0].channel;
        rack.remove_channel(last, &mut transport).unwrap();
        assert!(rack.is_empty());
        assert!(rack.start(&mut transport).is_err());
        assert!(!rack.is_active());
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(transport.stops, 1);
    }

    #[test]
    fn refused_stop_keeps_running_and_retry_stops() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        rack.add_default_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        // Stopping while already stopped is a no-op that sends nothing.
        rack.stop(&mut transport).unwrap();
        assert_eq!(transport.stops, 0);
        rack.start(&mut transport).unwrap();

        transport.fail_stop = true;
        let err = rack.stop(&mut transport).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert!(rack.is_active(), "engine still loops after a refused stop");
        assert_eq!(transport.stops, 0);

        transport.fail_stop = false;
        rack.stop(&mut transport).unwrap();
        assert!(!rack.is_active());
        assert_eq!(transport.stops, 1);
        // Stopping again sends nothing.
        rack.stop(&mut transport).unwrap();
        assert_eq!(transport.stops, 1);
    }

    #[test]
    fn external_stop_clears_state_without_sending_and_later_edits_stay_local() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let channel = rack
            .add_default_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);

        // Global Stop / Esc / MCP stop / lost device: the engine already
        // stopped the loop, so the UI only clears its running flag.
        rack.stop_without_command();
        assert!(!rack.is_active());
        assert_eq!(transport.stops, 0);

        rack.toggle_step(channel, 1, &mut transport).unwrap();
        rack.set_bpm(90.0, &mut transport).unwrap();
        rack.stop(&mut transport).unwrap();
        assert!(rack.rows[0].steps[1]);
        assert_eq!(rack.bpm(), 90.0);
        assert_eq!(
            transport.starts.len(),
            1,
            "edits after external stop stay local"
        );
        assert_eq!(transport.stops, 0);

        // Starting again uses the edits made while stopped.
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 2);
        assert_eq!(
            plan_frames(&transport.starts[1]),
            vec![
                0, 8_000, 8_000, 16_000, 32_000, 40_000, 64_000, 72_000, 96_000, 104_000
            ]
        );
    }

    #[test]
    fn invalid_step_indexes_and_unknown_channels_are_rejected_without_side_effects() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let channel = rack
            .add_default_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        for index in [STEP_COUNT, STEP_COUNT + 1, usize::MAX] {
            assert!(rack.toggle_step(channel, index, &mut transport).is_err());
        }
        assert!(rack.toggle_step(ChannelId(99), 0, &mut transport).is_err());
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert!(transport.starts.is_empty());

        rack.start(&mut transport).unwrap();
        assert!(
            rack.toggle_step(channel, STEP_COUNT, &mut transport)
                .is_err()
        );
        assert!(rack.toggle_step(ChannelId(99), 0, &mut transport).is_err());
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(transport.starts.len(), 1, "invalid edits sent no plan");
        assert!(rack.is_active());
    }

    #[test]
    fn silent_bar_without_enabled_steps_still_starts_and_stops() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        // add_channel starts with all 16 steps off.
        rack.add_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        assert_eq!(rack.enabled_steps(), 0);
        rack.start(&mut transport).unwrap();
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 1);
        assert!(transport.starts[0].events().is_empty());
        assert_eq!(transport.starts[0].frames(), 96_000);
        rack.stop(&mut transport).unwrap();
        assert!(!rack.is_active());
        assert_eq!(transport.stops, 1);
    }

    #[test]
    fn step_at_matches_the_compiled_combined_plan_at_rounding_sensitive_boundaries() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let channel = rack
            .add_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        // Valid UI tempos/device rates where precomputing frames-per-tick
        // differs by one frame from Plan::compile's absolute formula. Each step
        // is toggled through the Pattern (production source of truth), the
        // project Pattern is compiled directly, then the toggle is undone by
        // toggling the same step off again.
        for (bpm, rate) in [(36.4, 11_025), (66.0, 11_025), (145.6, 44_100)] {
            for index in 1..STEP_COUNT {
                rack.toggle_step(channel, index, &mut transport).unwrap();
                assert_eq!(
                    rack.rows[0].steps,
                    steps_with(&[index]),
                    "row cache derives from the Pattern note at step {index}"
                );
                let plan = Plan::compile(rack.pattern().unwrap(), bpm, rate).unwrap();
                assert_eq!(plan.events().len(), 2, "one note = NoteOn + NoteOff");
                let boundary = plan.events().first().expect("one note").frame;
                assert_eq!(step_at(boundary - 1, bpm, rate), index - 1);
                assert_eq!(step_at(boundary, bpm, rate), index);
                rack.toggle_step(channel, index, &mut transport).unwrap();
                assert!(rack.pattern().unwrap().notes.is_empty());
            }
        }
        assert_eq!(step_at(59_062, 36.4, 11_025), 12);
        assert_eq!(step_at(59_063, 36.4, 11_025), 13);
        assert!(
            transport.starts.is_empty(),
            "stopped edits never send plans"
        );
    }

    #[test]
    fn generated_wav_autoload_is_suppressed_while_the_loop_is_active_or_playing() {
        // Fully idle: a finished generation may be loaded automatically.
        assert!(may_autoload_generated(false, false, true, 0, None));
        // R2 lead fix: a locally active rack loop blocks auto-load even before
        // the first callback publishes `loop_position`.
        assert!(!may_autoload_generated(false, true, true, 0, None));
        assert!(!may_autoload_generated(false, true, true, 0, Some(0)));
        // An engine-published loop position, a manual voice, a loading WAV or
        // missing/failed output also suppress the automatic load.
        assert!(!may_autoload_generated(false, false, true, 0, Some(0)));
        assert!(!may_autoload_generated(false, false, true, 1, None));
        assert!(!may_autoload_generated(true, false, true, 0, None));
        assert!(!may_autoload_generated(false, false, false, 0, None));
    }

    // ------------------------------------------------------------------
    // R4: pattern-backed Channel Rack, Piano Roll controller, undo/redo, ABC
    // ------------------------------------------------------------------

    #[test]
    fn r4_default_bootstrap_is_pattern_backed_and_structural_changes_clear_history() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        // Default state: one empty bar Pattern, no channels, nothing selected.
        assert_eq!(rack.project.patterns.len(), 1);
        assert_eq!(rack.pattern_id, PatternId(1));
        assert_eq!(
            rack.project.patterns.keys().copied().collect::<Vec<_>>(),
            vec![PatternId(1)]
        );
        assert_eq!(rack.pattern().unwrap().name, PATTERN_NAME);
        assert_eq!(rack.pattern().unwrap().name, "Паттерн 1");
        assert_eq!(rack.pattern().unwrap().length, BAR_TICKS);
        assert!(rack.pattern().unwrap().notes.is_empty());
        assert_eq!(rack.selected_channel(), None);
        assert_eq!(rack.selected_label(), None);
        assert!(!rack.can_undo() && !rack.can_redo());

        let first = rack
            .add_default_channel("Drums.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        assert_eq!(rack.selected_channel(), Some(first));
        assert_eq!(rack.selected_label().as_deref(), Some("1. Drums.wav"));
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(rack.enabled_steps(), 4);
        // The first channel's steps are real notes in the same Pattern and the
        // bootstrap is not undo history.
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![
                (first, 0, 240, 60, 100),
                (first, 960, 240, 60, 100),
                (first, 1_920, 240, 60, 100),
                (first, 2_880, 240, 60, 100),
            ]
        );
        assert!(!rack.can_undo() && !rack.can_redo());
        assert!(transport.starts.is_empty());

        // A later edit is undoable; adding another channel is a structural
        // change: it keeps the Pattern notes but clears the undo/redo stacks.
        rack.toggle_step(first, 1, &mut transport).unwrap();
        assert!(rack.can_undo());
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 1, 4, 8, 12]));
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert_ne!(first, second);
        assert_eq!(
            rack.selected_channel(),
            Some(first),
            "adding keeps the current Piano Roll channel"
        );
        assert!(
            !rack.can_undo() && !rack.can_redo(),
            "structural add clears history"
        );
        assert_eq!(
            rack.rows[1].steps, [false; STEP_COUNT],
            "a new `+ WAV` row starts all off"
        );
        assert_eq!(
            rack.rows[0].steps,
            steps_with(&[0, 1, 4, 8, 12]),
            "earlier Pattern notes survive the add"
        );
        assert_eq!(rack.pattern().unwrap().notes.len(), 5);
        assert_eq!(rack.pattern().unwrap().name, "Паттерн 1");
        assert_eq!(
            rack.project.patterns.len(),
            1,
            "no extra Pattern was created"
        );
        assert!(transport.starts.is_empty());

        // Selecting another channel switches the Piano Roll target; unknown
        // channels are ignored and all channels still share the one Pattern.
        let third = rack
            .add_channel("Pad.wav".into(), tone_clip(3_000), &mut transport)
            .unwrap();
        assert_eq!(rack.selected_channel(), Some(first));
        assert!(rack.select_channel(third));
        assert_eq!(rack.selected_channel(), Some(third));
        assert_eq!(rack.selected_label().as_deref(), Some("3. Pad.wav"));
        assert!(rack.selected_channel_notes().is_empty());
        assert!(!rack.select_channel(ChannelId(999)));
        assert_eq!(rack.selected_channel(), Some(third));
        assert_eq!(rack.pattern().unwrap().notes.len(), 5);
        assert!(transport.starts.is_empty());
    }

    #[test]
    fn r4_toggle_step_is_a_history_command_and_resyncs_steps_from_pattern() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("Drums.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert!(!rack.can_undo(), "bootstrap is not undo history");
        let baseline = rack.pattern().unwrap().clone();

        // On: ToggleStep appends the default note on the second row's channel.
        rack.toggle_step(second, 1, &mut transport).unwrap();
        assert_eq!(rack.rows[1].steps, steps_with(&[1]));
        assert_eq!(
            rack.rows[0].steps, DEFAULT_STEPS,
            "only the toggled row changes"
        );
        assert_eq!(rack.enabled_steps(), 5);
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![
                (first, 0, 240, 60, 100),
                (first, 960, 240, 60, 100),
                (first, 1_920, 240, 60, 100),
                (first, 2_880, 240, 60, 100),
                (second, 240, 240, 60, 100),
            ]
        );
        assert!(rack.can_undo() && !rack.can_redo());
        assert!(transport.starts.is_empty());

        // Off: notes of that channel starting in the step are removed.
        rack.toggle_step(second, 1, &mut transport).unwrap();
        assert_eq!(rack.rows[1].steps, [false; STEP_COUNT]);
        assert_eq!(rack.pattern().unwrap().notes.len(), 4);
        assert!(rack.can_undo());
        assert!(transport.starts.is_empty());

        // Undo/redo operate on the same Pattern and resync the step cache.
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.rows[1].steps, steps_with(&[1]));
        assert_eq!(rack.pattern().unwrap().notes.len(), 5);
        assert!(rack.can_undo() && rack.can_redo());
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(rack.rows[1].steps, [false; STEP_COUNT]);
        assert_eq!(rack.pattern().unwrap().notes.len(), 4);
        assert!(!rack.can_redo());
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(rack.rows[1].steps, [false; STEP_COUNT]);
        assert!(!rack.can_undo() && rack.can_redo());
        // Two redos replay both undone steps in order: first On (5 notes), then
        // Off again (back to the 4-note baseline).
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap().notes.len(), 5);
        assert_eq!(rack.rows[1].steps, steps_with(&[1]));
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(rack.rows[1].steps, [false; STEP_COUNT]);
        assert!(!rack.can_redo());
        assert!(
            transport.starts.is_empty(),
            "stopped toggles/undo/redo stay local"
        );
        assert_eq!(transport.stops, 0);

        // Invalid indices/channels are rejected before touching pattern/history.
        let before = edit_state(&rack);
        for (channel, index) in [
            (second, STEP_COUNT),
            (second, STEP_COUNT + 5),
            (second, usize::MAX),
            (ChannelId(77), 0),
        ] {
            assert!(rack.toggle_step(channel, index, &mut transport).is_err());
            assert_eq!(edit_state(&rack), before);
        }
        assert!(transport.starts.is_empty());
    }

    #[test]
    fn r4_toggle_step_removes_all_notes_starting_in_the_step_but_keeps_overlapping_and_other_channels()
     {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_channel("Lead.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert!(rack.select_channel(first));
        let long = rack.add_note(4, 60, &mut transport).unwrap();
        assert_eq!(long, 0);
        // Resize the note at tick 960 to three steps (720 ticks): it starts in
        // step 4 (index 4) and overlaps step 5's interval [1200, 1440).
        assert!(rack.begin_resize(long, GridPos { column: 4, key: 60 }));
        assert_eq!(
            rack.drag_to(GridPos { column: 6, key: 60 }),
            Some(note(first, 960, 720, 60, 100))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        rack.add_note(5, 60, &mut transport).unwrap();
        rack.add_note(5, 64, &mut transport).unwrap();
        assert!(rack.select_channel(second));
        rack.add_note(5, 48, &mut transport).unwrap();
        assert!(rack.select_channel(first));
        rack.history.clear();
        assert_eq!(rack.rows[0].steps, steps_with(&[4, 5]));
        assert_eq!(rack.rows[1].steps, steps_with(&[5]));
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![
                (first, 960, 720, 60, 100),
                (first, 1_200, 240, 60, 100),
                (first, 1_200, 240, 64, 100),
                (second, 1_200, 240, 48, 100),
            ]
        );
        let before = edit_state(&rack);

        // Toggle first/step 5 (ticks [1200, 1440)): removes BOTH first-channel
        // notes starting there; the earlier overlapping note and the other
        // channel's note stay. The row's step 5 goes dark even though the long
        // note from step 4 still sounds through that interval.
        rack.toggle_step(first, 5, &mut transport).unwrap();
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![(first, 960, 720, 60, 100), (second, 1_200, 240, 48, 100),]
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[4]));
        assert_eq!(rack.rows[1].steps, steps_with(&[5]));
        assert_eq!(rack.enabled_steps(), 2);
        assert!(rack.can_undo());
        assert!(transport.starts.is_empty());

        // Undo restores both removed notes and the cache; redo removes them again.
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &before.pattern);
        assert_eq!(rack.rows[0].steps, steps_with(&[4, 5]));
        assert_eq!(rack.rows[1].steps, steps_with(&[5]));
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![(first, 960, 720, 60, 100), (second, 1_200, 240, 48, 100),]
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[4]));
        assert!(transport.starts.is_empty());
    }

    #[test]
    fn r4_add_select_remove_edits_only_the_selected_channel() {
        let (mut rack, mut transport, first) = single_channel_rack();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert_eq!(
            rack.selected_channel(),
            Some(first),
            "adding keeps the first channel selected"
        );

        // Click-to-add on the selected channel appends one default note.
        let a = rack.add_note(2, 64, &mut transport).unwrap();
        assert_eq!(a, 0);
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 480, 240, 64, 100)))
        );
        assert_eq!(
            rack.pattern().unwrap().notes,
            vec![note(first, 480, 240, 64, 100)]
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[2]));
        assert!(rack.can_undo() && !rack.can_redo());
        assert!(transport.starts.is_empty());

        let b = rack.add_note(15, 127, &mut transport).unwrap();
        assert_eq!(b, 1);
        assert_eq!(
            rack.pattern().unwrap().notes,
            vec![
                note(first, 480, 240, 64, 100),
                note(first, 3_600, 240, 127, 100),
            ]
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[2, 15]));
        assert_eq!(
            rack.selected_note(),
            Some((1, note(first, 3_600, 240, 127, 100)))
        );
        assert_eq!(
            rack.selected_channel_notes(),
            vec![
                (0, note(first, 480, 240, 64, 100)),
                (1, note(first, 3_600, 240, 127, 100)),
            ]
        );
        let first_notes = rack.pattern().unwrap().notes.clone();

        // Switching the Piano Roll target clears note selection and exposes
        // only the second channel's notes; other channels' indices are rejected.
        assert!(rack.select_channel(second));
        assert_eq!(rack.selected_note(), None);
        assert!(rack.selected_channel_notes().is_empty());
        assert!(!rack.select_note(0), "index 0 belongs to the first channel");
        assert_eq!(rack.selected_note(), None);
        assert!(!rack.select_note(99));
        let c = rack.add_note(0, 48, &mut transport).unwrap();
        assert_eq!(c, 2);
        assert_eq!(
            rack.selected_note(),
            Some((2, note(second, 0, 240, 48, 100)))
        );
        assert_eq!(rack.rows[1].steps, steps_with(&[0]));
        assert_eq!(
            rack.rows[0].steps,
            steps_with(&[2, 15]),
            "first channel cache is untouched"
        );
        assert_eq!(
            rack.selected_channel_notes(),
            vec![(2, note(second, 0, 240, 48, 100))]
        );
        assert_eq!(&rack.pattern().unwrap().notes[..2], &first_notes[..]);
        assert_eq!(rack.pattern().unwrap().notes.len(), 3);
        assert!(transport.starts.is_empty());

        // Remove the selected second-channel note: one RemoveNote step.
        assert_eq!(rack.remove_selected_note(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap().notes, first_notes);
        assert_eq!(rack.selected_note(), None);
        assert_eq!(rack.rows[1].steps, [false; STEP_COUNT]);
        assert_eq!(rack.rows[0].steps, steps_with(&[2, 15]));
        assert!(rack.can_undo());
        assert!(transport.starts.is_empty());

        // Undo restores it at its old index; redo removes it again.
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap().notes.len(), 3);
        assert_eq!(
            rack.pattern().unwrap().notes[2],
            note(second, 0, 240, 48, 100)
        );
        assert_eq!(rack.rows[1].steps, steps_with(&[0]));
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap().notes, first_notes);
        assert_eq!(rack.rows[1].steps, [false; STEP_COUNT]);

        // Back on the first channel, selecting and removing the first note
        // shifts the surviving note's index and brings its step cache along.
        assert!(rack.select_channel(first));
        assert!(rack.select_note(0));
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 480, 240, 64, 100)))
        );
        assert_eq!(rack.remove_selected_note(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes,
            vec![note(first, 3_600, 240, 127, 100)]
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[15]));
        assert_eq!(rack.selected_note(), None);
        // No selection -> no-op, no history entry, nothing removed.
        let before = edit_state(&rack);
        assert_eq!(rack.remove_selected_note(&mut transport), Ok(false));
        assert_eq!(edit_state(&rack), before);
        assert!(transport.starts.is_empty());
    }

    #[test]
    fn r4_move_drag_previews_without_history_and_commits_exactly_one_update() {
        let (mut rack, mut transport, first) = single_channel_rack();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert!(rack.select_channel(first));
        assert_eq!(rack.add_note(0, 60, &mut transport).unwrap(), 0);
        assert!(rack.select_channel(second));
        assert_eq!(rack.add_note(0, 48, &mut transport).unwrap(), 1);
        assert!(rack.select_channel(first));
        rack.history.clear();
        assert!(!rack.can_undo(), "clean slate for counting undo steps");
        let second_note = rack.pattern().unwrap().notes[1].clone();
        let first_before = rack.pattern().unwrap().clone();
        assert_eq!(
            pattern_rows(&first_before),
            vec![(first, 0, 240, 60, 100), (second, 0, 240, 48, 100),]
        );

        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(
            note_ons(&transport.starts[0]),
            vec![(0, first, 60, 100), (0, second, 48, 100)]
        );

        // Pointer down on the note body selects it and starts a move gesture.
        assert!(rack.begin_move(0, GridPos { column: 0, key: 60 }));
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 0, 240, 60, 100)))
        );
        let before_preview = edit_state(&rack);
        // Several pointer moves update only the preview.
        assert_eq!(
            rack.drag_to(GridPos { column: 1, key: 60 }),
            Some(note(first, 240, 240, 60, 100))
        );
        assert_eq!(
            rack.drag_to(GridPos { column: 2, key: 61 }),
            Some(note(first, 480, 240, 61, 100))
        );
        assert_eq!(
            rack.drag_to(GridPos { column: 4, key: 62 }),
            Some(note(first, 960, 240, 62, 100))
        );
        assert_eq!(
            rack.pattern().unwrap(),
            &first_before,
            "preview never mutates the Pattern"
        );
        assert_eq!(
            edit_state(&rack),
            before_preview,
            "preview never changes history, step caches or selection"
        );
        assert_eq!(transport.starts.len(), 1, "preview never sends a plan");
        assert!(
            rack.piano().drag().is_some_and(
                |drag| drag.changed() && drag.preview == note(first, 960, 240, 62, 100)
            )
        );

        // Pointer release: exactly ONE UpdateNote -> one plan replacement.
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        assert!(rack.piano().drag().is_none(), "gesture ended");
        assert_eq!(
            rack.pattern().unwrap().notes,
            vec![note(first, 960, 240, 62, 100), second_note.clone()]
        );
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 960, 240, 62, 100)))
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[4]));
        assert_eq!(rack.rows[1].steps, steps_with(&[0]));
        assert!(rack.can_undo() && !rack.can_redo());
        assert_eq!(transport.starts.len(), 2);
        let moved_plan = &transport.starts[1];
        assert_eq!(
            note_ons(moved_plan),
            vec![(0, second, 48, 100), (24_000, first, 62, 100)],
            "the note sounds at tick 960 = frame 24 000 on the next replacement"
        );
        assert_eq!(channel_ons(moved_plan, first), vec![(24_000, 62, 100)]);
        assert_eq!(channel_offs(moved_plan, first), vec![(30_000, 62)]);
        assert_eq!(channel_ons(moved_plan, second), vec![(0, 48, 100)]);
        assert!(
            channel_ons(moved_plan, first)
                .iter()
                .all(|(frame, _, _)| *frame != 0),
            "the original trigger at frame 0 is gone"
        );
        assert_eq!(
            moved_plan.events(),
            Plan::compile(rack.pattern().unwrap(), 120.0, 48_000)
                .unwrap()
                .events()
        );

        // Exactly ONE undo restores start, key, length and velocity together and
        // sends the original schedule; the add-note setup was cleared above, so
        // there is nothing left to undo after this single step.
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &first_before);
        assert_eq!(rack.selected_note(), None);
        assert_eq!(rack.rows[0].steps, steps_with(&[0]));
        assert_eq!(rack.rows[1].steps, steps_with(&[0]));
        assert!(!rack.can_undo() && rack.can_redo());
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(
            note_ons(&transport.starts[2]),
            vec![(0, first, 60, 100), (0, second, 48, 100)],
            "undo sends the original frame-0 schedule again"
        );
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 960, 240, 62, 100)
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[4]));
        assert!(!rack.can_redo());
        assert_eq!(transport.starts.len(), 4);
        assert_eq!(
            note_ons(&transport.starts[3]),
            vec![(0, second, 48, 100), (24_000, first, 62, 100)]
        );

        // No-op drags: pressing a note without moving selects it but commits
        // nothing, adds no history entry and sends no plan.
        let idle = edit_state(&rack);
        let starts = transport.starts.len();
        assert!(rack.begin_move(0, GridPos { column: 4, key: 62 }));
        assert_eq!(
            rack.drag_to(GridPos { column: 4, key: 62 }),
            Some(note(first, 960, 240, 62, 100))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(false));
        assert_eq!(rack.pattern().unwrap(), &idle.pattern);
        assert_eq!(rack.history, idle.history);
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 960, 240, 62, 100)))
        );
        assert_eq!(transport.starts.len(), starts);
        // Moving away and back to the press cell is also a no-op.
        assert!(rack.begin_move(0, GridPos { column: 4, key: 62 }));
        assert!(rack.drag_to(GridPos { column: 5, key: 63 }).is_some());
        assert_eq!(
            rack.drag_to(GridPos { column: 4, key: 62 }),
            Some(note(first, 960, 240, 62, 100))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(false));
        assert_eq!(rack.pattern().unwrap(), &idle.pattern);
        assert_eq!(rack.history, idle.history);
        assert_eq!(transport.starts.len(), starts);

        // Clamping through the gesture: far right/below clamps start+length to
        // the bar end and key to 127 before the single commit.
        assert!(rack.begin_move(0, GridPos { column: 4, key: 62 }));
        assert_eq!(
            rack.drag_to(GridPos {
                column: 100,
                key: 200
            }),
            Some(note(first, 3_600, 240, 127, 100))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 3_600, 240, 127, 100)
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[15]));
        assert_eq!(transport.starts.len(), starts + 1);
        let clamped = transport.starts.last().unwrap();
        assert_eq!(channel_ons(clamped, first), vec![(90_000, 127, 100)]);
        assert_eq!(channel_offs(clamped, first), vec![(96_000, 127)]);
        assert_eq!(
            rack.pattern().unwrap().notes[1],
            second_note,
            "the other channel's note is never touched by the selected-channel drag"
        );
    }

    #[test]
    fn r4_resize_drag_previews_and_commits_exactly_one_update() {
        let (mut rack, mut transport, first) = single_channel_rack();
        assert_eq!(rack.add_note(0, 60, &mut transport).unwrap(), 0);
        rack.history.clear();
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(note_ons(&transport.starts[0]), vec![(0, first, 60, 100)]);
        assert_eq!(note_offs(&transport.starts[0]), vec![(6_000, first, 60)]);

        // Right-edge grip at column 0 (the pointer starts inside the last pixel
        // of step 1): dragging to column 2 extends by 2 columns -> 720 ticks,
        // dragging on to column 3 -> 960 ticks (4 steps ending at tick 960).
        assert!(rack.begin_resize(0, GridPos { column: 0, key: 60 }));
        assert_eq!(
            rack.drag_to(GridPos { column: 2, key: 60 }),
            Some(note(first, 0, 720, 60, 100))
        );
        assert_eq!(
            rack.drag_to(GridPos { column: 4, key: 60 }),
            Some(note(first, 0, 1_200, 60, 100)),
            "each further column adds another 240 ticks"
        );
        assert_eq!(
            rack.drag_to(GridPos { column: 3, key: 60 }),
            Some(note(first, 0, 960, 60, 100))
        );
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 240, 60, 100),
            "resize preview never mutates the Pattern"
        );
        assert!(!rack.can_undo());
        assert_eq!(
            transport.starts.len(),
            1,
            "resize preview never sends a plan"
        );
        // Key and velocity are preserved by a resize even if the pointer row changes.
        assert_eq!(
            rack.drag_to(GridPos { column: 3, key: 40 }),
            Some(note(first, 0, 960, 60, 100))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 960, 60, 100)
        );
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 0, 960, 60, 100)))
        );
        assert_eq!(transport.starts.len(), 2);
        assert_eq!(note_ons(&transport.starts[1]), vec![(0, first, 60, 100)]);
        assert_eq!(
            note_offs(&transport.starts[1]),
            vec![(24_000, first, 60)],
            "tick 960 end is frame 24 000"
        );
        assert!(rack.can_undo() && !rack.can_redo());

        // One undo restores the one-step length and the original plan; redo
        // replays the 960-tick version.
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 240, 60, 100)
        );
        assert!(!rack.can_undo() && rack.can_redo());
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(note_offs(&transport.starts[2]), vec![(6_000, first, 60)]);
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 960, 60, 100)
        );
        assert_eq!(transport.starts.len(), 4);
        assert_eq!(note_offs(&transport.starts[3]), vec![(24_000, first, 60)]);

        // Shrinking below one step clamps to 240 ticks.
        assert!(rack.begin_resize(0, GridPos { column: 3, key: 60 }));
        assert_eq!(
            rack.drag_to(GridPos {
                column: -20,
                key: 60
            }),
            Some(note(first, 0, 240, 60, 100))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 240, 60, 100)
        );
        assert_eq!(
            note_offs(transport.starts.last().unwrap()),
            vec![(6_000, first, 60)]
        );
        assert_eq!(transport.starts.len(), 5);
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 960, 60, 100)
        );
        assert_eq!(transport.starts.len(), 6);

        // Growing past the bar clamps the end to 3840 ticks (frame 96 000).
        assert!(rack.begin_resize(0, GridPos { column: 3, key: 60 }));
        assert_eq!(
            rack.drag_to(GridPos {
                column: 100,
                key: 60
            }),
            Some(note(first, 0, 3_840, 60, 100))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 3_840, 60, 100)
        );
        assert_eq!(transport.starts.len(), 7);
        assert_eq!(
            note_ons(transport.starts.last().unwrap()),
            vec![(0, first, 60, 100)]
        );
        assert_eq!(
            note_offs(transport.starts.last().unwrap()),
            vec![(96_000, first, 60)]
        );
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 960, 60, 100)
        );
        assert_eq!(transport.starts.len(), 8);

        // No-op resize gestures (no drag, or moving only in pitch) commit nothing.
        // Pressing the grip selects the note, so snapshot after the press.
        assert!(rack.begin_resize(0, GridPos { column: 3, key: 60 }));
        let idle = edit_state(&rack);
        let starts = transport.starts.len();
        assert_eq!(
            rack.drag_to(GridPos { column: 3, key: 40 }),
            Some(note(first, 0, 960, 60, 100))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(false));
        assert_eq!(edit_state(&rack), idle);
        assert_eq!(transport.starts.len(), starts);
        assert!(rack.begin_resize(0, GridPos { column: 3, key: 60 }));
        assert_eq!(rack.finish_drag(&mut transport), Ok(false));
        assert_eq!(rack.pattern().unwrap(), &idle.pattern);
        assert_eq!(rack.history, idle.history);
        assert_eq!(transport.starts.len(), starts);
    }

    #[test]
    fn r4_velocity_edit_is_one_undo_step_and_reaches_the_plan() {
        let (mut rack, mut transport, first) = single_channel_rack();
        assert_eq!(rack.add_note(0, 60, &mut transport).unwrap(), 0);
        rack.history.clear();
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(note_ons(&transport.starts[0]), vec![(0, first, 60, 100)]);
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 0, 240, 60, 100)))
        );

        // Same value: no-op, no history entry, no plan.
        assert_eq!(rack.set_selected_velocity(100, &mut transport), Ok(false));
        assert!(!rack.can_undo());
        assert_eq!(transport.starts.len(), 1);

        // One velocity change before the first undo.
        assert_eq!(rack.set_selected_velocity(110, &mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 240, 60, 110)
        );
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 0, 240, 60, 110))),
            "the note stays selected after a velocity edit"
        );
        assert!(rack.can_undo());
        assert_eq!(transport.starts.len(), 2);
        assert_eq!(
            note_ons(&transport.starts[1]),
            vec![(0, first, 60, 110)],
            "replacement plan carries the new velocity"
        );
        assert_eq!(
            note_offs(&transport.starts[1]),
            vec![(6_000, first, 60)],
            "start, length and key are unchanged by velocity editing"
        );

        // A second gesture is a second step; undo restores 110, not 100.
        assert_eq!(rack.set_selected_velocity(64, &mut transport), Ok(true));
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(note_ons(&transport.starts[2]), vec![(0, first, 60, 64)]);
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 240, 60, 110)
        );
        assert!(rack.can_undo() && rack.can_redo());
        assert_eq!(transport.starts.len(), 4);
        assert_eq!(note_ons(&transport.starts[3]), vec![(0, first, 60, 110)]);
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 240, 60, 100)
        );
        assert!(!rack.can_undo() && rack.can_redo());
        assert_eq!(transport.starts.len(), 5);
        assert_eq!(note_ons(&transport.starts[4]), vec![(0, first, 60, 100)]);
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(
            note_ons(transport.starts.last().unwrap()),
            vec![(0, first, 60, 110)]
        );

        // Invalid velocities are rejected before any mutation or send.
        let before = edit_state(&rack);
        let starts = transport.starts.len();
        for invalid in [0u8, 128, 255] {
            let err = rack
                .set_selected_velocity(invalid, &mut transport)
                .unwrap_err();
            assert!(err.contains("Velocity"), "unexpected error: {err}");
            assert_eq!(edit_state(&rack), before);
            assert!(rack.piano().velocity_draft.is_none());
        }
        assert_eq!(transport.starts.len(), starts);

        // Without a selected note a valid value is a no-op (undo/redo cleared
        // the note selection earlier).
        assert_eq!(rack.selected_note(), None);
        let before = edit_state(&rack);
        assert_eq!(rack.set_selected_velocity(80, &mut transport), Ok(false));
        assert_eq!(edit_state(&rack), before);
        assert_eq!(transport.starts.len(), starts);
    }

    #[test]
    fn r4_cancel_drag_abandons_the_preview_without_editing_or_stopping_the_active_loop() {
        let (mut rack, mut transport, first) = single_channel_rack();
        assert_eq!(rack.add_note(0, 60, &mut transport).unwrap(), 0);
        rack.history.clear();
        rack.start(&mut transport).unwrap();
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 1);
        assert!(rack.begin_move(0, GridPos { column: 0, key: 60 }));
        assert_eq!(
            rack.drag_to(GridPos { column: 4, key: 62 }),
            Some(note(first, 960, 240, 62, 100))
        );
        let before = edit_state(&rack);
        // Esc during the gesture calls only cancel_drag (the window's Esc handler
        // is gated by `escape_stops_manual`): no UpdateNote, no plan replacement,
        // no stop command, and the loop stays active.
        assert!(rack.cancel_drag());
        assert!(rack.piano().drag().is_none());
        assert_eq!(edit_state(&rack), before);
        assert_eq!(
            rack.pattern().unwrap().notes,
            vec![note(first, 0, 240, 60, 100)]
        );
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 0, 240, 60, 100)))
        );
        assert!(rack.is_active(), "cancelling a drag never stops the loop");
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(transport.stops, 0);
        assert!(!rack.can_undo());
        // Cancelling without a gesture is a harmless no-op.
        assert!(!rack.cancel_drag());
        // A drag can still be started after the cancelled one, and the explicit
        // Stop path is unaffected.
        assert!(rack.begin_move(0, GridPos { column: 0, key: 60 }));
        assert!(rack.drag_to(GridPos { column: 1, key: 60 }).is_some());
        assert!(rack.cancel_drag());
        assert_eq!(transport.starts.len(), 1);
        rack.stop(&mut transport).unwrap();
        assert!(!rack.is_active());
        assert_eq!(transport.stops, 1);
        assert_eq!(transport.starts.len(), 1);
    }

    #[test]
    fn r4_active_undo_redo_refusal_restores_history_pattern_steps_and_selection() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("Drums.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);

        // Edit A: toggle step 2 (index 1) of the second channel while active.
        rack.toggle_step(second, 1, &mut transport).unwrap();
        assert_eq!(transport.starts.len(), 2);
        assert_eq!(
            channel_ons(&transport.starts[1], second),
            vec![(6_000, 60, 100)]
        );
        assert_eq!(
            rack.selected_note(),
            None,
            "a step toggle clears note selection"
        );
        // Edit B: add a Piano Roll note (key 64 at tick 480) on the selected
        // first channel. Two history entries exist (A then B).
        let added = rack.add_note(2, 64, &mut transport).unwrap();
        assert_eq!(added, 5);
        assert_eq!(
            rack.selected_note(),
            Some((5, note(first, 480, 240, 64, 100)))
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 2, 4, 8, 12]));
        assert_eq!(rack.rows[1].steps, steps_with(&[1]));
        assert_eq!(transport.starts.len(), 3);
        let expected_with_b = vec![
            (0, first, 60, 100),
            (6_000, second, 60, 100),
            (12_000, first, 64, 100),
            (24_000, first, 60, 100),
            (48_000, first, 60, 100),
            (72_000, first, 60, 100),
        ];
        assert_eq!(note_ons(&transport.starts[2]), expected_with_b);

        // Failed undo: nothing is undone; selection and both history stacks stay.
        transport.fail_start = true;
        let before = edit_state(&rack);
        assert_eq!(rack.undo(&mut transport), Err(QUEUE_FULL.to_string()));
        assert_eq!(edit_state(&rack), before);
        assert_eq!(
            rack.selected_note(),
            Some((5, note(first, 480, 240, 64, 100)))
        );
        assert!(rack.can_undo() && !rack.can_redo());
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(rack.pattern().unwrap().notes.len(), 6);

        // Once accepted, undo removes Edit B only and sends a replacement plan.
        transport.fail_start = false;
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap().notes.len(), 5);
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![
                (first, 0, 240, 60, 100),
                (first, 960, 240, 60, 100),
                (first, 1_920, 240, 60, 100),
                (first, 2_880, 240, 60, 100),
                (second, 240, 240, 60, 100),
            ]
        );
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(rack.rows[1].steps, steps_with(&[1]));
        assert_eq!(rack.selected_note(), None);
        assert!(rack.can_undo() && rack.can_redo());
        assert_eq!(transport.starts.len(), 4);
        assert_eq!(
            note_ons(&transport.starts[3]),
            vec![
                (0, first, 60, 100),
                (6_000, second, 60, 100),
                (24_000, first, 60, 100),
                (48_000, first, 60, 100),
                (72_000, first, 60, 100),
            ]
        );

        // Failed redo: the edit stays undone and state/history are untouched.
        transport.fail_start = true;
        let before = edit_state(&rack);
        assert_eq!(rack.redo(&mut transport), Err(QUEUE_FULL.to_string()));
        assert_eq!(edit_state(&rack), before);
        assert!(rack.can_redo());
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 4);

        // Accepted redo replays Edit B exactly.
        transport.fail_start = false;
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap().notes.len(), 6);
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 2, 4, 8, 12]));
        assert_eq!(rack.rows[1].steps, steps_with(&[1]));
        assert_eq!(rack.selected_note(), None);
        assert!(rack.can_undo() && !rack.can_redo());
        assert_eq!(transport.starts.len(), 5);
        assert_eq!(note_ons(&transport.starts[4]), expected_with_b);
        assert_eq!(
            transport.starts[4].events(),
            transport.starts[2].events(),
            "redo replays the exact schedule"
        );
        // Nothing left to redo: no-op, no plan.
        assert_eq!(rack.redo(&mut transport), Ok(false));
        assert_eq!(transport.starts.len(), 5);

        // Selecting a note before a refused undo proves the note selection is
        // restored along with the Pattern, history and step cache.
        assert!(rack.select_note(0));
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 0, 240, 60, 100)))
        );
        transport.fail_start = true;
        let before = edit_state(&rack);
        assert_eq!(rack.undo(&mut transport), Err(QUEUE_FULL.to_string()));
        assert_eq!(edit_state(&rack), before);
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 0, 240, 60, 100)))
        );
        assert!(rack.can_undo());
        assert_eq!(transport.starts.len(), 5);
        transport.fail_start = false;
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap().notes.len(), 5);
        assert_eq!(rack.selected_note(), None);
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(rack.rows[1].steps, steps_with(&[1]));
        assert!(rack.can_undo() && rack.can_redo());
        assert_eq!(transport.starts.len(), 6);
        assert!(rack.is_active());
        assert_eq!(transport.stops, 0);
    }

    #[test]
    fn r4_active_piano_roll_operations_roll_back_on_queue_refusal() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_default_channel("Drums.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        rack.start(&mut transport).unwrap();
        let baseline = rack.pattern().unwrap().clone();
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(channel_ons(&transport.starts[0], first), default_ons());
        assert_eq!(transport.stops, 0);

        // (a) Move drag refused: the preview was shown, nothing is committed.
        assert!(rack.begin_move(0, GridPos { column: 0, key: 60 }));
        assert_eq!(
            rack.drag_to(GridPos { column: 4, key: 62 }),
            Some(note(first, 960, 240, 62, 100))
        );
        let before = edit_state(&rack);
        transport.fail_start = true;
        assert_eq!(
            rack.finish_drag(&mut transport),
            Err(QUEUE_FULL.to_string())
        );
        assert_eq!(
            edit_state(&rack),
            before,
            "refused move restores pattern/history/steps/selection"
        );
        assert!(
            rack.piano().drag().is_none(),
            "a refused commit still ends the gesture"
        );
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(transport.starts.len(), 1, "no refused plan is recorded");
        assert!(rack.is_active());
        transport.fail_start = false;
        // Retry succeeds; one undo returns to the baseline schedule.
        assert!(rack.begin_move(0, GridPos { column: 0, key: 60 }));
        rack.drag_to(GridPos { column: 4, key: 62 });
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 960, 240, 62, 100)
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[4, 8, 12]));
        assert_eq!(transport.starts.len(), 2);
        // Note 0 moved onto tick 960 next to the default step-5 note (key 60):
        // both trigger at frame 24 000, moved key 62 first, and nothing fires at 0.
        assert_eq!(
            channel_ons(&transport.starts[1], first),
            vec![
                (24_000, 62, 100),
                (24_000, 60, 100),
                (48_000, 60, 100),
                (72_000, 60, 100),
            ]
        );
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(
            transport.starts[2].events(),
            transport.starts[0].events(),
            "undo of the accepted move restores the original plan"
        );

        // (b) Velocity gesture refused: the note stays selected and unchanged.
        assert!(rack.select_note(0));
        transport.fail_start = true;
        let before = edit_state(&rack);
        assert_eq!(
            rack.set_selected_velocity(50, &mut transport),
            Err(QUEUE_FULL.to_string())
        );
        assert_eq!(edit_state(&rack), before);
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 0, 240, 60, 100))),
            "selection survives a refused velocity edit"
        );
        assert!(
            rack.piano().velocity_draft.is_none(),
            "the velocity draft is cleared on refusal"
        );
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(transport.starts.len(), 3);
        assert!(rack.is_active());
        transport.fail_start = false;
        assert_eq!(rack.set_selected_velocity(50, &mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 240, 60, 50)
        );
        assert_eq!(transport.starts.len(), 4);
        assert_eq!(note_ons(&transport.starts[3])[0], (0, first, 60, 50));
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(transport.starts.len(), 5);
        assert!(rack.is_active());

        // (c) Add refused, then remove refused: both keep the accepted state.
        transport.fail_start = true;
        let before = edit_state(&rack);
        assert_eq!(
            rack.add_note(2, 64, &mut transport),
            Err(QUEUE_FULL.to_string())
        );
        assert_eq!(edit_state(&rack), before);
        assert_eq!(rack.selected_note(), None);
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert!(!rack.can_undo());
        assert_eq!(transport.starts.len(), 5);
        transport.fail_start = false;
        let idx = rack.add_note(2, 64, &mut transport).unwrap();
        assert_eq!(idx, 4);
        let after_add = rack.pattern().unwrap().clone();
        assert_eq!(after_add.notes[4], note(first, 480, 240, 64, 100));
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 2, 4, 8, 12]));
        assert_eq!(
            rack.selected_note(),
            Some((4, note(first, 480, 240, 64, 100)))
        );
        assert_eq!(transport.starts.len(), 6);
        assert_eq!(
            channel_ons(transport.starts.last().unwrap(), first),
            vec![
                (0, 60, 100),
                (12_000, 64, 100),
                (24_000, 60, 100),
                (48_000, 60, 100),
                (72_000, 60, 100),
            ]
        );
        transport.fail_start = true;
        let before = edit_state(&rack);
        assert_eq!(
            rack.remove_selected_note(&mut transport),
            Err(QUEUE_FULL.to_string())
        );
        assert_eq!(edit_state(&rack), before);
        assert_eq!(
            rack.selected_note(),
            Some((4, note(first, 480, 240, 64, 100))),
            "selection survives a refused remove"
        );
        assert_eq!(rack.pattern().unwrap(), &after_add);
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 2, 4, 8, 12]));
        assert_eq!(transport.starts.len(), 6);
        assert!(rack.is_active());
        transport.fail_start = false;
        assert_eq!(rack.remove_selected_note(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(rack.selected_note(), None);
        assert_eq!(transport.starts.len(), 7);
        assert_eq!(transport.starts[6].events(), transport.starts[0].events());

        // (d) Toggle refused: pattern, history and step cache roll back; after
        // the queue drains the toggle succeeds and active undo removes it again.
        transport.fail_start = true;
        let before = edit_state(&rack);
        assert_eq!(
            rack.toggle_step(first, 1, &mut transport),
            Err(QUEUE_FULL.to_string())
        );
        assert_eq!(edit_state(&rack), before);
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert!(
            rack.can_undo() && !rack.can_redo(),
            "earlier accepted edits remain undoable; the refused toggle consumes nothing"
        );
        assert_eq!(transport.starts.len(), 7);
        assert!(rack.is_active());
        transport.fail_start = false;
        rack.toggle_step(first, 1, &mut transport).unwrap();
        assert_eq!(rack.pattern().unwrap().notes.len(), 5);
        assert_eq!(
            rack.pattern().unwrap().notes[4],
            note(first, 240, 240, 60, 100)
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 1, 4, 8, 12]));
        assert_eq!(transport.starts.len(), 8);
        assert_eq!(
            channel_ons(transport.starts.last().unwrap(), first),
            vec![
                (0, 60, 100),
                (6_000, 60, 100),
                (24_000, 60, 100),
                (48_000, 60, 100),
                (72_000, 60, 100),
            ]
        );
        assert!(rack.can_undo() && !rack.can_redo());
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &baseline);
        assert_eq!(rack.rows[0].steps, DEFAULT_STEPS);
        assert_eq!(rack.selected_note(), None);
        assert!(
            rack.can_undo() && rack.can_redo(),
            "undoing the toggle returns to baseline with earlier edits still undoable"
        );
        assert_eq!(transport.starts.len(), 9);
        assert_eq!(transport.starts[8].events(), transport.starts[0].events());
        assert_eq!(transport.stops, 0);
        assert!(rack.is_active());
    }

    #[test]
    fn r4_stopped_edits_stay_local_and_start_compiles_the_edited_pattern() {
        let (mut rack, mut transport, first) = single_channel_rack();

        // Resize note 0 to two steps (480 ticks).
        assert_eq!(rack.add_note(0, 60, &mut transport).unwrap(), 0);
        assert!(rack.begin_resize(0, GridPos { column: 0, key: 60 }));
        assert_eq!(
            rack.drag_to(GridPos { column: 1, key: 60 }),
            Some(note(first, 0, 480, 60, 100))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        // Add a second note at step 5, re-voice it to 77, then move it one
        // column right and two semitones up (ticks 1200, key 69).
        assert_eq!(rack.add_note(4, 67, &mut transport).unwrap(), 1);
        assert_eq!(rack.set_selected_velocity(77, &mut transport), Ok(true));
        assert!(rack.begin_move(1, GridPos { column: 4, key: 67 }));
        assert_eq!(
            rack.drag_to(GridPos { column: 5, key: 69 }),
            Some(note(first, 1_200, 240, 69, 77))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        // Add then delete a third note: it must not survive to start().
        let third = rack.add_note(8, 50, &mut transport).unwrap();
        assert_eq!(third, 2);
        assert_eq!(rack.remove_selected_note(&mut transport), Ok(true));
        // Toggle step 8 on then undo it while stopped.
        rack.toggle_step(first, 7, &mut transport).unwrap();
        assert_eq!(rack.pattern().unwrap().notes.len(), 3);
        assert_eq!(rack.undo(&mut transport), Ok(true));

        // Every edit above stayed local: no plan, no stop, loop still stopped.
        assert!(transport.starts.is_empty(), "stopped edits send no plan");
        assert_eq!(transport.stops, 0);
        assert!(!rack.is_active());
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![(first, 0, 480, 60, 100), (first, 1_200, 240, 69, 77),]
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 5]));
        assert!(rack.can_undo() && rack.can_redo());

        // Start compiles the edited project Pattern (not the R3 row cache).
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);
        let plan = &transport.starts[0];
        assert_eq!(plan.frames(), 96_000);
        assert_eq!(
            plan.events(),
            Plan::compile(rack.pattern().unwrap(), 120.0, 48_000)
                .unwrap()
                .events()
        );
        assert_eq!(
            note_ons(plan),
            vec![(0, first, 60, 100), (30_000, first, 69, 77),],
            "note 0: ticks 0..480; note 1: ticks 1200..1440 at key 69, velocity 77"
        );
        assert_eq!(
            note_offs(plan),
            vec![(12_000, first, 60), (36_000, first, 69),]
        );
        // The old row-only helper would emit key 60 / velocity 100 / length 240
        // at ticks 0 and 1200, so production clearly did not use it.
        let legacy = compile_plan(rack.rows(), 120.0, 48_000).unwrap();
        assert_ne!(plan.events(), legacy.events());
        assert_eq!(legacy.events().len(), 4, "legacy helper: two default notes");
    }

    #[test]
    fn r4_resizing_an_imported_off_grid_note_snaps_to_the_sixteenth_grid() {
        let (mut rack, mut transport, first) = single_channel_rack();
        // ABC `c/4` at the default L:1/8 is 120 ticks; the pattern is 360
        // ticks long with notes at ticks 0 and 240, both 120 ticks long.
        assert_eq!(rack.apply_abc("K:C\nc/4 z/4 c/4", &mut transport), Ok(true));
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![(first, 0, 120, 72, 96), (first, 240, 120, 72, 96),]
        );
        assert_eq!(
            rack.pattern().unwrap().length,
            3_840,
            "pattern length is not shrunk"
        );
        assert_eq!(
            rack.rows[0].steps,
            steps_with(&[0, 1]),
            "step 1: tick 240 starts the second note"
        );
        rack.history.clear();
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(
            note_ons(&transport.starts[0]),
            vec![(0, first, 72, 96), (6_000, first, 72, 96)]
        );
        assert_eq!(
            note_offs(&transport.starts[0]),
            vec![(3_000, first, 72), (9_000, first, 72)]
        );

        // Drag the first note's right edge +1 column: 120 + 240 = 360 is not a
        // step multiple; the real gesture must land on the grid (480), never 360.
        assert!(rack.begin_resize(0, GridPos { column: 0, key: 72 }));
        assert_eq!(
            rack.drag_to(GridPos { column: 1, key: 72 }),
            Some(note(first, 0, 480, 72, 96))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes,
            vec![note(first, 0, 480, 72, 96), note(first, 240, 120, 72, 96),]
        );
        assert_eq!(transport.starts.len(), 2);
        let after_grow = &transport.starts[1];
        assert_eq!(
            note_ons(after_grow),
            vec![(0, first, 72, 96), (6_000, first, 72, 96)]
        );
        assert_eq!(
            note_offs(after_grow),
            vec![(9_000, first, 72), (12_000, first, 72)],
            "480-tick note ends at frame 12 000 instead of off-grid 9 000"
        );
        // One undo restores the imported 120-tick lengths and the original plan.
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![(first, 0, 120, 72, 96), (first, 240, 120, 72, 96)]
        );
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(transport.starts[2].events(), transport.starts[0].events());

        // Dragging the right edge left below one step clamps to the 240 minimum.
        assert!(rack.begin_resize(0, GridPos { column: 0, key: 72 }));
        assert_eq!(
            rack.drag_to(GridPos {
                column: -3,
                key: 72
            }),
            Some(note(first, 0, 240, 72, 96))
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[0],
            note(first, 0, 240, 72, 96)
        );
        assert_eq!(transport.starts.len(), 4);
        assert_eq!(
            note_offs(transport.starts.last().unwrap()),
            vec![(6_000, first, 72), (9_000, first, 72)]
        );
        // A zero-column click on the off-grid note stays a no-op (length 120).
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(
            rack.pattern().unwrap().notes[1],
            note(first, 240, 120, 72, 96)
        );
        // Pressing the note selects it (begin_resize), so snapshot after that:
        // the no-op gesture must not change the Pattern, history or steps.
        assert!(rack.begin_resize(1, GridPos { column: 1, key: 72 }));
        let idle = edit_state(&rack);
        let starts = transport.starts.len();
        assert_eq!(
            rack.drag_to(GridPos { column: 1, key: 72 }),
            Some(note(first, 240, 120, 72, 96)),
            "no horizontal delta never re-snaps an imported off-grid length"
        );
        assert_eq!(rack.finish_drag(&mut transport), Ok(false));
        assert_eq!(edit_state(&rack), idle);
        assert_eq!(transport.starts.len(), starts);
    }

    #[test]
    fn r4_abc_import_merges_into_the_same_pattern_and_is_one_undo_step() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_channel("Lead.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert_eq!(rack.selected_channel(), Some(first));
        assert_eq!(rack.add_note(0, 72, &mut transport).unwrap(), 0);
        assert!(rack.select_channel(second));
        assert_eq!(rack.add_note(4, 36, &mut transport).unwrap(), 1);
        assert_eq!(rack.set_selected_velocity(80, &mut transport), Ok(true));
        assert!(rack.select_channel(first));
        rack.history.clear();
        let pattern_id = rack.pattern_id;
        let before_import = rack.pattern().unwrap().clone();
        assert_eq!(before_import.name, "Паттерн 1");
        assert_eq!(before_import.length, 3_840);
        assert_eq!(
            pattern_rows(&before_import),
            vec![(first, 0, 240, 72, 100), (second, 960, 240, 36, 80),]
        );
        assert!(before_import.chords.is_empty());
        assert!(!rack.can_undo(), "clean slate for counting undo steps");
        assert!(transport.starts.is_empty());

        // Supported architecture example: C major, 4/4, L:1/8, "C"[CEG]2 z2 c/2 c3/2 G2.
        assert_eq!(rack.apply_abc(ARCH_ABC, &mut transport), Ok(true));

        // Still the SAME Pattern object: one PatternId, same name and length,
        // no second Pattern was created anywhere in the project.
        assert_eq!(rack.pattern_id, pattern_id);
        assert_eq!(rack.pattern_id, PatternId(1));
        assert_eq!(
            rack.project.patterns.keys().copied().collect::<Vec<_>>(),
            vec![PatternId(1)]
        );
        assert_eq!(rack.project.patterns.len(), 1);
        let merged = rack.pattern().unwrap();
        assert_eq!(merged.name, "Паттерн 1");
        assert_eq!(
            merged.length, 3_840,
            "a shorter score never shrinks the pattern"
        );
        assert_eq!(merged.chords, vec![(0, "C".to_string())]);
        // Selected-channel notes are replaced by the six imported notes (in
        // imported order); the other channel's note keeps its fields and comes
        // first, as PatternEdit::ImportChannel retains other channels in place.
        assert_eq!(
            pattern_rows(merged),
            vec![
                (second, 960, 240, 36, 80),
                (first, 0, 960, 60, 96),
                (first, 0, 960, 64, 96),
                (first, 0, 960, 67, 96),
                (first, 1_920, 240, 72, 96),
                (first, 2_160, 720, 72, 96),
                (first, 2_880, 960, 67, 96),
            ],
            "the old (first, 0, 240, 72, 100) note is gone; other channels are kept"
        );
        // Steps resynchronise from the merged Pattern notes: first channel has
        // notes starting at ticks 0, 1920, 2160, 2880 -> steps 1, 9, 10, 13.
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 8, 9, 12]));
        assert_eq!(
            rack.rows[1].steps,
            steps_with(&[4]),
            "the bass note at tick 960 keeps step 5 on"
        );
        assert_eq!(rack.enabled_steps(), 5);
        assert_eq!(rack.selected_channel(), Some(first));
        assert_eq!(rack.selected_note(), None);
        assert!(
            rack.can_undo() && !rack.can_redo(),
            "import is one undoable command"
        );
        assert!(
            rack.piano()
                .import_message()
                .is_some_and(|message| message.contains("Импортировано"))
        );
        assert!(transport.starts.is_empty(), "stopped import stays local");

        // Starting the loop compiles the merged Pattern; the imported 96-velocity
        // notes and the other channel's note produce the expected frame schedule.
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);
        let imported_plan = &transport.starts[0];
        assert_eq!(imported_plan.frames(), 96_000);
        assert_eq!(
            note_ons(imported_plan),
            vec![
                (0, first, 60, 96),
                (0, first, 64, 96),
                (0, first, 67, 96),
                (24_000, second, 36, 80),
                (48_000, first, 72, 96),
                (54_000, first, 72, 96),
                (72_000, first, 67, 96),
            ]
        );
        assert_eq!(
            note_offs(imported_plan),
            vec![
                (24_000, first, 60),
                (24_000, first, 64),
                (24_000, first, 67),
                (30_000, second, 36),
                (54_000, first, 72),
                (72_000, first, 72),
                (96_000, first, 67),
            ]
        );
        assert_eq!(
            imported_plan.events(),
            Plan::compile(rack.pattern().unwrap(), 120.0, 48_000)
                .unwrap()
                .events()
        );

        // ONE undo restores the exact pre-import Pattern (notes and chords, both
        // channels) and sends the previous schedule; redo replays the merge.
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &before_import);
        assert!(rack.pattern().unwrap().chords.is_empty());
        assert_eq!(rack.rows[0].steps, steps_with(&[0]));
        assert_eq!(rack.rows[1].steps, steps_with(&[4]));
        assert_eq!(rack.selected_note(), None);
        assert!(
            !rack.can_undo() && rack.can_redo(),
            "the import was a single undo step"
        );
        assert_eq!(transport.starts.len(), 2);
        let undone_plan = &transport.starts[1];
        assert_eq!(
            note_ons(undone_plan),
            vec![(0, first, 72, 100), (24_000, second, 36, 80)]
        );
        assert_eq!(
            note_offs(undone_plan),
            vec![(6_000, first, 72), (30_000, second, 36)]
        );
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            pattern_rows(&before_import)
                .into_iter()
                .filter(|(channel, _, _, _, _)| *channel == second)
                .chain(vec![
                    (first, 0, 960, 60, 96),
                    (first, 0, 960, 64, 96),
                    (first, 0, 960, 67, 96),
                    (first, 1_920, 240, 72, 96),
                    (first, 2_160, 720, 72, 96),
                    (first, 2_880, 960, 67, 96),
                ])
                .collect::<Vec<_>>()
        );
        assert_eq!(rack.pattern().unwrap().chords, vec![(0, "C".to_string())]);
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 8, 9, 12]));
        assert_eq!(rack.selected_note(), None);
        assert!(!rack.can_redo());
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(transport.starts[2].events(), transport.starts[0].events());
        assert_eq!(rack.project.patterns.len(), 1);

        // Importing the identical score again is a no-op: no history entry, no
        // duplicate chords and no plan replacement.
        let history_before = rack.history.clone();
        assert_eq!(rack.apply_abc(ARCH_ABC, &mut transport), Ok(false));
        assert_eq!(rack.history, history_before);
        assert_eq!(rack.pattern().unwrap().chords, vec![(0, "C".to_string())]);
        assert_eq!(transport.starts.len(), 3);
        assert!(
            rack.piano()
                .import_message()
                .is_some_and(|message| message.contains("не изменил"))
        );
    }

    #[test]
    fn r4_abc_import_while_active_sends_a_replacement_and_rolls_back_on_refusal() {
        let (mut rack, mut transport, first) = single_channel_rack();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert!(rack.select_channel(first));
        assert_eq!(rack.add_note(0, 72, &mut transport).unwrap(), 0);
        assert!(rack.select_channel(second));
        assert_eq!(rack.add_note(4, 36, &mut transport).unwrap(), 1);
        assert_eq!(rack.set_selected_velocity(80, &mut transport), Ok(true));
        assert!(rack.select_channel(first));
        rack.history.clear();
        rack.start(&mut transport).unwrap();
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(
            note_ons(&transport.starts[0]),
            vec![(0, first, 72, 100), (24_000, second, 36, 80)]
        );

        // A shorter supported score (1920 ticks < 3840) is accepted while active.
        assert_eq!(rack.apply_abc("K:C\nC2 D2", &mut transport), Ok(true));
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![
                (second, 960, 240, 36, 80),
                (first, 0, 960, 60, 96),
                (first, 960, 960, 62, 96),
            ]
        );
        assert_eq!(rack.pattern().unwrap().length, 3_840);
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 4]));
        assert_eq!(rack.rows[1].steps, steps_with(&[4]));
        assert!(rack.can_undo() && rack.is_active());
        assert_eq!(transport.starts.len(), 2);
        let replacement = &transport.starts[1];
        assert_eq!(
            note_ons(replacement),
            vec![
                (0, first, 60, 96),
                (24_000, second, 36, 80),
                (24_000, first, 62, 96),
            ],
            "replacement plan replaces the selected channel's notes and keeps the bass"
        );
        assert_eq!(
            note_offs(replacement),
            vec![
                (24_000, first, 60),
                (30_000, second, 36),
                (48_000, first, 62),
            ]
        );
        assert_eq!(
            replacement.events(),
            Plan::compile(rack.pattern().unwrap(), 120.0, 48_000)
                .unwrap()
                .events()
        );

        // Refused active import: the valid score is rolled back completely.
        let before = edit_state(&rack);
        transport.fail_start = true;
        let err = rack.apply_abc("K:C\nE2 F2", &mut transport).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert_eq!(edit_state(&rack), before);
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![
                (second, 960, 240, 36, 80),
                (first, 0, 960, 60, 96),
                (first, 960, 960, 62, 96),
            ]
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 4]));
        assert!(
            rack.can_undo() && !rack.can_redo(),
            "history is not consumed by the refusal"
        );
        assert!(rack.is_active());
        assert_eq!(transport.starts.len(), 2);
        assert!(
            rack.piano()
                .import_message()
                .is_some_and(|message| message.contains("Очередь")),
            "the refusal reason is shown in the import footer"
        );
        // The earlier accepted import is still undoable after the failed one.
        transport.fail_start = false;
        assert_eq!(rack.apply_abc("K:C\nE2 F2", &mut transport), Ok(true));
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![
                (second, 960, 240, 36, 80),
                (first, 0, 960, 64, 96),
                (first, 960, 960, 65, 96),
            ]
        );
        assert_eq!(
            note_ons(&transport.starts[2]),
            vec![
                (0, first, 64, 96),
                (24_000, second, 36, 80),
                (24_000, first, 65, 96),
            ]
        );
        // Active undo restores the C2 D2 state and replaces the plan again.
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![
                (second, 960, 240, 36, 80),
                (first, 0, 960, 60, 96),
                (first, 960, 960, 62, 96),
            ]
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 4]));
        assert_eq!(transport.starts.len(), 4);
        assert_eq!(transport.starts[3].events(), transport.starts[1].events());
        assert!(rack.can_undo() && rack.can_redo());
    }

    #[test]
    fn r4_abc_import_preserves_existing_chords_and_other_channels() {
        let (mut rack, mut transport, first) = single_channel_rack();
        let second = rack
            .add_channel("Bass.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        assert!(rack.select_channel(second));
        assert_eq!(rack.add_note(2, 48, &mut transport).unwrap(), 0);
        assert!(rack.select_channel(first));
        rack.history.clear();
        let original = rack.pattern().unwrap().clone();
        assert_eq!(pattern_rows(&original), vec![(second, 480, 240, 48, 100)]);

        // First import adds the "C" chord annotation.
        assert_eq!(rack.apply_abc(ARCH_ABC, &mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap().chords, vec![(0, "C".to_string())]);
        let after_first = rack.pattern().unwrap().clone();
        assert!(rack.can_undo());

        // Second import: A minor score with chords "Am" at 0 and "C" at 960.
        // Replaces only the first channel's notes, keeps the bass note, keeps
        // the existing (0, "C") and appends the new unique chord pairs in order.
        assert_eq!(
            rack.apply_abc("K:Am\n\"Am\"A2 \"C\"c2", &mut transport),
            Ok(true)
        );
        let merged = rack.pattern().unwrap().clone();
        assert_eq!(merged.name, "Паттерн 1");
        assert_eq!(
            merged.length, 3_840,
            "1920-tick score fits in the 3840-tick pattern"
        );
        assert_eq!(
            pattern_rows(&merged),
            vec![
                (second, 480, 240, 48, 100),
                (first, 0, 960, 69, 96),
                (first, 960, 960, 72, 96),
            ]
        );
        assert_eq!(
            merged.chords,
            vec![
                (0, "C".to_string()),
                (0, "Am".to_string()),
                (960, "C".to_string()),
            ],
            "existing chord kept; new unique pairs appended once in first-seen order"
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 4]));
        assert_eq!(rack.rows[1].steps, steps_with(&[2]));
        assert_eq!(rack.project.patterns.len(), 1);
        assert!(transport.starts.is_empty());

        // Identical re-import is a no-op: no duplicate chord, no history entry.
        let history_before = rack.history.clone();
        assert_eq!(
            rack.apply_abc("K:Am\n\"Am\"A2 \"C\"c2", &mut transport),
            Ok(false)
        );
        assert_eq!(rack.history, history_before);
        assert_eq!(rack.pattern().unwrap().chords.len(), 3);
        assert_eq!(pattern_rows(rack.pattern().unwrap()), pattern_rows(&merged));

        // Undo restores the prior chord set/notes step by step; redo replays.
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &after_first);
        assert_eq!(rack.pattern().unwrap().chords, vec![(0, "C".to_string())]);
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &original);
        assert!(rack.pattern().unwrap().chords.is_empty());
        assert_eq!(rack.rows[0].steps, [false; STEP_COUNT]);
        assert_eq!(rack.rows[1].steps, steps_with(&[2]));
        assert!(!rack.can_undo() && rack.can_redo());
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(rack.redo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap().chords.len(), 3);
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 4]));
        assert!(
            transport.starts.is_empty(),
            "stopped ABC edits/undo/redo send no plan"
        );
    }

    #[test]
    fn r4_abc_import_rejects_unsupported_or_too_long_scores_without_side_effects() {
        let (mut rack, mut transport, first) = single_channel_rack();
        assert_eq!(rack.add_note(0, 60, &mut transport).unwrap(), 0);
        rack.history.clear();
        rack.piano_mut().import_open = true;
        rack.piano_mut().import_text = "K:C\nC".into();
        let before = edit_state(&rack);
        let starts = transport.starts.len();

        // Unsupported / malformed / empty scores: clear error, zero mutation.
        let rejected = [
            "K:G\nF",                           // unsupported key
            "K:C\n(3DEF",                       // triole
            "K:C\n[CE",                         // malformed chord
            "",                                 // empty text
            "   \n\n",                          // whitespace only
            "K:C\nC/0",                         // zero divisor
            "K:C\nC-D",                         // tie/unsupported token
            "K:C\nC/7",                         // duration between ticks
            "K:C\nC99999999999999999999999999", // length overflow
        ];
        for bad in rejected {
            let err = rack.apply_abc(bad, &mut transport).unwrap_err();
            assert!(!err.is_empty(), "clear message for {bad:?}");
            assert_eq!(
                edit_state(&rack),
                before,
                "rejected score {bad:?} must not mutate anything"
            );
            assert!(
                rack.piano().import_message().is_some(),
                "panel shows the error for {bad:?}"
            );
            assert!(
                rack.piano().import_open(),
                "editor stays open for correction"
            );
            assert_eq!(
                rack.piano().import_text,
                "K:C\nC",
                "the user's text is not touched"
            );
            assert!(!rack.can_undo() && !rack.can_redo());
            assert!(transport.starts.is_empty());
        }
        assert_eq!(rack.pattern().unwrap().chords.len(), 0);

        // Longer than the bar: 9 eighth notes = 4320 ticks > 3840. Rejected by
        // the UI length check with a clear message; nothing is truncated/merged.
        let too_long = format!("K:C\n{}", "C".repeat(9));
        let err = rack.apply_abc(&too_long, &mut transport).unwrap_err();
        assert!(err.contains("не помещается"), "unexpected error: {err}");
        assert!(
            err.contains("4320") && err.contains("3840"),
            "unexpected error: {err}"
        );
        assert_eq!(edit_state(&rack), before);
        assert_eq!(rack.pattern().unwrap().chords.len(), 0);
        assert!(transport.starts.is_empty());

        // Exactly one bar (8 eighth notes = 3840 ticks) is allowed.
        let exact = format!("K:C\n{}", "C".repeat(8));
        assert_eq!(rack.apply_abc(&exact, &mut transport), Ok(true));
        let expected_exact: Vec<Note> = (0..8)
            .map(|index| note(first, index * 480, 480, 60, 96))
            .collect();
        assert_eq!(rack.pattern().unwrap().notes, expected_exact);
        assert_eq!(rack.pattern().unwrap().length, 3_840);
        assert_eq!(rack.pattern().unwrap().chords.len(), 0);
        assert_eq!(
            rack.rows[0].steps,
            steps_with(&[0, 2, 4, 6, 8, 10, 12, 14]),
            "eighth-note starts at 480 ticks -> every second 1/16 step"
        );
        assert!(
            rack.piano()
                .import_message()
                .is_some_and(|message| message.contains("Импортировано"))
        );
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &before.pattern);

        // A shorter supported score is accepted and does not shrink the pattern.
        assert_eq!(rack.apply_abc("K:C\nC2 D2", &mut transport), Ok(true));
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![(first, 0, 960, 60, 96), (first, 960, 960, 62, 96)]
        );
        assert_eq!(rack.pattern().unwrap().length, 3_840);
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 4]));
        assert_eq!(rack.undo(&mut transport), Ok(true));
        assert_eq!(rack.pattern().unwrap(), &before.pattern);

        // No selected channel: rejected before parsing, nothing changed.
        let mut empty = ChannelRack::default();
        let mut empty_transport = FakeTransport::new(48_000);
        let before_empty = edit_state(&empty);
        let err = empty.apply_abc(ARCH_ABC, &mut empty_transport).unwrap_err();
        assert!(err.contains("выберите канал"), "unexpected error: {err}");
        assert_eq!(edit_state(&empty), before_empty);
        assert!(empty.piano().import_message().is_some());
        assert_eq!(empty.project.patterns.len(), 1);
        assert!(empty_transport.starts.is_empty());
        assert_eq!(transport.starts.len(), starts);
    }

    #[test]
    fn r4_removing_channels_cleans_pattern_notes_history_and_piano_state() {
        let mut rack = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let first = rack
            .add_channel("First.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        let second = rack
            .add_channel("Second.wav".into(), tone_clip(2_000), &mut transport)
            .unwrap();
        let third = rack
            .add_channel("Third.wav".into(), tone_clip(3_000), &mut transport)
            .unwrap();
        assert_eq!(rack.selected_channel(), Some(first));
        // First channel: C2 D2 with a "C" chord annotation (notes 960/960).
        assert_eq!(rack.apply_abc("K:C\n\"C\"C2 D2", &mut transport), Ok(true));
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 4]));
        assert!(rack.select_channel(third));
        rack.add_note(2, 64, &mut transport).unwrap();
        rack.add_note(8, 67, &mut transport).unwrap();
        assert!(rack.select_note(3));
        rack.piano_mut().import_open = true;
        rack.piano_mut().import_text = "K:C\nC".into();
        rack.piano_mut().import_message = Some("старое сообщение".into());
        assert!(rack.can_undo());
        let racks_before = transport.racks.len();

        // (a) Remove a non-selected channel: selection stays, the removed
        // channel's notes vanish, history and note selection clear, import
        // open/text survive.
        rack.remove_channel(second, &mut transport).unwrap();
        assert_eq!(rack.len(), 2);
        assert_eq!(
            rack.rows.iter().map(|row| row.channel).collect::<Vec<_>>(),
            vec![first, third]
        );
        assert_eq!(
            rack.selected_channel(),
            Some(third),
            "removing another channel keeps the Piano Roll target"
        );
        assert!(rack.selected_note().is_none());
        assert!(!rack.can_undo() && !rack.can_redo());
        assert_eq!(transport.racks.len(), racks_before + 1);
        assert_eq!(transport.last_rack().len(), 2);
        assert_eq!(rack.rows[1].steps, steps_with(&[2, 8]));
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 4]));
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![
                (first, 0, 960, 60, 96),
                (first, 960, 960, 62, 96),
                (third, 480, 240, 64, 100),
                (third, 1_920, 240, 67, 100),
            ]
        );
        assert_eq!(rack.pattern().unwrap().chords, vec![(0, "C".to_string())]);
        assert!(rack.piano().import_open());
        assert_eq!(rack.piano().import_text, "K:C\nC");
        assert!(
            rack.piano().import_message().is_none(),
            "stale import message is cleared with note state"
        );

        // (b) Remove the selected channel while another remains: the first
        // remaining row is selected, its notes (and chords) are kept, and the
        // removed channel's notes are stripped from the same Pattern.
        rack.add_note(4, 70, &mut transport).unwrap();
        assert!(rack.select_note(4));
        assert!(rack.can_undo());
        rack.remove_channel(third, &mut transport).unwrap();
        assert_eq!(
            rack.rows.iter().map(|row| row.channel).collect::<Vec<_>>(),
            vec![first]
        );
        assert_eq!(
            rack.selected_channel(),
            Some(first),
            "removing the selected channel selects the first remaining row"
        );
        assert_eq!(rack.selected_label().as_deref(), Some("1. First.wav"));
        assert!(rack.selected_note().is_none());
        assert!(!rack.can_undo() && !rack.can_redo());
        assert_eq!(
            pattern_rows(rack.pattern().unwrap()),
            vec![(first, 0, 960, 60, 96), (first, 960, 960, 62, 96),]
        );
        assert_eq!(
            rack.pattern().unwrap().chords,
            vec![(0, "C".to_string())],
            "chord annotations survive channel removal"
        );
        assert_eq!(rack.rows[0].steps, steps_with(&[0, 4]));
        assert!(
            rack.piano().scroll_to_note,
            "grid is asked to reveal the new channel"
        );
        assert!(
            rack.piano().import_open(),
            "import editor survives while a channel remains"
        );
        assert_eq!(rack.piano().import_text, "K:C\nC");

        // (c) Remove the last channel: the Pattern object stays (empty notes,
        // chord kept) and the Piano Roll closes and resets completely.
        rack.remove_channel(first, &mut transport).unwrap();
        assert!(rack.is_empty());
        assert_eq!(rack.selected_channel(), None);
        assert_eq!(rack.selected_label(), None);
        assert!(!rack.piano().import_open());
        assert!(rack.piano().import_text.is_empty());
        assert!(rack.piano().selected_note().is_none());
        assert!(rack.piano().drag().is_none());
        assert!(rack.piano().scroll_to_note);
        assert_eq!(
            rack.project.patterns.len(),
            1,
            "the Pattern object itself is kept"
        );
        let pattern = rack.pattern().unwrap();
        assert_eq!(pattern.name, "Паттерн 1");
        assert_eq!(pattern.length, 3_840);
        assert!(
            pattern.notes.is_empty(),
            "removed channels leave no dangling notes"
        );
        assert_eq!(pattern.chords, vec![(0, "C".to_string())]);
        assert!(
            rack.start(&mut transport).is_err(),
            "an empty rack cannot start"
        );
        assert!(!rack.is_active());

        // (d) A new channel after the empty rack reuses the lowest free
        // ChannelId, is selected and starts with a clean Piano Roll.
        let fresh = rack
            .add_channel("Fresh.wav".into(), tone_clip(4_000), &mut transport)
            .unwrap();
        assert_eq!(fresh, first, "ChannelId 1 is free again");
        assert_eq!(rack.selected_channel(), Some(fresh));
        assert!(rack.pattern().unwrap().notes.is_empty());
        assert_eq!(rack.rows[0].steps, [false; STEP_COUNT]);
        assert!(!rack.can_undo() && !rack.can_redo());
        assert!(rack.project.channels[&fresh].insert.is_none());

        // (e) Refused membership edits leave Pattern, history, selection and the
        // import editor untouched.
        rack.add_note(0, 60, &mut transport).unwrap();
        assert!(rack.select_note(0));
        rack.piano_mut().import_open = true;
        rack.piano_mut().import_text = "K:C\nC".into();
        let before = edit_state(&rack);
        let racks_before = transport.racks.len();
        transport.fail_set_rack = true;
        assert!(rack.remove_channel(fresh, &mut transport).is_err());
        assert_eq!(edit_state(&rack), before);
        assert!(rack.can_undo(), "history survives a refused remove");
        assert!(rack.piano().import_open());
        assert_eq!(rack.piano().import_text, "K:C\nC");
        assert_eq!(transport.racks.len(), racks_before);
        let err = rack
            .add_channel("Blocked.wav".into(), tone_clip(5_000), &mut transport)
            .unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert_eq!(edit_state(&rack), before);
        assert_eq!(rack.len(), 1);
        assert_eq!(transport.racks.len(), racks_before);
        assert_eq!(
            rack.pattern().unwrap().notes,
            vec![note(fresh, 0, 240, 60, 100)]
        );
    }

    #[test]
    fn r4_out_of_range_operations_are_safe_and_never_panic() {
        // Default rack: no channel, no notes. Every command is a safe no-op or
        // clear error; nothing is sent.
        let mut empty = ChannelRack::default();
        let mut transport = FakeTransport::new(48_000);
        let before = edit_state(&empty);
        assert!(
            empty
                .add_note(0, 60, &mut transport)
                .unwrap_err()
                .contains("выберите канал")
        );
        assert_eq!(empty.remove_selected_note(&mut transport), Ok(false));
        assert_eq!(empty.set_selected_velocity(80, &mut transport), Ok(false));
        assert!(!empty.begin_move(0, GridPos { column: 0, key: 60 }));
        assert!(!empty.begin_resize(0, GridPos { column: 0, key: 60 }));
        assert_eq!(empty.drag_to(GridPos { column: 2, key: 60 }), None);
        assert_eq!(empty.finish_drag(&mut transport), Ok(false));
        assert!(!empty.cancel_drag());
        assert_eq!(empty.undo(&mut transport), Ok(false));
        assert_eq!(empty.redo(&mut transport), Ok(false));
        assert!(!empty.select_note(0));
        assert!(!empty.select_channel(ChannelId(9)));
        assert!(empty.selected_channel_notes().is_empty());
        assert_eq!(
            empty.apply_abc(ARCH_ABC, &mut transport).unwrap_err(),
            "Импорт ABC: сначала выберите канал в Channel Rack"
        );
        assert_eq!(edit_state(&empty), before);
        assert!(transport.starts.is_empty());

        // One channel, one note, clean history.
        let (mut rack, mut transport, first) = single_channel_rack();
        assert_eq!(rack.add_note(0, 60, &mut transport).unwrap(), 0);
        rack.history.clear();
        let before = edit_state(&rack);
        let starts = transport.starts.len();

        // Out-of-range grid cell / key: rejected before any mutation.
        for (column, key) in [
            (piano_roll::GRID_COLUMNS, 60),
            (usize::MAX, 60),
            (0, 128),
            (0, 255),
        ] {
            let err = rack.add_note(column, key, &mut transport).unwrap_err();
            assert!(
                err.contains("вне сетки") || err.contains("Паттерн"),
                "unexpected error: {err}"
            );
            assert_eq!(edit_state(&rack), before);
        }

        // Out-of-range note indices for gestures and selection.
        assert!(!rack.begin_move(1, GridPos { column: 0, key: 60 }));
        assert!(!rack.begin_move(usize::MAX, GridPos::default()));
        assert!(!rack.begin_resize(1, GridPos::default()));
        assert_eq!(rack.drag_to(GridPos { column: 1, key: 60 }), None);
        assert_eq!(rack.finish_drag(&mut transport), Ok(false));
        assert!(!rack.cancel_drag());
        assert_eq!(
            rack.selected_note(),
            Some((0, note(first, 0, 240, 60, 100))),
            "invalid gesture targets never disturb the current selection"
        );
        assert!(!rack.select_note(999));
        assert!(!rack.select_note(usize::MAX));
        assert_eq!(rack.selected_note(), None);

        // Valid velocity with no selection is a no-op; invalid values are errors.
        let no_selection = edit_state(&rack);
        assert_eq!(rack.set_selected_velocity(80, &mut transport), Ok(false));
        for invalid in [0u8, 128, 255] {
            let err = rack
                .set_selected_velocity(invalid, &mut transport)
                .unwrap_err();
            assert!(err.contains("Velocity"), "unexpected error: {err}");
            assert_eq!(edit_state(&rack), no_selection);
            assert!(rack.piano().velocity_draft.is_none());
        }
        assert_eq!(rack.remove_selected_note(&mut transport), Ok(false));
        assert_eq!(edit_state(&rack), no_selection);
        assert_eq!(transport.starts.len(), starts);

        // A valid gesture on a valid note can still be cancelled safely.
        assert!(rack.begin_move(0, GridPos { column: 0, key: 60 }));
        assert_eq!(
            rack.drag_to(GridPos { column: 2, key: 60 }),
            Some(note(first, 480, 240, 60, 100))
        );
        assert!(rack.cancel_drag());
        assert_eq!(
            rack.pattern().unwrap().notes,
            vec![note(first, 0, 240, 60, 100)]
        );
        assert!(!rack.can_undo());
        assert_eq!(transport.starts.len(), starts);
        assert_eq!(rack.rows[0].steps, steps_with(&[0]));

        // If the Pattern has been removed externally, every command fails
        // gracefully (clear error or no-op) instead of panicking.
        assert!(rack.select_note(0));
        assert!(rack.begin_move(0, GridPos { column: 0, key: 60 }));
        rack.project.patterns.clear();
        assert!(rack.pattern().is_none());
        assert!(rack.selected_channel_notes().is_empty());
        assert_eq!(rack.selected_note(), None);
        assert!(!rack.select_note(0));
        assert!(!rack.begin_move(0, GridPos::default()));
        assert!(!rack.begin_resize(0, GridPos::default()));
        let err = rack.add_note(0, 60, &mut transport).unwrap_err();
        assert!(err.contains("Паттерн не найден"), "unexpected error: {err}");
        let err = rack.toggle_step(first, 0, &mut transport).unwrap_err();
        assert!(err.contains("Паттерн не найден"), "unexpected error: {err}");
        assert_eq!(
            rack.undo(&mut transport),
            Ok(false),
            "empty history stays a no-op"
        );
        assert_eq!(rack.redo(&mut transport), Ok(false));
        let err = rack.apply_abc(ARCH_ABC, &mut transport).unwrap_err();
        assert!(err.contains("паттерн не найден"), "unexpected error: {err}");
        let err = rack.start(&mut transport).unwrap_err();
        assert!(err.contains("Паттерн не найден"), "unexpected error: {err}");
        assert!(!rack.is_active());
        assert_eq!(rack.remove_selected_note(&mut transport), Ok(false));
        assert_eq!(rack.set_selected_velocity(80, &mut transport), Ok(false));
        assert!(transport.starts.is_empty());
        assert_eq!(transport.stops, 0);
    }
}
