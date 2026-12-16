//! Cross-crate R3 contracts: shared sample clips, channel routing by ID,
//! bounded rack construction data and atomic insert assignment.

use audio_engine::{Rack, decode_wav};
use midi_utils::{Message, MidiEvent};
use project_model::{
    AssetId, ChannelId, InsertId, Instrument, Note, PPQ, Pattern, Project, RouteError, Tick,
};
use std::io::Cursor;

fn stereo_wav(frames: &[[i16; 2]], rate: u32) -> Vec<u8> {
    let data_len = (frames.len() * 4) as u32;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 4).to_le_bytes());
    wav.extend_from_slice(&4u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for [left, right] in frames {
        wav.extend_from_slice(&left.to_le_bytes());
        wav.extend_from_slice(&right.to_le_bytes());
    }
    wav
}

fn clip(value: i16, rate: u32) -> audio_engine::Clip {
    let frames = vec![[value, -value]; 8];
    decode_wav(Box::new(Cursor::new(stereo_wav(&frames, rate))), rate).unwrap()
}

fn note(channel: ChannelId, start: Tick, key: u8) -> Note {
    Note {
        channel,
        start,
        length: PPQ / 4,
        key,
        velocity: 100,
    }
}

fn pattern(notes: Vec<Note>) -> Pattern {
    Pattern {
        name: "R3 integration".into(),
        length: 4 * PPQ,
        notes,
        chords: Vec::new(),
    }
}

fn on(frame: u64, tick: Tick, channel: ChannelId, key: u8) -> audio_engine::plan::ScheduledEvent {
    audio_engine::plan::ScheduledEvent {
        frame,
        event: MidiEvent {
            tick,
            channel,
            message: Message::NoteOn { key, velocity: 100 },
        },
    }
}

fn off(frame: u64, tick: Tick, channel: ChannelId, key: u8) -> audio_engine::plan::ScheduledEvent {
    audio_engine::plan::ScheduledEvent {
        frame,
        event: MidiEvent {
            tick,
            channel,
            message: Message::NoteOff(key),
        },
    }
}

#[test]
fn shared_clips_and_rack_insert_replace_remove() {
    let first = clip(8192, 48_000); // 0.25 / -0.25
    let second = clip(4096, 48_000); // 0.125 / -0.125
    let shared = first.clone();

    assert_eq!(first.frames(), shared.frames());
    assert_eq!(first.frames().as_ptr(), shared.frames().as_ptr());
    assert_eq!(first.frames()[0], [0.25, -0.25]);
    assert_eq!(second.frames()[0], [0.125, -0.125]);

    let mut rack = Rack::new();
    assert!(rack.is_empty());
    assert_eq!(rack.len(), 0);
    assert!(!rack.contains(ChannelId(1)));
    assert!(rack.get(ChannelId(1)).is_none());

    assert!(rack.insert(ChannelId(1), first.clone()).is_none());
    assert_eq!(rack.len(), 1);
    assert!(rack.contains(ChannelId(1)));
    assert_eq!(rack.get(ChannelId(1)).unwrap().frames(), first.frames());

    let replaced = rack.insert(ChannelId(1), second.clone()).unwrap();
    assert_eq!(replaced.frames(), first.frames());
    assert_eq!(rack.len(), 1, "replacement must not duplicate the channel");
    assert_eq!(rack.get(ChannelId(1)).unwrap().frames(), second.frames());

    for id in 2..=8 {
        assert!(rack.insert(ChannelId(id), shared.clone()).is_none());
    }
    assert_eq!(rack.len(), 8);
    assert!(rack.get(ChannelId(4)).is_some());

    let removed = rack.remove(ChannelId(4)).unwrap();
    assert_eq!(removed.frames(), first.frames());
    assert_eq!(rack.len(), 7);
    assert!(rack.get(ChannelId(4)).is_none());
    assert!(rack.remove(ChannelId(4)).is_none());
    assert!(rack.insert(ChannelId(4), first.clone()).is_none());
    assert_eq!(rack.len(), 8);
}

