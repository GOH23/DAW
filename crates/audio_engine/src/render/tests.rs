use super::*;

fn load(frames: usize) -> Command {
    Command::Load(Clip {
        original: None,
        frames: vec![[0.75, -0.25]; frames].into(),
        rate: 48000,
    })
}

#[test]
fn silent_until_trigger_then_exact_length_and_silence() {
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(load(257)).unwrap();
    let mut buffer = [1.0f32; 256];
    rt.render(&mut buffer, 2);
    assert_eq!(buffer, [0.0; 256]);
    ui.send(Command::Trigger).unwrap();
    rt.render(&mut buffer, 2);
    assert_eq!(&buffer[128..130], &[0.75, -0.25]);
    assert_eq!(rt.status.position.load(Relaxed), 128);
    rt.render(&mut buffer, 2);
    assert_eq!(rt.cursor, Some(256));
    rt.render(&mut buffer, 2);
    assert_eq!(rt.cursor, None);
    assert_eq!(buffer, [0.0; 256]);
}

#[test]
fn stop_and_retrigger_fade_across_small_blocks() {
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(load(500)).unwrap();
    ui.send(Command::Trigger).unwrap();
    rt.render(&mut [0.0f32; 128], 1);
    ui.send(Command::Trigger).unwrap();
    let mut mono = [0.0f32; 100];
    rt.render(&mut mono, 1);
    assert_eq!(mono, [0.25; 100]);
    assert_eq!(rt.cursor, Some(100));
    ui.send(Command::Stop).unwrap();
    for block in mono.chunks_mut(13) {
        rt.render(block, 1);
    }
    assert_eq!(mono[0], 0.25);
    assert!(mono.windows(2).all(|p| p[0] >= p[1]));
    assert_eq!(mono[FADE], 0.0);
    assert_eq!(rt.cursor, None);
}

#[test]
fn integer_device_and_surround_silence() {
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(load(256)).unwrap();
    ui.send(Command::Trigger).unwrap();
    let mut data = [1u16; 4 * 128];
    rt.render(&mut data, 4);
    assert_eq!(&data[4 * 64..4 * 65], &[57344, 24576, 32768, 32768]);
}

#[test]
fn command_queue_is_bounded_even_if_gui_floods_it() {
    let (mut ui, mut rt) = pair(Arc::default());
    for _ in 0..COMMANDS {
        ui.send(Command::Stop).unwrap();
    }
    assert!(ui.send(Command::Trigger).is_err());
    rt.render(&mut [0i16; 8], 2);
    assert_eq!(rt.commands.slots(), COMMANDS - MAX_PER_BLOCK);
}

#[test]
fn no_heap_activity_in_render_even_if_return_queue_fills() {
    let (mut ui, mut rt) = pair(Arc::default());
    let mut block = [0.0f32; 256];
    let mut render = |rt: &mut Renderer| {
        let counts = allocation_counter::measure(|| rt.render(&mut block, 2));
        assert_eq!(counts.count_total, 0, "allocation");
        assert_eq!(counts.count_current, 0, "deallocation");
    };
    ui.send(load(512)).unwrap();
    ui.send(Command::Trigger).unwrap();
    render(&mut rt);
    ui.send(Command::Trigger).unwrap();
    render(&mut rt);
    for frames in 300..305 {
        ui.send(load(frames)).unwrap();
    }
    ui.send(Command::Trigger).unwrap();
    render(&mut rt);
    assert!(rt.pending_return.is_some());
    render(&mut rt);
    for _ in 0..3 {
        ui.collect_retired();
        render(&mut rt);
    }
    assert_eq!(rt.clip.as_ref().unwrap().frames.len(), 304);
    assert!(rt.pending_return.is_none());
    assert_eq!(rt.cursor, Some(256));
    render(&mut rt);
    assert_eq!(rt.cursor, None);
    ui.send(Command::Stop).unwrap();
    render(&mut rt);
}

// ---- R2 loop transport tests -------------------------------------------------

use project_model::{ChannelId, Note, PPQ, Pattern};

/// Two-frame marker clip: a trigger writes left samples 0.5, 0.25 and silence
/// afterwards, so every trigger frame is directly observable in the output.
fn mark_clip() -> Clip {
    Clip {
        original: None,
        frames: vec![[0.5, -0.5], [0.25, -0.25]].into(),
        rate: 48_000,
    }
}

/// 500-frame constant clip used to check fades and ordinary WAV playback.
fn long_clip() -> Clip {
    Clip {
        original: None,
        frames: vec![[0.75, -0.25]; 500].into(),
        rate: 48_000,
    }
}

/// Ten-second clip: stays active across a whole 96 000-frame bar at 120 BPM.
fn sustain_clip() -> Clip {
    Clip {
        original: None,
        frames: vec![[0.75, -0.25]; 100_000].into(),
        rate: 48_000,
    }
}

/// Compile one 4/4 bar (3840 ticks) with a 1/16 note on each given zero-based
/// step: step i starts at tick i * 240 and lasts 240 ticks.
fn loop_plan(steps: &[usize], bpm: f64, sample_rate: u32) -> Plan {
    let step = PPQ / 4;
    let pattern = Pattern {
        name: "loop transport test".into(),
        length: 4 * PPQ,
        notes: steps
            .iter()
            .map(|&index| Note {
                channel: ChannelId(1),
                start: index as u64 * step,
                length: step,
                key: 60,
                velocity: 100,
            })
            .collect(),
        chords: Vec::new(),
    };
    Plan::compile(&pattern, bpm, sample_rate).unwrap()
}

fn note_on_frames(plan: &Plan) -> Vec<u64> {
    plan.events()
        .iter()
        .filter(|event| matches!(&event.event.message, Message::NoteOn { .. }))
        .map(|event| event.frame)
        .collect()
}

/// Test-only render loop: render `total_frames` in the repeating block sizes and
/// return one sample per frame (left channel for stereo, mono sample for one
/// channel). Result buffers are built here, never inside measured closures.
fn render_frames(
    rt: &mut Renderer,
    total_frames: usize,
    sizes: &[usize],
    channels: usize,
) -> Vec<f32> {
    assert!(!sizes.is_empty() && sizes.iter().all(|&size| size > 0));
    let widest = sizes.iter().copied().max().unwrap();
    let mut buffer = vec![0.0f32; widest * channels];
    let mut samples = Vec::with_capacity(total_frames);
    let mut rendered = 0usize;
    let mut block = 0usize;
    while rendered < total_frames {
        let frames = sizes[block % sizes.len()].min(total_frames - rendered);
        let out = &mut buffer[..frames * channels];
        rt.render(out, channels);
        if channels == 2 {
            samples.extend(out.iter().step_by(2).copied());
        } else {
            samples.extend_from_slice(out);
        }
        rendered += frames;
        block += 1;
    }
    samples
}

fn stereo(rt: &mut Renderer, total_frames: usize, sizes: &[usize]) -> Vec<f32> {
    render_frames(rt, total_frames, sizes, 2)
}

/// Extract trigger frames from the two-frame marker clip output. A trigger
/// frame has left sample 0.5 and the next frame 0.25; every other frame is
/// silent. A double trigger on one frame would sum to 1.0 and fail here.
fn mark_triggers(samples: &[f32]) -> Vec<u64> {
    let mut triggers = Vec::new();
    for (index, &value) in samples.iter().enumerate() {
        if value == 0.5 {
            assert_eq!(
                samples.get(index + 1).copied(),
                Some(0.25),
                "marker clip frame after trigger at frame {index}"
            );
            triggers.push(index as u64);
        } else if value == 0.25 {
            assert!(
                index > 0 && samples[index - 1] == 0.5,
                "orphan marker tail at frame {index}"
            );
        } else {
            assert_eq!(value, 0.0, "unexpected sample {value} at frame {index}");
        }
    }
    triggers
}

#[test]
fn loop_triggers_steps_one_five_nine_thirteen_every_24000_frames() {
    let plan = loop_plan(&[0, 4, 8, 12], 120.0, 48_000);
    assert_eq!(plan.frames(), 96_000);
    assert_eq!(note_on_frames(&plan), vec![0, 24_000, 48_000, 72_000]);
    // Frames 0, 24 000, ..., 288 000: three full bars plus the next step 1.
    let expected: Vec<u64> = (0..=288_000u64).step_by(24_000).collect();
    assert_eq!(expected.len(), 13);

    let layouts: [&[usize]; 7] = [
        &[512],
        &[257],
        &[64],
        &[1],
        // One callback block spanning three full bars and a partial one.
        &[300_000],
        &[1, 64, 257, 512],
        &[257, 1, 64, 512, 3],
    ];
    for sizes in layouts {
        let (mut ui, mut rt) = pair(Arc::default());
        ui.send(Command::Load(mark_clip())).unwrap();
        ui.send(Command::StartLoop(plan.clone())).unwrap();
        let samples = stereo(&mut rt, 300_000, sizes);
        assert_eq!(mark_triggers(&samples), expected, "block sizes {sizes:?}");
        // 300 000 = 3 * 96 000 + 12 000: the last block ends inside step 3.
        assert_eq!(
            rt.status.loop_position.load(Relaxed),
            12_000,
            "block sizes {sizes:?}"
        );
        assert!(rt.status.looping.load(Relaxed));
        assert_eq!(rt.looping.as_ref().unwrap().bar_pos, 12_000);
        assert_eq!(rt.cursor, None, "two-frame marker clip finished");
        assert!(ui.retired_plans.is_empty());
    }
}

#[test]
fn loop_seam_with_steps_sixteen_and_one_triggers_once() {
    // Step 16 (tick 3600 -> frame 90 000) releases at tick 3840 -> frame
    // 96 000, exactly the bar length and the next bar's step 1 frame. The
    // NoteOff and the next bar's NoteOn share the seam; only the NoteOn may
    // trigger the voice, exactly once.
    let plan = loop_plan(&[15, 0], 120.0, 48_000);
    assert_eq!(plan.frames(), 96_000);
    assert_eq!(note_on_frames(&plan), vec![0, 90_000]);
    let seam_event = plan
        .events()
        .iter()
        .find(|event| event.frame == 96_000)
        .expect("step 16 releases on the seam frame");
    assert!(matches!(&seam_event.event.message, Message::NoteOff(60)));

    let expected = vec![0, 90_000, 96_000, 186_000, 192_000, 282_000, 288_000];
    for sizes in [&[512usize][..], &[257], &[64], &[1], &[1, 257, 64]] {
        let (mut ui, mut rt) = pair(Arc::default());
        ui.send(Command::Load(mark_clip())).unwrap();
        ui.send(Command::StartLoop(plan.clone())).unwrap();
        let samples = stereo(&mut rt, 300_000, sizes);
        assert_eq!(mark_triggers(&samples), expected, "block sizes {sizes:?}");
        // The seam frame carries one hit (0.5) followed by its tail (0.25).
        assert_eq!(samples[96_000], 0.5);
        assert_eq!(samples[96_001], 0.25);
        assert_eq!(samples[186_000], 0.5);
        assert_eq!(samples[186_001], 0.25);
        assert_eq!(samples[282_000], 0.5);
    }
}

#[test]
fn loop_note_off_on_the_seam_does_not_trigger_by_itself() {
    // Only step 16 is enabled: its NoteOff lands on the 96 000-frame seam,
    // while the only NoteOn is at frame 90 000. The seam must stay silent.
    let plan = loop_plan(&[15], 120.0, 48_000);
    assert_eq!(note_on_frames(&plan), vec![90_000]);
    assert_eq!(plan.events().last().unwrap().frame, 96_000);

    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(Command::Load(mark_clip())).unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    let samples = stereo(&mut rt, 300_000, &[257, 64]);
    assert_eq!(mark_triggers(&samples), vec![90_000, 186_000, 282_000]);
    for seam in [96_000usize, 192_000, 288_000] {
        assert_eq!(samples[seam], 0.0, "no trigger on seam {seam}");
    }
}

