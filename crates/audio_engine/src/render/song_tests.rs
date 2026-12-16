use super::*;
use project_model::{AssetId, ClipSource, MASTER, Note, PPQ, Placement, Project};
use std::collections::BTreeMap;

const RATE: u32 = 48_000;
const BEAT: usize = 24_000;
fn pcm(samples: Vec<[f32; 2]>) -> Clip {
    Clip {
        original: None,
        frames: samples.into(),
        rate: RATE,
    }
}
fn audio(start: u64, offset_frames: u64) -> Placement {
    Placement {
        start,
        length: PPQ,
        source: ClipSource::Audio {
            asset: AssetId(8),
            offset_frames,
            gain_db: 0,
            insert: MASTER,
        },
    }
}
fn project() -> Project {
    let mut p = Project::new(120.);
    for i in 1..=4 {
        p.playlist.add_lane(format!("Track {i}"));
    }
    p
}
fn render(plan: Plan, frames: usize) -> Vec<[f32; 2]> {
    let (mut control, mut rt) = pair(Arc::default());
    control.send(Command::StartLoop(plan)).unwrap();
    let mut out = vec![[0f32; 2]; frames];
    let counts = allocation_counter::measure(|| {
        for block in out.chunks_mut(347) {
            rt.render(block.as_flattened_mut(), 2);
        }
    });
    assert_eq!((counts.count_total, counts.count_current), (0, 0));
    out
}

#[test]
fn shared_edits_are_audible_in_both_repeats_and_a_copy_is_independent() {
    let mut p = project();
    let channel = p.add_sampler_channel("key", AssetId(1));
    let id = p.add_pattern("verse", PPQ);
    let unique = p.add_pattern("chorus", PPQ);
    let note = Note {
        channel,
        start: 0,
        length: PPQ,
        key: 60,
        velocity: 100,
    };
    for k in [id, unique] {
        p.patterns.get_mut(&k).unwrap().notes.push(note.clone());
    }
    for (n, id) in [id, id, unique].into_iter().enumerate() {
        p.playlist
            .place(
                None,
                0,
                Placement {
                    start: n as u64 * PPQ,
                    length: PPQ,
                    source: ClipSource::Pattern { id, offset: 0 },
                },
            )
            .unwrap();
    }
    let mut rack = Rack::new();
    rack.insert(channel, pcm(vec![[0.5, -0.5]; BEAT * 2]));
    let compile = |p: &Project| Plan::compile_song(p, &rack, &BTreeMap::new(), RATE).unwrap();
    let before = compile(&p);
    p.patterns.get_mut(&id).unwrap().notes[0].velocity = 50;
    let after = compile(&p);
    let original = render(before, BEAT * 3);
    let edited = render(after, BEAT * 3 + 1000);
    for i in 0..3 {
        assert_eq!(original[i * BEAT + 123], [0.5, -0.5]);
        assert_eq!(
            edited[i * BEAT + 123],
            if i == 2 { [0.5, -0.5] } else { [0.25, -0.25] }
        );
    }
    assert_eq!(&edited[..1000], &edited[BEAT * 3..]);
}
#[test]
fn trimmed_pattern_with_source_offset_preserves_pitch_and_ends_on_boundary() {
    let mut p = project();
    let channel = p.add_sampler_channel("keys", AssetId(1));
    let id = p.add_pattern("p", PPQ * 4);
    p.patterns.get_mut(&id).unwrap().notes.push(Note {
        channel,
        start: 0,
        length: PPQ * 4,
        key: 72,
        velocity: 100,
    });
    let mut rack = Rack::new();
    let mut samples = vec![[0.; 2]; BEAT * 8];
    samples[(BEAT + 200) * 2] = [0.7; 2];
    samples[(BEAT * 2 + 200) * 2] = [0.8; 2];
    rack.insert(channel, pcm(samples));
    p.playlist
        .place(
            None,
            0,
            Placement {
                start: PPQ,
                length: PPQ,
                source: ClipSource::Pattern { id, offset: PPQ },
            },
        )
        .unwrap();
    let out = render(
        Plan::compile_song(&p, &rack, &BTreeMap::new(), RATE).unwrap(),
        BEAT * 3,
    );
    assert_eq!(out[BEAT + 200], [0.7; 2]);
    assert_eq!(out.iter().filter(|x| x[0] != 0.).count(), 1);
}
#[test]
fn wav_trim_mute_absolute_timing_and_silent_gaps() {
    let mut p = project();
    let mut samples = vec![[0.2, 0.]; BEAT * 2];
    samples[500] = [0.5, -0.25];
    let assets = BTreeMap::from([(AssetId(8), pcm(samples))]);
    let compile = |p: &Project| Plan::compile_song(p, &Rack::new(), &assets, RATE).unwrap();
    p.playlist.place(None, 0, audio(PPQ, 300)).unwrap();
    p.playlist.place(None, 1, audio(PPQ, 0)).unwrap();
    p.playlist.place(None, 2, audio(PPQ * 2, 0)).unwrap();
    p.playlist.lanes[2].muted = true;
    let plan = compile(&p);
    assert_eq!(plan.frames(), 3 * BEAT as u64);
    let out = render(plan, BEAT * 3);
    assert!(
        out[..BEAT]
            .iter()
            .chain(&out[BEAT * 2..])
            .all(|x| *x == [0.; 2])
    );
    assert_eq!(out[BEAT + 200], [0.7, -0.25]);
    p.playlist.lanes[1].muted = true;
    assert_eq!(render(compile(&p), BEAT * 2)[BEAT + 200], [0.5, -0.25]);
}

