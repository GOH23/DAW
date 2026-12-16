//! FL-style Channel Rack state for the studio window (R3).
//!
//! The rack owns the project channels that map to WAV sampler rows. Every row
//! keeps its own 16 step switches on the 1/16 grid derived from `PPQ`; the
//! combined one-bar [`Pattern`] lists notes for every enabled step on the
//! row's stable [`ChannelId`] and is compiled into an immutable engine [`Plan`]
//! on the control thread. Nothing here draws or touches the audio callback:
//! state edits go through [`RackTransport`], which the studio implements with
//! the real engine (`Option<AudioEngine>`) and the tests with a recording
//! double.
//!
//! Membership changes (adding/removing rows) are refused while the loop is
//! marked active, so the engine rack and the combined plan stay consistent:
//! stop the loop first. A row's insert button always calls
//! `Project::route_to_free_insert`; the project seeds four inserts while
//! [`audio_engine::MAX_RACK_CHANNELS`] allows eight channels, so the
//! `NoFreeInsert` path is reachable from the UI and is shown without changing
//! the project.

use crate::sequencer::{
    BAR_TICKS, BPM_DEFAULT, BPM_MAX, BPM_MIN, DEFAULT_STEPS, STEP_COUNT, STEP_TICKS,
};
use audio_engine::plan::Plan;
use audio_engine::{AudioEngine, Clip, MAX_RACK_CHANNELS, Rack};
use project_model::{AssetId, ChannelId, InsertId, Note, Pattern, Project, RouteError, Tick};

/// How many neutral mixer inserts the studio seeds at startup.
///
/// Four inserts keep the one-click assignment flow small while allowing up to
/// `MAX_RACK_CHANNELS` (8) rack rows: adding a fifth channel and pressing its
/// insert button reaches `RouteError::NoFreeInsert` in the real product UI.
pub const SEEDED_INSERTS: usize = 4;

const STEP_KEY: u8 = 60;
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
            None => Err("Нет аудиовыхода".into()),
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
/// `channel` is the stable `Project` [`ChannelId`] referenced by the combined
/// pattern's notes; `asset` identifies the sampler instrument and is unique
/// among live rows. `clip` is a cheap handle: cloning it shares the PCM buffer
/// with the snapshot sent to the engine.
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

/// Studio-side Channel Rack: the project channels, their 16-step rows, the
/// global loop tempo (kept in `Project::bpm`) and the local running flag.
///
/// `active` tracks the loop the last accepted command asked the engine to run;
/// a refused command leaves it unchanged. It is cleared without a command
/// when playback was stopped elsewhere (global Stop, Esc, MCP/CLI stop, lost
/// audio device or reconnect).
pub struct ChannelRack {
    project: Project,
    rows: Vec<RackRow>,
    active: bool,
    /// Monotonic serial used for the unique sampler `AssetId` and the row's
    /// display/project name. It only advances when a row is appended, so a
    /// refused add leaves no gap and ids stay unique among live rows.
    next_serial: u64,
}

