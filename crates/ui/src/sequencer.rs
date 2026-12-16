//! One-bar 4/4 step sequencer state for the studio window (R2).
//!
//! The sequencer works on the 1/16 grid derived from the model's ticks per
//! quarter note ([`PPQ`]). Every enabled step schedules a one-shot trigger for
//! the current WAV on its 1/16 slot; the studio compiles a [`Plan`] off the
//! audio callback and hands it to the engine through the bounded command
//! queue. Step and tempo edits while the loop is running recompile and send a
//! replacement plan; if the queue refuses a command, the edit is rolled back
//! so the visible state keeps matching the plan the engine is actually
//! playing. Nothing in this module draws.

use audio_engine::AudioEngine;
use audio_engine::plan::Plan;
use project_model::{ChannelId, Note, PPQ, Pattern, Tick};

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
/// Channel id used for the current single WAV's trigger pattern.
pub const LOOP_CHANNEL: ChannelId = ChannelId(1);
/// Initial pattern: steps 1, 5, 9 and 13 (zero-based 0, 4, 8, 12) on.
pub const DEFAULT_STEPS: [bool; STEP_COUNT] = [
    true, false, false, false, true, false, false, false, true, false, false, false, true, false,
    false, false,
];

const STEP_KEY: u8 = 60;
const STEP_VELOCITY: u8 = 100;

/// Compile-time checks that the 1/16 grid and the bar are derived from `PPQ`.
const _: () = {
    assert!(PPQ.is_multiple_of(4));
    assert!(STEP_TICKS * STEP_COUNT as Tick == BAR_TICKS);
};

/// Sink for compiled loop plans: implemented by the audio engine and by test
/// doubles. Errors are user-visible messages (for example a full command
/// queue); the plan is dropped on the control thread.
pub trait LoopTransport {
    fn start_loop(&mut self, plan: Plan) -> Result<(), String>;
    fn stop_loop(&mut self) -> Result<(), String>;
}

/// The studio's engine handle, or no output device yet. With no engine, edits
/// are still kept in the model; starting a loop reports the missing output.
impl LoopTransport for Option<AudioEngine> {
    fn start_loop(&mut self, plan: Plan) -> Result<(), String> {
        match self {
            Some(engine) => engine.start_loop(plan).map_err(|err| err.to_string()),
            None => Err("Нет аудиовыхода".to_string()),
        }
    }

    fn stop_loop(&mut self) -> Result<(), String> {
        match self {
            Some(engine) => engine.stop_loop().map_err(|err| err.to_string()),
            None => Err("Нет аудиовыхода".to_string()),
        }
    }
}

/// Build the editable one-bar [`Pattern`] for the enabled steps.
///
/// The pattern is always one 4/4 bar (`4 * PPQ` ticks). Each enabled zero-based
/// step `i` is a note at tick `i * STEP_TICKS` with length `STEP_TICKS`, key 60
/// and velocity 100 on `channel`. No enabled steps yields a positive-length
/// pattern without notes (a silent bar).
pub fn build_pattern(enabled: &[bool; STEP_COUNT], channel: ChannelId) -> Pattern {
    let notes = enabled
        .iter()
        .enumerate()
        .filter(|(_, on)| **on)
        .map(|(index, _)| Note {
            channel,
            start: index as Tick * STEP_TICKS,
            length: STEP_TICKS,
            key: STEP_KEY,
            velocity: STEP_VELOCITY,
        })
        .collect();
    Pattern {
        name: "Цикл 4/4".into(),
        length: BAR_TICKS,
        notes,
        chords: Vec::new(),
    }
}

/// Compile the current step pattern and tempo into an immutable engine plan.
///
/// This runs on the control thread when the user starts the loop or edits it
/// while running; the audio callback only reads the finished plan.
pub fn compile_plan(
    enabled: &[bool; STEP_COUNT],
    bpm: f64,
    sample_rate: u32,
    channel: ChannelId,
) -> Result<Plan, String> {
    let pattern = build_pattern(enabled, channel);
    Plan::compile(&pattern, bpm, sample_rate).map_err(|err| format!("Ошибка плана цикла · {err:#}"))
}

