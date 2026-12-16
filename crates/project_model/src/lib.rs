//! Editable project state. The audio callback never reads these collections.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

pub type Tick = u64;
pub const PPQ: Tick = 960;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PatternId(pub u64);
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ChannelId(pub u64);
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct InsertId(pub u64);
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AssetId(pub u64);

#[derive(Clone, Debug)]
pub struct Note {
    pub channel: ChannelId,
    pub start: Tick,
    pub length: Tick,
    pub key: u8,
    pub velocity: u8,
}

#[derive(Clone, Debug, Default)]
pub struct Pattern {
    pub name: String,
    pub length: Tick,
    pub notes: Vec<Note>,
    /// ABC chord symbols such as "Am7" are annotations, not voiced notes.
    pub chords: Vec<(Tick, String)>,
}

pub enum Instrument {
    Sampler(AssetId),
    Synth(String),
}

pub struct Channel {
    pub name: String,
    pub instrument: Instrument,
    pub insert: Option<InsertId>,
}

pub enum ClipSource {
    Pattern {
        id: PatternId,
        offset: Tick,
    },
    Audio {
        asset: AssetId,
        offset_frames: u64,
        insert: InsertId,
    },
}

pub struct Placement {
    pub start: Tick,
    pub length: Tick,
    pub source: ClipSource,
}

pub struct Lane {
    pub name: String,
    pub muted: bool,
    pub clips: Vec<Placement>,
}

#[derive(Default)]
pub struct Playlist {
    pub lanes: Vec<Lane>,
}

pub struct Insert {
    pub name: String,
    pub gain_db: f32,
    pub pan: f32,
    pub muted: bool,
    pub solo: bool,
}

#[derive(Default)]
pub struct Mixer {
    pub inserts: BTreeMap<InsertId, Insert>,
    pub master_db: f32,
}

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
    /// Idempotent one-click assignment. Playlist audio also reserves inserts.
    pub fn route_to_free_insert(&mut self, channel: ChannelId) -> Result<InsertId, RouteError> {
        let current = self
            .channels
            .get(&channel)
            .ok_or(RouteError::UnknownChannel)?;
        if let Some(id) = current.insert {
            return Ok(id);
        }
        let id =
            self.mixer
                .inserts
                .keys()
                .copied()
                .find(|&id| {
                    let in_rack = self.channels.values().any(|c| c.insert == Some(id));
                    let in_playlist = self.playlist.lanes.iter().flat_map(|lane| &lane.clips)
                .any(|clip| matches!(clip.source, ClipSource::Audio {insert, ..} if insert == id));
                    !in_rack && !in_playlist
                })
                .ok_or(RouteError::NoFreeInsert)?;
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
                            insert: InsertId(2),
                        },
                    }],
                }],
            },
            mixer: Mixer {
                inserts,
                master_db: 0.,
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
}