#[test]
fn song_edits_keep_phase_and_replaced_buffers_leave_through_retirement() {
    let mut p = project();
    p.playlist.place(None, 0, audio(0, 0)).unwrap();
    let assets = BTreeMap::from([(AssetId(8), pcm(vec![[0.3; 2]; 2 * BEAT]))]);
    let compile = |p: &Project| Plan::compile_song(p, &Rack::new(), &assets, RATE).unwrap();
    let (mut control, mut rt) = pair(Arc::default());
    control.send(Command::StartLoop(compile(&p))).unwrap();
    rt.render(&mut [0f32; 1024], 2);
    p.bpm = 60.;
    control.send(Command::StartLoop(compile(&p))).unwrap();
    let c = allocation_counter::measure(|| rt.render(&mut [0f32; 1024], 2));
    assert_eq!((c.count_total, c.count_current), (0, 0));
    assert_eq!(rt.status.loop_position.load(Relaxed), 1536);
    assert!(control.retired_plans.pop().is_ok());
    control.send(Command::StopLoop).unwrap();
    let mut out = [0f32; 256];
    let c = allocation_counter::measure(|| rt.render(&mut out, 2));
    assert_eq!((c.count_total, c.count_current), (0, 0));
    assert_eq!(out[0], 0.3);
    assert_eq!(out[2 * FADE..], [0.; 128]);
}
#[test]
fn missing_assets_and_invalid_ranges_refuse_compilation() {
    let mut p = project();
    let rack = Rack::new();
    let assets = BTreeMap::new();
    assert!(Plan::compile_song(&p, &rack, &assets, RATE).is_err());
    p.playlist.place(None, 0, audio(0, 500)).unwrap();
    assert!(Plan::compile_song(&p, &rack, &assets, RATE).is_err());
    let assets = BTreeMap::from([(AssetId(8), pcm(vec![[0.; 2]; 500]))]);
    assert!(Plan::compile_song(&p, &rack, &assets, RATE).is_err());
    p.playlist.lanes[0].clips[0] = audio(u64::MAX, 0);
    assert!(Plan::compile_song(&p, &rack, &assets, RATE).is_err());
}

#[test]
fn explicit_cue_plays_mid_clip_then_wraps_to_zero() {
    let mut p = project();
    let mut item = audio(0, 0);
    item.length = PPQ * 2;
    p.playlist.place(None, 0, item).unwrap();
    let mut samples = vec![[0.; 2]; 2 * BEAT];
    samples[BEAT + 123] = [0.3; 2];
    samples[123] = [-0.2; 2];
    let assets = BTreeMap::from([(AssetId(8), pcm(samples))]);
    let mut plan = Plan::compile_song(&p, &Rack::new(), &assets, RATE).unwrap();
    assert!(plan.cue_song(PPQ * 2).is_err());
    plan.cue_song(PPQ).unwrap();
    let out = render(plan, BEAT + 200);
    assert_eq!(out[123], [0.3; 2]);
    assert_eq!(out[BEAT + 123], [-0.2; 2]);
}

#[test]
fn simultaneous_song_voices_are_bounded_before_publication() {
    let mut p = project();
    let assets = BTreeMap::from([(AssetId(8), pcm(vec![[0.01; 2]; 3000]))]);
    for i in 0..=MAX_STREAMS {
        p.playlist.add_lane("another lane");
        p.playlist.place(None, i, audio(0, 0)).unwrap();
    }
    assert!(Plan::compile_song(&p, &Rack::new(), &assets, RATE).is_err());
    p.playlist.lanes[0].muted = true;
    let plan = Plan::compile_song(&p, &Rack::new(), &assets, RATE).unwrap();
    assert!((render(plan, 128)[100][0] - 0.32).abs() < 0.00001);
}

