//! Timeline edits use half-open tick ranges. Different lanes may overlap.
use super::{InsertId, Lane, Placement, Playlist, Tick};

/// Direct routing for WAV placements without a mixer insert.
pub const MASTER: InsertId = InsertId(0);

/// A location in a specific playlist snapshot. Deletion invalidates later
/// indices in that lane, so callers retain the new selection with the edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub lane: usize,
    pub index: usize,
}

impl Placement {
    pub fn end(&self) -> Option<Tick> {
        self.start.checked_add(self.length)
    }
}

impl Playlist {
    pub fn add_lane(&mut self, name: impl Into<String>) {
        self.lanes.push(Lane {
            name: name.into(),
            muted: false,
            clips: Vec::new(),
        });
    }

    pub fn clip(&self, slot: Slot) -> Option<&Placement> {
        self.lanes.get(slot.lane)?.clips.get(slot.index)
    }

    pub fn remove(&mut self, slot: Slot) -> Option<Placement> {
        self.clip(slot)?;
        Some(self.lanes[slot.lane].clips.remove(slot.index))
    }

    /// The loop length includes muted lanes so mute never changes the beat.
    pub fn length(&self) -> Tick {
        self.lanes
            .iter()
            .flat_map(|lane| &lane.clips)
            .map(|p| p.start.saturating_add(p.length))
            .max()
            .unwrap_or(0)
    }

    /// Place, resize or move a clip. Validate the entire target range before
    /// touching the original lane. Adjacent clips may share a boundary.
    pub fn place(
        &mut self,
        from: Option<Slot>,
        lane: usize,
        p: Placement,
    ) -> Result<Slot, &'static str> {
        let target = self.lanes.get(lane).ok_or("Дорожка не найдена")?;
        if from.is_some_and(|s| self.clip(s).is_none()) {
            return Err("Клип не найден");
        }
        let end = p
            .end()
            .filter(|_| p.length > 0)
            .ok_or("Недопустимая длина клипа")?;
        for (index, other) in target.clips.iter().enumerate() {
            if Some(Slot { lane, index }) != from
                && other.start < end
                && p.start < other.end().ok_or("Неверная граница клипа")?
            {
                return Err("Это место занято. Выберите другую дорожку или позицию.");
            }
        }
        if let Some(slot) = from {
            if slot.lane == lane {
                self.lanes[lane].clips[slot.index] = p;
                return Ok(slot);
            }
            self.remove(slot);
        }
        let clips = &mut self.lanes[lane].clips;
        let index = clips.len();
        clips.push(p);
        Ok(Slot { lane, index })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClipSource, PatternId};
    fn clip(start: Tick) -> Placement {
        Placement {
            start,
            length: 10,
            source: ClipSource::Pattern {
                id: PatternId(1),
                offset: 0,
            },
        }
    }
    #[test]
    fn moves_are_atomic_and_edges_touch() {
        let mut p = Playlist::default();
        p.add_lane("a");
        p.add_lane("b");
        let s = p.place(None, 0, clip(0)).unwrap();
        p.place(None, 0, clip(10)).unwrap();
        let before = p.clone();
        assert!(p.place(Some(s), 0, clip(1)).is_err());
        assert!(p.place(Some(s), 1, clip(Tick::MAX)).is_err());
        assert!(p.place(Some(s), 2, clip(0)).is_err());
        assert_eq!(p, before);
        let target = p.place(Some(s), 1, clip(15)).unwrap();
        assert_eq!(p.clip(target), Some(&clip(15)));
        assert_eq!(p.lanes[0].clips.len(), 1);
        p.lanes[1].muted = true;
        assert_eq!(p.length(), 25);
        p.remove(target);
        assert_eq!(p.length(), 20);
    }
}
