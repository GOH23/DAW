//! Channel Rack snapshot: a small, immutable-ready map from rack channel ids
//! to shared sampler clips.
//!
//! A [`Rack`] is built on the control thread and moved to the renderer only as
//! part of a command. Clips are cloneable handles whose PCM lives behind an
//! [`std::sync::Arc`], so building a new rack from existing clips never copies
//! the sample data and the renderer can read each clip without owning a
//! separate reference count per voice.

use crate::wav::Clip;
use project_model::ChannelId;
use std::collections::BTreeMap;

/// Immutable-ready snapshot of the Channel Rack's sampler clips.
///
/// Channel ids are unique keys: [`Rack::insert`] on an existing channel
/// replaces its clip and returns the previous one. The map is ordered by
/// [`ChannelId`], so iteration and [`std::fmt::Debug`] output are deterministic.
/// A rack may temporarily hold more than [`crate::MAX_RACK_CHANNELS`] entries
/// when built by hand; [`crate::AudioEngine::set_rack`] rejects such a snapshot
/// before it reaches the audio callback.
#[derive(Clone, Debug, Default)]
pub struct Rack {
    clips: BTreeMap<ChannelId, Clip>,
    pub(crate) mix: Option<crate::mixer::Mix>,
}

impl Rack {
    /// Publish initial routing atomically with a new set of rack voices.
    pub fn with_mix(mut self, mix: crate::mixer::Mix) -> Self {
        self.mix = Some(mix);
        self
    }

    /// Create an empty rack. An empty active rack selects the R2 legacy
    /// single-voice loop path in the renderer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert `clip` for `channel`, returning the clip it replaced, if any.
    ///
    /// Replacing an existing channel never leaves a duplicate: the old clip
    /// leaves the rack through this return value, so the control thread can
    /// drop it outside the audio callback. Cloning the returned clip shares
    /// its PCM buffer.
    pub fn insert(&mut self, channel: ChannelId, clip: Clip) -> Option<Clip> {
        self.clips.insert(channel, clip)
    }

    /// Remove and return the clip assigned to `channel`, if any.
    pub fn remove(&mut self, channel: ChannelId) -> Option<Clip> {
        self.clips.remove(&channel)
    }

    /// Borrow the clip assigned to `channel`, if any.
    pub fn get(&self, channel: ChannelId) -> Option<&Clip> {
        self.clips.get(&channel)
    }

    /// Whether `channel` has a clip in this rack.
    pub fn contains(&self, channel: ChannelId) -> bool {
        self.clips.contains_key(&channel)
    }

    /// Number of assigned rack channels.
    pub fn len(&self) -> usize {
        self.clips.len()
    }

    /// Whether no channel is assigned.
    pub fn is_empty(&self) -> bool {
        self.clips.is_empty()
    }

    /// Iterate over assigned `(channel, clip)` pairs in ascending channel id
    /// order. Crate-internal: used to validate a snapshot on the control thread
    /// before sending it to the renderer.
    pub(crate) fn clips(&self) -> impl Iterator<Item = (&ChannelId, &Clip)> {
        self.clips.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn clip(level: f32, frames: usize) -> Clip {
        Clip {
            original: None,
            frames: vec![[level, -level]; frames].into(),
            rate: 48_000,
        }
    }

    #[test]
    fn new_rack_is_empty_and_insert_get_remove_round_trip() {
        let mut rack = Rack::new();
        assert!(rack.is_empty());
        assert_eq!(rack.len(), 0);
        assert!(!rack.contains(ChannelId(1)));
        assert!(rack.get(ChannelId(1)).is_none());

        assert!(rack.insert(ChannelId(1), clip(0.25, 8)).is_none());
        assert!(rack.insert(ChannelId(2), clip(0.5, 8)).is_none());
        assert_eq!(rack.len(), 2);
        assert!(rack.contains(ChannelId(1)));
        assert!(rack.contains(ChannelId(2)));
        let one = rack.get(ChannelId(1)).unwrap();
        assert_eq!(one.frames(), [[0.25, -0.25]; 8].as_slice());
        assert_eq!(one.rate, 48_000);

        let removed = rack.remove(ChannelId(1)).unwrap();
        assert_eq!(removed.frames(), [[0.25, -0.25]; 8].as_slice());
        assert!(rack.remove(ChannelId(1)).is_none());
        assert!(rack.remove(ChannelId(9)).is_none());
        assert!(!rack.contains(ChannelId(1)));
        assert_eq!(rack.len(), 1);
        assert!(!rack.is_empty());
    }

    #[test]
    fn insert_replaces_without_duplicating_a_channel() {
        let mut rack = Rack::new();
        assert!(rack.insert(ChannelId(4), clip(0.25, 8)).is_none());
        let old = rack.insert(ChannelId(4), clip(0.75, 4)).unwrap();
        assert_eq!(old.frames(), [[0.25, -0.25]; 8].as_slice());
        assert_eq!(rack.len(), 1, "replace must not add a duplicate channel");
        let current = rack.get(ChannelId(4)).unwrap();
        assert_eq!(current.frames(), [[0.75, -0.75]; 4].as_slice());
    }

    #[test]
    fn cloning_a_rack_or_its_clips_shares_pcm_inside_one_arc() {
        let original = clip(0.5, 4);
        let original_ptr = original.frames().as_ptr();
        assert_eq!(Arc::strong_count(&original.frames), 1);

        let mut rack = Rack::new();
        rack.insert(ChannelId(1), original.clone());
        let snapshot = rack.clone();
        assert_eq!(Arc::strong_count(&original.frames), 3);
        assert!(std::ptr::eq(
            snapshot.get(ChannelId(1)).unwrap().frames().as_ptr(),
            original_ptr
        ));
        assert!(std::ptr::eq(
            rack.get(ChannelId(1)).unwrap().frames().as_ptr(),
            original_ptr
        ));

        drop(snapshot);
        assert_eq!(Arc::strong_count(&original.frames), 2);
        drop(rack);
        assert_eq!(Arc::strong_count(&original.frames), 1);
        assert_eq!(original.frames(), [[0.5, -0.5]; 4].as_slice());
    }

    #[test]
    fn iteration_is_ordered_by_channel_id() {
        let mut rack = Rack::new();
        rack.insert(ChannelId(7), clip(0.5, 1));
        rack.insert(ChannelId(2), clip(0.25, 1));
        rack.insert(ChannelId(5), clip(0.75, 1));
        let seen: Vec<u64> = rack.clips().map(|(channel, _)| channel.0).collect();
        assert_eq!(seen, vec![2, 5, 7]);
        assert_eq!(rack.len(), 3);
    }

    #[test]
    fn empty_rack_is_default() {
        let rack = Rack::default();
        assert!(rack.is_empty());
        assert_eq!(rack.len(), 0);
        assert!(!rack.contains(ChannelId(1)));
        assert!(rack.get(ChannelId(1)).is_none());
        let mut rack = rack;
        assert!(rack.remove(ChannelId(1)).is_none());
        assert!(rack.is_empty());
    }
}
