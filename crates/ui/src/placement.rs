//! Control-thread insertion of generated takes. Decode off-thread without
//! disturbing the sampler. Validate the destination again at commit time.
use super::{Clip, EditorTab, Sampler, sequencer::BAR_TICKS};
use anyhow::{Context, Result, ensure};
use project_model::{ClipSource, InsertId, PPQ, PatternId, Placement};
use serde_json::{Value, json};
use std::path::PathBuf;
use studio_control::Place;
use tokio::sync::oneshot;

pub fn library_path(names: &[String], name: &str) -> Result<PathBuf> {
    ensure!(names.iter().any(|n| n == name), "Выберите WAV из daw_clips");
    let path = studio_control::home()?.join("audio").join(name);
    ensure!(path.symlink_metadata()?.is_file(), "Требуется обычный WAV");
    Ok(path)
}

pub fn arrangement(s: &Sampler, offset: u32) -> Value {
    let rack = &s.rack;
    let lanes = &rack.playlist().lanes;
    let clips = lanes
        .iter()
        .enumerate()
        .flat_map(|(i, l)| l.clips.iter().map(move |p| (i, p)));
    let total = lanes.iter().map(|l| l.clips.len()).sum::<usize>();
    let list = clips
        .skip(offset as usize)
        .take(100)
        .map(|(i, p)| {
            let source = match p.source {
                ClipSource::Pattern { id, offset } => json!({"pattern":id.0,"offset_ticks":offset}),
                ClipSource::Audio {
                    asset,
                    offset_frames,
                    gain_db,
                    insert,
                } => json!({
                    "wav":rack.asset(asset).map(|(label,_)|label),
                    "offset_frames":offset_frames,
                    "gain_db":gain_db,"insert":insert.0
                }),
            };
            json!({
                "lane":i+1, "bar":1+p.start/BAR_TICKS,
                "beat":1.+(p.start%BAR_TICKS) as f64/PPQ as f64,
                "start_ticks":p.start, "length_ticks":p.length, "source":source
            })
        })
        .collect::<Vec<_>>();
    json!({
        "bpm":rack.bpm(), "ticks_per_bar":BAR_TICKS, "total":total, "offset":offset, "clips":list,
        "lanes":lanes.iter().enumerate().map(|(i,l)|json!({
            "lane":i+1, "name":l.name, "muted":l.muted
        })).collect::<Vec<_>>(),
        "patterns":rack.patterns().iter().map(|(id,p)|json!({
            "pattern":id.0, "name":p.name, "length_ticks":p.length
        })).collect::<Vec<_>>()
    })
}

struct Destination {
    start: u64,
    lane: Option<usize>,
}
impl Destination {
    fn new(req: &Place, lanes: usize) -> Result<Self> {
        ensure!(
            req.gain_db
                .is_none_or(|v| req.name.is_some() && (-48..=0).contains(&v)),
            "Уровень от −48 до 0 дБ применим только к WAV"
        );
        ensure!(
            req.insert.is_none_or(
                |v| req.name.is_some() && usize::from(v) <= audio_engine::mixer::INSERTS
            ),
            "Выход WAV — Master (0) или Insert 1–4"
        );
        let beat = req.beat.unwrap_or(1);
        ensure!(
            (1..=1024).contains(&req.bar) && (1..=4).contains(&beat),
            "Такт 1–1024, доля 1–4"
        );
        ensure!(
            req.lane.is_none_or(|l| (1..=lanes).contains(&(l as usize))),
            "Дорожка не найдена"
        );
        ensure!(
            req.name.is_some() ^ req.pattern.is_some(),
            "Укажите либо имя WAV, либо номер паттерна"
        );
        Ok(Self {
            start: u64::from(req.bar - 1) * BAR_TICKS + u64::from(beat - 1) * PPQ,
            lane: req.lane.map(|l| l as usize - 1),
        })
    }

    fn commit(
        self,
        s: &mut Sampler,
        label: String,
        source: ClipSource,
        length: u64,
    ) -> Result<usize> {
        let p = Placement {
            start: self.start,
            length,
            source,
        };
        let lane = s
            .rack
            .insert_clip(self.lane, label, p, &mut s.engine)
            .map_err(anyhow::Error::msg)?;
        s.editor_tab = EditorTab::Playlist;
        s.timeline.reveal(self.start, lane);
        s.error = None;
        Ok(lane + 1)
    }
}

struct Pending {
    target: Destination,
    epoch: u64,
    gain_db: i8,
    insert: InsertId,
    rate: u32,
    name: String,
    decoded: oneshot::Receiver<Result<Clip>>,
    client: Option<String>,
}
#[derive(Default)]
pub struct Inserts {
    pending: Option<Pending>,
    id: u64,
    pub status: Value,
}
fn ready(s: &Sampler) -> Result<()> {
    ensure!(
        !s.timeline.dragging() && s.rack.piano().drag().is_none(),
        "Завершите перетаскивание в редакторе"
    );
    Ok(())
}

