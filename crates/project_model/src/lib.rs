//! Editable project state. The audio callback never reads these collections.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

pub mod edit;
mod playlist;
pub use edit::{EditError, PatternEdit, PatternHistory};
pub use playlist::{MASTER, Slot};

pub type Tick = u64;
pub const PPQ: Tick = 960;

/// One 1/16-note step of the Piano Roll / Channel Rack grid: a quarter of
/// [`PPQ`], i.e. 240 ticks at the current resolution.
pub const STEP_TICKS: Tick = PPQ / 4;

/// Number of 1/16-note steps in one 4/4 bar (see [`STEP_TICKS`]).
pub const STEP_COUNT: usize = 16;

// Compile-time guard: the step grid must keep spanning exactly one 4/4 bar.
const _: () = {
    assert!(STEP_TICKS * 4 == PPQ);
    assert!((STEP_COUNT as Tick) * STEP_TICKS == 4 * PPQ);
};

#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd,
)]
pub struct PatternId(pub u64);
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd,
)]
pub struct ChannelId(pub u64);
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd,
)]
pub struct InsertId(pub u64);
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd,
)]
pub struct AssetId(pub u64);

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub channel: ChannelId,
    pub start: Tick,
    pub length: Tick,
    pub key: u8,
    pub velocity: u8,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Pattern {
    pub name: String,
    pub length: Tick,
    pub notes: Vec<Note>,
    /// ABC chord symbols such as "Am7" are annotations, not voiced notes.
    pub chords: Vec<(Tick, String)>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
pub enum Instrument {
    Sampler(AssetId),
    Synth(String),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct Channel {
    pub name: String,
    pub instrument: Instrument,
    pub insert: Option<InsertId>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum ClipSource {
    Pattern {
        id: PatternId,
        offset: Tick,
    },
    Audio {
        asset: AssetId,
        offset_frames: u64,
        /// Non-destructive trim in dB, -48..=0. Zero keeps source amplitude.
        gain_db: i8,
        insert: InsertId,
    },
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub start: Tick,
    pub length: Tick,
    pub source: ClipSource,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Lane {
    pub name: String,
    pub muted: bool,
    pub clips: Vec<Placement>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Playlist {
    pub lanes: Vec<Lane>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct Insert {
    pub name: String,
    pub gain_db: f32,
    pub pan: f32,
    pub muted: bool,
    pub solo: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Effects {
    pub bass_db: f32,
    pub treble_db: f32,
    pub compressor: f32,
    pub sidechain: u8,
    pub delay: f32,
    pub room: f32,
    pub limiter: bool,
    pub bypass: bool,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Mixer {
    #[serde(default)]
    pub effects: [Effects; 5],
    pub inserts: BTreeMap<InsertId, Insert>,
    pub master_db: f32,
    pub master_muted: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct Project {
    pub bpm: f64,
    pub channels: BTreeMap<ChannelId, Channel>,
    pub patterns: BTreeMap<PatternId, Pattern>,
    pub playlist: Playlist,
    pub mixer: Mixer,
}

#[derive(Debug, PartialEq)]
pub enum RouteError {
    UnknownChannel,
    NoFreeInsert,
}

impl Project {
    /// Creates an empty project at `bpm`: no rack channels, patterns, or
    /// playlist lanes, and a default mixer with no inserts and `master_db: 0.0`.
    pub fn new(bpm: f64) -> Self {
        Self {
            bpm,
            channels: BTreeMap::new(),
            patterns: BTreeMap::new(),
            playlist: Playlist::default(),
            mixer: Mixer::default(),
        }
    }

    /// Adds a neutral mixer insert (`gain_db: 0.0`, `pan: 0.0`, unmuted, not
    /// soloed) and returns the smallest unused positive [`InsertId`].
    ///
    /// IDs start at 1, and holes left by removed inserts are reused.
    ///
    /// # Panics
    ///
    /// Panics only if every positive `u64` insert ID is already occupied,
    /// which cannot happen in practice.
    pub fn add_insert(&mut self, name: impl Into<String>) -> InsertId {
        let id = (1..=u64::MAX)
            .map(InsertId)
            .find(|id| !self.mixer.inserts.contains_key(id))
            .expect("all positive InsertId values are already in use");
        self.mixer.inserts.insert(
            id,
            Insert {
                name: name.into(),
                gain_db: 0.0,
                pan: 0.0,
                muted: false,
                solo: false,
            },
        );
        id
    }

    /// Adds a sampler rack channel for `asset` with no insert assigned yet and
    /// returns the smallest unused positive [`ChannelId`].
    ///
    /// IDs start at 1, and holes left by [`Project::remove_channel`] are
    /// reused. The UI assigns the channel explicitly through
    /// [`Project::route_to_free_insert`].
    ///
    /// # Panics
    ///
    /// Panics only if every positive `u64` channel ID is already occupied,
    /// which cannot happen in practice.
    pub fn add_sampler_channel(&mut self, name: impl Into<String>, asset: AssetId) -> ChannelId {
        let id = (1..=u64::MAX)
            .map(ChannelId)
            .find(|id| !self.channels.contains_key(id))
            .expect("all positive ChannelId values are already in use");
        self.channels.insert(
            id,
            Channel {
                name: name.into(),
                instrument: Instrument::Sampler(asset),
                insert: None,
            },
        );
        id
    }

    /// Adds an empty pattern at `length` ticks, with `name` and no notes or
    /// chord annotations, and returns the smallest unused positive
    /// [`PatternId`].
    ///
    /// IDs start at 1, and holes left by removed patterns are reused.
    /// [`Project::new`] itself does not create any pattern.
    ///
    /// # Panics
    ///
    /// Panics only if every positive `u64` pattern ID is already occupied,
    /// which cannot happen in practice.
    pub fn add_pattern(&mut self, name: impl Into<String>, length: Tick) -> PatternId {
        let id = (1..=u64::MAX)
            .map(PatternId)
            .find(|id| !self.patterns.contains_key(id))
            .expect("all positive PatternId values are already in use");
        self.patterns.insert(
            id,
            Pattern {
                name: name.into(),
                length,
                notes: Vec::new(),
                chords: Vec::new(),
            },
        );
        id
    }

    /// Removes and returns the rack channel `channel`, or `None` if it is
    /// unknown.
    ///
    /// After a known channel is removed, every pattern loses all notes whose
    /// `channel` equals it so that no dangling notes remain; pattern names,
    /// lengths and chord annotations, other channels' notes, mixer entries,
    /// assignments and playlist placements are left unchanged. An unknown
    /// channel returns `None` without touching any pattern. The removed
    /// channel's previously assigned insert becomes free for routing again.
    pub fn remove_channel(&mut self, channel: ChannelId) -> Option<Channel> {
        let removed = self.channels.remove(&channel)?;
        for pattern in self.patterns.values_mut() {
            pattern.notes.retain(|note| note.channel != channel);
        }
        Some(removed)
    }

    pub fn insert_in_use(&self, id: InsertId) -> bool {
        self.channels.values().any(|c| c.insert == Some(id))
            || self
                .playlist
                .lanes
                .iter()
                .flat_map(|lane| &lane.clips)
                .any(|clip| matches!(clip.source, ClipSource::Audio{insert,..} if insert==id))
    }

    pub fn free_insert(&self) -> Option<InsertId> {
        self.mixer
            .inserts
            .keys()
            .copied()
            .find(|&id| !self.insert_in_use(id))
    }

    /// Idempotent one-click assignment. Playlist audio also reserves inserts.
    pub fn route_to_free_insert(&mut self, channel: ChannelId) -> Result<InsertId, RouteError> {
        let current = self
            .channels
            .get(&channel)
            .ok_or(RouteError::UnknownChannel)?;
        if let Some(id) = current.insert {
            return Ok(id);
        }
        let id = self.free_insert().ok_or(RouteError::NoFreeInsert)?;
        self.channels
            .get_mut(&channel)
            .ok_or(RouteError::UnknownChannel)?
            .insert = Some(id);
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Plain, comparable row types for snapshotting every public project field.
    type ChannelRow = (u64, String, String, Option<u64>);
    type InsertRow = (u64, String, u32, u32, bool, bool);
    type NoteRow = (u64, u64, u64, u8, u8);
    type PatternRow = (u64, String, u64, Vec<NoteRow>, Vec<(u64, String)>);
    type ClipRow = (u64, u64, String);
    type LaneRow = (String, bool, Vec<ClipRow>);

    /// Comparable copy of every project field, built directly from public
    /// fields (not through project methods) so tests can assert that an
    /// operation changed nothing outside its contract.
    #[derive(Debug, PartialEq)]
    struct ProjectState {
        bpm_bits: u64,
        master_db_bits: u32,
        /// (id, name, instrument, assigned insert)
        channels: Vec<ChannelRow>,
        /// (id, name, gain_db bits, pan bits, muted, solo)
        inserts: Vec<InsertRow>,
        /// (id, name, length, notes, chords)
        patterns: Vec<PatternRow>,
        /// (name, muted, clips: start, length, source)
        playlist: Vec<LaneRow>,
    }

    fn snapshot(project: &Project) -> ProjectState {
        let channels = project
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
                    instrument,
                    channel.insert.map(|insert| insert.0),
                )
            })
            .collect();
        let inserts = project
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
            .collect();
        let patterns = project
            .patterns
            .iter()
            .map(|(id, pattern)| {
                let notes = pattern
                    .notes
                    .iter()
                    .map(|note| {
                        (
                            note.channel.0,
                            note.start,
                            note.length,
                            note.key,
                            note.velocity,
                        )
                    })
                    .collect();
                (
                    id.0,
                    pattern.name.clone(),
                    pattern.length,
                    notes,
                    pattern.chords.clone(),
                )
            })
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
                                format!("pattern:{}:{offset}", id.0)
                            }
                            ClipSource::Audio {
                                asset,
                                offset_frames,
                                gain_db,
                                insert,
                            } => {
                                format!("audio:{}:{offset_frames}:{}:{gain_db}", asset.0, insert.0)
                            }
                        };
                        (clip.start, clip.length, source)
                    })
                    .collect();
                (lane.name.clone(), lane.muted, clips)
            })
            .collect();
        ProjectState {
            bpm_bits: project.bpm.to_bits(),
            master_db_bits: project.mixer.master_db.to_bits(),
            channels,
            inserts,
            patterns,
            playlist,
        }
    }

    #[test]
    fn assignment_respects_existing_rack_and_audio_routes() {
        let channels = (1..=3)
            .map(|id| {
                (
                    ChannelId(id),
                    Channel {
                        name: format!("Track {id}"),
                        instrument: Instrument::Sampler(AssetId(id)),
                        insert: (id == 1).then_some(InsertId(1)),
                    },
                )
            })
            .collect();
        let inserts = (1..=3)
            .map(|id| {
                (
                    InsertId(id),
                    Insert {
                        name: format!("Insert {id}"),
                        gain_db: 0.,
                        pan: 0.,
                        muted: false,
                        solo: false,
                    },
                )
            })
            .collect();
        let mut project = Project {
            bpm: 120.,
            channels,
            patterns: BTreeMap::new(),
            playlist: Playlist {
                lanes: vec![Lane {
                    name: "Vocal".into(),
                    muted: false,
                    clips: vec![Placement {
                        start: 0,
                        length: 4 * PPQ,
                        source: ClipSource::Audio {
                            asset: AssetId(4),
                            offset_frames: 0,
                            gain_db: 0,
                            insert: InsertId(2),
                        },
                    }],
                }],
            },
            mixer: Mixer {
                effects: Default::default(),
                inserts,
                master_db: 0.,
                master_muted: false,
            },
        };
        assert_eq!(project.route_to_free_insert(ChannelId(2)), Ok(InsertId(3)));
        assert_eq!(project.route_to_free_insert(ChannelId(2)), Ok(InsertId(3)));
        assert_eq!(
            project.route_to_free_insert(ChannelId(3)),
            Err(RouteError::NoFreeInsert)
        );
        assert_eq!(
            project.route_to_free_insert(ChannelId(4)),
            Err(RouteError::UnknownChannel)
        );
    }

    #[test]
    fn new_project_starts_empty_with_supplied_tempo_and_default_mixer() {
        let project = Project::new(128.5);
        assert_eq!(project.bpm.to_bits(), 128.5f64.to_bits());
        assert!(project.channels.is_empty());
        assert!(project.patterns.is_empty());
        assert!(project.playlist.lanes.is_empty());
        assert!(project.mixer.inserts.is_empty());
        assert_eq!(project.mixer.master_db.to_bits(), 0.0f32.to_bits());
    }

    #[test]
    fn add_insert_allocates_ids_from_one_with_neutral_values() {
        let mut project = Project::new(120.318);
        assert_eq!(project.add_insert("Insert 1"), InsertId(1));
        assert_eq!(project.add_insert("Insert 21"), InsertId(2));
        assert_eq!(project.add_insert("Insert 3"), InsertId(3));
        assert_eq!(
            project.mixer.inserts.keys().copied().collect::<Vec<_>>(),
            vec![InsertId(1), InsertId(2), InsertId(3)]
        );
        for (id, name) in [(1, "Insert 1"), (2, "Insert 21"), (3, "Insert 3")] {
            let insert = &project.mixer.inserts[&InsertId(id)];
            assert_eq!(insert.name, name);
            assert_eq!(insert.gain_db.to_bits(), 0.0f32.to_bits());
            assert_eq!(insert.pan.to_bits(), 0.0f32.to_bits());
            assert!(!insert.muted);
            assert!(!insert.solo);
        }
        // Adding inserts does not disturb the existing project fields.
        assert_eq!(project.bpm.to_bits(), 120.318f64.to_bits());
        assert_eq!(project.mixer.master_db.to_bits(), 0.0f32.to_bits());
        assert!(project.channels.is_empty());
        assert!(project.patterns.is_empty());
        assert!(project.playlist.lanes.is_empty());
    }

    #[test]
    fn add_sampler_channel_allocates_ids_from_one_and_starts_unassigned() {
        let mut project = Project::new(120.0);
        assert_eq!(
            project.add_sampler_channel("Kick", AssetId(40)),
            ChannelId(1)
        );
        assert_eq!(
            project.add_sampler_channel("Snare", AssetId(41)),
            ChannelId(2)
        );
        assert_eq!(project.channels.len(), 2);
        for (id, name, asset) in [(1, "Kick", 40), (2, "Snare", 41)] {
            let channel = &project.channels[&ChannelId(id)];
            assert_eq!(channel.name, name);
            match &channel.instrument {
                Instrument::Sampler(found) => assert_eq!(*found, AssetId(asset)),
                Instrument::Synth(_) => panic!("sampler channel got a synth instrument"),
            }
            assert_eq!(channel.insert, None);
        }
        // Neither adding channels nor leaving them unassigned touches the mixer.
        assert!(project.mixer.inserts.is_empty());
        assert_eq!(project.mixer.master_db.to_bits(), 0.0f32.to_bits());
        assert_eq!(project.bpm.to_bits(), 120.0f64.to_bits());
    }

    #[test]
    fn repeated_routing_keeps_each_samplers_existing_insert() {
        let mut project = Project::new(120.0);
        assert_eq!(project.add_insert("Insert 1"), InsertId(1));
        assert_eq!(project.add_insert("Insert 2"), InsertId(2));
        let kick = project.add_sampler_channel("Kick", AssetId(1));
        let snare = project.add_sampler_channel("Snare", AssetId(2));
        assert_eq!(kick, ChannelId(1));
        assert_eq!(snare, ChannelId(2));

        assert_eq!(project.route_to_free_insert(kick), Ok(InsertId(1)));
        assert_eq!(project.route_to_free_insert(snare), Ok(InsertId(2)));
        // Both channels are assigned now. Repeating either click must return
        // its own insert: no switch, no extra consumption, no new entries.
        for _ in 0..3 {
            assert_eq!(project.route_to_free_insert(kick), Ok(InsertId(1)));
            assert_eq!(project.route_to_free_insert(snare), Ok(InsertId(2)));
        }
        assert_eq!(project.channels[&kick].insert, Some(InsertId(1)));
        assert_eq!(project.channels[&snare].insert, Some(InsertId(2)));
        assert_eq!(
            project.mixer.inserts.keys().copied().collect::<Vec<_>>(),
            vec![InsertId(1), InsertId(2)]
        );
        assert_eq!(project.channels.len(), 2);
    }

    #[test]
    fn routing_failure_is_atomic_and_removed_channel_frees_its_insert() {
        let mut project = Project::new(126.0);
        assert_eq!(project.add_insert("Insert 1"), InsertId(1));
        assert_eq!(project.add_insert("Insert 2"), InsertId(2));
        let kick = project.add_sampler_channel("Kick", AssetId(10));
        let snare = project.add_sampler_channel("Snare", AssetId(11));
        let hat = project.add_sampler_channel("Hat", AssetId(12));
        assert_eq!(
            (kick, snare, hat),
            (ChannelId(1), ChannelId(2), ChannelId(3))
        );

        assert_eq!(project.route_to_free_insert(kick), Ok(InsertId(1)));
        assert_eq!(project.route_to_free_insert(snare), Ok(InsertId(2)));
        assert_eq!(project.route_to_free_insert(kick), Ok(InsertId(1)));

        // Unrelated pattern and playlist contents are part of the state that a
        // rejected click must leave alone.
        project.patterns.insert(
            PatternId(5),
            Pattern {
                name: "Verse".into(),
                length: 4 * PPQ,
                notes: vec![Note {
                    channel: kick,
                    start: 0,
                    length: PPQ,
                    key: 60,
                    velocity: 100,
                }],
                chords: vec![(0, "C".into())],
            },
        );
        project.playlist.lanes.push(Lane {
            name: "Vocal".into(),
            muted: true,
            clips: vec![
                Placement {
                    start: 0,
                    length: 4 * PPQ,
                    source: ClipSource::Pattern {
                        id: PatternId(5),
                        offset: 960,
                    },
                },
                Placement {
                    start: 4 * PPQ,
                    length: 960,
                    source: ClipSource::Audio {
                        asset: AssetId(9),
                        offset_frames: 12,
                        gain_db: 0,
                        insert: InsertId(9),
                    },
                },
            ],
        });

        let before = snapshot(&project);
        assert_eq!(before.channels.len(), 3);
        assert_eq!(before.inserts.len(), 2);
        assert_eq!(before.patterns.len(), 1);
        assert_eq!(before.playlist.len(), 1);

        // The third sampler has no free mixer insert. Every public field must
        // remain unchanged after the rejected click.
        assert_eq!(
            project.route_to_free_insert(hat),
            Err(RouteError::NoFreeInsert)
        );
        assert_eq!(snapshot(&project), before);
        assert_eq!(project.channels[&kick].insert, Some(InsertId(1)));
        assert_eq!(project.channels[&snare].insert, Some(InsertId(2)));
        assert_eq!(project.channels[&hat].insert, None);
        assert_eq!(
            project.mixer.inserts.keys().copied().collect::<Vec<_>>(),
            vec![InsertId(1), InsertId(2)]
        );
        assert_eq!(project.mixer.inserts[&InsertId(1)].name, "Insert 1");
        assert_eq!(project.mixer.inserts[&InsertId(2)].name, "Insert 2");

        // Removing Kick frees Insert 1 while Snare keeps 2, Hat stays
        // unassigned, and mixer/playlist/pattern entries remain in place.
        let removed_kick = project.remove_channel(kick).expect("Kick is in the rack");
        assert_eq!(removed_kick.name, "Kick");
        assert!(
            matches!(removed_kick.instrument, Instrument::Sampler(asset) if asset == AssetId(10))
        );
        assert_eq!(removed_kick.insert, Some(InsertId(1)));
        assert!(!project.channels.contains_key(&kick));
        assert_eq!(project.channels[&snare].insert, Some(InsertId(2)));
        assert_eq!(project.channels[&hat].insert, None);
        assert_eq!(
            project.channels.keys().copied().collect::<Vec<_>>(),
            vec![snare, hat]
        );

        let removed_snare = project.remove_channel(snare).expect("Snare is in the rack");
        assert_eq!(removed_snare.name, "Snare");
        assert!(
            matches!(removed_snare.instrument, Instrument::Sampler(asset) if asset == AssetId(11))
        );
        assert_eq!(removed_snare.insert, Some(InsertId(2)));
        // Removing channels never deletes mixer entries, so inserts 1 and 2
        // both remain and are free for routing; only Hat remains in the rack.
        assert_eq!(
            project.mixer.inserts.keys().copied().collect::<Vec<_>>(),
            vec![InsertId(1), InsertId(2)]
        );
        assert_eq!(
            project.channels.keys().copied().collect::<Vec<_>>(),
            vec![hat]
        );

        // Unknown channels still fail without mutation while inserts are free.
        let after_removal = snapshot(&project);
        assert_eq!(
            project.route_to_free_insert(ChannelId(404)),
            Err(RouteError::UnknownChannel)
        );
        assert_eq!(snapshot(&project), after_removal);

        // Routing the unassigned channel picks the lowest freed insert (1).
        assert_eq!(project.route_to_free_insert(hat), Ok(InsertId(1)));
        assert_eq!(project.channels[&hat].insert, Some(InsertId(1)));
        // A second click keeps Insert 1 even though Insert 2 is still free.
        assert_eq!(project.route_to_free_insert(hat), Ok(InsertId(1)));

        let after = snapshot(&project);
        assert_eq!(
            after.channels,
            vec![(3, "Hat".into(), "sampler:12".into(), Some(1))]
        );
        assert_eq!(after.inserts, before.inserts);
        // R4: removing a channel now also strips its notes from every pattern.
        // The pattern itself (id, name, length, chords) survives; only Kick's
        // note disappears.
        assert_eq!(after.patterns.len(), 1);
        let (pattern_id, name, length, notes, chords) = &after.patterns[0];
        assert_eq!(*pattern_id, 5);
        assert_eq!(name, "Verse");
        assert_eq!(*length, 4 * PPQ);
        assert!(notes.is_empty());
        assert_eq!(chords, &vec![(0u64, "C".to_string())]);
        assert_eq!(after.playlist, before.playlist);
        assert_eq!(after.bpm_bits, before.bpm_bits);
        assert_eq!(after.master_db_bits, before.master_db_bits);
    }

    #[test]
    fn add_insert_reuses_lowest_positive_hole_after_removal() {
        let mut project = Project::new(120.0);
        assert_eq!(project.add_insert("Insert 1"), InsertId(1));
        assert_eq!(project.add_insert("Insert 2"), InsertId(2));
        assert_eq!(project.add_insert("Insert 3"), InsertId(3));

        let removed = project
            .mixer
            .inserts
            .remove(&InsertId(2))
            .expect("Insert 2 exists");
        assert_eq!(removed.name, "Insert 2");
        assert_eq!(project.add_insert("Insert 2 again"), InsertId(2));
        assert_eq!(
            project.mixer.inserts.keys().copied().collect::<Vec<_>>(),
            vec![InsertId(1), InsertId(2), InsertId(3)]
        );
        assert_eq!(project.mixer.inserts[&InsertId(2)].name, "Insert 2 again");
        assert_eq!(
            project.mixer.inserts[&InsertId(2)].gain_db.to_bits(),
            0.0f32.to_bits()
        );
        assert_eq!(
            project.mixer.inserts[&InsertId(2)].pan.to_bits(),
            0.0f32.to_bits()
        );
        assert!(!project.mixer.inserts[&InsertId(2)].muted);
        assert!(!project.mixer.inserts[&InsertId(2)].solo);

        // With holes at 1 and 2, the next inserts take 1 then 2, not 4.
        project.mixer.inserts.remove(&InsertId(1));
        project.mixer.inserts.remove(&InsertId(2));
        assert_eq!(project.add_insert("Insert 1 again"), InsertId(1));
        assert_eq!(project.add_insert("Insert 2 again"), InsertId(2));
        assert_eq!(
            project.mixer.inserts.keys().copied().collect::<Vec<_>>(),
            vec![InsertId(1), InsertId(2), InsertId(3)]
        );
        assert_eq!(project.mixer.inserts[&InsertId(1)].name, "Insert 1 again");
        assert_eq!(project.mixer.inserts[&InsertId(3)].name, "Insert 3");
    }

    #[test]
    fn add_sampler_channel_reuses_lowest_positive_hole_after_removal() {
        let mut project = Project::new(120.0);
        assert_eq!(
            project.add_sampler_channel("Kick", AssetId(1)),
            ChannelId(1)
        );
        assert_eq!(
            project.add_sampler_channel("Snare", AssetId(2)),
            ChannelId(2)
        );
        assert_eq!(project.add_sampler_channel("Hat", AssetId(3)), ChannelId(3));

        let removed = project
            .remove_channel(ChannelId(2))
            .expect("Snare is in the rack");
        assert_eq!(removed.name, "Snare");
        assert!(matches!(removed.instrument, Instrument::Sampler(asset) if asset == AssetId(2)));
        assert_eq!(removed.insert, None);
        assert_eq!(
            project.channels.keys().copied().collect::<Vec<_>>(),
            vec![ChannelId(1), ChannelId(3)]
        );
        assert_eq!(project.channels[&ChannelId(1)].name, "Kick");
        assert_eq!(project.channels[&ChannelId(3)].name, "Hat");
        assert!(project.mixer.inserts.is_empty());

        // The hole at ChannelId(2) is reused before allocating ChannelId(4).
        assert_eq!(
            project.add_sampler_channel("Clap", AssetId(4)),
            ChannelId(2)
        );
        let clap = &project.channels[&ChannelId(2)];
        assert_eq!(clap.name, "Clap");
        assert!(matches!(&clap.instrument, Instrument::Sampler(asset) if *asset == AssetId(4)));
        assert_eq!(clap.insert, None);
        assert_eq!(
            project.channels.keys().copied().collect::<Vec<_>>(),
            vec![ChannelId(1), ChannelId(2), ChannelId(3)]
        );
        assert!(project.mixer.inserts.is_empty());
    }

    #[test]
    fn remove_unknown_channel_returns_none_without_changing_state() {
        let mut project = Project::new(120.0);
        let kick = project.add_sampler_channel("Kick", AssetId(1));
        let insert = project.add_insert("Insert 1");
        assert_eq!(project.route_to_free_insert(kick), Ok(insert));
        project.playlist.lanes.push(Lane {
            name: "Audio".into(),
            muted: false,
            clips: vec![Placement {
                start: 0,
                length: PPQ,
                source: ClipSource::Audio {
                    asset: AssetId(2),
                    offset_frames: 0,
                    gain_db: 0,
                    insert: InsertId(7),
                },
            }],
        });
        let before = snapshot(&project);

        assert!(project.remove_channel(ChannelId(0)).is_none());
        assert!(project.remove_channel(ChannelId(2)).is_none());
        assert_eq!(snapshot(&project), before);
        // The only existing channel, its assignment, and its insert stay intact.
        assert_eq!(project.channels[&kick].insert, Some(InsertId(1)));
        assert_eq!(project.channels.len(), 1);
        assert_eq!(project.mixer.inserts.len(), 1);
        assert_eq!(project.playlist.lanes.len(), 1);
    }
}
