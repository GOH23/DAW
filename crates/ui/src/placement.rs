//! Control-thread insertion of generated takes. Decode off-thread without
//! disturbing the sampler. Validate the destination again at commit time.
use super::{
    Clip, EditorTab, Sampler, Waveform,
    sequencer::{BAR_TICKS, ClipClock},
};
use anyhow::{Context, Result, ensure};
use project_model::{ClipSource, InsertId, PPQ, PatternId, Placement, Slot};
use serde_json::{Value, json};
use std::path::PathBuf;
use studio_control::{Nudge, Place};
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
                "beat_index":1+(p.start%BAR_TICKS)/PPQ, "tick":p.start%PPQ,
                "start_seconds":p.start as f64 * 60. / (rack.bpm() * PPQ as f64),
                "start_ticks":p.start, "length_ticks":p.length, "source":source
            })
        })
        .collect::<Vec<_>>();
    json!({
        "bpm":rack.bpm(), "ticks_per_beat":PPQ, "ticks_per_bar":BAR_TICKS, "total":total, "offset":offset, "clips":list,
        "lanes":lanes.iter().enumerate().map(|(i,l)|json!({
            "lane":i+1, "name":l.name, "muted":l.muted
        })).collect::<Vec<_>>(),
        "patterns":rack.patterns().iter().map(|(id,p)|json!({
            "pattern":id.0, "name":p.name, "length_ticks":p.length
        })).collect::<Vec<_>>()
    })
}

pub(super) fn position(bar: u32, beat: Option<u32>, tick: Option<u32>) -> Result<u64> {
    let beat = beat.unwrap_or(1);
    let tick = u64::from(tick.unwrap_or(0));
    ensure!(
        (1..=1024).contains(&bar) && (1..=4).contains(&beat) && tick < PPQ,
        "Такт 1–1024, доля 1–4, тик 0–{}",
        PPQ - 1
    );
    Ok(u64::from(bar - 1) * BAR_TICKS + u64::from(beat - 1) * PPQ + tick)
}