#[test]
fn loop_seam_restarts_a_sustained_voice_once_and_wraps_position() {
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(Command::Load(sustain_clip())).unwrap();
    ui.send(Command::StartLoop(loop_plan(&[0, 4, 8, 12], 120.0, 48_000)))
        .unwrap();
    // [0, 96 002): triggers at 0, 24 000, 48 000, 72 000 and the seam 96 000
    // (next bar's step 1). Frames 96 000 and 96 001 stay at the old voice level
    // through the 64-frame crossfade, without silence or a doubled amplitude.
    let samples = stereo(&mut rt, 96_002, &[257]);
    assert_eq!(rt.status.loop_position.load(Relaxed), 2);
    assert!(rt.status.looping.load(Relaxed));
    assert_eq!(
        rt.cursor,
        Some(2),
        "two frames played since the seam restart"
    );
    assert!(rt.voice_from_loop);
    assert_eq!(samples[0], 0.0);
    assert_eq!(samples[96_000], 0.75);
    assert_eq!(samples[96_001], 0.75);
    // Without the seam restart the trigger at 72 000 would be 24 002 frames in.
    assert_eq!(rt.looping.as_ref().unwrap().bar_pos, 2);
}

#[test]
fn changing_bpm_replaces_plan_returns_old_one_and_restarts_spacing() {
    let (mut ui, mut rt) = pair(Arc::default());
    let fast = loop_plan(&[0, 4, 8, 12], 120.0, 48_000);
    let slow = loop_plan(&[0, 4, 8, 12], 60.0, 48_000);
    assert_eq!(fast.frames(), 96_000);
    assert_eq!(slow.frames(), 192_000);
    assert_eq!(note_on_frames(&slow), vec![0, 48_000, 96_000, 144_000]);

    ui.send(Command::Load(mark_clip())).unwrap();
    ui.send(Command::StartLoop(fast.clone())).unwrap();
    let before = stereo(&mut rt, 30_000, &[257]);
    assert_eq!(mark_triggers(&before), vec![0, 24_000]);

    // A new tempo: the ready 60 BPM plan replaces the 120 BPM plan and restarts
    // the bar from its first frame at the next callback block.
    ui.send(Command::StartLoop(slow.clone())).unwrap();
    let after = stereo(&mut rt, 250_000, &[257]);
    // The new loop restarts when the replacement is applied at absolute frame
    // 30 000. Sample indices in `after` are relative to that block start, so the
    // new-plan frames 0, 48 000, 96 000, 144 000, 192 000 (loop seam) and
    // 240 000 appear at relative frames 0, 48 000, ..., 240 000, i.e. absolute
    // frames 30 000, 78 000, ..., 270 000.
    assert_eq!(
        mark_triggers(&after),
        vec![0, 48_000, 96_000, 144_000, 192_000, 240_000]
    );
    assert_eq!(rt.looping.as_ref().unwrap().plan.events(), slow.events());
    assert_eq!(rt.looping.as_ref().unwrap().plan.frames(), 192_000);
    // 250 000 elapsed - 192 000 (one wrapped bar) = 58 000.
    assert_eq!(rt.status.loop_position.load(Relaxed), 58_000);
    assert_eq!(rt.looping.as_ref().unwrap().bar_pos, 58_000);

    // The replaced 120 BPM plan came back through the retired queue, outside
    // the callback; this test drops it on the control thread.
    assert_eq!(ui.retired_plans.slots(), 1);
    let returned = ui.retired_plans.pop().unwrap();
    assert_eq!(returned.frames(), 96_000);
    assert_eq!(returned.events(), fast.events());
    assert!(ui.retired_plans.is_empty());
    assert!(rt.pending_plan.is_none());
}

#[test]
fn stop_loop_fades_a_loop_started_voice_and_returns_its_plan() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plan = loop_plan(&[0, 4, 8, 12], 120.0, 48_000);
    ui.send(Command::Load(long_clip())).unwrap();
    ui.send(Command::StartLoop(plan.clone())).unwrap();
    let first = stereo(&mut rt, 128, &[128]);
    assert_eq!(rt.cursor, Some(128));
    assert!(rt.voice_from_loop);
    assert!(rt.status.looping.load(Relaxed));
    assert!(first.iter().any(|&value| value > 0.0));

    ui.send(Command::StopLoop).unwrap();
    let faded = stereo(&mut rt, 128, &[128]);
    assert_eq!(rt.cursor, None, "loop-triggered voice stops");
    assert!(!rt.voice_from_loop);
    assert!(rt.looping.is_none());
    assert!(!rt.status.looping.load(Relaxed));
    assert_eq!(rt.status.loop_position.load(Relaxed), 0);
    assert_eq!(
        faded[0], 0.75,
        "first fade frame is the old voice at full gain"
    );
    assert_eq!(faded[1], 0.75 * 63.0 / 64.0);
    assert!(faded[63] > 0.0);
    assert!(faded[64..].iter().all(|&value| value == 0.0));
    assert_eq!(ui.retired_plans.slots(), 1);
    let returned = ui.retired_plans.pop().unwrap();
    assert_eq!(returned.events(), plan.events());
    assert!(rt.pending_plan.is_none());

    // The retired voice tail has drained; the loop stays stopped and silent.
    let silent = stereo(&mut rt, 256, &[256]);
    assert!(silent.iter().all(|&value| value == 0.0));
    assert!(!rt.status.looping.load(Relaxed));
    assert_eq!(rt.status.position.load(Relaxed), 0);
    assert!(rt.looping.is_none());
}

#[test]
fn stop_command_stops_the_loop_and_returns_its_plan() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plan = loop_plan(&[0, 4, 8, 12], 120.0, 48_000);
    ui.send(Command::Load(long_clip())).unwrap();
    ui.send(Command::StartLoop(plan.clone())).unwrap();
    let _ = stereo(&mut rt, 128, &[128]);
    assert_eq!(rt.cursor, Some(128));

    ui.send(Command::Stop).unwrap();
    let stopped = stereo(&mut rt, 128, &[128]);
    assert_eq!(rt.cursor, None, "Stop silences the whole transport");
    assert!(!rt.voice_from_loop);
    assert!(rt.looping.is_none());
    assert!(!rt.status.looping.load(Relaxed));
    assert_eq!(rt.status.loop_position.load(Relaxed), 0);
    assert_eq!(stopped[0], 0.75);
    assert!(stopped[64..].iter().all(|&value| value == 0.0));
    assert_eq!(ui.retired_plans.slots(), 1);
    let returned = ui.retired_plans.pop().unwrap();
    assert_eq!(returned.events(), plan.events());
    assert!(rt.pending_plan.is_none());

    let silent = stereo(&mut rt, 256, &[256]);
    assert!(silent.iter().all(|&value| value == 0.0));
    assert_eq!(rt.status.position.load(Relaxed), 0);
    assert!(!rt.status.looping.load(Relaxed));
}

#[test]
fn stopping_loop_keeps_manual_wav_playback_and_normal_listening_intact() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plan = loop_plan(&[0, 4, 8, 12], 120.0, 48_000);
    ui.send(Command::Load(long_clip())).unwrap();
    ui.send(Command::StartLoop(plan.clone())).unwrap();
    let _ = stereo(&mut rt, 128, &[128]);
    assert_eq!(rt.cursor, Some(128));
    assert!(rt.voice_from_loop);

    // An ordinary manual trigger while the loop runs retriggers the WAV with
    // the usual crossfade. Stopping the loop afterwards must not cut that
    // manually started voice.
    ui.send(Command::Trigger).unwrap();
    ui.send(Command::StopLoop).unwrap();
    let manual = stereo(&mut rt, 128, &[128]);
    assert_eq!(
        rt.cursor,
        Some(128),
        "manual voice continues after StopLoop"
    );
    assert!(!rt.voice_from_loop);
    assert!(rt.looping.is_none());
    assert!(!rt.status.looping.load(Relaxed));
    assert_eq!(ui.retired_plans.slots(), 1);
    let returned = ui.retired_plans.pop().unwrap();
    assert_eq!(returned.events(), plan.events());
    assert!(manual.iter().any(|&value| value > 0.0));

    // Finish the 500-frame clip: the manual voice plays to its natural end,
    // then silence; no loop events fire after the loop was stopped.
    let tail = stereo(&mut rt, 500, &[256]);
    assert_eq!(rt.cursor, None);
    assert!(tail[372..].iter().all(|&value| value == 0.0));
    assert_eq!(rt.status.position.load(Relaxed), 0);

    // Ordinary WAV listening still works after the loop is stopped: one shot
    // from frame 0 with the 64-frame fade-in/out, then silence. Checked in
    // mono on the left channel of the constant 0.75/-0.25 clip.
    ui.send(Command::Trigger).unwrap();
    let normal = stereo(&mut rt, 600, &[128]);
    assert_eq!(rt.cursor, None);
    assert_eq!(normal[0], 0.0, "clip fades in from zero");
    assert!(normal[1] > 0.0);
    assert_eq!(normal[64], 0.75);
    assert_eq!(normal[435], 0.75);
    assert_eq!(normal[436], 0.75 * 63.0 / 64.0);
    assert_eq!(normal[499], 0.0, "clip fades out to zero");
    assert!(normal[500..].iter().all(|&value| value == 0.0));
    assert_eq!(rt.status.position.load(Relaxed), 0);
    assert!(!rt.status.looping.load(Relaxed));

    // Replay is deterministic and identical.
    ui.send(Command::Trigger).unwrap();
    let replay = stereo(&mut rt, 600, &[600]);
    assert_eq!(replay, normal);
    assert_eq!(rt.status.position.load(Relaxed), 0);
}

#[test]
fn plan_return_queue_applies_backpressure_without_dropping_or_panicking() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plans: Vec<Plan> = (0..5)
        .map(|index| loop_plan(&[0, 4, 8, 12], 60.0 + index as f64, 48_000))
        .collect();
    ui.send(Command::Load(mark_clip())).unwrap();
    ui.send(Command::StartLoop(plans[0].clone())).unwrap();
    let _ = stereo(&mut rt, 128, &[128]);
    assert_eq!(
        rt.looping.as_ref().unwrap().plan.events(),
        plans[0].events()
    );

    // Queue four replacements in one batch. The return queue holds two old
    // plans; the third old plan is retained in `pending_plan`, and processing
    // pauses before the fourth command, as with a full PCM return queue.
    for plan in &plans[1..] {
        ui.send(Command::StartLoop(plan.clone())).unwrap();
    }
    let _ = stereo(&mut rt, 128, &[128]);
    assert_eq!(
        rt.looping.as_ref().unwrap().plan.events(),
        plans[3].events()
    );
    assert_eq!(
        rt.pending_plan.as_ref().unwrap().events(),
        plans[2].events()
    );
    assert_eq!(ui.retired_plans.slots(), 2);
    assert_eq!(
        rt.commands.slots(),
        1,
        "fourth replacement waits in the command queue"
    );

    // While the return queue is full the callback keeps rendering the active
    // plan, keeps the pending plan, and leaves the queued command untouched.
    let _ = stereo(&mut rt, 128, &[128]);
    assert_eq!(
        rt.looping.as_ref().unwrap().plan.events(),
        plans[3].events()
    );
    assert_eq!(
        rt.pending_plan.as_ref().unwrap().events(),
        plans[2].events()
    );
    assert_eq!(ui.retired_plans.slots(), 2);
    assert_eq!(rt.commands.slots(), 1);

    // Drain the returned plans on the control thread. The held plan flushes
    // and the queued fourth replacement is then accepted, returning the old
    // active plan and the previously held one.
    let first = ui.retired_plans.pop().unwrap();
    let second = ui.retired_plans.pop().unwrap();
    assert_eq!(first.events(), plans[0].events());
    assert_eq!(second.events(), plans[1].events());
    let _ = stereo(&mut rt, 128, &[128]);
    assert_eq!(
        rt.looping.as_ref().unwrap().plan.events(),
        plans[4].events()
    );
    assert!(rt.pending_plan.is_none());
    assert_eq!(ui.retired_plans.slots(), 2);
    let third = ui.retired_plans.pop().unwrap();
    let fourth = ui.retired_plans.pop().unwrap();
    assert_eq!(third.events(), plans[2].events());
    assert_eq!(fourth.events(), plans[3].events());
    assert!(ui.retired_plans.is_empty());
    assert_eq!(rt.commands.slots(), 0);

    // Nothing is retained or returned any more; the active plan keeps looping.
    let _ = stereo(&mut rt, 128, &[128]);
    assert_eq!(
        rt.looping.as_ref().unwrap().plan.events(),
        plans[4].events()
    );
    assert!(rt.pending_plan.is_none());
    assert!(ui.retired_plans.is_empty());
}

