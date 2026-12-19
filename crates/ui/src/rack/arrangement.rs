//! Control-thread state for arranging clips. Only a compiled Plan reaches CPAL.
use super::{BAR_TICKS, ChannelRack, PatternHistory, RackTransport};
use crate::Waveform;
use audio_engine::Clip;
use project_model::{AssetId, ClipSource, Pattern, PatternId, Placement, Playlist, Slot};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    #[default]
    Pattern,
    Song,
}

#[derive(Default)]
pub(super) struct Arrangement {
    pub(super) mode: Mode,
    pub(super) other_histories: BTreeMap<PatternId, PatternHistory>,
    pub(super) assets: BTreeMap<AssetId, Clip>,
    pub(super) previews: BTreeMap<AssetId, (String, Waveform)>,
    selection: Option<Slot>,
    past: Vec<Snapshot>,
    future: Vec<Snapshot>,
    pub(super) next_audio: u64,
    pub(super) vocals: BTreeMap<AssetId, super::session::VocalTake>,
}

type Snapshot = (Playlist, Option<Slot>);

impl ChannelRack {
    pub(super) fn seed_song(&mut self) -> Result<(), String> {
        // Reuse the starter's original notes. An intro and an outro illustrate
        // linked clips without doubling the same voices in the full pattern.
        let first = self.rows[0].channel;
        let mut keys = self.pattern().unwrap().clone();
        let mut drums = keys.clone();
        keys.notes.retain(|n| n.channel == first);
        drums.notes.retain(|n| n.channel != first);
        let keys = self.store_pattern(keys, "Клавиши".into());
        let drums = self.store_pattern(drums, "Ударные".into());
        for (lane, id, bars) in [
            (0, self.pattern_id, &[2, 3, 4, 5][..]),
            (1, drums, &[1, 6]),
            (2, keys, &[0, 1, 6, 7]),
        ] {
            for &bar in bars {
                self.project.playlist.place(
                    None,
                    lane,
                    Placement {
                        start: bar * BAR_TICKS,
                        length: BAR_TICKS,
                        source: ClipSource::Pattern { id, offset: 0 },
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Publish once. Invalid cues and rejected commands leave both mode and
    /// transport state unchanged.
    pub fn play_from(
        &mut self,
        mode: Mode,
        tick: u64,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        if mode == Mode::Pattern && (self.rows.is_empty() || tick != 0) {
            return Err("Для Pattern нужны каналы и начало первого такта".into());
        }
        let rate = transport.sample_rate().ok_or("Нет аудиовыхода")?;
        let previous = std::mem::replace(&mut self.arrangement.mode, mode);
        let result = self.current_plan(rate).and_then(|mut plan| {
            if mode == Mode::Song {
                plan.cue_song(tick).map_err(|e| e.to_string())?;
            }
            transport.start_loop(plan)
        });
        if result.is_err() {
            self.arrangement.mode = previous;
        } else {
            self.active = true;
        }
        result
    }

    pub fn mode(&self) -> Mode {
        self.arrangement.mode
    }
    pub fn set_mode(
        &mut self,
        mode: Mode,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        let old = self.mode();
        if mode == old {
            return Ok(());
        }
        self.arrangement.mode = mode;
        if self.active
            && let Err(e) = self.try_send_current(transport)
        {
            self.arrangement.mode = old;
            return Err(e);
        }
        Ok(())
    }

    pub fn pattern_id(&self) -> PatternId {
        self.pattern_id
    }
    pub fn patterns(&self) -> &BTreeMap<PatternId, Pattern> {
        &self.project.patterns
    }
    pub fn playlist(&self) -> &Playlist {
        &self.project.playlist
    }
    pub fn selection(&self) -> Option<Slot> {
        self.arrangement.selection
    }
    pub fn select_slot(&mut self, slot: Option<Slot>) {
        self.arrangement.selection = slot.filter(|s| self.playlist().clip(*s).is_some());
    }

    pub fn asset(&self, id: AssetId) -> Option<(&str, &Clip)> {
        Some((
            &self.arrangement.previews.get(&id)?.0,
            self.arrangement.assets.get(&id)?,
        ))
    }

    pub fn waveform(&self, id: AssetId) -> Option<&Waveform> {
        Some(&self.arrangement.previews.get(&id)?.1)
    }

    /// The clip is already decoded and resampled. Keep it independent of the
    /// currently previewed WAV and any sampler row removed later.
    pub fn keep_audio(&mut self, name: String, wave: Waveform, clip: Clip) -> AssetId {
        let a = &mut self.arrangement;
        if let Some((&id, _)) = a
            .assets
            .iter()
            .find(|(_, c)| std::ptr::eq(c.frames(), clip.frames()))
        {
            return id;
        }
        self.keep_distinct_audio(name, wave, clip)
    }

    /// The unedited take may share its PCM buffer with the original, but its
    /// arrangement identity must stay independent for edits and undo.
    pub(super) fn keep_distinct_audio(
        &mut self,
        name: String,
        wave: Waveform,
        clip: Clip,
    ) -> AssetId {
        let a = &mut self.arrangement;
        a.next_audio += 1;
        let id = AssetId((1 << 63) | a.next_audio);
        a.assets.insert(id, clip);
        a.previews.insert(id, (name, wave));
        id
    }

    fn collect_audio(&mut self) {
        let a = &mut self.arrangement;
        let mut keep: BTreeSet<_> = std::iter::once(&self.project.playlist)
            .chain(a.past.iter().chain(&a.future).map(|s| &s.0))
            .flat_map(|p| &p.lanes)
            .flat_map(|lane| &lane.clips)
            .filter_map(|p| match p.source {
                ClipSource::Audio { asset, .. } => Some(asset),
                _ => None,
            })
            .collect();
        a.vocals.retain(|id, _| keep.contains(id));
        keep.extend(a.vocals.values().map(|t| t.original));
        a.assets.retain(|k, _| keep.contains(k));
        a.previews.retain(|k, _| keep.contains(k));
    }

    fn store_pattern(&mut self, mut pattern: Pattern, name: String) -> PatternId {
        let id = self.project.add_pattern(&name, BAR_TICKS);
        pattern.name = name;
        self.project.patterns.insert(id, pattern);
        id
    }

    pub fn switch_pattern(
        &mut self,
        id: PatternId,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        if self.pattern_id == id {
            return Ok(());
        }
        if !self.patterns().contains_key(&id) {
            return Err("Паттерн не найден".into());
        }
        let old = std::mem::replace(&mut self.pattern_id, id);
        if self.active
            && self.mode() == Mode::Pattern
            && let Err(e) = self.try_send_current(transport)
        {
            self.pattern_id = old;
            return Err(e);
        }
        let histories = &mut self.arrangement.other_histories;
        histories.insert(old, std::mem::take(&mut self.history));
        self.history = histories.remove(&id).unwrap_or_default();
        self.piano.clear_note_state();
        self.piano.scroll_to_note = true;
        self.resync_steps();
        Ok(())
    }

    pub fn new_pattern(&mut self, transport: &mut dyn RackTransport) -> Result<(), String> {
        let id = self
            .project
            .add_pattern(format!("Паттерн {}", self.patterns().len() + 1), BAR_TICKS);
        if let Err(e) = self.switch_pattern(id, transport) {
            self.project.patterns.remove(&id);
            return Err(e);
        }
        Ok(())
    }

    pub fn make_unique(
        &mut self,
        slot: Slot,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        let mut p = self.playlist().clip(slot).ok_or("Клип не найден")?.clone();
        let ClipSource::Pattern { id, offset } = p.source else {
            return Err("Выберите паттерн".into());
        };
        let source = self.patterns().get(&id).ok_or("Паттерн не найден")?.clone();
        let new = self.store_pattern(source, format!("Вариант {}", self.patterns().len() + 1));
        p.source = ClipSource::Pattern { id: new, offset };
        if let Err(e) = self.place(Some(slot), slot.lane, p, transport) {
            self.project.patterns.remove(&new);
            return Err(e);
        }
        // In Pattern mode the active loop stays on the currently playing
        // pattern. The new variation is available from the picker.
        if !self.active || self.mode() == Mode::Song {
            self.switch_pattern(new, transport)?;
        }
        Ok(())
    }

    fn swap_snapshot(
        &mut self,
        new: Snapshot,
        transport: &mut dyn RackTransport,
    ) -> Result<Snapshot, String> {
        let old = std::mem::replace(&mut self.project.playlist, new.0);
        if self.active && self.mode() == Mode::Song {
            let publish = if self.playlist().length() == 0 {
                self.stop(transport)
            } else {
                self.try_send_current(transport)
            };
            if let Err(err) = publish {
                self.project.playlist = old;
                return Err(err);
            }
        }
        Ok((
            old,
            std::mem::replace(&mut self.arrangement.selection, new.1),
        ))
    }

    fn edit_playlist(
        &mut self,
        transport: &mut dyn RackTransport,
        edit: impl FnOnce(&mut Playlist) -> Result<Option<Slot>, &'static str>,
    ) -> Result<(), String> {
        let mut candidate = self.playlist().clone();
        let selection = edit(&mut candidate)?;
        if candidate == *self.playlist() {
            self.select_slot(selection);
            return Ok(());
        }
        let old = self.swap_snapshot((candidate, selection), transport)?;
        self.arrangement.past.push(old);
        if self.arrangement.past.len() > 32 {
            self.arrangement.past.remove(0);
        }
        self.arrangement.future.clear();
        self.collect_audio();
        Ok(())
    }

    /// All precomputed audio is published with one plan swap and one undo.
    /// No slot changes position, order, trim, gain or mixer routing.
    pub fn replace_group(
        &mut self,
        updates: Vec<(Slot, String, Waveform, Clip)>,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        let selection = self.selection();
        let updates = updates
            .into_iter()
            .map(|(slot, name, wave, clip)| (slot, self.keep_audio(name, wave, clip)))
            .collect::<Vec<_>>();
        let result = self.edit_playlist(transport, |list| {
            for (slot, id) in updates {
                let p = list
                    .lanes
                    .get_mut(slot.lane)
                    .and_then(|l| l.clips.get_mut(slot.index))
                    .ok_or("Клип не найден")?;
                let ClipSource::Audio { asset, .. } = &mut p.source else {
                    return Err("Нужен клип WAV");
                };
                *asset = id;
            }
            Ok(selection)
        });
        if result.is_err() {
            self.collect_audio();
        }
        result
    }

    pub fn history_available(&self, redo: bool) -> bool {
        if redo {
            !self.arrangement.future.is_empty()
        } else {
            !self.arrangement.past.is_empty()
        }
    }

    pub fn playlist_history(
        &mut self,
        redo: bool,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        let source = if redo {
            &self.arrangement.future
        } else {
            &self.arrangement.past
        };
        let Some(next) = source.last().cloned() else {
            return Ok(());
        };
        let old = self.swap_snapshot(next, transport)?;
        if redo {
            self.arrangement.future.pop();
            self.arrangement.past.push(old);
        } else {
            self.arrangement.past.pop();
            self.arrangement.future.push(old);
        }
        Ok(())
    }

    pub fn nudge(
        &mut self,
        slot: Slot,
        delta: i64,
        transport: &mut dyn RackTransport,
    ) -> Result<u64, String> {
        if delta == 0 {
            return Err("Для сдвига нужен хотя бы один тик".into());
        }
        let mut p = self.playlist().clip(slot).ok_or("Клип не найден")?.clone();
        let start = p
            .start
            .checked_add_signed(delta)
            .ok_or("Сдвиг за границы Playlist")?;
        p.start = start;
        self.place(Some(slot), slot.lane, p, transport)?;
        Ok(start)
    }

    pub fn place(
        &mut self,
        from: Option<Slot>,
        lane: usize,
        p: Placement,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        if p.end().is_none_or(|t| t > 1024 * BAR_TICKS) {
            self.collect_audio();
            return Err("Предел Playlist — 1024 такта".into());
        }
        match p.source {
            ClipSource::Pattern { id, offset }
                if !self.patterns().get(&id).is_some_and(|pat| {
                    offset
                        .checked_add(p.length)
                        .is_some_and(|t| t <= pat.length)
                }) =>
            {
                return Err("За пределами паттерна".into());
            }
            ClipSource::Audio {
                asset,
                offset_frames,
                ..
            } if !self
                .asset(asset)
                .is_some_and(|(_, clip)| offset_frames < clip.frames().len() as u64) =>
            {
                return Err("За пределами WAV".into());
            }
            _ => {}
        }
        let result = self.edit_playlist(transport, |list| list.place(from, lane, p).map(Some));
        if result.is_err() {
            self.collect_audio();
        }
        result
    }

    /// Commit a clip and an optional new lane together. A failed
    /// publication must not leave an empty lane or an orphan PCM buffer.
    pub fn insert_clip(
        &mut self,
        lane: Option<usize>,
        label: String,
        clip: Placement,
        transport: &mut dyn RackTransport,
    ) -> Result<usize, String> {
        if let Some(lane) = lane {
            self.place(None, lane, clip, transport)?;
            return Ok(lane);
        }
        let lane = self.playlist().lanes.len();
        let result = self.edit_playlist(transport, |list| {
            if clip.end().is_none_or(|t| t > 1024 * BAR_TICKS) {
                return Err("Предел Playlist — 1024 такта");
            }
            list.add_lane(label);
            list.place(None, lane, clip).map(Some)
        });
        if result.is_err() {
            self.collect_audio()
        }
        result.map(|()| lane)
    }

    pub fn delete_clip(
        &mut self,
        slot: Slot,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        self.edit_playlist(transport, |list| {
            list.remove(slot).ok_or("Клип не найден")?;
            Ok(None)
        })
    }

    pub fn mute_lane(
        &mut self,
        lane: usize,
        transport: &mut dyn RackTransport,
    ) -> Result<(), String> {
        let selected = self.selection();
        self.edit_playlist(transport, |list| {
            let track = list.lanes.get_mut(lane).ok_or("Дорожка не найдена")?;
            track.muted = !track.muted;
            Ok(selected)
        })
    }

    pub fn add_lane(&mut self, transport: &mut dyn RackTransport) -> Result<(), String> {
        let selection = self.selection();
        self.edit_playlist(transport, |list| {
            list.add_lane(format!("Трек {}", list.lanes.len() + 1));
            Ok(selection)
        })
    }
}