#[test]
fn explicit_first_bar_has_the_same_attack_on_every_pass() {
    let mut p = project();
    p.playlist.place(None, 0, audio(0, 0)).unwrap();
    let assets = BTreeMap::from([(AssetId(8), pcm(vec![[0.6; 2]; 3000]))]);
    let mut plan = Plan::compile_song(&p, &Rack::new(), &assets, RATE).unwrap();
    plan.cue_song(0).unwrap();
    let output = render(plan, BEAT * 2);
    assert_eq!(&output[..BEAT], &output[BEAT..]);
    assert_eq!(output[FADE / 2], [0.3; 2]);
}

#[test]
fn same_wav_with_per_clip_gain_is_attenuated_before_summing() {
    let mut p = project();
    let assets = BTreeMap::from([(AssetId(8), pcm(vec![[0.8, -0.8]; BEAT]))]);
    let first = audio(0, 0);
    let mut quiet = audio(0, 0);
    let ClipSource::Audio { gain_db, .. } = &mut quiet.source else {
        unreachable!()
    };
    *gain_db = -20;
    p.playlist.place(None, 0, first).unwrap();
    p.playlist.place(None, 1, quiet).unwrap();
    let plan = Plan::compile_song(&p, &Rack::new(), &assets, RATE).unwrap();
    let mix = render(plan, 300);
    assert!((mix[200][0] - 0.88).abs() < 1e-6);
    assert!((mix[200][1] + 0.88).abs() < 1e-6);
    assert_eq!(assets[&AssetId(8)].frames()[200], [0.8, -0.8]);
}

fn routed_project() -> (Project, Rack, ChannelId) {
    let mut p = project();
    let a = p.add_insert("Keys");
    let b = p.add_insert("Vocals");
    let ch = p.add_sampler_channel("keys", AssetId(1));
    p.channels.get_mut(&ch).unwrap().insert = Some(a);
    p.mixer.inserts.get_mut(&a).unwrap().pan = -1.;
    p.mixer.inserts.get_mut(&b).unwrap().pan = 1.;
    let id = p.add_pattern("verse", PPQ);
    p.patterns.get_mut(&id).unwrap().notes.push(Note {
        channel: ch,
        start: 0,
        length: PPQ,
        key: 60,
        velocity: 100,
    });
    let pattern = Placement {
        start: 0,
        length: PPQ,
        source: ClipSource::Pattern { id, offset: 0 },
    };
    p.playlist.place(None, 0, pattern).unwrap();
    let mut wav = audio(0, 0);
    if let ClipSource::Audio { insert, .. } = &mut wav.source {
        *insert = b;
    }
    p.playlist.place(None, 1, wav).unwrap();
    let mut rack = Rack::new();
    rack.insert(ch, pcm(vec![[0.75, -0.5]; BEAT]));
    (p, rack, ch)
}

fn block(rt: &mut Renderer) -> [[f32; 2]; 160] {
    let mut out = [[0f32; 2]; 160];
    let counts = allocation_counter::measure(|| {
        for slice in out.chunks_mut(41) {
            rt.render(slice.as_flattened_mut(), 2);
        }
    });
    assert_eq!((counts.count_total, counts.count_current), (0, 0));
    out
}

#[test]
fn song_balances_wav_and_keys_solo_groups_and_direct_route_without_allocating() {
    let (mut p, rack, _) = routed_project();
    let assets = BTreeMap::from([(AssetId(8), pcm(vec![[-0.25, 0.5]; BEAT]))]);
    p.playlist.place(None, 2, audio(0, 0)).unwrap();
    let plan = Plan::compile_song(&p, &rack, &assets, RATE).unwrap();
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(Command::SetMix(Mix::compile(&p).unwrap())).unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    assert_eq!(block(&mut rt)[159], [0.5, 1.]);
    let peaks =
        |i: usize| std::array::from_fn(|j| f32::from_bits(rt.status.peaks[i][j].load(Relaxed)));
    assert_eq!(peaks(1), [0.75, 0.]);
    assert_eq!(peaks(2), [0., 0.5]);
    let mut edit = |p: &Project| {
        ui.send(Command::SetMix(Mix::compile(p).unwrap())).unwrap();
        block(&mut rt)
    };
    let keys = project_model::InsertId(1);
    let voice = project_model::InsertId(2);
    p.mixer.inserts.get_mut(&keys).unwrap().solo = true;
    let out = edit(&p);
    assert_eq!(out[0], [0.5, 1.]);
    assert_eq!(out[64], [0.625, 0.5]);
    assert_eq!(out[128], [0.75, 0.]);
    p.mixer.inserts.get_mut(&voice).unwrap().solo = true;
    assert_eq!(edit(&p)[159], [0.75, 0.5]);
    p.mixer.inserts.get_mut(&keys).unwrap().muted = true;
    assert_eq!(edit(&p)[159], [0., 0.5]);
    p.mixer.master_muted = true;
    assert_eq!(edit(&p)[159], [0., 0.]);
    assert_eq!(rt.status.loop_position.load(Relaxed), 800);
}