#[test]
fn zero_frame_plan_is_returned_without_disturbing_the_loop() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plan = loop_plan(&[0, 4, 8, 12], 120.0, 48_000);
    ui.send(Command::Load(mark_clip())).unwrap();
    ui.send(Command::StartLoop(Plan::default())).unwrap();
    let samples = stereo(&mut rt, 128, &[128]);
    assert!(samples.iter().all(|&value| value == 0.0));
    assert!(rt.looping.is_none());
    assert!(!rt.status.looping.load(Relaxed));
    assert!(ui.retired_plans.slots() == 1);
    let returned = ui.retired_plans.pop().unwrap();
    assert_eq!(returned.frames(), 0);
    assert!(returned.events().is_empty());

    // A zero-frame plan arriving while a loop runs is returned and ignored;
    // the active bar continues from its current position (no reset to 0).
    ui.send(Command::StartLoop(plan.clone())).unwrap();
    let _ = stereo(&mut rt, 128, &[128]); // bar_pos 0..128, trigger at 0
    ui.send(Command::StartLoop(Plan::default())).unwrap();
    let continued = stereo(&mut rt, 128, &[128]); // bar_pos 128..256, no trigger
    assert!(continued.iter().all(|&value| value == 0.0));
    assert_eq!(rt.looping.as_ref().unwrap().plan.events(), plan.events());
    assert_eq!(rt.status.loop_position.load(Relaxed), 256);
    assert!(rt.pending_plan.is_none());
    assert_eq!(ui.retired_plans.slots(), 1);
    let returned = ui.retired_plans.pop().unwrap();
    assert_eq!(returned.frames(), 0);
}

#[test]
fn loop_render_and_plan_replacement_do_not_touch_the_allocator() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plans: Vec<Plan> = (0..5)
        .map(|index| loop_plan(&[0, 4, 8, 12], 60.0 + index as f64, 48_000))
        .collect();
    ui.send(Command::Load(mark_clip())).unwrap();
    ui.send(Command::StartLoop(plans[0].clone())).unwrap();
    let mut block = [0.0f32; 512]; // 256 stereo frames
    // Apply the load and the first plan before measuring.
    rt.render(&mut block, 2);
    // Queue four replacements. Inside the measured blocks the return queue
    // fills with the first two replaced plans, the third old plan is retained
    // in `pending_plan`, and the fourth replacement waits in the command
    // queue. No plan may be dropped (deallocated) in the callback.
    for plan in &plans[1..] {
        ui.send(Command::StartLoop(plan.clone())).unwrap();
    }
    let counts = allocation_counter::measure(|| {
        rt.render(&mut block, 2);
        rt.render(&mut block, 2);
        rt.render(&mut block, 2);
    });
    assert_eq!(counts.count_total, 0, "loop render allocated");
    assert_eq!(counts.count_current, 0, "loop render released memory");
    assert_eq!(
        rt.looping.as_ref().unwrap().plan.events(),
        plans[3].events()
    );
    assert_eq!(
        rt.pending_plan.as_ref().unwrap().events(),
        plans[2].events()
    );
    assert_eq!(ui.retired_plans.slots(), 2);

    // Outside the measured callback: free the returned plans, then render to
    // flush the held plan and accept the queued fourth plan.
    ui.collect_retired();
    assert!(rt.pending_plan.is_some());
    assert!(ui.retired_plans.is_empty());
    rt.render(&mut block, 2);
    assert_eq!(
        rt.looping.as_ref().unwrap().plan.events(),
        plans[4].events()
    );
    assert!(rt.pending_plan.is_none());
    assert_eq!(ui.retired_plans.slots(), 2);
    let third = ui.retired_plans.pop().unwrap();
    let fourth = ui.retired_plans.pop().unwrap();
    assert_eq!(third.events(), plans[2].events());
    assert_eq!(fourth.events(), plans[3].events());
    assert!(ui.retired_plans.is_empty());
}

// ---- R3: Channel Rack and bounded voice pool -------------------------------

use crate::{MAX_VOICES, Rack};

/// Constant stereo clip of `frames` samples at 48 kHz.
fn constant_clip(frames: usize, left: f32, right: f32) -> Clip {
    Clip {
        original: None,
        frames: vec![[left, right]; frames].into(),
        rate: 48_000,
    }
}

/// Rack from `(channel id, clip)` pairs; clips are shared by clone.
fn rack_of(channels: &[(u64, Clip)]) -> Rack {
    let mut rack = Rack::new();
    for (channel, clip) in channels {
        rack.insert(ChannelId(*channel), clip.clone());
    }
    rack
}

/// One 1/16 note on `channel` at zero-based `step` (240 ticks = 6 000 frames
/// at 120 BPM / 48 kHz). C4 and velocity 100 preserve the original sound.
fn step_note(channel: u64, step: usize) -> Note {
    let step_ticks = PPQ / 4;
    Note {
        channel: ChannelId(channel),
        start: step as u64 * step_ticks,
        length: step_ticks,
        key: 60,
        velocity: 100,
    }
}

/// One 4/4 bar of 3840 ticks with the given notes.
fn bar_pattern(notes: Vec<Note>) -> Pattern {
    Pattern {
        name: "rack test bar".into(),
        length: 4 * PPQ,
        notes,
        chords: Vec::new(),
    }
}

fn active_voices(rt: &Renderer) -> usize {
    rt.voices.iter().filter(|slot| slot.is_some()).count()
}

/// Render `total_frames` frames with the repeating block sizes and return
/// every interleaved output sample. Result buffers are built outside any
/// allocation measurement.
fn render_interleaved(
    rt: &mut Renderer,
    total_frames: usize,
    sizes: &[usize],
    channels: usize,
) -> Vec<f32> {
    assert!(!sizes.is_empty() && sizes.iter().all(|&size| size > 0));
    assert!(channels > 0);
    let widest = sizes.iter().copied().max().unwrap();
    let mut buffer = vec![0.0f32; widest * channels];
    let mut samples = Vec::with_capacity(total_frames * channels);
    let mut rendered = 0usize;
    let mut block = 0usize;
    while rendered < total_frames {
        let frames = sizes[block % sizes.len()].min(total_frames - rendered);
        let out = &mut buffer[..frames * channels];
        rt.render(out, channels);
        samples.extend_from_slice(out);
        rendered += frames;
        block += 1;
    }
    samples
}

/// Fresh pair with a rack installed and `plan` looping, with no legacy clip.
fn start_rack(rack: Rack, plan: &Plan) -> (Control, Renderer) {
    let (mut ui, rt) = pair(Arc::default());
    ui.send(Command::SetRack(rack)).unwrap();
    ui.send(Command::StartLoop(plan.clone())).unwrap();
    (ui, rt)
}

/// First rack channel's left level (test racks below use channel 1).
fn rack_level(rack: &Rack) -> f32 {
    rack.get(ChannelId(1)).unwrap().frames()[0][0]
}

/// Eight-channel rack; channel k has the constant stereo level
/// `[scale * k, -scale * k]` for `frames` frames.
fn eight_channel_rack(scale: f32, frames: usize) -> Rack {
    let mut rack = Rack::new();
    for channel in 1..=8u64 {
        let level = scale * channel as f32;
        rack.insert(ChannelId(channel), constant_clip(frames, level, -level));
    }
    rack
}

/// One bar whose NoteOns are eight channels at frame 0, the same eight at
/// frame 24 000, and a single channel-8 NoteOn at frame 48 000: exactly
/// MAX_VOICES after the second batch, then one steal from the oldest batch.
fn tracker_plan() -> Plan {
    let mut notes = Vec::new();
    for channel in 1..=8u64 {
        notes.push(step_note(channel, 0));
        notes.push(step_note(channel, 4));
    }
    notes.push(step_note(8, 8));
    Plan::compile(&bar_pattern(notes), 120.0, 48_000).unwrap()
}

#[test]
fn two_rack_channels_trigger_at_the_same_frame_and_mix_in_stereo_mono_and_extra_outputs() {
    let rack = rack_of(&[
        (1, constant_clip(2000, 0.25, -0.125)),
        (2, constant_clip(2000, 0.125, 0.375)),
    ]);
    let plan = Plan::compile(
        &bar_pattern(vec![step_note(1, 0), step_note(2, 0)]),
        120.0,
        48_000,
    )
    .unwrap();
    assert_eq!(note_on_frames(&plan), vec![0, 0]);

    // Both NoteOns are on frame 0 of distinct channels: two voices start
    // together in the two lowest free slots even with no legacy clip loaded.
    let (_ui, mut rt) = start_rack(rack.clone(), &plan);
    let stereo_out = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(stereo_out.len(), 256);
    assert_eq!(&stereo_out[0..2], &[0.0, 0.0]);
    // Frame 1: both natural fade-ins at 1/64. Left = (0.25 + 0.125) / 64,
    // right = (-0.125 + 0.375) / 64.
    assert_eq!(stereo_out[2], 0.375 / 64.0);
    assert_eq!(stereo_out[3], 0.25 / 64.0);
    // From frame 64 both channels sum simultaneously in stereo.
    assert_eq!(&stereo_out[128..130], &[0.375, 0.25]);
    assert_eq!(&stereo_out[254..256], &[0.375, 0.25]);
    assert!(rt.clip.is_none());
    assert!(
        rt.cursor.is_none(),
        "rack NoteOns do not use the legacy voice"
    );
    assert_eq!(active_voices(&rt), 2);
    let low = rt.voices[0].unwrap();
    assert_eq!((low.channel, low.pos, low.order), (ChannelId(1), 128, 0));
    let high = rt.voices[1].unwrap();
    assert_eq!((high.channel, high.pos, high.order), (ChannelId(2), 128, 1));
    assert_eq!(rt.next_order, 2);

    // Mono output receives half the stereo sum: (0.375 + 0.25) / 2 = 0.3125.
    let (_ui, mut rt) = start_rack(rack.clone(), &plan);
    let mono = render_interleaved(&mut rt, 128, &[128], 1);
    assert_eq!(mono.len(), 128);
    assert_eq!(mono[0], 0.0);
    assert_eq!(mono[64], 0.3125);
    assert_eq!(mono[127], 0.3125);
    assert_eq!(active_voices(&rt), 2);

    // Extra device channels stay silent while the first two carry the mix.
    let (_ui, mut rt) = start_rack(rack, &plan);
    let four = render_interleaved(&mut rt, 128, &[128], 4);
    assert_eq!(four.len(), 512);
    assert_eq!(&four[0..4], &[0.0, 0.0, 0.0, 0.0]);
    assert_eq!(&four[64 * 4..64 * 4 + 4], &[0.375, 0.25, 0.0, 0.0]);
    assert_eq!(&four[127 * 4..128 * 4], &[0.375, 0.25, 0.0, 0.0]);
}