impl Inserts {
    pub fn start(
        &mut self,
        req: Place,
        s: &mut Sampler,
        names: &[String],
        client: Option<&str>,
    ) -> Result<Value> {
        ensure!(self.pending.is_none(), "Дождитесь предыдущей вставки WAV");
        ready(s)?;
        let target = Destination::new(&req, s.rack.playlist().lanes.len())?;
        let id = self.id + 1;
        if let Some(n) = req.pattern {
            let pat = PatternId(n);
            let p = s.rack.patterns().get(&pat).context("Паттерн не найден")?;
            let lane = target.commit(
                s,
                p.name.clone(),
                ClipSource::Pattern { id: pat, offset: 0 },
                p.length,
            )?;
            self.status = json!({"id":id,"state":"complete","lane":lane,"bar":req.bar,"pattern":n});
        } else {
            let name = req.name.context("Выберите WAV")?;
            let path = library_path(names, &name)?;
            let rate = s
                .engine
                .as_ref()
                .filter(|e| !e.failed())
                .context("Нет аудиовыхода")?
                .sample_rate();
            let (send, decoded) = oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let _ = send.send(audio_engine::load_wav(&path, rate));
            });
            self.status = json!({"id":id,"state":"loading","name":name,"bar":req.bar});
            self.pending = Some(Pending {
                target,
                epoch: s.project_epoch,
                gain_db: req.gain_db.unwrap_or_default(),
                insert: InsertId(u64::from(req.insert.unwrap_or_default())),
                rate,
                name,
                decoded,
                client: client.map(str::to_owned),
            });
        }
        self.id = id;
        Ok(json!({"accepted":true,"id":id,"placement":self.status}))
    }

    pub fn revoke(&mut self) {
        if self.pending.as_ref().is_some_and(|p| p.client.is_some()) {
            self.pending = None;
            self.status["state"] = json!("cancelled");
        }
    }

    pub fn poll(&mut self, s: &mut Sampler) -> Option<(String, Result<String>)> {
        let decoded = match self.pending.as_mut()?.decoded.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("Чтение WAV прервано")),
        };
        let p = self.pending.take()?;
        let commit = || -> Result<usize> {
            let clip = decoded?;
            ensure!(
                s.project_epoch == p.epoch && s.engine.as_ref().is_some_and(|e| !e.failed()),
                "Аудиовыход изменился"
            );
            ready(s)?;
            let duration =
                clip.frames().len() as f64 * s.rack.bpm() * PPQ as f64 / (60. * p.rate as f64);
            let asset = s.rack.keep_audio(p.name.clone(), clip);
            let source = ClipSource::Audio {
                asset,
                offset_frames: 0,
                insert: p.insert,
                gain_db: p.gain_db,
            };
            let label = if p.name.ends_with("-vocals.wav") {
                "Вокал"
            } else {
                "Аудио"
            };
            p.target.commit(
                s,
                format!("{label} {}", s.rack.playlist().lanes.len() + 1),
                source,
                duration.ceil() as u64,
            )
        };
        let result = match commit() {
            Ok(lane) => {
                self.status["state"] = json!("complete");
                self.status["lane"] = json!(lane);
                Ok(format!("Дорожка {lane} · {}", p.name))
            }
            Err(err) => {
                self.status["state"] = json!("error");
                self.status["error"] = json!(err.to_string());
                Err(err)
            }
        };
        Some((p.client.unwrap_or_else(|| "Студия".into()), result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_based_positions_and_exclusive_sources() {
        for value in [
            json!({"bar":0,"pattern":1}),
            json!({"bar":1,"beat":5,"pattern":1}),
            json!({"bar":1,"pattern":1,"lane":0}),
            json!({"bar":1,"pattern":1,"lane":5}),
            json!({"bar":1,"pattern":1,"name":"x.wav"}),
            json!({"bar":1,"pattern":1,"insert":1}),
            json!({"bar":1,"name":"x.wav","insert":5}),
            json!({"bar":1,"pattern":1,"gain_db":-3}),
            json!({"bar":1,"name":"x.wav","gain_db":1}),
            json!({"bar":1,"name":"x.wav","gain_db":-49}),
            json!({"bar":1}),
        ] {
            assert!(Destination::new(&serde_json::from_value(value).unwrap(), 4).is_err());
        }
    }

    #[test]
    fn linked_pattern_and_new_lane_are_one_undo_step() {
        let mut s = Sampler::default();
        let mut ops = Inserts::default();
        let pattern = s.rack.pattern_id().0;
        let req = Place {
            name: None,
            pattern: Some(pattern),
            gain_db: None,
            insert: None,
            bar: 3,
            beat: Some(2),
            lane: None,
        };
        let result = ops.start(req.clone(), &mut s, &[], Some("test")).unwrap();
        assert_eq!(result["placement"]["lane"], 5);
        let data = arrangement(&s, 0);
        assert_eq!(data["clips"][0]["source"]["pattern"], pattern);
        assert_eq!(data["clips"][0]["start_ticks"], 2 * BAR_TICKS + PPQ);
        assert_eq!(arrangement(&s, 1)["clips"], json!([]));
        assert!(
            ops.start(
                Place {
                    lane: Some(5),
                    ..req.clone()
                },
                &mut s,
                &[],
                Some("test")
            )
            .is_err()
        );
        assert_eq!(arrangement(&s, 0), data);
        s.rack.playlist_history(false, &mut s.engine).unwrap();
        assert_eq!(s.rack.playlist().lanes.len(), 4);
        assert_eq!(s.rack.playlist().length(), 0);
        assert!(
            ops.start(Place { bar: 1024, ..req }, &mut s, &[], None)
                .is_err()
        );
        assert_eq!(s.rack.playlist().lanes.len(), 4);
        s.rack.playlist_history(true, &mut s.engine).unwrap();
        assert_eq!(arrangement(&s, 0), data);
    }

    #[test]
    fn cancel_an_uncommitted_external_insert() {
        let mut ops = Inserts::default();
        let (_, decoded) = oneshot::channel();
        ops.status = json!({"state":"loading"});
        ops.pending = Some(Pending {
            target: Destination {
                start: 0,
                lane: None,
            },
            epoch: 0,
            gain_db: 0,
            insert: project_model::MASTER,
            rate: 48000,
            name: "x.wav".into(),
            client: Some("Студия".into()),
            decoded,
        });
        ops.revoke();
        assert_eq!(ops.status["state"], "cancelled");
        assert!(ops.pending.is_none());
    }
}
