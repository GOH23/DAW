//! Mixer transactions live on the UI thread, independent of note and clip undo.
use super::{ChannelId, ChannelRack, InsertId, RackTransport};
use audio_engine::mixer::Mix;
use project_model::{MASTER, Mixer, Project};
use std::collections::BTreeMap;
use studio_control::MixEdit;

#[derive(Clone, PartialEq)]
struct State {
    mixer: Mixer,
    routes: BTreeMap<ChannelId, Option<InsertId>>,
}

impl State {
    fn read(p: &Project) -> Self {
        Self {
            mixer: p.mixer.clone(),
            routes: p.channels.iter().map(|(&id, c)| (id, c.insert)).collect(),
        }
    }

    fn install(self, p: &mut Project) {
        p.mixer = self.mixer;
        for (id, ch) in &mut p.channels {
            ch.insert = self.routes[id];
        }
    }

    fn patch(&mut self, edit: &MixEdit) -> Result<(), String> {
        let id = InsertId(u64::from(edit.insert));
        let fx = self
            .mixer
            .effects
            .get_mut(edit.insert as usize)
            .ok_or("Недопустимый канал")?;
        if let Some(value) = edit.bass_db {
            fx.bass_db = value;
        }
        if let Some(value) = edit.treble_db {
            fx.treble_db = value;
        }
        if let Some(value) = edit.compressor {
            fx.compressor = value;
        }
        if let Some(value) = edit.delay {
            fx.delay = value;
        }
        if let Some(value) = edit.room {
            fx.room = value;
        }
        if let Some(value) = edit.limiter {
            fx.limiter = value;
        }
        if let Some(value) = edit.bypass {
            fx.bypass = value;
        }
        if let Some(value) = edit.sidechain {
            fx.sidechain = value;
        }
        if id == MASTER {
            if edit.solo.is_some() || edit.pan.is_some() {
                return Err("Pan и Solo доступны на Insert 1–4".into());
            }
            if let Some(db) = edit.gain_db {
                self.mixer.master_db = db;
            }
            if let Some(mute) = edit.mute {
                self.mixer.master_muted = mute;
            }
        } else {
            let bus = self.mixer.inserts.get_mut(&id).ok_or("Нет такого Insert")?;
            if let Some(db) = edit.gain_db {
                bus.gain_db = db;
            }
            if let Some(pan) = edit.pan {
                bus.pan = pan;
            }
            if let Some(mute) = edit.mute {
                bus.muted = mute;
            }
            if let Some(solo) = edit.solo {
                bus.solo = solo;
            }
        }
        if let Some(ch) = edit.channel {
            *self
                .routes
                .get_mut(&ChannelId(ch))
                .ok_or("Не найден канал стойки")? = (id != MASTER).then_some(id);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct History {
    undo: Vec<State>,
    redo: Vec<State>,
    gesture: Option<u8>,
}

impl ChannelRack {
    pub fn mixer(&self) -> &Mixer {
        &self.project.mixer
    }
    pub fn bus(&self, channel: ChannelId) -> u8 {
        self.project
            .channels
            .get(&channel)
            .and_then(|c| c.insert)
            .unwrap_or(MASTER)
            .0 as u8
    }

    pub fn connect_free(
        &mut self,
        channel: ChannelId,
        output: &mut dyn RackTransport,
    ) -> Result<(), String> {
        if self.bus(channel) != 0 {
            return Ok(());
        }
        let id = self.project.free_insert().ok_or("Нет свободного Insert")?;
        self.edit_mix(
            &MixEdit {
                insert: id.0 as u8,
                channel: Some(channel.0),
                ..Default::default()
            },
            false,
            output,
        )
    }

    fn publish(&mut self, next: State, output: &mut dyn RackTransport) -> Result<State, String> {
        let prev = State::read(&self.project);
        next.install(&mut self.project);
        if let Err(e) = Mix::compile(&self.project)
            .map_err(|e| e.to_string())
            .and_then(|mix| output.set_mix(mix))
        {
            prev.install(&mut self.project);
            return Err(e);
        }
        Ok(prev)
    }

    pub fn edit_mix(
        &mut self,
        edit: &MixEdit,
        dragging: bool,
        output: &mut dyn RackTransport,
    ) -> Result<(), String> {
        let mut next = State::read(&self.project);
        next.patch(edit)?;
        self.commit_mix(next, dragging.then_some(edit.insert), output)
    }

    pub fn clear_solo(&mut self, output: &mut dyn RackTransport) -> Result<(), String> {
        let mut next = State::read(&self.project);
        for b in next.mixer.inserts.values_mut() {
            b.solo = false;
        }
        self.commit_mix(next, None, output)
    }

    fn commit_mix(
        &mut self,
        next: State,
        gesture: Option<u8>,
        output: &mut dyn RackTransport,
    ) -> Result<(), String> {
        if next.mixer == self.project.mixer
            && next
                .routes
                .iter()
                .all(|(id, route)| self.project.channels[id].insert == *route)
        {
            return Ok(());
        }
        let prev = self.publish(next, output)?;
        let history = &mut self.mix_history;
        if gesture.is_none() || history.gesture != gesture {
            if history.undo.len() == 128 {
                history.undo.remove(0);
            }
            history.undo.push(prev);
        }
        history.gesture = gesture;
        history.redo.clear();
        Ok(())
    }
    pub fn end_mix_gesture(&mut self) {
        self.mix_history.gesture = None;
    }

    pub fn mix_available(&self, redo: bool) -> bool {
        if redo {
            !self.mix_history.redo.is_empty()
        } else {
            !self.mix_history.undo.is_empty()
        }
    }

    pub fn recall_mix(&mut self, redo: bool, output: &mut dyn RackTransport) -> Result<(), String> {
        let h = &self.mix_history;
        let source = if redo { &h.redo } else { &h.undo };
        if let Some(next) = source.last() {
            let prev = self.publish(next.clone(), output)?;
            let h = &mut self.mix_history;
            h.gesture = None;
            if redo {
                h.redo.pop();
                h.undo.push(prev);
            } else {
                h.undo.pop();
                h.redo.push(prev);
            }
        }
        Ok(())
    }
}