#[test]
fn two_note_ons_on_one_channel_same_frame_start_one_voice_each() {
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(Command::SetRack(rack_of(&[(
        1,
        constant_clip(2000, 0.125, -0.0625),
    )])))
    .unwrap();
    // Two notes of the same channel both start at tick 0: the plan yields two
    // NoteOn events for channel 1 on frame 0.
    let plan = Plan::compile(
        &bar_pattern(vec![
            step_note(1, 0),
            Note {
                channel: ChannelId(1),
                start: 0,
                length: PPQ / 4,
                key: 64,
                velocity: 90,
            },
        ]),
        120.0,
        48_000,
    )
    .unwrap();
    assert_eq!(note_on_frames(&plan), vec![0, 0]);
    ui.send(Command::StartLoop(plan)).unwrap();

    let samples = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(
        active_voices(&rt),
        2,
        "one voice per NoteOn on the same channel and frame"
    );
    let first = rt.voices[0].unwrap();
    assert_eq!(
        (first.channel, first.order, first.pos),
        (ChannelId(1), 0, 128)
    );
    let second = rt.voices[1].unwrap();
    assert_eq!(
        (second.channel, second.order, second.pos),
        (ChannelId(1), 1, 161)
    );
    assert_eq!(rt.next_order, 2);
    // The second voice plays a major third up, at 90% gain.
    assert_eq!(&samples[128..130], &[0.2375, -0.11875]);
    assert_eq!(&samples[254..256], &[0.2375, -0.11875]);
}

#[test]
fn multi_channel_rack_output_is_identical_across_block_partitions() {
    let vary_left = Clip {
        original: None,
        frames: (0..3000)
            .map(|i| [((i % 8) + 1) as f32 * 0.0625, -0.25])
            .collect::<Vec<[f32; 2]>>()
            .into(),
        rate: 48_000,
    };
    let vary_right = Clip {
        original: None,
        frames: (0..2500)
            .map(|i| [-0.125, ((i % 4) + 1) as f32 * 0.0625])
            .collect::<Vec<[f32; 2]>>()
            .into(),
        rate: 48_000,
    };
    let rack = rack_of(&[
        (1, vary_left),
        (2, vary_right),
        (3, constant_clip(700, 0.03125, -0.03125)),
    ]);
    // Triggers: channels 1+2 at frame 0, channel 2 at 24 000, channel 1 at
    // 48 000, channel 3 at 90 000, and channels 1+2 again on the 96 000 seam.
    let plan = Plan::compile(
        &bar_pattern(vec![
            step_note(1, 0),
            step_note(2, 0),
            step_note(2, 4),
            step_note(1, 8),
            step_note(3, 15),
        ]),
        120.0,
        48_000,
    )
    .unwrap();
    assert_eq!(note_on_frames(&plan), vec![0, 0, 24_000, 48_000, 90_000]);
    assert_eq!(plan.frames(), 96_000);

    let layouts: [&[usize]; 6] = [
        &[512],
        &[257],
        &[64],
        &[1],
        &[1, 64, 257, 512],
        &[257, 1, 64, 512, 3],
    ];
    let mut baseline: Option<Vec<f32>> = None;
    for sizes in layouts {
        let (_ui, mut rt) = start_rack(rack.clone(), &plan);
        let samples = render_interleaved(&mut rt, 100_000, sizes, 2);
        assert_eq!(samples.len(), 200_000);
        match &baseline {
            Some(expected) => assert_eq!(&samples, expected, "block layout {sizes:?}"),
            None => baseline = Some(samples),
        }
    }
    let samples = baseline.expect("at least one layout");
    // Frame 64: ch1 at position 64 plays 0.0625 / -0.25; ch2 at position 64
    // plays -0.125 / 0.0625. Both are at natural full gain.
    assert_eq!(&samples[64 * 2..64 * 2 + 2], &[-0.0625, -0.1875]);
    // Frame 24 000: ch2's second note starts from sample 0 (zero gain); ch1's
    // first 3000-frame clip has already ended.
    assert_eq!(&samples[24_000 * 2..24_000 * 2 + 2], &[0.0, 0.0]);
    assert_eq!(&samples[24_064 * 2..24_064 * 2 + 2], &[-0.125, 0.0625]);
    // Frame 48 000: ch1's second note starts; ch2's earlier voice has ended.
    assert_eq!(&samples[48_000 * 2..48_000 * 2 + 2], &[0.0, 0.0]);
    assert_eq!(&samples[48_064 * 2..48_064 * 2 + 2], &[0.0625, -0.25]);
    // Frame 96 000 is the seam: both channels retrigger from sample 0 (zero
    // gain); frame 96 064 sums both new voices.
    assert_eq!(&samples[96_000 * 2..96_000 * 2 + 2], &[0.0, 0.0]);
    assert_eq!(&samples[96_064 * 2..96_064 * 2 + 2], &[-0.0625, -0.1875]);
}

#[test]
fn voice_pool_steals_the_oldest_started_voice_deterministically() {
    let mut rack = Rack::new();
    for channel in 1..=8u64 {
        let level = channel as f32 / 512.0;
        rack.insert(ChannelId(channel), constant_clip(100_000, level, -level));
    }
    let plan = tracker_plan();
    // NoteOn frames: eight channels at 0, eight again at 24 000, channel 8 at
    // 48 000. Sum of channel levels 1..=8 is 36/512.
    assert_eq!(
        note_on_frames(&plan),
        vec![
            0, 0, 0, 0, 0, 0, 0, 0, 24_000, 24_000, 24_000, 24_000, 24_000, 24_000, 24_000, 24_000,
            48_000,
        ]
    );
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(Command::SetRack(rack)).unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    let samples = render_interleaved(&mut rt, 48_100, &[257], 2);
    let left = |frame: usize| samples[frame * 2];
    let right = |frame: usize| samples[frame * 2 + 1];

    // Frame 0: every voice starts at sample 0 with the natural fade-in gain 0.
    assert_eq!((left(0), right(0)), (0.0, 0.0));
    // Frame 64: batch 1 has faded in fully: sum 36/512.
    assert_eq!((left(64), right(64)), (36.0 / 512.0, -36.0 / 512.0));
    assert_eq!((left(24_000), right(24_000)), (36.0 / 512.0, -36.0 / 512.0));
    // Frame 24 064: batch 2 has faded in too: 2 * 36 / 512 = 72/512.
    assert_eq!((left(24_064), right(24_064)), (72.0 / 512.0, -72.0 / 512.0));
    assert_eq!(active_voices(&rt), 16);
    assert_eq!(rt.next_order, 17);

    // At frame 48 000 all 16 slots are active. The new channel-8 NoteOn steals
    // the oldest-started voice: order 0, which is batch-1 channel 1 in slot 0
    // (level 1/512). The new channel-8 voice starts at sample 0 with gain 0,
    // so the sum at that frame is 72/512 - 1/512 = 71/512. Without stealing
    // (or with any other victim) the value would differ, e.g. 72/512.
    assert_eq!((left(48_000), right(48_000)), (71.0 / 512.0, -71.0 / 512.0));
    assert_ne!(left(48_000), 72.0 / 512.0);
    // By frame 48 064 the new channel-8 voice is at full gain: 71/512 + 8/512.
    assert_eq!((left(48_064), right(48_064)), (79.0 / 512.0, -79.0 / 512.0));
    assert_eq!(left(48_099), 79.0 / 512.0);
    assert_eq!(right(48_099), -79.0 / 512.0);

    // Slot 0 was taken by the newest channel-8 voice (order 16); slots 1..7
    // keep batch-1 channels 2..8; slots 8..15 keep batch-2 channels 1..8.
    let slot0 = rt.voices[0].unwrap();
    assert_eq!(
        (slot0.channel, slot0.order, slot0.pos),
        (ChannelId(8), 16, 100)
    );
    let slot1 = rt.voices[1].unwrap();
    assert_eq!(
        (slot1.channel, slot1.order, slot1.pos),
        (ChannelId(2), 1, 48_100)
    );
    let slot7 = rt.voices[7].unwrap();
    assert_eq!(
        (slot7.channel, slot7.order, slot7.pos),
        (ChannelId(8), 7, 48_100)
    );
    let slot8 = rt.voices[8].unwrap();
    assert_eq!(
        (slot8.channel, slot8.order, slot8.pos),
        (ChannelId(1), 8, 24_100)
    );
    let slot15 = rt.voices[15].unwrap();
    assert_eq!(
        (slot15.channel, slot15.order, slot15.pos),
        (ChannelId(8), 15, 24_100)
    );
    assert_eq!(active_voices(&rt), 16);
    assert_eq!(rt.next_order, 17);
}

#[test]
fn stop_loop_releases_rack_voices_and_keeps_manual_legacy_voice() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plan = loop_plan(&[0], 120.0, 48_000);
    ui.send(Command::Load(constant_clip(1000, 0.5, -0.25)))
        .unwrap();
    ui.send(Command::SetRack(rack_of(&[(
        1,
        constant_clip(1000, 0.25, -0.125),
    )])))
    .unwrap();
    ui.send(Command::StartLoop(plan.clone())).unwrap();
    let first = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(&first[0..2], &[0.0, 0.0]);
    assert_eq!(&first[128..130], &[0.25, -0.125]);
    assert_eq!(active_voices(&rt), 1);
    assert_eq!(rt.voices[0].unwrap().pos, 128);
    assert!(
        rt.cursor.is_none(),
        "loop NoteOn did not start the legacy voice"
    );
    assert!(rt.looping.is_some());
    // The SetRack replacement returned the previous empty rack.
    assert_eq!(ui.retired_racks.slots(), 1);
    assert!(ui.retired_racks.pop().unwrap().is_empty());
    assert!(ui.retired_racks.is_empty());

    // Manual Trigger starts the legacy voice at the same boundary as
    // StopLoop: the loop stops, its rack voice releases over 64 frames, and
    // the manually started legacy voice keeps playing.
    ui.send(Command::Trigger).unwrap();
    ui.send(Command::StopLoop).unwrap();
    let released = render_interleaved(&mut rt, 128, &[128], 2);
    assert!(rt.looping.is_none());
    assert!(!rt.status.looping.load(Relaxed));
    assert_eq!(rt.status.loop_position.load(Relaxed), 0);
    assert!(!rt.voice_from_loop);
    assert_eq!(
        rt.cursor,
        Some(128),
        "manual voice continues after StopLoop"
    );
    assert_eq!(
        active_voices(&rt),
        0,
        "rack slot is free after the 64-frame release"
    );
    assert!(rt.pending_plan.is_none());
    assert_eq!(ui.retired_plans.slots(), 1);
    let returned = ui.retired_plans.pop().unwrap();
    assert_eq!(returned.events(), plan.events());
    assert!(ui.retired_racks.is_empty());

    // Frames 0..63 combine the legacy fade-in with the rack release fade;
    // from frame 64 only the manual legacy voice remains.
    assert_eq!(&released[0..2], &[0.25, -0.125]);
    // Frame 1: legacy 0.5/64 + rack 0.25*63/64; right is the mirrored sum.
    assert_eq!(released[2], 0.25390625);
    assert_eq!(released[3], -(0.125 * 63.0 / 64.0 + 0.25 / 64.0));
    // Frame 63: legacy 0.5*63/64 + rack 0.25/64.
    assert_eq!(released[2 * 63], 0.49609375);
    assert_eq!(released[2 * 63 + 1], -(0.25 * 63.0 / 64.0 + 0.125 / 64.0));
    for frame in 64..128 {
        assert_eq!(
            &released[2 * frame..2 * frame + 2],
            &[0.5, -0.25],
            "manual legacy voice only at frame {frame}"
        );
    }
    // The manual voice plays on normally after the loop is gone.
    let more = render_interleaved(&mut rt, 100, &[100], 2);
    assert!(
        more.as_chunks::<2>()
            .0
            .iter()
            .all(|pair| *pair == [0.5f32, -0.25])
    );
    assert_eq!(rt.cursor, Some(228));
    assert_eq!(active_voices(&rt), 0);
}

