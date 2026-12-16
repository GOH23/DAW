//! Clip-local lyric and melody editing. One render = one Playlist snapshot.
mod panel;
use crate::{
    ChannelRack, Clip, EditorTab, Sampler, Waveform, placement,
    rack::session::{Session, VocalTake},
};
use anyhow::{Context, Result, ensure};
use native_audio::audio::singing::{Note, Score};
use project_model::{AssetId, ClipSource, Placement, Slot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use studio_control::Vocal;
use tokio::sync::oneshot;

fn slot(r: &ChannelRack, lane: u32, tick: u64) -> Result<Slot> {
    let lane = lane.checked_sub(1).context("Дорожки начинаются с 1")? as usize;
    let index = r
        .playlist()
        .lanes
        .get(lane)
        .context("Нет дорожки")?
        .clips
        .iter()
        .position(|p| p.start == tick)
        .context("Клип не найден")?;
    Ok(Slot { lane, index })
}

#[derive(Clone, PartialEq)]
struct Target {
    slot: Slot,
    position: Placement,
    bpm: f64,
    epoch: u64,
}
impl Target {
    fn new(r: &ChannelRack, slot: Slot, epoch: u64) -> Result<Self> {
        let position = r.playlist().clip(slot).context("Нет клипа")?.clone();
        ensure!(
            matches!(position.source, ClipSource::Audio { .. }),
            "Для вокала выберите WAV"
        );
        Ok(Self {
            slot,
            position,
            bpm: r.bpm(),
            epoch,
        })
    }
    fn asset(&self) -> AssetId {
        let ClipSource::Audio { asset, .. } = self.position.source else {
            unreachable!()
        };
        asset
    }
    fn current(&self, s: &Sampler) -> bool {
        self.epoch == s.project_epoch
            && self.bpm == s.rack.bpm()
            && s.rack.playlist().clip(self.slot) == Some(&self.position)
    }
    fn revision(&self) -> Result<String> {
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(
                std::process::id(),
                self.epoch,
                self.slot.lane,
                self.slot.index,
                self.bpm,
                &self.position
            ))?)
        ))
    }
    fn source(&self, r: &ChannelRack) -> Result<(AssetId, Clip)> {
        let original = r
            .vocal_take(self.asset())
            .map_or(self.asset(), |t| t.original);
        Ok((
            original,
            r.asset(original).context("Нет исходника")?.1.clone(),
        ))
    }
}