#[test]
fn pattern_and_song_reroute_sustained_notes_without_reset_or_clicks() {
    for song in [false, true] {
        let (mut p, rack, ch) = routed_project();
        p.playlist.lanes[1].clips.clear();
        let plan = if song {
            Plan::compile_song(&p, &rack, &BTreeMap::new(), RATE).unwrap()
        } else {
            Plan::compile(p.patterns.values().next().unwrap(), p.bpm, RATE).unwrap()
        };
        let (mut ui, mut rt) = pair(Arc::default());
        ui.send(Command::SetRack(rack.with_mix(Mix::compile(&p).unwrap())))
            .unwrap();
        ui.send(Command::StartLoop(plan)).unwrap();
        assert_eq!(block(&mut rt)[159], [0.75, 0.]);
        p.channels.get_mut(&ch).unwrap().insert = Some(project_model::InsertId(2));
        ui.send(Command::SetMix(Mix::compile(&p).unwrap())).unwrap();
        let out = block(&mut rt);
        assert_eq!(out[0], [0.75, 0.]);
        assert_eq!(out[64], [0.375, -0.25]);
        assert_eq!(out[128], [0., -0.5]);
        assert_eq!(rt.status.loop_position.load(Relaxed), 320);
    }
}

#[test]
fn master_attenuates_after_sum_including_preview_and_holds_overload_before_clamp() {
    let (mut p, rack, _) = routed_project();
    let plan = Plan::compile(p.patterns.values().next().unwrap(), p.bpm, RATE).unwrap();
    p.mixer.master_db = -6.;
    p.mixer
        .inserts
        .get_mut(&project_model::InsertId(1))
        .unwrap()
        .solo = true;
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(Command::SetRack(rack.with_mix(Mix::compile(&p).unwrap())))
        .unwrap();
    ui.send(Command::Load(pcm(vec![[0.75, 0.25]; BEAT])))
        .unwrap();
    ui.send(Command::Trigger).unwrap();
    ui.send(Command::StartLoop(plan)).unwrap();
    let out = block(&mut rt);
    let coeff = 10f32.powf(-6. / 20.);
    assert_eq!(out[159], [1.5 * coeff, 0.25 * coeff]);
    p.mixer.master_db = 0.;
    ui.send(Command::SetMix(Mix::compile(&p).unwrap())).unwrap();
    assert_eq!(block(&mut rt)[159], [1., 0.25]);
    assert_eq!(f32::from_bits(rt.status.peaks[0][0].load(Relaxed)), 1.5);
    p.mixer.master_muted = true;
    ui.send(Command::SetMix(Mix::compile(&p).unwrap())).unwrap();
    assert_eq!(block(&mut rt)[159], [0., 0.]);
}

#[test]
fn rejects_bad_routes_and_nonfinite_controls_before_render() {
    let (mut p, rack, ch) = routed_project();
    for db in [f32::NAN, f32::INFINITY, -61., 6.1] {
        p.mixer.master_db = db;
        assert!(Mix::compile(&p).is_err());
    }
    p.mixer.master_db = 0.;
    for pan in [f32::NAN, f32::INFINITY, -1.1, 1.1] {
        p.mixer.inserts.values_mut().next().unwrap().pan = pan;
        assert!(Mix::compile(&p).is_err());
    }
    p.mixer.inserts.values_mut().next().unwrap().pan = 0.;
    p.channels.get_mut(&ch).unwrap().insert = Some(project_model::InsertId(5));
    assert!(Mix::compile(&p).is_err());
    for name in ["3", "4", "5"] {
        p.add_insert(name);
    }
    assert!(Mix::compile(&p).is_err());
    if let ClipSource::Audio { insert, .. } = &mut p.playlist.lanes[1].clips[0].source {
        *insert = project_model::InsertId(5);
    }
    let assets = BTreeMap::from([(AssetId(8), pcm(vec![[0.5; 2]; BEAT]))]);
    assert!(Plan::compile_song(&p, &rack, &assets, RATE).is_err());
}