#[test]
fn stop_releases_all_rack_voices_and_stops_the_legacy_voice() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plan = Plan::compile(
        &bar_pattern(vec![step_note(1, 0), step_note(2, 0)]),
        120.0,
        48_000,
    )
    .unwrap();
    ui.send(Command::Load(constant_clip(1000, 0.5, -0.25)))
        .unwrap();
    ui.send(Command::Trigger).unwrap();
    ui.send(Command::SetRack(rack_of(&[
        (1, constant_clip(1000, 0.25, -0.25)),
        (2, constant_clip(1000, 0.125, 0.125)),
    ])))
    .unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    let first = render_interleaved(&mut rt, 128, &[128], 2);
    // Frame 64: legacy 0.5/-0.25 + rack 0.25/-0.25 + rack 0.125/0.125.
    assert_eq!(&first[128..130], &[0.875, -0.375]);
    assert_eq!(rt.cursor, Some(128));
    assert_eq!(active_voices(&rt), 2);
    assert!(rt.looping.is_some());

    ui.send(Command::Stop).unwrap();
    let stopped = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(rt.cursor, None);
    assert!(!rt.voice_from_loop);
    assert!(rt.looping.is_none());
    assert!(!rt.status.looping.load(Relaxed));
    assert_eq!(rt.status.position.load(Relaxed), 0);
    assert_eq!(active_voices(&rt), 0);
    assert_eq!(ui.retired_plans.slots(), 1);
    let returned = ui.retired_plans.pop().unwrap();
    assert_eq!(returned.frames(), 96_000);
    assert!(rt.pending_plan.is_none());

    // Stop fades the legacy voice through its tail and releases both rack
    // voices with the same ramp: frame j is (64-j)/64 * [0.875, -0.375].
    assert_eq!(&stopped[0..2], &[0.875, -0.375]);
    assert_eq!(stopped[2], 0.875 * 63.0 / 64.0);
    assert_eq!(stopped[3], -(0.375 * 63.0 / 64.0));
    assert_eq!(stopped[2 * 63], 0.013671875);
    assert_eq!(stopped[2 * 63 + 1], -0.005859375);
    assert!(stopped[2 * 64..].iter().all(|&v| v == 0.0));
    let silent = render_interleaved(&mut rt, 128, &[128], 2);
    assert!(silent.iter().all(|&v| v == 0.0));
    assert_eq!(rt.status.position.load(Relaxed), 0);
}

#[test]
fn natural_end_frees_the_slot_and_next_trigger_reuses_lowest_free_slot() {
    let (mut ui, mut rt) = pair(Arc::default());
    let rack = rack_of(&[(1, constant_clip(256, 0.5, -0.25))]);
    let plan = Plan::compile(
        &bar_pattern(vec![step_note(1, 0), step_note(1, 1)]),
        120.0,
        48_000,
    )
    .unwrap();
    assert_eq!(note_on_frames(&plan), vec![0, 6_000]);
    ui.send(Command::SetRack(rack)).unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    let samples = render_interleaved(&mut rt, 6_065, &[257], 2);

    // First voice: 256-frame clip. At position 64 the natural fade-in is
    // complete; positions 64..=191 are full gain. Position 254 (len-1-pos=1)
    // has gain 1/64; position 255 has gain 0 and the slot becomes free.
    assert_eq!(samples[0], 0.0);
    assert_eq!(&samples[2 * 64..2 * 64 + 2], &[0.5, -0.25]);
    assert_eq!(&samples[2 * 128..2 * 128 + 2], &[0.5, -0.25]);
    assert_eq!(samples[2 * 254], 0.5 / 64.0);
    assert_eq!(samples[2 * 254 + 1], -0.25 / 64.0);
    assert_eq!(samples[2 * 255], 0.0);
    assert!(samples[2 * 256..2 * 6_000].iter().all(|&v| v == 0.0));

    // The step-1 note starts at frame 6 000 in the lowest free slot 0.
    assert_eq!(&samples[2 * 6_000..2 * 6_000 + 2], &[0.0, 0.0]);
    assert_eq!(samples[2 * 6_063], 0.5 * 63.0 / 64.0);
    assert_eq!(samples[2 * 6_063 + 1], -0.25 * 63.0 / 64.0);
    assert_eq!(&samples[2 * 6_064..2 * 6_064 + 2], &[0.5, -0.25]);
    let voice = rt.voices[0].expect("second NoteOn reuses slot 0");
    assert_eq!(voice.channel, ChannelId(1));
    assert_eq!(voice.pos, 65);
    assert_eq!(voice.order, 1);
    assert_eq!(voice.release, None);
    assert_eq!(active_voices(&rt), 1);
    assert_eq!(rt.next_order, 2);
}

#[test]
fn missing_rack_channel_is_silent_and_never_falls_back_to_the_legacy_clip() {
    // A legacy clip is loaded but never triggered manually; the non-empty rack
    // only has channel 2.
    let rack = rack_of(&[(2, constant_clip(1000, 0.25, 0.25))]);
    let absent = Plan::compile(
        &bar_pattern(vec![step_note(1, 0), step_note(3, 0)]),
        120.0,
        48_000,
    )
    .unwrap();
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(Command::Load(constant_clip(1000, 0.5, -0.25)))
        .unwrap();
    ui.send(Command::SetRack(rack.clone())).unwrap();
    ui.send(Command::StartLoop(absent)).unwrap();
    let samples = render_interleaved(&mut rt, 128, &[128], 2);
    assert!(
        samples.iter().all(|&v| v == 0.0),
        "no legacy fallback for channels missing from the rack"
    );
    assert_eq!(active_voices(&rt), 0);
    assert_eq!(
        rt.next_order, 0,
        "missing channels consume no trigger order"
    );
    assert!(
        rt.cursor.is_none(),
        "legacy voice must not be triggered by missing rack channels"
    );
    assert!(rt.looping.is_some());
    let _ = ui;

    // With channel 1 and 2 in the plan and only channel 2 in the rack, only
    // channel 2 sounds; channel 1 stays silent without legacy fallback.
    let mixed = Plan::compile(
        &bar_pattern(vec![step_note(1, 0), step_note(2, 0)]),
        120.0,
        48_000,
    )
    .unwrap();
    let (mut ui2, mut rt2) = pair(Arc::default());
    ui2.send(Command::Load(constant_clip(1000, 0.5, -0.25)))
        .unwrap();
    ui2.send(Command::SetRack(rack)).unwrap();
    ui2.send(Command::StartLoop(mixed)).unwrap();
    let samples = render_interleaved(&mut rt2, 128, &[128], 2);
    assert_eq!(&samples[0..2], &[0.0, 0.0]);
    // Channel 2's voice alone: 0.25 at natural full gain from frame 64.
    assert_eq!(&samples[128..130], &[0.25, 0.25]);
    assert_eq!(&samples[254..256], &[0.25, 0.25]);
    assert_eq!(active_voices(&rt2), 1);
    assert_eq!(rt2.voices[0].unwrap().channel, ChannelId(2));
    assert!(rt2.cursor.is_none());
    assert_eq!(rt2.next_order, 1);
}

#[test]
fn removing_a_channel_deactivates_its_voices_and_replacement_keeps_positions() {
    let rack_a = rack_of(&[(1, constant_clip(1000, 0.25, -0.125))]);
    let rack_b = rack_of(&[(1, constant_clip(1000, 0.5, 0.125))]);
    let rack_c = rack_of(&[(2, constant_clip(1000, 0.25, 0.25))]);
    let plan = Plan::compile(
        &bar_pattern(vec![step_note(1, 0), step_note(1, 1)]),
        120.0,
        48_000,
    )
    .unwrap();
    assert_eq!(note_on_frames(&plan), vec![0, 6_000]);
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(Command::SetRack(rack_a.clone())).unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    let first = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(&first[128..130], &[0.25, -0.125]);
    assert_eq!(active_voices(&rt), 1);
    assert_eq!(rt.voices[0].unwrap().pos, 128);
    assert_eq!(rt.next_order, 1);
    // The initial empty rack returned by SetRack is drained implicitly on the
    // next control call; drain it explicitly here.
    assert!(ui.retired_racks.pop().unwrap().is_empty());

    // Replace channel 1's clip while its voice is sounding. The voice holds
    // no clip: at the next sample it reads the new rack at its stored
    // position 128, with no fade-in restart and no new trigger order.
    ui.send(Command::SetRack(rack_b.clone())).unwrap();
    let second = render_interleaved(&mut rt, 1, &[1], 2);
    assert_eq!(&second[..], &[0.5, 0.125]);
    let voice = rt.voices[0].unwrap();
    assert_eq!(
        (voice.channel, voice.pos, voice.order),
        (ChannelId(1), 129, 0)
    );
    assert_eq!(active_voices(&rt), 1);
    assert_eq!(rt.next_order, 1);
    let returned_a = ui.retired_racks.pop().unwrap();
    assert!(returned_a.contains(ChannelId(1)));
    assert_eq!(
        returned_a.get(ChannelId(1)).unwrap().frames()[0],
        [0.25, -0.125]
    );
    assert_eq!(ui.retired_racks.slots(), 0);

    // Replace with a rack that no longer contains channel 1: its voice is
    // deactivated at the very next sample and the old rack comes back.
    ui.send(Command::SetRack(rack_c)).unwrap();
    let third = render_interleaved(&mut rt, 1, &[1], 2);
    assert_eq!(&third[..], &[0.0, 0.0]);
    assert_eq!(active_voices(&rt), 0);
    assert!(rt.voices[0].is_none());
    assert_eq!(rt.next_order, 1, "removal is not a trigger");
    let returned_b = ui.retired_racks.pop().unwrap();
    assert_eq!(
        returned_b.get(ChannelId(1)).unwrap().frames()[0],
        [0.5, 0.125]
    );
    assert!(!returned_b.contains(ChannelId(2)));

    // The later NoteOn at frame 6 000 targets channel 1, which is still
    // missing from the active rack: silence, no fallback, no slot consumed.
    let rest = render_interleaved(&mut rt, 6_001 - 130, &[257], 2);
    assert!(rest.iter().all(|&v| v == 0.0));
    assert_eq!(active_voices(&rt), 0);
    assert_eq!(rt.next_order, 1);
}