impl Default for ChannelRack {
    fn default() -> Self {
        let mut project = Project::new(BPM_DEFAULT);
        for index in 1..=SEEDED_INSERTS {
            project.add_insert(format!("Insert {index}"));
        }
        Self {
            project,
            rows: Vec::new(),
            active: false,
            next_serial: 1,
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
            .channels
            .values()
            .filter(|channel| channel.insert.is_some())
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

    /// Add the first/only channel with the R2 default steps (1, 5, 9, 13).
    pub fn add_default_channel(
        &mut self,
        source: String,
        clip: Clip,
        transport: &mut dyn RackTransport,
    ) -> Result<ChannelId, String> {
        self.add_row(source, clip, DEFAULT_STEPS, transport)
    }

    /// Add another WAV sampler channel with all 16 steps off.
    pub fn add_channel(
        &mut self,
        source: String,
        clip: Clip,
        transport: &mut dyn RackTransport,
    ) -> Result<ChannelId, String> {
        self.add_row(source, clip, [false; STEP_COUNT], transport)
    }

    fn add_row(
        &mut self,
        source: String,
        clip: Clip,
        steps: [bool; STEP_COUNT],
        transport: &mut dyn RackTransport,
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
        match transport.set_rack(rack) {
            Ok(()) => {
                self.rows.push(RackRow {
                    channel,
                    asset: AssetId(serial),
                    name,
                    source,
                    clip,
                    steps,
                });
                self.next_serial += 1;
                Ok(channel)
            }
            Err(err) => {
                // Leave the project and the visible rows exactly as they were;
                // the engine keeps the previously accepted rack.
                let _ = self.project.remove_channel(channel);
                Err(err)
            }
        }
    }

    /// Remove a rack row: send the rack without it first, and only on `Ok`
    /// drop the project channel (freeing its insert for routing) and the row.
    /// The last channel may be removed; starting the loop then reports that a
    /// channel is required until one is added again.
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
        let _ = self.project.remove_channel(channel);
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

    /// Toggle one step of one row. While stopped this only edits the model;
    /// while active the combined plan is recompiled and sent as a replacement,
    /// and a refused command rolls just this toggle back.
    pub fn toggle_step(
        &mut self,
        channel: ChannelId,
        index: usize,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        if index >= STEP_COUNT {
            return Err(format!("Шаг вне диапазона 1–{STEP_COUNT}"));
        }
        let Some(row) = self.rows.iter_mut().find(|row| row.channel == channel) else {
            return Err("Канал не найден в стойке".into());
        };
        let previous = row.steps[index];
        row.steps[index] = !previous;
        if !self.active {
            return Ok(());
        }
        match self.try_send_current(transport) {
            Ok(()) => Ok(()),
            Err(err) => {
                if let Some(row) = self.rows.iter_mut().find(|row| row.channel == channel) {
                    row.steps[index] = previous;
                }
                Err(err)
            }
        }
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

    /// Compile the combined rack bar and start the loop from frame 0.
    ///
    /// Requires at least one rack channel and a usable output device; on any
    /// error the rack stays stopped and no plan is sent.
    pub fn start(&mut self, transport: &mut dyn RackTransport) -> Result<(), String> {
        if self.rows.is_empty() {
            return Err("Добавьте хотя бы один канал в стойку".into());
        }
        let Some(sample_rate) = transport.sample_rate() else {
            return Err("Нет аудиовыхода".into());
        };
        let plan = compile_plan(&self.rows, self.project.bpm, sample_rate)?;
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

    fn send_current(
        &self,
        transport: &mut dyn RackTransport,
        sample_rate: u32,
    ) -> Result<(), String> {
        let plan = compile_plan(&self.rows, self.project.bpm, sample_rate)?;
        transport.start_loop(plan)
    }

    fn try_send_current(&self, transport: &mut dyn RackTransport) -> Result<(), String> {
        let Some(sample_rate) = transport.sample_rate() else {
            return Err("Нет аудиовыхода".into());
        };
        self.send_current(transport, sample_rate)
    }
}

/// Build the combined one-bar [`Pattern`] for every rack row.
///
/// The pattern is always one 4/4 bar (`BAR_TICKS`). For each row in row order
/// and each enabled step `i` it adds a `STEP_TICKS`-long note on that row's
/// `ChannelId` at tick `i * STEP_TICKS`, key 60 and velocity 100. With no
/// enabled steps the result is a positive-length silent bar. Keeping row order
/// is what makes equal-frame `NoteOn`s deterministic (stable ordering after
/// `midi_utils::midi_events`): two channels enabled on the same step produce
/// two `NoteOn` events at the same absolute frame on distinct channel ids.
pub fn build_pattern(rows: &[RackRow]) -> Pattern {
    let mut notes = Vec::new();
    for row in rows {
        for (index, on) in row.steps.iter().enumerate() {
            if *on {
                notes.push(Note {
                    channel: row.channel,
                    start: index as Tick * STEP_TICKS,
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

/// Compile the combined rack pattern at `bpm` and `sample_rate` on the control
/// thread; the audio callback only ever receives the finished immutable plan.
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
    use project_model::Instrument;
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

    fn plan_frames(plan: &Plan) -> Vec<u64> {
        plan.events().iter().map(|event| event.frame).collect()
    }

    /// Channels of the `NoteOn` events at `frame`.
    ///
    /// `midi_utils` is not a direct dependency of `ui`, so the message kind is
    /// read through its stable `Debug` name. Independent expected frames are
    /// literals in each test; the helper only filters the compiled plan.
    fn note_on_channels_at(plan: &Plan, frame: u64) -> Vec<ChannelId> {
        plan.events()
            .iter()
            .filter(|event| {
                event.frame == frame && format!("{:?}", event.event.message).starts_with("NoteOn")
            })
            .map(|event| event.event.channel)
            .collect()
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
        assert!(rack.project.patterns.is_empty());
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

        // No enabled steps still yields a positive-length bar used as a silent loop.
        let silent = build_pattern(rack.rows());
        assert_eq!(silent.name, "Channel Rack · 4/4");
        assert_eq!(silent.length, BAR_TICKS);
        assert_eq!(silent.length, 3_840);
        assert!(silent.notes.is_empty());
        assert!(silent.chords.is_empty());
        let silent_plan = compile_plan(rack.rows(), 120.0, 48_000).unwrap();
        assert_eq!(silent_plan.frames(), 96_000);
        assert!(silent_plan.events().is_empty());

        // Row order then step order determines the note list.
        rack.rows[0].steps[0] = true;
        rack.rows[0].steps[15] = true;
        rack.rows[1].steps[3] = true;
        let pattern = build_pattern(rack.rows());
        let notes: Vec<(ChannelId, Tick, Tick, u8, u8)> = pattern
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
            .collect();
        assert_eq!(
            notes,
            vec![
                (first, 0, 240, 60, 100),
                (first, 3_600, 240, 60, 100),
                (second, 720, 240, 60, 100),
            ],
            "each enabled step is a 1/16 note at i * 240 ticks on its row's channel"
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
        rack.add_channel("Orbit.wav".into(), tone_clip(1_000), &mut transport)
            .unwrap();
        // Valid UI tempos/device rates where precomputing frames-per-tick
        // differs by one frame from Plan::compile's absolute formula.
        for (bpm, rate) in [(36.4, 11_025), (66.0, 11_025), (145.6, 44_100)] {
            for index in 1..STEP_COUNT {
                rack.rows[0].steps = [false; STEP_COUNT];
                rack.rows[0].steps[index] = true;
                let plan = compile_plan(rack.rows(), bpm, rate).unwrap();
                let boundary = plan.events().first().expect("one note").frame;
                assert_eq!(step_at(boundary - 1, bpm, rate), index - 1);
                assert_eq!(step_at(boundary, bpm, rate), index);
            }
        }
        assert_eq!(step_at(59_062, 36.4, 11_025), 12);
        assert_eq!(step_at(59_063, 36.4, 11_025), 13);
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
}