struct Ready {
    take: VocalTake,
    audio: Clip,
    wave: Waveform,
}
fn prepare(original: AssetId, source: Clip, bpm: f64, requested: Option<Score>) -> Result<Ready> {
    let rate = source.rate();
    let score = match requested {
        Some(score) => score,
        None => Score::detect(source.frames(), rate, bpm)?,
    };
    let samples = score.render(source.frames(), rate)?;
    let audio = Clip::from_stereo(samples, rate, rate, source.source_length())?;
    let wave = Waveform::new(&audio, rate);
    Ok(Ready {
        take: VocalTake { original, score },
        audio,
        wave,
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    lane: u32,
    start_ticks: u64,
    score: Score,
}
#[derive(clap::Args)]
pub struct Offline {
    /// .daw project. Without --score print all marked vocal clips as JSON.
    project: PathBuf,
    /// JSON array of {lane,start_ticks,score}. Re-render from each original.
    #[arg(long, requires = "output")]
    score: Option<PathBuf>,
    /// New project only. Never overwrites an existing file.
    #[arg(long, requires = "score")]
    output: Option<PathBuf>,
}
impl Offline {
    pub fn run(self) -> Result<()> {
        let mut rack = Session::load(&self.project, None)?.restore()?;
        if let (Some(input), Some(output)) = (self.score, self.output) {
            ensure!(
                !output.try_exists()?
                    && output
                        .extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("daw")),
                "Выберите новое имя .daw"
            );
            ensure!(
                input.metadata()?.len() <= 16 << 20,
                "Партитура больше 16 МиБ"
            );
            let parts: Vec<Part> = serde_json::from_slice(&std::fs::read(input)?)?;
            let mut used = std::collections::BTreeSet::new();
            ensure!(!parts.is_empty(), "Партитура пуста");
            for part in parts {
                ensure!(
                    used.insert((part.lane, part.start_ticks)),
                    "Клип указан дважды"
                );
                let slot = slot(&rack, part.lane, part.start_ticks)?;
                let target = Target::new(&rack, slot, 0)?;
                let (id, source) = target.source(&rack)?;
                let p = prepare(id, source, rack.bpm(), Some(part.score))?;
                rack.commit_vocal(slot, p.take, p.audio, p.wave, &mut None)?;
            }
            rack.session().save(&output, false)?;
            println!("{}", json!({"output":output,"clips":used.len()}));
        } else {
            let mut result = vec![];
            for (i, lane) in rack.playlist().lanes.iter().enumerate() {
                for p in &lane.clips {
                    if let ClipSource::Audio { asset, .. } = p.source
                        && let Some(t) = rack.vocal_take(asset)
                    {
                        result.push(Part {
                            lane: i as u32 + 1,
                            start_ticks: p.start,
                            score: t.score.clone(),
                        });
                    }
                }
            }
            println!("{}", serde_json::to_string(&result)?);
        }
        Ok(())
    }
}

struct Pending {
    target: Target,
    index: usize,
    rx: oneshot::Receiver<Result<Ready>>,
}
#[derive(Default)]
pub struct Editor {
    target: Option<Target>,
    draft: Option<Score>,
    selected: usize,
    bar: u64,
    bars: u64,
    center: u8,
    snap: u64,
    drag: Option<(usize, Note, bool)>,
    pending: Option<Pending>,
    id: u64,
    pub status: Value,
    error: Option<String>,
}
impl Editor {
    pub fn reset(&mut self) {
        *self = Self {
            id: self.id,
            ..Self::default()
        };
    }
    fn load(&mut self, s: &Sampler, t: Target, index: usize) {
        self.draft = s.rack.vocal_take(t.asset()).map(|x| x.score.clone());
        self.target = Some(t);
        self.selected = index.min(
            self.draft
                .as_ref()
                .map_or(0, |d| d.notes.len().saturating_sub(1)),
        );
        self.drag = None;
        self.bars = self.bars.clamp(2, 4);
        if self.snap == 0 {
            self.snap = 120;
        }
        self.center = 64;
        self.bar = 0;
        self.error = None;
        self.focus();
    }
    fn focus(&mut self) {
        if let Some(n) = self.draft.as_ref().and_then(|d| d.notes.get(self.selected)) {
            self.bar = n.start / 3840;
            self.center = n.key;
        }
    }
    fn dirty(&self, rack: &ChannelRack) -> bool {
        self.target
            .as_ref()
            .and_then(|t| rack.vocal_take(t.asset()))
            .map(|t| &t.score)
            != self.draft.as_ref()
    }
    fn start(
        &mut self,
        s: &Sampler,
        target: Target,
        score: Option<Score>,
        index: usize,
    ) -> Result<Value> {
        placement::ready(s)?;
        ensure!(
            target.current(s) && self.pending.is_none(),
            "Проверьте клип или дождитесь рендера"
        );
        let (original, audio) = target.source(&s.rack)?;
        if let Some(sc) = &score {
            sc.validate(audio.frames().len(), audio.rate())?;
        }
        let bpm = target.bpm;
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(prepare(original, audio, bpm, score));
        });
        self.id += 1;
        self.status = json!({"id":self.id,"state":"running","lane":target.slot.lane+1,"start_ticks":target.position.start});
        self.pending = Some(Pending { target, index, rx });
        self.error = None;
        Ok(json!({"id":self.id,"accepted":true}))
    }
    fn poll(&mut self, s: &mut Sampler) -> Option<Result<String, String>> {
        let r = match self.pending.as_mut()?.rx.try_recv() {
            Ok(x) => x,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("Рендер прерван")),
        };
        let job = self.pending.take()?;
        let result = r.and_then(|new| {
            placement::ready(s)?;
            ensure!(
                job.target.current(s),
                "Клип или проект изменился. Повторите правку"
            );
            let count = new.take.score.notes.len();
            s.rack.commit_vocal(
                job.target.slot,
                new.take,
                new.audio,
                new.wave,
                &mut s.engine,
            )?;
            let t = Target::new(&s.rack, job.target.slot, s.project_epoch)?;
            self.status["state"] = json!("complete");
            self.status["count"] = json!(count);
            self.status["revision"] = json!(t.revision()?);
            if self.target.as_ref() == Some(&job.target) {
                self.load(s, t, job.index.min(count.saturating_sub(1)));
            }
            Ok(format!("Сохранено нот · {count}"))
        });
        Some(result.map_err(|e| {
            self.status["state"] = json!("error");
            self.status["error"] = json!(e.to_string());
            self.error = Some(e.to_string());
            e.to_string()
        }))
    }

    fn request(&mut self, s: &mut Sampler, req: Vocal) -> Result<Value> {
        let slot = slot(&s.rack, req.lane, req.start_ticks)?;
        let t = Target::new(&s.rack, slot, s.project_epoch)?;
        let revision = t.revision()?;
        let snapshot = s.rack.vocal_take(t.asset()).cloned();
        let take = snapshot.as_ref();
        let index = req
            .note
            .unwrap_or(1)
            .checked_sub(1)
            .context("Нумерация с 1")? as usize;
        let editing = req.key.is_some()
            || req.start.is_some()
            || req.length.is_some()
            || req.cents.is_some()
            || req.unit.is_some()
            || req.text.is_some()
            || req.phones.is_some()
            || req.pickup_ms.is_some()
            || req.speed.is_some()
            || req.vibrato.is_some()
            || req.breath.is_some()
            || req.gain_db.is_some();
        if req.show || editing || req.detect {
            ensure!(
                self.pending.is_none() && !self.dirty(&s.rack),
                "Завершите правку в редакторе вокала"
            );
        }
        if editing || req.detect {
            ensure!(
                req.revision.as_deref() == Some(&revision),
                "Обновите ревизию вокальной партии"
            );
        }
        let notes = take.map_or(&[][..], |t| t.score.notes.as_slice());
        if req.note.is_some() {
            ensure!(index < notes.len(), "Нет такой ноты");
        }
        if req.show {
            self.load(s, t.clone(), index);
            s.rack.select_slot(Some(slot));
            s.editor_tab = EditorTab::Voice;
        }
        if req.detect {
            ensure!(
                take.is_none() && !editing,
                "Анализ доступен для WAV без разметки"
            );
            return self.start(s, t, None, 0);
        }
        if !editing {
            let page = &notes[index..(index + 32).min(notes.len())];
            let mut page = json!(page);
            for item in page.as_array_mut().unwrap() {
                item["unit"] = json!(item["unit"].as_u64().unwrap() + 1);
            }
            return Ok(
                json!({"revision":revision,"marked":take.is_some(),"count":notes.len(),"first":index+1,"notes":page,
                "bpm":take.map_or(t.bpm,|v|v.score.bpm),"units":take.map_or(0,|t|t.score.units.len())}),
            );
        }
        ensure!(req.note.is_some(), "Укажите номер ноты");
        let mut score = take.context("Нужна разметка")?.score.clone();
        let n = &mut score.notes[index];
        if let Some(id) = req.unit {
            let unit = id.checked_sub(1).context("Нумерация с 1")? as usize;
            n.use_unit(unit, score.units.get(unit).context("Нет слога")?);
        }
        macro_rules! field { ($($f:ident),*)=>{$(if let Some(value)=req.$f{n.$f=value;})*}; }
        field!(
            key, start, length, cents, vibrato, speed, breath, gain_db, pickup_ms, text, phones
        );
        self.start(s, t, Some(score), index)
    }
}