#[test]
fn manual_trigger_and_load_do_not_stop_rack_voices() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plan = loop_plan(&[0], 120.0, 48_000);
    ui.send(Command::Load(constant_clip(1000, 0.5, -0.25)))
        .unwrap();
    ui.send(Command::SetRack(rack_of(&[(
        1,
        constant_clip(1000, 0.25, -0.125),
    )])))
    .unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    let first = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(&first[128..130], &[0.25, -0.125]);
    assert_eq!(rt.voices[0].unwrap().pos, 128);
    assert!(rt.cursor.is_none());

    // A manual Trigger starts the legacy voice; the rack voice keeps its slot
    // and position and mixes with it.
    ui.send(Command::Trigger).unwrap();
    let second = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(&second[0..2], &[0.25, -0.125]); // rack only, legacy gain 0
    assert_eq!(&second[128..130], &[0.75, -0.375]); // frame 64: both full
    assert_eq!(&second[2 * 127..2 * 127 + 2], &[0.75, -0.375]);
    assert_eq!(rt.cursor, Some(128));
    assert_eq!(rt.voices[0].unwrap().pos, 256);
    assert_eq!(active_voices(&rt), 1);
    assert!(!rt.voice_from_loop);

    // Loading a new legacy clip returns the old legacy clip through the tail
    // fade and leaves the rack voice alone: it continues at position 256 in
    // its current clip, while the newly loaded legacy clip is not started.
    ui.send(Command::Load(constant_clip(1000, 0.125, 0.5)))
        .unwrap();
    let third = render_interleaved(&mut rt, 128, &[128], 2);
    // Frame 0: rack [0.25, -0.125] + first old-voice tail frame [0.5, -0.25].
    assert_eq!(&third[0..2], &[0.75, -0.375]);
    // Frame 63: rack + the old voice tail at 1/64 gain.
    assert_eq!(third[2 * 63], 0.25 + 0.5 / 64.0);
    assert_eq!(third[2 * 63 + 1], -0.125 - 0.25 / 64.0);
    // From frame 64 only the rack voice remains.
    for frame in 64..128 {
        assert_eq!(
            &third[2 * frame..2 * frame + 2],
            &[0.25, -0.125],
            "rack voice only at frame {frame}"
        );
    }
    assert_eq!(rt.cursor, None, "loaded legacy clip was not triggered");
    assert_eq!(rt.voices[0].unwrap().pos, 384);
    assert_eq!(active_voices(&rt), 1);
}

#[test]
fn replacing_the_loop_plan_leaves_sounding_rack_voices_to_finish() {
    let (mut ui, mut rt) = pair(Arc::default());
    let first_plan = loop_plan(&[0], 120.0, 48_000);
    let silent_bar = loop_plan(&[], 120.0, 48_000);
    ui.send(Command::SetRack(rack_of(&[(
        1,
        constant_clip(1000, 0.25, -0.125),
    )])))
    .unwrap();
    ui.send(Command::StartLoop(first_plan.clone())).unwrap();
    let first = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(&first[128..130], &[0.25, -0.125]);
    assert_eq!(rt.voices[0].unwrap().pos, 128);
    assert_eq!(rt.voices[0].unwrap().order, 0);

    // A new silent plan replaces the loop. The old plan comes back, but the
    // sounding rack voice is neither released nor dropped: it continues from
    // position 128 in its clip.
    ui.send(Command::StartLoop(silent_bar.clone())).unwrap();
    let second = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(
        rt.looping.as_ref().unwrap().plan.events(),
        silent_bar.events()
    );
    assert_eq!(ui.retired_plans.slots(), 1);
    let returned = ui.retired_plans.pop().unwrap();
    assert_eq!(returned.events(), first_plan.events());
    assert!(rt.pending_plan.is_none());
    assert!(
        second
            .as_chunks::<2>()
            .0
            .iter()
            .all(|pair| *pair == [0.25f32, -0.125])
    );
    assert_eq!(rt.voices[0].unwrap().pos, 256);
    assert_eq!(active_voices(&rt), 1);

    // The 1000-frame clip plays to its natural end (natural fade over the last
    // 64 frames), then the slot frees even though the silent bar loops on.
    let rest = render_interleaved(&mut rt, 1000, &[257], 2);
    // Rest frame i is clip position 256 + i. Position 936 has gain 63/64;
    // position 999 has gain 0; position 1000 ends the voice.
    assert_eq!(rest[0], 0.25);
    assert_eq!(rest[2 * 680], 0.25 * 63.0 / 64.0);
    assert_eq!(rest[2 * 743], 0.0);
    assert!(rest[2 * 744..].iter().all(|&v| v == 0.0));
    assert_eq!(active_voices(&rt), 0);
    assert!(rt.voices[0].is_none());
    assert!(rt.looping.is_some(), "silent plan keeps looping");
}

#[test]
fn empty_rack_restores_the_legacy_loop_trigger_path() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plan = Plan::compile(
        &bar_pattern(vec![step_note(1, 0), step_note(1, 1)]),
        120.0,
        48_000,
    )
    .unwrap();
    ui.send(Command::Load(mark_clip())).unwrap();
    ui.send(Command::SetRack(rack_of(&[(
        1,
        constant_clip(1000, 0.25, -0.125),
    )])))
    .unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    let first = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(&first[128..130], &[0.25, -0.125]);
    assert_eq!(active_voices(&rt), 1);
    assert!(
        rt.cursor.is_none(),
        "legacy clip not started while the rack is non-empty"
    );
    // The initial empty rack came back from SetRack; drain it on the control
    // thread before the next replacement.
    assert!(ui.retired_racks.pop().unwrap().is_empty());
    assert!(ui.retired_racks.is_empty());

    // An empty rack snapshot makes channel 1 missing at once (the rack voice
    // is deactivated) and restores the legacy R2 loop path: the next NoteOn
    // at frame 6 000 retriggers the loaded two-frame marker clip.
    ui.send(Command::SetRack(Rack::new())).unwrap();
    let samples = render_interleaved(&mut rt, 6_002, &[257], 2);
    assert_eq!(samples.len(), 12_004);
    assert_eq!(active_voices(&rt), 0);
    // Absolute frames 128..5 999 are silent; frame 6 000 is relative 5 872.
    assert!(samples[..5_872 * 2].iter().all(|&v| v == 0.0));
    assert_eq!(&samples[5_872 * 2..5_872 * 2 + 2], &[0.5, -0.5]);
    assert_eq!(&samples[5_873 * 2..5_873 * 2 + 2], &[0.25, -0.25]);
    assert!(samples[5_874 * 2..].iter().all(|&v| v == 0.0));
    assert!(
        rt.voice_from_loop,
        "the empty rack NoteOn used the legacy path"
    );
    assert!(rt.cursor.is_none(), "two-frame marker clip finished");
    assert!(rt.voices[0].is_none());
    assert!(rt.rack.is_empty());
    let old_rack = ui.retired_racks.pop().unwrap();
    assert_eq!(
        old_rack.get(ChannelId(1)).unwrap().frames()[0],
        [0.25, -0.125]
    );
    assert!(ui.retired_racks.is_empty());
}

#[test]
fn rack_return_queue_applies_backpressure_without_dropping_or_panicking() {
    let (mut ui, mut rt) = pair(Arc::default());
    let racks: Vec<Rack> = (0..5usize)
        .map(|index| {
            let level = (index + 1) as f32 * 0.125;
            rack_of(&[(1, constant_clip(1000, level, -level))])
        })
        .collect();
    assert_eq!(rack_level(&racks[0]), 0.125);
    assert_eq!(rack_level(&racks[4]), 0.625);
    ui.send(Command::SetRack(racks[0].clone())).unwrap();
    ui.send(Command::StartLoop(loop_plan(&[0], 120.0, 48_000)))
        .unwrap();
    let first = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(&first[128..130], &[0.125, -0.125]);
    assert_eq!(rack_level(&rt.rack), 0.125);
    assert_eq!(rt.voices[0].unwrap().pos, 128);
    let old = ui.retired_racks.pop().unwrap();
    assert!(old.is_empty(), "the initial empty rack came back");
    assert!(ui.retired_racks.is_empty());

    // Four replacements in one batch: racks 0 and 1 fill the two-slot return
    // queue, rack 2 waits in `pending_rack`, and the fourth command waits.
    for rack in &racks[1..] {
        ui.send(Command::SetRack(rack.clone())).unwrap();
    }
    let second = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(rack_level(&rt.rack), 0.5, "rack 3 (index 3) is active");
    assert_eq!(
        rack_level(rt.pending_rack.as_ref().unwrap()),
        0.375,
        "rack 2 waits in pending_rack"
    );
    assert_eq!(ui.retired_racks.slots(), 2);
    assert_eq!(
        rt.commands.slots(),
        1,
        "fourth replacement waits in the queue"
    );
    // The voice keeps sounding and reads the active rack (0.5) at its current
    // position 128 without restarting.
    assert!(
        second
            .as_chunks::<2>()
            .0
            .iter()
            .all(|pair| *pair == [0.5f32, -0.5])
    );
    assert_eq!(rt.voices[0].unwrap().pos, 256);

    // While the rack return queue is full, the callback keeps rendering the
    // active rack and holding rack 2; nothing is dropped or replaced.
    let third = render_interleaved(&mut rt, 128, &[128], 2);
    assert!(
        third
            .as_chunks::<2>()
            .0
            .iter()
            .all(|pair| *pair == [0.5f32, -0.5])
    );
    assert_eq!(rack_level(&rt.rack), 0.5);
    assert_eq!(rack_level(rt.pending_rack.as_ref().unwrap()), 0.375);
    assert_eq!(ui.retired_racks.slots(), 2);
    assert_eq!(rt.commands.slots(), 1);
    assert_eq!(rt.voices[0].unwrap().pos, 384);

    // Drain the two returned racks (0.125 and 0.25) on the control thread.
    let first_returned = ui.retired_racks.pop().unwrap();
    let second_returned = ui.retired_racks.pop().unwrap();
    assert_eq!(rack_level(&first_returned), 0.125);
    assert_eq!(rack_level(&second_returned), 0.25);
    assert!(ui.retired_racks.is_empty());

    // Next block: rack 2 flushes, the queued fourth replacement (0.625) is
    // accepted, and the replaced rack 3 is held and then returned; the same
    // block's samples read rack 4 at the stored position.
    let fourth = render_interleaved(&mut rt, 128, &[128], 2);
    assert_eq!(rack_level(&rt.rack), 0.625);
    assert!(rt.pending_rack.is_none());
    assert!(rt.pending_plan.is_none());
    assert_eq!(rt.commands.slots(), 0);
    assert_eq!(rt.voices[0].unwrap().pos, 512);
    assert!(
        fourth
            .as_chunks::<2>()
            .0
            .iter()
            .all(|pair| *pair == [0.625f32, -0.625])
    );
    assert_eq!(ui.retired_racks.slots(), 2);
    let third_returned = ui.retired_racks.pop().unwrap();
    let fourth_returned = ui.retired_racks.pop().unwrap();
    assert_eq!(
        rack_level(&third_returned),
        0.375,
        "rack 2 flushed from pending"
    );
    assert_eq!(
        rack_level(&fourth_returned),
        0.5,
        "rack 3 returned by the fourth replacement"
    );
    assert!(ui.retired_racks.is_empty());

    // Nothing retained; the active rack keeps playing.
    let last = render_interleaved(&mut rt, 128, &[64], 2);
    assert!(
        last.as_chunks::<2>()
            .0
            .iter()
            .all(|pair| *pair == [0.625f32, -0.625])
    );
    assert_eq!(rt.voices[0].unwrap().pos, 640);
    assert!(rt.pending_rack.is_none());
    assert_eq!(ui.retired_racks.slots(), 0);
}

