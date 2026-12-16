use super::*;

fn load(frames: usize) -> Command {
    Command::Load(Clip {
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
        frames: vec![[0.5, -0.5], [0.25, -0.25]].into(),
        rate: 48_000,
    }
}

/// 500-frame constant clip used to check fades and ordinary WAV playback.
fn long_clip() -> Clip {
    Clip {
        frames: vec![[0.75, -0.25]; 500].into(),
        rate: 48_000,
    }
}

/// Ten-second clip: stays active across a whole 96 000-frame bar at 120 BPM.
fn sustain_clip() -> Clip {
    Clip {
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