/// Zero-based 1/16 step containing `position` frames into the bar for `bpm` and
/// `sample_rate`.
///
/// Step boundaries use the same absolute formula as [`Plan::compile`]:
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

/// Studio-side loop state shown by the 16 step switches, the BPM field and the
/// start/stop loop button. `active` tracks the loop the last accepted command
/// asked the engine to run; a refused command leaves it unchanged.
#[derive(Clone, Debug)]
pub struct Sequencer {
    enabled: [bool; STEP_COUNT],
    bpm: f64,
    active: bool,
}

impl Default for Sequencer {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_STEPS,
            bpm: BPM_DEFAULT,
            active: false,
        }
    }
}

impl Sequencer {
    pub fn enabled(&self) -> &[bool; STEP_COUNT] {
        &self.enabled
    }

    pub fn is_enabled(&self, index: usize) -> bool {
        self.enabled.get(index).copied().unwrap_or(false)
    }

    pub fn bpm(&self) -> f64 {
        self.bpm
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Clear only the local running flag without sending a command: used when
    /// playback was stopped elsewhere (global `Stop`, Esc, MCP stop, a lost
    /// audio device or reconnect). Never alters steps or tempo.
    pub fn stop_without_command(&mut self) {
        self.active = false;
    }

    /// Toggle a step. While the loop is running the updated pattern is
    /// compiled and sent to the engine; if that command is refused, the step
    /// is rolled back and the previously accepted plan keeps playing.
    pub fn toggle_step(
        &mut self,
        index: usize,
        transport: &mut dyn LoopTransport,
        sample_rate: u32,
    ) -> Result<(), String> {
        if index >= STEP_COUNT {
            return Err(format!("Шаг вне диапазона 1–{STEP_COUNT}"));
        }
        let previous = self.enabled[index];
        self.enabled[index] = !previous;
        if !self.active {
            return Ok(());
        }
        match self.send_current(transport, sample_rate) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.enabled[index] = previous;
                Err(err)
            }
        }
    }

    /// Set the tempo. Accepts only finite values in `BPM_MIN..=BPM_MAX`. While
    /// the loop is running a replacement plan is compiled at the new tempo; if
    /// the command is refused, the tempo is rolled back.
    pub fn set_bpm(
        &mut self,
        bpm: f64,
        transport: &mut dyn LoopTransport,
        sample_rate: u32,
    ) -> Result<(), String> {
        if !bpm.is_finite() || !(BPM_MIN..=BPM_MAX).contains(&bpm) {
            return Err(format!("BPM должен быть от {BPM_MIN} до {BPM_MAX}"));
        }
        if bpm == self.bpm {
            return Ok(());
        }
        let previous = self.bpm;
        self.bpm = bpm;
        if !self.active {
            return Ok(());
        }
        match self.send_current(transport, sample_rate) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.bpm = previous;
                Err(err)
            }
        }
    }

    /// Compile the current bar and start the loop from frame 0. On a rejected
    /// command the sequencer stays stopped.
    pub fn start(
        &mut self,
        transport: &mut dyn LoopTransport,
        sample_rate: u32,
    ) -> Result<(), String> {
        let plan = compile_plan(&self.enabled, self.bpm, sample_rate, LOOP_CHANNEL)?;
        transport.start_loop(plan)?;
        self.active = true;
        Ok(())
    }

    /// Stop the running loop. If the command is refused the sequencer stays
    /// marked active, matching the engine which keeps playing.
    pub fn stop(&mut self, transport: &mut dyn LoopTransport) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        transport.stop_loop()?;
        self.active = false;
        Ok(())
    }

    fn send_current(
        &self,
        transport: &mut dyn LoopTransport,
        sample_rate: u32,
    ) -> Result<(), String> {
        let plan = compile_plan(&self.enabled, self.bpm, sample_rate, LOOP_CHANNEL)?;
        transport.start_loop(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_FRAMES_120: [u64; 8] = [0, 6_000, 24_000, 30_000, 48_000, 54_000, 72_000, 78_000];

    fn frames(plan: &Plan) -> Vec<u64> {
        plan.events().iter().map(|event| event.frame).collect()
    }

    /// Test double: records accepted plans/stops and can refuse commands with
    /// the same error the real bounded command queue reports when full.
    struct FakeTransport {
        fail_start: bool,
        fail_stop: bool,
        starts: Vec<Plan>,
        stops: usize,
    }

    impl FakeTransport {
        fn new() -> Self {
            Self {
                fail_start: false,
                fail_stop: false,
                starts: Vec::new(),
                stops: 0,
            }
        }
    }

    const QUEUE_FULL: &str = "Очередь аудиокоманд заполнена";

    impl LoopTransport for FakeTransport {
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
    fn grid_and_defaults_derive_from_ppq() {
        assert_eq!(PPQ, 960);
        assert_eq!(STEP_COUNT, 16);
        assert_eq!(STEP_TICKS, PPQ / 4);
        assert_eq!(STEP_TICKS, 240);
        assert_eq!(BAR_TICKS, 4 * PPQ);
        assert_eq!(BAR_TICKS, 3_840);
        assert_eq!(STEP_TICKS * STEP_COUNT as Tick, BAR_TICKS);

        let seq = Sequencer::default();
        let enabled: Vec<usize> = (0..STEP_COUNT).filter(|&i| seq.is_enabled(i)).collect();
        assert_eq!(enabled, vec![0, 4, 8, 12], "steps 1, 5, 9, 13");
        assert_eq!(seq.bpm(), 120.0);
        assert!(!seq.is_active());
        assert!(!seq.is_enabled(STEP_COUNT));
    }

    #[test]
    fn pattern_uses_one_bar_and_sixteenth_notes() {
        let pattern = build_pattern(&DEFAULT_STEPS, LOOP_CHANNEL);
        assert_eq!(pattern.name, "Цикл 4/4");
        assert_eq!(pattern.length, BAR_TICKS);
        assert!(pattern.chords.is_empty());
        let notes: Vec<(Tick, Tick, u8, u8, ChannelId)> = pattern
            .notes
            .iter()
            .map(|n| (n.start, n.length, n.key, n.velocity, n.channel))
            .collect();
        assert_eq!(
            notes,
            vec![
                (0, 240, 60, 100, ChannelId(1)),
                (960, 240, 60, 100, ChannelId(1)),
                (1_920, 240, 60, 100, ChannelId(1)),
                (2_880, 240, 60, 100, ChannelId(1)),
            ]
        );

        let silent = build_pattern(&[false; STEP_COUNT], LOOP_CHANNEL);
        assert_eq!(silent.length, BAR_TICKS);
        assert!(silent.notes.is_empty());
    }

    #[test]
    fn default_plan_triggers_steps_one_five_nine_thirteen_at_24000_frame_intervals() {
        // 120 BPM, 48 kHz: one 1/16 = 240 ticks = 6 000 frames; steps 1, 5, 9,
        // 13 sound at frames 0, 24 000, 48 000, 72 000 and release 6 000 later.
        let plan = compile_plan(&DEFAULT_STEPS, 120.0, 48_000, LOOP_CHANNEL).unwrap();
        assert_eq!(plan.frames(), 96_000, "one 4/4 bar = 4 * 24 000 frames");
        assert_eq!(frames(&plan), DEFAULT_FRAMES_120);
        for trigger in [0, 24_000, 48_000, 72_000] {
            assert!(frames(&plan).contains(&trigger));
        }
    }

    #[test]
    fn bpm_change_changes_bar_length_and_trigger_spacing() {
        let plan = compile_plan(&DEFAULT_STEPS, 60.0, 48_000, LOOP_CHANNEL).unwrap();
        assert_eq!(plan.frames(), 192_000);
        assert_eq!(
            frames(&plan),
            vec![0, 12_000, 48_000, 60_000, 96_000, 108_000, 144_000, 156_000]
        );

        let empty = compile_plan(&[false; STEP_COUNT], 120.0, 48_000, LOOP_CHANNEL).unwrap();
        assert_eq!(empty.frames(), 96_000);
        assert!(empty.events().is_empty());

        assert!(compile_plan(&DEFAULT_STEPS, 0.0, 48_000, LOOP_CHANNEL).is_err());
        assert!(compile_plan(&DEFAULT_STEPS, f64::NAN, 48_000, LOOP_CHANNEL).is_err());
        assert!(compile_plan(&DEFAULT_STEPS, 120.0, 0, LOOP_CHANNEL).is_err());
    }

    #[test]
    fn step_at_matches_sixteenth_frame_boundaries() {
        // 120 BPM, 48 kHz: boundaries every 6 000 frames (steps 0..15).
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

        // Invalid inputs highlight nothing rather than panicking.
        assert_eq!(step_at(24_000, 0.0, 48_000), 0);
        assert_eq!(step_at(24_000, f64::NAN, 48_000), 0);
        assert_eq!(step_at(24_000, 120.0, 0), 0);
    }

    #[test]
    fn step_at_matches_compiled_plan_at_rounding_sensitive_boundaries() {
        // Valid UI tempos/device rates where precomputing frames-per-tick
        // differs by one frame from Plan::compile's absolute formula.
        for (bpm, rate) in [(36.4, 11_025), (66.0, 11_025), (145.6, 44_100)] {
            for index in 1..STEP_COUNT {
                let mut enabled = [false; STEP_COUNT];
                enabled[index] = true;
                let plan = compile_plan(&enabled, bpm, rate, LOOP_CHANNEL).unwrap();
                let boundary = plan.events().first().expect("one note").frame;
                assert_eq!(step_at(boundary - 1, bpm, rate), index - 1);
                assert_eq!(step_at(boundary, bpm, rate), index);
            }
        }
        assert_eq!(step_at(59_062, 36.4, 11_025), 12);
        assert_eq!(step_at(59_063, 36.4, 11_025), 13);
    }

    #[test]
    fn edits_before_start_stay_local_and_start_stop_send_plans() {
        let mut seq = Sequencer::default();
        let mut transport = FakeTransport::new();

        // Edits while stopped only change the model.
        seq.toggle_step(2, &mut transport, 48_000).unwrap();
        seq.set_bpm(90.0, &mut transport, 48_000).unwrap();
        assert!(seq.is_enabled(2));
        assert_eq!(seq.bpm(), 90.0);
        assert!(transport.starts.is_empty());

        // Starting compiles the edited pattern and sends one plan.
        seq.start(&mut transport, 48_000).unwrap();
        assert!(seq.is_active());
        assert_eq!(transport.starts.len(), 1);
        assert_eq!(transport.starts[0].frames(), 128_000); // 90 BPM bar
        // 90 BPM, 48 kHz: 1/16 = 8 000 frames; steps 1, 3, 5, 9, 13.
        assert_eq!(
            frames(&transport.starts[0]),
            vec![
                0, 8_000, 16_000, 24_000, 32_000, 40_000, 64_000, 72_000, 96_000, 104_000
            ]
        );

        seq.stop(&mut transport).unwrap();
        assert!(!seq.is_active());
        assert_eq!(transport.stops, 1);
    }

    #[test]
    fn toggling_a_step_while_running_sends_the_updated_plan() {
        let mut seq = Sequencer::default();
        let mut transport = FakeTransport::new();
        seq.start(&mut transport, 48_000).unwrap();
        assert_eq!(transport.starts.len(), 1);

        // Turn step 2 (index 1) on: its NoteOn at 6 000 sorts after step 1's
        // NoteOff at 6 000, and it releases at 12 000.
        seq.toggle_step(1, &mut transport, 48_000).unwrap();
        assert!(seq.is_enabled(1));
        assert_eq!(transport.starts.len(), 2);
        assert_eq!(
            frames(&transport.starts[1]),
            vec![
                0, 6_000, 6_000, 12_000, 24_000, 30_000, 48_000, 54_000, 72_000, 78_000
            ]
        );

        // Turn step 1 (index 0) off: no trigger remains at frame 0.
        seq.toggle_step(0, &mut transport, 48_000).unwrap();
        assert!(!seq.is_enabled(0));
        assert_eq!(transport.starts.len(), 3);
        assert_eq!(
            frames(&transport.starts[2]),
            vec![
                6_000, 12_000, 24_000, 30_000, 48_000, 54_000, 72_000, 78_000
            ]
        );
        assert!(seq.is_active());
        assert_eq!(transport.stops, 0);
    }

    #[test]
    fn changing_bpm_while_running_sends_a_new_plan_and_updates_bar_length() {
        let mut seq = Sequencer::default();
        let mut transport = FakeTransport::new();
        seq.start(&mut transport, 48_000).unwrap();
        assert_eq!(transport.starts[0].frames(), 96_000);

        seq.set_bpm(60.0, &mut transport, 48_000).unwrap();
        assert_eq!(seq.bpm(), 60.0);
        assert!(seq.is_active());
        assert_eq!(transport.starts.len(), 2);
        assert_eq!(transport.starts[1].frames(), 192_000);
        assert_eq!(
            frames(&transport.starts[1]),
            vec![0, 12_000, 48_000, 60_000, 96_000, 108_000, 144_000, 156_000]
        );

        // Same value is a no-op; it must not send a duplicate plan.
        seq.set_bpm(60.0, &mut transport, 48_000).unwrap();
        assert_eq!(transport.starts.len(), 2);
    }

    #[test]
    fn refused_start_keeps_stopped_and_can_be_retried() {
        let mut seq = Sequencer::default();
        let mut transport = FakeTransport::new();
        transport.fail_start = true;
        let err = seq.start(&mut transport, 48_000).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert!(
            !seq.is_active(),
            "refused start must not mark the loop running"
        );
        assert!(transport.starts.is_empty());

        transport.fail_start = false;
        seq.start(&mut transport, 48_000).unwrap();
        assert!(seq.is_active());
        assert_eq!(transport.starts.len(), 1);
    }

    #[test]
    fn refused_toggle_rolls_back_and_old_plan_keeps_running() {
        let mut seq = Sequencer::default();
        let mut transport = FakeTransport::new();
        seq.start(&mut transport, 48_000).unwrap();
        assert_eq!(frames(&transport.starts[0]), DEFAULT_FRAMES_120);

        transport.fail_start = true;
        let err = seq.toggle_step(1, &mut transport, 48_000).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert!(!seq.is_enabled(1), "refused toggle is rolled back");
        assert!(seq.is_active(), "loop keeps running with the accepted plan");
        assert_eq!(transport.starts.len(), 1, "no new plan reached the engine");

        transport.fail_start = false;
        seq.toggle_step(1, &mut transport, 48_000).unwrap();
        assert!(seq.is_enabled(1));
        assert_eq!(transport.starts.len(), 2);
        assert!(seq.is_active());
    }

    #[test]
    fn refused_bpm_change_rolls_back_while_old_plan_keeps_running() {
        let mut seq = Sequencer::default();
        let mut transport = FakeTransport::new();
        seq.start(&mut transport, 48_000).unwrap();

        transport.fail_start = true;
        let err = seq.set_bpm(60.0, &mut transport, 48_000).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert_eq!(seq.bpm(), 120.0, "tempo rolled back to the running plan");
        assert!(seq.is_active());
        assert_eq!(transport.starts.len(), 1);

        transport.fail_start = false;
        seq.set_bpm(60.0, &mut transport, 48_000).unwrap();
        assert_eq!(seq.bpm(), 60.0);
        assert_eq!(transport.starts.len(), 2);
        assert_eq!(transport.starts[1].frames(), 192_000);
    }

    #[test]
    fn refused_stop_keeps_running_and_retry_stops() {
        let mut seq = Sequencer::default();
        let mut transport = FakeTransport::new();
        seq.start(&mut transport, 48_000).unwrap();

        transport.fail_stop = true;
        let err = seq.stop(&mut transport).unwrap_err();
        assert_eq!(err, QUEUE_FULL);
        assert!(seq.is_active(), "engine still loops after a refused stop");
        assert_eq!(transport.stops, 0);

        transport.fail_stop = false;
        seq.stop(&mut transport).unwrap();
        assert!(!seq.is_active());
        assert_eq!(transport.stops, 1);

        // Stopping again sends nothing.
        seq.stop(&mut transport).unwrap();
        assert_eq!(transport.stops, 1);
    }

    #[test]
    fn external_stop_clears_state_and_later_edits_stay_local() {
        let mut seq = Sequencer::default();
        let mut transport = FakeTransport::new();
        seq.start(&mut transport, 48_000).unwrap();
        assert_eq!(transport.starts.len(), 1);

        // Global Stop / Esc / MCP stop / lost device: the engine already
        // stopped the loop, so the UI only clears its running flag.
        seq.stop_without_command();
        assert!(!seq.is_active());
        assert_eq!(transport.stops, 0);

        seq.toggle_step(1, &mut transport, 48_000).unwrap();
        seq.set_bpm(90.0, &mut transport, 48_000).unwrap();
        seq.stop(&mut transport).unwrap();
        assert!(seq.is_enabled(1));
        assert_eq!(seq.bpm(), 90.0);
        assert_eq!(
            transport.starts.len(),
            1,
            "edits after external stop stay local"
        );
        assert_eq!(transport.stops, 0);
    }

    #[test]
    fn invalid_bpm_and_step_index_are_rejected_without_side_effects() {
        let mut seq = Sequencer::default();
        let mut transport = FakeTransport::new();
        seq.start(&mut transport, 48_000).unwrap();
        let before = seq.enabled;
        for bpm in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            BPM_MIN - 0.1,
            BPM_MAX + 0.1,
        ] {
            assert!(
                seq.set_bpm(bpm, &mut transport, 48_000).is_err(),
                "bpm {bpm}"
            );
            assert_eq!(seq.bpm(), 120.0);
        }
        for index in [STEP_COUNT, STEP_COUNT + 1, usize::MAX] {
            assert!(seq.toggle_step(index, &mut transport, 48_000).is_err());
        }
        assert_eq!(seq.enabled, before);
        assert!(seq.is_active());
        assert_eq!(transport.starts.len(), 1, "invalid edits sent no plan");

        // Inclusive boundaries are accepted.
        seq.set_bpm(BPM_MIN, &mut transport, 48_000).unwrap();
        seq.set_bpm(BPM_MAX, &mut transport, 48_000).unwrap();
        assert_eq!(seq.bpm(), BPM_MAX);
        assert_eq!(transport.starts.len(), 3);
    }

    #[test]
    fn silent_bar_without_enabled_steps_still_starts_and_stops() {
        let mut seq = Sequencer::default();
        for index in [0, 4, 8, 12] {
            seq.toggle_step(index, &mut FakeTransport::new(), 48_000)
                .unwrap();
        }
        assert!(seq.enabled.iter().all(|&on| !on));
        let mut transport = FakeTransport::new();
        seq.start(&mut transport, 48_000).unwrap();
        assert!(seq.is_active());
        assert!(transport.starts[0].events().is_empty());
        assert_eq!(transport.starts[0].frames(), 96_000);
        seq.stop(&mut transport).unwrap();
        assert!(!seq.is_active());
    }
}