pub(super) fn nudge(s: &mut Sampler, req: Nudge) -> Result<Value> {
    ready(s)?;
    let delta = match (req.ms, req.ticks) {
        (Some(ms), None) if ms.is_finite() => super::sequencer::ticks_for_ms(ms, s.rack.bpm()),
        (None, Some(ticks)) => ticks,
        _ => anyhow::bail!("Укажите сдвиг в мс или тиках"),
    };
    let lane = req.lane.checked_sub(1).context("Дорожки начинаются с 1")? as usize;
    let index = s
        .rack
        .playlist()
        .lanes
        .get(lane)
        .context("Дорожка не найдена")?
        .clips
        .iter()
        .position(|p| p.start == req.start_ticks)
        .context("Клип не найден в этой позиции. Проверьте daw_arrangement")?;
    let start = s
        .rack
        .nudge(Slot { lane, index }, delta, &mut s.engine)
        .map_err(anyhow::Error::msg)?;
    s.editor_tab = EditorTab::Playlist;
    s.timeline.reveal(start, lane);
    s.error = None;
    Ok(
        json!({"accepted":true, "lane":req.lane, "start_ticks":start, "delta_ticks":delta,
        "delta_ms":delta as f64 * 60_000. / (s.rack.bpm() * PPQ as f64)}),
    )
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
        ensure!(
            req.lane.is_none_or(|l| (1..=lanes).contains(&(l as usize))),
            "Дорожка не найдена"
        );
        ensure!(
            req.name.is_some() ^ req.pattern.is_some(),
            "Укажите либо имя WAV, либо номер паттерна"
        );
        Ok(Self {
            start: position(req.bar, req.beat, req.tick)?,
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
    decoded: oneshot::Receiver<Result<(Clip, Waveform)>>,
    client: Option<String>,
}
#[derive(Default)]
pub struct Inserts {
    pending: Option<Pending>,
    id: u64,
    pub status: Value,
}
pub(super) fn ready(s: &Sampler) -> Result<()> {
    ensure!(
        !s.starter && !(s.loading.is_some() && s.rack.is_empty()),
        "Дождитесь загрузки стойки"
    );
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
        let start = target.start;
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
                let _ = send.send(audio_engine::load_wav(&path, rate).map(|clip| {
                    let wave = Waveform::new(&clip, rate);
                    (clip, wave)
                }));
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
        self.status["start_ticks"] = json!(start);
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
            let (clip, wave) = decoded?;
            ensure!(
                s.project_epoch == p.epoch && s.engine.as_ref().is_some_and(|e| !e.failed()),
                "Аудиовыход изменился"
            );
            ready(s)?;
            let clock = ClipClock {
                bpm: s.rack.bpm(),
                rate: p.rate,
            };
            let duration = clock.wav_ticks(p.target.start, clip.frames().len() as u64);
            let asset = s.rack.keep_audio(p.name.clone(), wave, clip);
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
                duration,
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
            json!({"bar":1025,"pattern":1}),
            json!({"bar":1,"beat":0,"pattern":1}),
            json!({"bar":1,"tick":960,"pattern":1}),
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
            tick: None,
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
    fn exact_positions_round_trip_and_nudges_are_undoable() {
        let mut s = Sampler::default();
        s.rack.set_bpm(174.2, &mut s.engine).unwrap();
        let mut ops = Inserts::default();
        let req = serde_json::from_value(json!({
            "pattern": s.rack.pattern_id().0, "bar":3, "beat":2, "tick":240, "lane":1
        }))
        .unwrap();
        let result = ops.start(req, &mut s, &[], Some("test")).unwrap();
        let start = 2 * BAR_TICKS + PPQ + 240;
        assert_eq!(result["placement"]["start_ticks"], start);
        let before = arrangement(&s, 0);
        let clip = &before["clips"][0];
        assert_eq!(clip["tick"], 240);
        assert_eq!(clip["beat_index"], 2);
        assert_eq!(clip["beat"], 2.25);
        assert_eq!(position(3, Some(2), Some(240)).unwrap(), start);
        assert_eq!(
            position(1024, Some(4), Some(959)).unwrap(),
            1024 * BAR_TICKS - 1
        );
        let edit = || Nudge {
            lane: 1,
            start_ticks: start,
            ms: Some(-10.),
            ticks: None,
        };
        let res = nudge(&mut s, edit()).unwrap();
        assert_eq!(res["delta_ticks"], -28);
        assert_eq!(res["start_ticks"], start - 28);
        let after = arrangement(&s, 0);
        assert_eq!(after["clips"][0]["start_ticks"], start - 28);
        assert!(nudge(&mut s, edit()).is_err());
        assert_eq!(arrangement(&s, 0), after);
        s.rack.playlist_history(false, &mut s.engine).unwrap();
        assert_eq!(arrangement(&s, 0), before);
        s.rack.playlist_history(true, &mut s.engine).unwrap();
        assert_eq!(arrangement(&s, 0), after);
    }

    #[test]
    fn nudge_rejects_bad_offsets_and_collisions_without_mutating_the_playlist() {
        let mut s = Sampler::default();
        let mut ops = Inserts::default();
        for bar in [1, 2] {
            let req = serde_json::from_value(json!({
                "pattern":s.rack.pattern_id().0, "bar":bar, "lane":1
            }))
            .unwrap();
            ops.start(req, &mut s, &[], None).unwrap();
        }
        let before = arrangement(&s, 0);
        for (ms, ticks) in [
            (None, None),
            (Some(1.), Some(1)),
            (Some(f64::NAN), None),
            (Some(0.01), None),
            (None, Some(i64::MIN)),
            (None, Some(i64::MAX)),
            (None, Some(-1)),
            (None, Some(1)),
        ] {
            assert!(
                nudge(
                    &mut s,
                    Nudge {
                        lane: 1,
                        start_ticks: 0,
                        ms,
                        ticks
                    }
                )
                .is_err()
            );
            assert_eq!(arrangement(&s, 0), before);
        }
        // A failed edit must not consume an undo step.
        s.rack.playlist_history(false, &mut s.engine).unwrap();
        assert_eq!(s.rack.playlist().lanes[0].clips.len(), 1);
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