#[test]
fn rack_replacement_waits_for_full_pcm_and_plan_return_queues() {
    // --- Full PCM return queue: the queued SetRack waits behind it ---
    {
        let (mut ui, mut rt) = pair(Arc::default());
        ui.send(Command::Load(constant_clip(100, 0.1, 0.2)))
            .unwrap();
        rt.render(&mut [0.0f32; 4], 2); // applies clip A
        assert!(ui.retired.is_empty());
        ui.send(Command::Load(constant_clip(100, 0.3, 0.4)))
            .unwrap(); // B
        ui.send(Command::Load(constant_clip(100, 0.5, 0.6)))
            .unwrap(); // C
        ui.send(Command::Load(constant_clip(100, 0.7, 0.8)))
            .unwrap(); // D
        ui.send(Command::SetRack(rack_of(&[(
            1,
            constant_clip(100, 0.25, -0.25),
        )])))
        .unwrap();
        assert_eq!(rt.commands.slots(), 4);
        let mut block = [0.0f32; 256];
        rt.render(&mut block, 2);
        // A and B are in the retired-PCM queue, C is held in `pending_return`,
        // and D is the active clip. The SetRack command is deferred.
        assert_eq!(ui.retired.slots(), 2);
        assert!(rt.pending_return.is_some());
        assert_eq!(rt.clip.as_ref().unwrap().frames()[0], [0.7, 0.8]);
        assert_eq!(
            rt.commands.slots(),
            1,
            "SetRack waits behind the full PCM return queue"
        );
        assert!(rt.rack.is_empty());
        assert!(rt.pending_rack.is_none());
        // Still full: the callback keeps the pending clip and the queued command.
        rt.render(&mut block, 2);
        assert_eq!(rt.commands.slots(), 1);
        assert!(rt.rack.is_empty());
        assert_eq!(ui.retired.slots(), 2);
        let first = ui.retired.pop().unwrap();
        let second = ui.retired.pop().unwrap();
        assert_eq!(first.frames()[0], [0.1, 0.2]);
        assert_eq!(second.frames()[0], [0.3, 0.4]);
        assert!(ui.retired.is_empty());
        // Freeing one entry lets C flush, SetRack run, and the previous empty
        // rack take the retired-rack path in the same callback batch.
        rt.render(&mut block, 2);
        assert!(rt.pending_return.is_none());
        assert_eq!(ui.retired.slots(), 1);
        assert_eq!(ui.retired_racks.slots(), 1);
        assert!(rt.pending_rack.is_none());
        assert_eq!(rt.commands.slots(), 0);
        assert_eq!(
            rt.rack.get(ChannelId(1)).unwrap().frames()[0],
            [0.25, -0.25]
        );
        assert_eq!(
            rt.clip.as_ref().unwrap().frames()[0],
            [0.7, 0.8],
            "clip D stays loaded"
        );
        assert_eq!(ui.retired.pop().unwrap().frames()[0], [0.5, 0.6]);
        assert!(ui.retired_racks.pop().unwrap().is_empty());
        assert!(ui.retired.is_empty() && ui.retired_racks.is_empty());
    }

    // --- Full Plan return queue: the queued SetRack waits behind it ---
    {
        let (mut ui, mut rt) = pair(Arc::default());
        let plans: Vec<Plan> = (0..4)
            .map(|index| loop_plan(&[0], 60.0 + index as f64, 48_000))
            .collect();
        ui.send(Command::StartLoop(plans[0].clone())).unwrap();
        rt.render(&mut [0.0f32; 4], 2); // applies plan 0
        assert!(rt.pending_plan.is_none());
        assert_eq!(ui.retired_plans.slots(), 0);
        ui.send(Command::StartLoop(plans[1].clone())).unwrap();
        ui.send(Command::StartLoop(plans[2].clone())).unwrap();
        ui.send(Command::StartLoop(plans[3].clone())).unwrap();
        ui.send(Command::SetRack(rack_of(&[(
            1,
            constant_clip(1000, 0.25, -0.25),
        )])))
        .unwrap();
        assert_eq!(rt.commands.slots(), 4);
        let mut block = [0.0f32; 256];
        rt.render(&mut block, 2);
        assert_eq!(
            rt.looping.as_ref().unwrap().plan.events(),
            plans[3].events()
        );
        assert_eq!(
            rt.pending_plan.as_ref().unwrap().events(),
            plans[2].events()
        );
        assert_eq!(ui.retired_plans.slots(), 2);
        assert_eq!(
            rt.commands.slots(),
            1,
            "SetRack waits behind the full Plan return queue"
        );
        assert!(rt.rack.is_empty());
        assert!(rt.pending_rack.is_none());
        rt.render(&mut block, 2);
        assert_eq!(rt.commands.slots(), 1);
        assert!(rt.rack.is_empty());
        assert_eq!(ui.retired_plans.slots(), 2);
        let first = ui.retired_plans.pop().unwrap();
        let second = ui.retired_plans.pop().unwrap();
        assert_eq!(first.events(), plans[0].events());
        assert_eq!(second.events(), plans[1].events());
        rt.render(&mut block, 2);
        assert!(rt.pending_plan.is_none());
        assert_eq!(ui.retired_plans.slots(), 1);
        assert_eq!(ui.retired_plans.pop().unwrap().events(), plans[2].events());
        assert!(ui.retired_plans.is_empty());
        assert_eq!(rt.commands.slots(), 0);
        assert_eq!(
            rt.rack.get(ChannelId(1)).unwrap().frames()[0],
            [0.25, -0.25]
        );
        assert_eq!(ui.retired_racks.slots(), 1);
        assert!(ui.retired_racks.pop().unwrap().is_empty());
        assert_eq!(
            rt.looping.as_ref().unwrap().plan.events(),
            plans[3].events()
        );
        assert!(rt.pending_rack.is_none());
    }
}

#[test]
fn rack_render_stealing_release_and_return_backpressure_do_not_touch_the_allocator() {
    let first_plan = tracker_plan();
    let second_plan = tracker_plan();
    // Replacement rack scales; kept as literals so assertions compare exactly.
    let scales = [0.004f32, 0.005, 0.006, 0.007];
    let (mut ui, mut rt) = pair(Arc::default());

    // Warm-up outside the measurement: rack 0 carries all eight channels and
    // the first plan starts eight voices at frame 0.
    ui.send(Command::SetRack(eight_channel_rack(0.002, 100_000)))
        .unwrap();
    ui.send(Command::StartLoop(first_plan.clone())).unwrap();
    let mut warm = vec![0.0f32; 2 * 256];
    rt.render(&mut warm, 2);
    assert_eq!(active_voices(&rt), 8);
    assert!(rt.pending_rack.is_none());
    assert_eq!(ui.retired_racks.slots(), 1);
    ui.collect_retired();
    assert!(ui.retired_racks.is_empty());

    // Phase 1: a plan replacement and a rack replacement queued outside the
    // measurement. The three measured 16 384-frame blocks cross the plan's
    // 24 000- and 48 000-frame NoteOns: eight voices join at 24 256, and the
    // single channel-8 NoteOn at 48 256 steals the oldest active voice.
    ui.send(Command::StartLoop(second_plan.clone())).unwrap();
    ui.send(Command::SetRack(eight_channel_rack(0.003, 100_000)))
        .unwrap();
    let mut block = vec![0.0f32; 2 * 16_384];
    let counts = allocation_counter::measure(|| {
        rt.render(&mut block, 2);
        rt.render(&mut block, 2);
        rt.render(&mut block, 2);
    });
    assert_eq!(counts.count_total, 0, "rack rendering/stealing allocated");
    assert_eq!(
        counts.count_current, 0,
        "rack rendering/stealing released memory"
    );
    assert_eq!(active_voices(&rt), MAX_VOICES);
    assert_eq!(rt.next_order, 25);
    assert!(rt.pending_plan.is_none());
    assert!(rt.pending_rack.is_none());
    assert_eq!(rack_level(&rt.rack), 0.003);
    // Slots 0..7: batch 2 (orders 16..23, channels 1..8) from absolute 24 256.
    let slot0 = rt.voices[0].unwrap();
    assert_eq!(
        (slot0.channel, slot0.order, slot0.pos),
        (ChannelId(1), 16, 25_152)
    );
    let slot7 = rt.voices[7].unwrap();
    assert_eq!(
        (slot7.channel, slot7.order, slot7.pos),
        (ChannelId(8), 23, 25_152)
    );
    // Slot 8 was stolen at 48 256 by the new channel-8 voice (order 24).
    let slot8 = rt.voices[8].unwrap();
    assert_eq!(
        (slot8.channel, slot8.order, slot8.pos),
        (ChannelId(8), 24, 1_152)
    );
    // Slots 9..15 keep batch 1 (orders 9..15, channels 2..8) from frame 256.
    let slot9 = rt.voices[9].unwrap();
    assert_eq!(
        (slot9.channel, slot9.order, slot9.pos),
        (ChannelId(2), 9, 49_152)
    );
    let slot15 = rt.voices[15].unwrap();
    assert_eq!(
        (slot15.channel, slot15.order, slot15.pos),
        (ChannelId(8), 15, 49_152)
    );
    // The replaced plan and rack were returned, not dropped in the callback.
    assert_eq!(ui.retired_plans.slots(), 1);
    assert_eq!(ui.retired_racks.slots(), 1);
    assert_eq!(
        ui.retired_plans.pop().unwrap().events(),
        first_plan.events()
    );
    assert_eq!(rack_level(&ui.retired_racks.pop().unwrap()), 0.002);
    assert!(ui.retired_plans.is_empty() && ui.retired_racks.is_empty());

    // Phase 2: four more rack snapshots plus StopLoop queued before measuring.
    // During the measured blocks the retired-rack queue fills with the
    // previous rack and the first replacement; the second replacement is held
    // in `pending_rack`, so the fourth replacement and the StopLoop command
    // behind it both wait in the command queue. Nothing may drop.
    for &scale in &scales {
        ui.send(Command::SetRack(eight_channel_rack(scale, 100_000)))
            .unwrap();
    }
    ui.send(Command::StopLoop).unwrap();
    let counts = allocation_counter::measure(|| {
        rt.render(&mut block, 2);
        rt.render(&mut block, 2);
    });
    assert_eq!(counts.count_total, 0, "rack replacement allocated");
    assert_eq!(counts.count_current, 0, "rack replacement released memory");
    assert_eq!(rack_level(&rt.rack), scales[2], "replacement C is active");
    assert_eq!(
        rack_level(rt.pending_rack.as_ref().unwrap()),
        scales[1],
        "replacement B is held in pending_rack"
    );
    assert_eq!(ui.retired_racks.slots(), 2);
    assert_eq!(
        rt.commands.slots(),
        2,
        "replacement D and the StopLoop behind it wait in the queue"
    );
    assert_eq!(active_voices(&rt), MAX_VOICES);
    assert!(
        rt.looping.is_some(),
        "deferred StopLoop leaves the loop running"
    );
    assert!(rt.status.looping.load(Relaxed));
    assert!(ui.retired_plans.is_empty());
    assert_eq!(rt.voices[0].unwrap().pos, 25_152 + 2 * 16_384);
    assert_eq!(rt.voices[7].unwrap().pos, 25_152 + 2 * 16_384);
    assert_eq!(rt.voices[8].unwrap().pos, 1_152 + 2 * 16_384);
    assert_eq!(rt.voices[9].unwrap().pos, 49_152 + 2 * 16_384);
    assert_eq!(rt.voices[15].unwrap().pos, 49_152 + 2 * 16_384);
    assert!(rt.pending_plan.is_none());

    // Free the two retired racks (0.003 and 0.004), then measure the release
    // fade: the first block flushes the held rack B, accepts replacement D and
    // finally runs the deferred StopLoop, which releases all 16 voices and
    // retires the plan; the fade finishes inside the second measured block
    // without touching the heap.
    let older = ui.retired_racks.pop().unwrap();
    let newer = ui.retired_racks.pop().unwrap();
    assert_eq!(rack_level(&older), 0.003);
    assert_eq!(rack_level(&newer), scales[0]);
    assert!(ui.retired_racks.is_empty());
    let mut release_a = vec![0.0f32; 2 * 32];
    let mut release_b = vec![0.0f32; 2 * 33];
    let counts = allocation_counter::measure(|| {
        rt.render(&mut release_a, 2);
        rt.render(&mut release_b, 2);
    });
    assert_eq!(counts.count_total, 0, "rack release allocated");
    assert_eq!(counts.count_current, 0, "rack release released memory");
    assert_eq!(rack_level(&rt.rack), scales[3], "replacement D is active");
    assert_eq!(active_voices(&rt), 0);
    assert!(rt.voices.iter().all(Option::is_none));
    assert!(rt.pending_rack.is_none());
    assert!(rt.pending_plan.is_none());
    assert!(rt.looping.is_none());
    assert!(!rt.status.looping.load(Relaxed));
    assert_eq!(rt.status.loop_position.load(Relaxed), 0);
    assert_eq!(rt.commands.slots(), 0);
    assert_eq!(ui.retired_racks.slots(), 2);
    assert_eq!(ui.retired_plans.slots(), 1);
    assert_eq!(
        rack_level(&ui.retired_racks.pop().unwrap()),
        scales[1],
        "held rack B flushed from pending_rack"
    );
    assert_eq!(
        rack_level(&ui.retired_racks.pop().unwrap()),
        scales[2],
        "active rack C returned when D was installed"
    );
    assert_eq!(
        ui.retired_plans.pop().unwrap().events(),
        second_plan.events()
    );
    assert!(ui.retired_racks.is_empty() && ui.retired_plans.is_empty());
    // Output: sum of the 16 voice levels (channel index sum 79) times the
    // release ramp (64-j)/64. Left is positive and strictly decreasing, the
    // right channel is its exact mirror, and frame 64 is silent.
    assert!(release_a[0] > 0.5);
    assert_eq!(release_a[1], -release_a[0]);
    assert!(release_a[2 * 31] > 0.0);
    assert!(release_a[2 * 31] < release_a[0]);
    assert!(release_b[0] > 0.0);
    assert!(release_b[0] < release_a[2 * 31]);
    assert!(release_b[2 * 31] > 0.0);
    assert_eq!(&release_b[2 * 32..2 * 32 + 2], &[0.0, 0.0]);
}