#[test]
fn project_ids_assignments_and_no_free_insert_are_atomic() {
    let mut project = Project::new(120.0);
    assert_eq!(project.bpm, 120.0);
    assert!(project.channels.is_empty());
    assert!(project.patterns.is_empty());
    assert!(project.playlist.lanes.is_empty());
    assert!(project.mixer.inserts.is_empty());
    assert_eq!(project.mixer.master_db, 0.0);

    for expected in 1..=4 {
        let id = project.add_insert(format!("Insert {expected}"));
        assert_eq!(id, InsertId(expected));
        let insert = &project.mixer.inserts[&id];
        assert_eq!(insert.name, format!("Insert {expected}"));
        assert_eq!((insert.gain_db, insert.pan), (0.0, 0.0));
        assert!(!insert.muted && !insert.solo);
    }

    let c1 = project.add_sampler_channel("Kick", AssetId(11));
    let c2 = project.add_sampler_channel("Snare", AssetId(22));
    let c3 = project.add_sampler_channel("Hat", AssetId(33));
    let c4 = project.add_sampler_channel("Clap", AssetId(44));
    let c5 = project.add_sampler_channel("Bass", AssetId(55));
    assert_eq!(
        [c1, c2, c3, c4, c5],
        [
            ChannelId(1),
            ChannelId(2),
            ChannelId(3),
            ChannelId(4),
            ChannelId(5)
        ]
    );
    assert!(matches!(
        &project.channels[&c1].instrument,
        Instrument::Sampler(AssetId(11))
    ));
    assert!(
        project
            .channels
            .values()
            .all(|channel| channel.insert.is_none())
    );

    for (channel, free) in [(c1, 1), (c2, 2), (c3, 3), (c4, 4)] {
        assert_eq!(project.route_to_free_insert(channel), Ok(InsertId(free)));
    }
    // Repeated clicks keep the already assigned insert, including when a
    // lower insert is free; they never consume another output.
    assert_eq!(project.route_to_free_insert(c1), Ok(InsertId(1)));
    assert_eq!(project.route_to_free_insert(c3), Ok(InsertId(3)));
    assert_eq!(
        project
            .channels
            .iter()
            .map(|(id, channel)| (id.0, channel.insert.map(|insert| insert.0)))
            .collect::<Vec<_>>(),
        vec![
            (1, Some(1)),
            (2, Some(2)),
            (3, Some(3)),
            (4, Some(4)),
            (5, None)
        ]
    );

    let channels_before: Vec<_> = project
        .channels
        .iter()
        .map(|(id, channel)| {
            (
                *id,
                channel.name.clone(),
                channel.insert,
                match &channel.instrument {
                    Instrument::Sampler(asset) => *asset,
                    Instrument::Synth(_) => unreachable!(),
                },
            )
        })
        .collect();
    let inserts_before: Vec<_> = project
        .mixer
        .inserts
        .iter()
        .map(|(id, insert)| {
            (
                *id,
                insert.name.clone(),
                insert.gain_db,
                insert.pan,
                insert.muted,
                insert.solo,
            )
        })
        .collect();

    assert_eq!(
        project.route_to_free_insert(c5),
        Err(RouteError::NoFreeInsert)
    );
    let channels_after: Vec<_> = project
        .channels
        .iter()
        .map(|(id, channel)| {
            (
                *id,
                channel.name.clone(),
                channel.insert,
                match &channel.instrument {
                    Instrument::Sampler(asset) => *asset,
                    Instrument::Synth(_) => unreachable!(),
                },
            )
        })
        .collect();
    let inserts_after: Vec<_> = project
        .mixer
        .inserts
        .iter()
        .map(|(id, insert)| {
            (
                *id,
                insert.name.clone(),
                insert.gain_db,
                insert.pan,
                insert.muted,
                insert.solo,
            )
        })
        .collect();
    assert_eq!(channels_after, channels_before);
    assert_eq!(inserts_after, inserts_before);
    assert!(project.patterns.is_empty());
    assert!(project.playlist.lanes.is_empty());
    assert_eq!(
        project.route_to_free_insert(ChannelId(99)),
        Err(RouteError::UnknownChannel)
    );

    let removed = project.remove_channel(c2).unwrap();
    assert_eq!(removed.name, "Snare");
    assert_eq!(removed.insert, Some(InsertId(2)));
    assert!(!project.channels.contains_key(&c2));
    assert_eq!(
        project.route_to_free_insert(ChannelId(99)),
        Err(RouteError::UnknownChannel)
    );
    assert_eq!(project.remove_channel(ChannelId(99)).map(|_| ()), None);

    // The freed insert is the first free output for the waiting channel.
    assert_eq!(project.route_to_free_insert(c5), Ok(InsertId(2)));
    assert_eq!(project.route_to_free_insert(c5), Ok(InsertId(2)));
    assert_eq!(project.channels[&c5].insert, Some(InsertId(2)));

    // Freed channel ids are reused from the lowest hole, just like inserts.
    let replacement = project.add_sampler_channel("Snare 2", AssetId(66));
    assert_eq!(replacement, ChannelId(2));
    assert!(matches!(
        &project.channels[&replacement].instrument,
        Instrument::Sampler(AssetId(66))
    ));
    assert_eq!(project.channels[&replacement].insert, None);
    assert_eq!(
        project.route_to_free_insert(replacement),
        Err(RouteError::NoFreeInsert),
        "all four inserts are used by channels 1, 5, 3 and 4"
    );

    assert_eq!(project.add_insert("Insert 5"), InsertId(5));
    assert_eq!(project.route_to_free_insert(replacement), Ok(InsertId(5)));

    project.mixer.inserts.remove(&InsertId(3));
    assert_eq!(project.add_insert("Insert 3 again"), InsertId(3));
    assert_eq!(
        project.mixer.inserts.keys().copied().collect::<Vec<_>>(),
        [
            InsertId(1),
            InsertId(2),
            InsertId(3),
            InsertId(4),
            InsertId(5)
        ]
    );
}