impl Sampler {
    /// Explicit project actions must not silently drop a draft or export
    /// the previous version while its replacement is still being rendered.
    pub fn voice_ready(&self) -> Result<()> {
        ensure!(self.voice.pending.is_none(), "Дождитесь рендера вокала");
        ensure!(
            !self.voice.dirty(&self.rack),
            "Вокал · F8 · примените или сбросьте черновик"
        );
        Ok(())
    }

    pub fn voice_poll(&mut self) -> Option<Result<String, String>> {
        let mut editor = std::mem::take(&mut self.voice);
        let result = editor.poll(self);
        self.voice = editor;
        result
    }
    pub fn voice_request(&mut self, req: Vocal) -> Result<Value> {
        let mut editor = std::mem::take(&mut self.voice);
        let result = editor.request(self, req);
        self.voice = editor;
        result
    }
    pub fn voice_history(&mut self, redo: bool) {
        if self.voice.pending.is_some() {
            return;
        }
        if self.voice.dirty(&self.rack) {
            if !redo {
                self.voice.draft = self
                    .voice
                    .target
                    .as_ref()
                    .and_then(|t| self.rack.vocal_take(t.asset()))
                    .map(|t| t.score.clone());
                self.voice.error = None;
                self.voice.drag = None;
            }
            return;
        }
        self.error = self.rack.playlist_history(redo, &mut self.engine).err();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use project_model::MASTER;

    fn singer() -> Sampler {
        let mut s = Sampler::default();
        let pcm: Vec<_> = (0..48000)
            .flat_map(|i| {
                let v = (std::f32::consts::TAU * 440. * i as f32 / 48000.).sin() * 0.4;
                [v, v]
            })
            .collect();
        let clip = Clip::from_stereo(pcm, 48000, 48000, (48000, 48000)).unwrap();
        let id = s
            .rack
            .keep_audio("Lead".into(), Waveform::new(&clip, 48000), clip);
        s.rack
            .place(
                None,
                0,
                Placement {
                    start: 960,
                    length: 1720,
                    source: ClipSource::Audio {
                        asset: id,
                        offset_frames: 120,
                        gain_db: -4,
                        insert: MASTER,
                    },
                },
                &mut s.engine,
            )
            .unwrap();
        s
    }
    fn request(s: &mut Sampler, mut values: Value) -> Result<Value> {
        values["lane"] = json!(1);
        values["start_ticks"] = json!(960);
        s.voice_request(serde_json::from_value(values)?)
    }
    async fn finish(s: &mut Sampler) -> Result<String, String> {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if let Some(result) = s.voice_poll() {
                    return result;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }
    #[tokio::test]
    async fn live_note_roundtrip_keeps_original_trim_and_undo_history() {
        let mut s = singer();
        let initial = s.rack.playlist().lanes[0].clips[0].clone();
        let before = request(&mut s, json!({})).unwrap();
        assert_eq!(before["marked"], false);
        request(
            &mut s,
            json!({"revision":before["revision"],"detect":true,"show":true}),
        )
        .unwrap();
        finish(&mut s).await.unwrap();
        let first = request(&mut s, json!({})).unwrap();
        assert_eq!(first["notes"][0]["key"], 69);
        assert_eq!(first["notes"][0]["unit"], 1);
        s.voice.draft.as_mut().unwrap().notes[0].cents = 12;
        assert!(s.voice_ready().is_err());
        assert!(request(&mut s, json!({"show":true})).is_err());
        s.voice_history(false);
        s.voice_ready().unwrap();
        let mut change = json!({"revision":first["revision"],"note":1,"key":71,"text":"へ","phones":"e","vibrato":22});
        request(&mut s, change.clone()).unwrap();
        assert!(request(&mut s, change.clone()).is_err());
        assert!(s.voice_ready().is_err());
        finish(&mut s).await.unwrap();
        assert!(request(&mut s, change.clone()).is_err());
        let next = request(&mut s, json!({})).unwrap();
        assert_eq!(next["notes"][0]["text"], "へ");
        assert_ne!(first["revision"], next["revision"]);
        s.voice_history(false);
        assert_eq!(request(&mut s, json!({})).unwrap(), first);
        s.voice_history(true);
        assert_eq!(request(&mut s, json!({})).unwrap(), next);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("song.daw");
        let project = s.rack.session();
        project.save(&file, false).unwrap();
        s.rack = Session::load(&file, None).unwrap().restore().unwrap();
        let slot = slot(&s.rack, 1, 960).unwrap();
        let target = Target::new(&s.rack, slot, s.project_epoch).unwrap();
        let (original, source) = target.source(&s.rack).unwrap();
        let mut expected = initial;
        let ClipSource::Audio { asset, .. } = &mut expected.source else {
            panic!()
        };
        assert_eq!(*asset, original);
        *asset = target.asset();
        assert_eq!(target.position, expected);
        assert_ne!(
            s.rack.asset(target.asset()).unwrap().1.frames(),
            source.frames()
        );
        change["revision"] = next["revision"].clone();
        change["key"] = json!(69);
        change["vibrato"] = json!(0);
        request(&mut s, change).unwrap();
        finish(&mut s).await.unwrap();
        let reverted = Target::new(&s.rack, slot, s.project_epoch).unwrap();
        assert_eq!(
            s.rack.asset(reverted.asset()).unwrap().1.frames(),
            source.frames()
        );
    }

    #[tokio::test]
    async fn changed_project_cannot_receive_an_old_render() {
        let mut s = singer();
        let v = request(&mut s, json!({})).unwrap();
        assert!(request(&mut s, json!({"note":1,"key":80})).is_err());
        request(&mut s, json!({"revision":v["revision"],"detect":true})).unwrap();
        s.project_epoch += 1;
        assert!(finish(&mut s).await.is_err());
        assert_eq!(s.voice.status["state"], "error");
        assert_eq!(request(&mut s, json!({})).unwrap()["marked"], false);
    }
}