#[test]
fn free_slot_is_lowest_index_and_order_ties_steal_the_lowest_slot() {
    let (_ui, mut rt) = pair(Arc::default());
    rt.rack = rack_of(&[
        (1, constant_clip(100, 0.25, -0.25)),
        (2, constant_clip(100, 0.5, -0.5)),
    ]);
    let voice = |channel: u64, order: u64| Voice {
        step: 1 << 32,
        phase: 0,
        velocity: 100,
        channel: ChannelId(channel),
        pos: 0,
        order,
        release: None,
    };

    // Lowest-index free slot wins over later free slots.
    for (slot, entry) in rt.voices.iter_mut().enumerate() {
        *entry = Some(voice(1, 100 + slot as u64));
    }
    rt.voices[3] = None;
    rt.voices[9] = None;
    rt.next_order = 7;
    rt.trigger_rack_voice(ChannelId(2), 60, 100);
    assert_eq!(rt.voices[3].unwrap(), voice(2, 7));
    assert!(rt.voices[9].is_none(), "only the lowest free slot is used");
    assert_eq!(rt.next_order, 8);
    assert_eq!(active_voices(&rt), MAX_VOICES - 1);

    // All slots active with a unique oldest voice (order 4 in slot 7): that
    // voice is stolen regardless of slot index. Orders 5 in slots 0 and 1
    // then tie for next-oldest: the lower slot index (0) is stolen on the
    // next trigger, while slot 1 keeps its voice.
    for (slot, entry) in rt.voices.iter_mut().enumerate() {
        *entry = Some(voice(1, 50 + slot as u64));
    }
    rt.voices[0] = Some(voice(1, 5));
    rt.voices[1] = Some(voice(1, 5));
    rt.voices[7] = Some(voice(1, 4));
    rt.next_order = 20;
    rt.trigger_rack_voice(ChannelId(2), 60, 100);
    assert_eq!(rt.voices[7].unwrap(), voice(2, 20));
    assert_eq!(
        rt.voices[6].unwrap().order,
        56,
        "slot 6 keeps its order-56 voice"
    );
    rt.next_order = 21;
    rt.trigger_rack_voice(ChannelId(2), 60, 100);
    assert_eq!(rt.voices[0].unwrap(), voice(2, 21));
    assert_eq!(
        rt.voices[1].unwrap(),
        voice(1, 5),
        "tie keeps the lower slot"
    );
    assert_eq!(rt.next_order, 22);
    assert_eq!(active_voices(&rt), MAX_VOICES);
}

#[test]
fn empty_clip_missing_channel_and_release_overflow_are_handled_without_panics() {
    let (_ui, mut rt) = pair(Arc::default());
    let mut rack = Rack::new();
    // Empty and mismatched-rate clip: the callback only guards empty frames
    // and out-of-range positions; rate validation lives on the control thread
    // in AudioEngine::set_rack.
    rack.insert(
        ChannelId(1),
        Clip {
            original: None,
            frames: Vec::new().into(),
            rate: 44_100,
        },
    );
    rack.insert(
        ChannelId(2),
        Clip {
            original: None,
            frames: vec![[0.5, -0.5]; 4].into(),
            rate: 44_100,
        },
    );
    rt.rack = rack;

    rt.trigger_rack_voice(ChannelId(1), 60, 100);
    assert_eq!(active_voices(&rt), 0, "an empty clip starts no voice");
    assert_eq!(rt.next_order, 0);
    rt.trigger_rack_voice(ChannelId(99), 60, 100);
    assert_eq!(active_voices(&rt), 0, "a missing channel starts no voice");
    assert_eq!(rt.next_order, 0);

    rt.trigger_rack_voice(ChannelId(2), 60, 100);
    assert_eq!(active_voices(&rt), 1);
    assert_eq!(rt.next_order, 1);
    // A voice pointing at the empty clip is freed on the next sample; an
    // exhausted position and an overflowed release counter are also safe.
    rt.voices[3] = Some(Voice {
        step: 1 << 32,
        phase: 0,
        velocity: 100,
        channel: ChannelId(1),
        pos: 0,
        order: 0,
        release: None,
    });
    rt.voices[4] = Some(Voice {
        step: 1 << 32,
        phase: 0,
        velocity: 100,
        channel: ChannelId(2),
        pos: usize::MAX,
        order: 1,
        release: None,
    });
    rt.voices[5] = Some(Voice {
        step: 1 << 32,
        phase: 0,
        velocity: 100,
        channel: ChannelId(2),
        pos: 0,
        order: 2,
        release: Some(usize::MAX),
    });
    assert_eq!(rt.next_frame(), [0.0, 0.0]);
    assert!(rt.voices[3].is_none());
    assert!(rt.voices[4].is_none());
    assert!(rt.voices[5].is_none());
    assert_eq!(
        active_voices(&rt),
        1,
        "only the valid slot-0 voice survives"
    );
    // Four-frame clip: ramp = 2, so positions 0, 1, 2, 3 have gains
    // 0, 1/2, 1/2, 0; position 4 frees the slot.
    assert_eq!(rt.next_frame(), [0.25, -0.25]);
    assert_eq!(rt.next_frame(), [0.25, -0.25]);
    assert_eq!(rt.next_frame(), [0.0, 0.0]);
    assert_eq!(active_voices(&rt), 0);
    assert!(rt.voices[0].is_none());
}

#[test]
fn rack_mix_with_legacy_voice_is_clamped_at_the_output() {
    let (mut ui, mut rt) = pair(Arc::default());
    let plan = loop_plan(&[0], 120.0, 48_000);
    let level = constant_clip(1000, 0.75, 0.25);
    ui.send(Command::Load(level.clone())).unwrap();
    ui.send(Command::Trigger).unwrap();
    ui.send(Command::SetRack(rack_of(&[(1, level)]))).unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    let samples = render_interleaved(&mut rt, 128, &[128], 2);
    // Frame 0: both voices fade in from gain 0.
    assert_eq!(&samples[0..2], &[0.0, 0.0]);
    // Frame 1: each voice contributes 0.75/64 and 0.25/64; sum is in range.
    assert_eq!(samples[2], 1.5 / 64.0);
    assert_eq!(samples[3], 0.5 / 64.0);
    // Frame 64: both at full gain: left 0.75 + 0.75 = 1.5 clamps to 1.0;
    // right 0.25 + 0.25 = 0.5 stays.
    assert_eq!(&samples[2 * 64..2 * 64 + 2], &[1.0, 0.5]);
    assert_eq!(&samples[2 * 127..2 * 127 + 2], &[1.0, 0.5]);
    assert_eq!(rt.cursor, Some(128));
    assert_eq!(rt.voices[0].unwrap().pos, 128);
    assert_eq!(active_voices(&rt), 1);
}

#[test]
fn pitched_notes_change_actual_pcm_and_remain_independent_of_block_size() {
    fn pcm(key: u8, velocity: u8, sizes: &[usize]) -> Vec<f32> {
        let frames: Vec<_> = (0..19200)
            .map(|i| [0.3 * (i as f32 * std::f32::consts::TAU * 220. / 48000.).sin(); 2])
            .collect();
        let clip = Clip {
            original: None,
            frames: frames.into(),
            rate: 48000,
        };
        let note = Note {
            key,
            velocity,
            ..step_note(1, 0)
        };
        let plan = Plan::compile(&bar_pattern(vec![note]), 120., 48000).unwrap();
        let (_ui, mut rt) = start_rack(rack_of(&[(1, clip)]), &plan);
        render_interleaved(&mut rt, 9600, sizes, 1)
    }
    let base = pcm(60, 100, &[64]);
    let low = pcm(48, 100, &[1, 64, 257, 512]);
    let soft = pcm(60, 15, &[257]);
    let crossings = |data: &[f32]| data.windows(2).filter(|x| x[0] <= 0. && x[1] > 0.).count();
    assert_eq!(crossings(&base), 44);
    assert_eq!(crossings(&low), 22);
    assert_eq!(pcm(48, 100, &[256]), low);
    assert!(
        base.iter()
            .zip(soft)
            .all(|(&x, y)| (x * 0.15 - y).abs() < 1e-6)
    );
}

#[test]
fn stereo_bus_holds_peaks_until_ui_consumes_them() {
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(load(257)).unwrap();
    ui.send(Command::Trigger).unwrap();
    rt.render(&mut [0f32; 1024], 2);
    rt.render(&mut [0f32; 1024], 2);
    let read = |rt: &Renderer| {
        std::array::from_fn(|i| f32::from_bits(rt.status.peaks[0][i].swap(0, Relaxed)))
    };
    assert_eq!(read(&rt), [0.75, 0.25]);
    rt.render(&mut [0f32; 1024], 2);
    assert_eq!(read(&rt), [0., 0.]);
}