#[test]
fn multi_channel_plan_routes_events_to_distinct_channels() {
    let a = ChannelId(7);
    let b = ChannelId(9);
    let p = pattern(vec![
        note(a, 0, 60),
        note(b, 960, 64),
        note(a, 1_920, 67),
        note(b, 2_880, 72),
    ]);
    let plan = audio_engine::plan::Plan::compile(&p, 120.0, 48_000).unwrap();
    assert_eq!(plan.frames(), 96_000);
    assert_eq!(
        plan.events(),
        [
            on(0, 0, a, 60),
            off(6_000, 240, a, 60),
            on(24_000, 960, b, 64),
            off(30_000, 1_200, b, 64),
            on(48_000, 1_920, a, 67),
            off(54_000, 2_160, a, 67),
            on(72_000, 2_880, b, 72),
            off(78_000, 3_120, b, 72),
        ]
    );

    // Both channels may be enabled on the same step: their NoteOns share
    // the frame but keep distinct ChannelIds for rack voice routing.
    let together = pattern(vec![note(a, 0, 60), note(b, 0, 64)]);
    let plan = audio_engine::plan::Plan::compile(&together, 120.0, 48_000).unwrap();
    assert_eq!(
        plan.events(),
        [
            on(0, 0, a, 60),
            on(0, 0, b, 64),
            off(6_000, 240, a, 60),
            off(6_000, 240, b, 64),
        ]
    );
}

#[test]
fn default_single_channel_plan_keeps_r2_frames() {
    let channel = ChannelId(1);
    let notes = [0u64, 4, 8, 12]
        .into_iter()
        .map(|step| note(channel, step * (PPQ / 4), 60))
        .collect();
    let plan = audio_engine::plan::Plan::compile(&pattern(notes), 120.0, 48_000).unwrap();
    assert_eq!(plan.frames(), 96_000);
    assert_eq!(
        plan.events(),
        [
            on(0, 0, channel, 60),
            off(6_000, 240, channel, 60),
            on(24_000, 960, channel, 60),
            off(30_000, 1_200, channel, 60),
            on(48_000, 1_920, channel, 60),
            off(54_000, 2_160, channel, 60),
            on(72_000, 2_880, channel, 60),
            off(78_000, 3_120, channel, 60),
        ]
    );
}
