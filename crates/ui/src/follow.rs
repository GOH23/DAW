//! Prepare a whole group off the UI thread, then commit exactly that preview.
use crate::{
    Clip, EditorTab, Sampler, Waveform, placement,
    rack::{ChannelRack, session::Session},
};
use anyhow::{Context, Result, ensure};
use native_audio::audio::follow::{Plan, Region, Settings};
use project_model::{ClipSource, Playlist, Slot};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::PathBuf};
use studio_control::Follow;
use tokio::sync::oneshot;
mod panel;

struct Part {
    slot: Slot,
    name: String,
    audio: Clip,
    start: usize,
    trim: std::ops::Range<usize>,
}
impl Part {
    fn region(&self) -> Region<'_> {
        Region {
            start: self.start,
            frames: &self.audio.frames()[self.trim.clone()],
        }
    }
}

struct Job {
    voice: Vec<Part>,
    band: Vec<Part>,
    guides: usize,
    settings: Settings,
}

type Replacement = (Slot, String, Waveform, Clip);
struct Preview {
    plan: Plan,
    updates: Vec<Replacement>,
    measurement: (usize, Option<f64>),
}

impl Job {
    fn capture(rack: &ChannelRack, req: &Follow) -> Result<Self> {
        let bpm = rack.bpm();
        let mut rate = None;
        let mut seen = BTreeSet::new();
        let mut count = 0usize;
        let mut lane = |id: u32| -> Result<Vec<Part>> {
            ensure!(seen.insert(id), "Дорожки не должны повторяться");
            let index = id
                .checked_sub(1)
                .context("Нумерация дорожек начинается с 1")? as usize;
            let lane = rack
                .playlist()
                .lanes
                .get(index)
                .context("Нет такой дорожки")?;
            let mut parts = vec![];
            for (k, p) in lane.clips.iter().enumerate() {
                let ClipSource::Audio {
                    asset,
                    offset_frames,
                    ..
                } = p.source
                else {
                    anyhow::bail!("Дорожка {id} содержит паттерн. Выберите дорожку только с WAV")
                };
                let (name, audio) = rack.asset(asset).context("Нет звука")?;
                let hz = audio.rate();
                ensure!(*rate.get_or_insert(hz) == hz, "Частоты дорожек различаются");
                let frame =
                    |tick: u64| (tick as f64 * 60. * hz as f64 / (960. * bpm)).round() as usize;
                let start = frame(p.start);
                let length = frame(p.end().context("Длина клипа")?).saturating_sub(start);
                let offset = usize::try_from(offset_frames)?;
                let end = offset.saturating_add(length).min(audio.frames().len());
                ensure!(end > offset, "Пустой клип на дорожке {id}");
                // Bound copies even if one long asset was placed many times.
                count = count.saturating_add(audio.frames().len());
                ensure!(
                    count <= 128 * 1024 * 1024,
                    "Выберите меньше дорожек за один проход (до 1 ГиБ звука)"
                );
                parts.push(Part {
                    slot: Slot {
                        lane: index,
                        index: k,
                    },
                    name: name.to_owned(),
                    audio: audio.clone(),
                    start,
                    trim: offset..end,
                });
            }
            ensure!(!parts.is_empty(), "Дорожка {id} пуста");
            Ok(parts)
        };
        let voice = lane(req.vocal)?;
        let (first, rest) = req
            .targets
            .split_first()
            .context("Выберите дорожку ритма")?;
        let mut band = lane(*first)?;
        let guides = band.len();
        for id in rest {
            band.extend(lane(*id)?);
        }
        Ok(Self {
            voice,
            band,
            guides,
            settings: Settings {
                rate: rate.context("Нет звука")?,
                bpm,
                window_ms: req.window_ms.unwrap_or(110.),
                strength: req.strength.unwrap_or(0.8),
                accents_only: req.accents_only,
            },
        })
    }

    fn prepare(self, render: bool) -> Result<Preview> {
        let voice = self.voice.iter().map(Part::region).collect::<Vec<_>>();
        let band = self.band.iter().map(Part::region).collect::<Vec<_>>();
        let (guide, others) = band.split_at(self.guides);
        let plan = Plan::analyze(&voice, guide, others, self.settings)?;
        let mut updates = vec![];
        let mut measurement = (0, None);
        if render {
            let mut rendered_guide = vec![];
            for (index, part) in self.band.iter().enumerate() {
                let Some(samples) = plan.render(part.region())? else {
                    if index < self.guides {
                        rendered_guide.push((part, part.audio.clone()));
                    }
                    continue;
                };
                // Hidden samples before and after the edit must survive a later untrim.
                let mut pcm = part.audio.frames().as_flattened().to_vec();
                pcm[part.trim.start * 2..part.trim.end * 2].copy_from_slice(&samples);
                let rate = part.audio.rate();
                let clip = Clip::from_stereo(pcm, rate, rate, part.audio.source_length())?;
                let wave = Waveform::new(&clip, rate);
                if index < self.guides {
                    rendered_guide.push((part, clip.clone()));
                }
                updates.push((
                    part.slot,
                    format!("Follow · {}", part.name.trim_start_matches("Follow · ")),
                    wave,
                    clip,
                ));
            }
            let guide = rendered_guide
                .iter()
                .map(|(part, clip)| Region {
                    start: part.start,
                    frames: &clip.frames()[part.trim.clone()],
                })
                .collect::<Vec<_>>();
            measurement = plan.measure(&guide);
        }
        Ok(Preview {
            plan,
            updates,
            measurement,
        })
    }
}

impl Preview {
    fn summary(&self) -> Value {
        let moves = &self.plan.moves;
        let (mut before, mut after, mut changed) = (0., 0., 0);
        for m in moves {
            let error = m.voice_ms - m.beat_ms;
            before += error.abs();
            after += (error - m.shift_ms).abs();
            if m.shift_ms != 0. {
                changed += 1;
            }
        }
        let mean = |total: f64| {
            (!moves.is_empty()).then(|| (total * 10. / moves.len() as f64).round() / 10.)
        };
        json!({"syllable_count":self.plan.syllables.len(),
              "accent_count":self.plan.syllables.iter().filter(|v|v.accent).count(),
              "hits":self.plan.hits_ms.len(),"estimated_bpm":self.plan.estimated_bpm,
              "matched":moves.len(),"changed":changed,"clips":self.updates.len(),
              "verified":self.measurement.0,"mean_rendered_ms":self.measurement.1,
              "mean_before_ms":mean(before),"mean_planned_ms":mean(after),
              "moves":&moves[..moves.len().min(64)]})
    }
}

#[derive(clap::Args)]
pub struct Offline {
    /// Input .daw file.
    project: PathBuf,
    #[command(flatten)]
    req: Follow,
    /// Write to a NEW .daw file. Without --output print analysis only.
    #[arg(long)]
    output: Option<PathBuf>,
}

impl Offline {
    pub fn run(self) -> Result<()> {
        if let Some(path) = &self.output {
            ensure!(
                path.extension()
                    .is_some_and(|p| p.eq_ignore_ascii_case("daw"))
                    && !path.try_exists()?,
                "Выберите новое имя .daw"
            );
        }
        let mut rack = Session::load(&self.project, None)?.restore()?;
        let preview = Job::capture(&rack, &self.req)?.prepare(self.output.is_some())?;
        let mut report = preview.summary();
        report["bpm"] = json!(rack.bpm());
        report["request"] = json!(self.req);
        report["hits_ms"] = json!(preview.plan.hits_ms);
        report["moves"] = json!(preview.plan.moves);
        report["syllables"] = json!(preview.plan.syllables);
        report["output"] = json!(self.output);
        if let Some(path) = self.output {
            ensure!(!preview.updates.is_empty(), "Нет сдвигов для применения");
            rack.replace_group(preview.updates, &mut None)
                .map_err(anyhow::Error::msg)?;
            rack.session().save(&path, false)?;
        }
        println!("{}", serde_json::to_string(&report)?);
        Ok(())
    }
}

struct Snapshot {
    playlist: Playlist,
    bpm: f64,
    epoch: u64,
}
impl Snapshot {
    fn current(&self, s: &Sampler) -> bool {
        self.epoch == s.project_epoch
            && self.bpm == s.rack.bpm()
            && self.playlist == *s.rack.playlist()
    }
}

pub struct Editor {
    req: Follow,
    id: u64,
    snapshot: Option<Snapshot>,
    pending: Option<oneshot::Receiver<Result<Preview>>>,
    preview: Option<Preview>,
    pub status: Value,
    error: Option<String>,
}
impl Default for Editor {
    fn default() -> Self {
        Self {
            req: Follow {
                vocal: 1,
                targets: vec![],
                strength: Some(0.8),
                window_ms: Some(110.),
                accents_only: false,
            },
            id: 0,
            snapshot: None,
            pending: None,
            preview: None,
            status: json!({"state":"idle"}),
            error: None,
        }
    }
}
impl Editor {
    pub fn start(&mut self, s: &Sampler, mut req: Follow) -> Result<Value> {
        placement::ready(s)?;
        ensure!(self.pending.is_none(), "Идёт анализ");
        let job = Job::capture(&s.rack, &req)?;
        req.strength = Some(job.settings.strength);
        req.window_ms = Some(job.settings.window_ms);
        self.snapshot = Some(Snapshot {
            playlist: s.rack.playlist().clone(),
            bpm: s.rack.bpm(),
            epoch: s.project_epoch,
        });
        self.id += 1;
        self.status = json!({"id":self.id,"state":"running","request":req,"bpm":s.rack.bpm()});
        self.req = req;
        self.preview = None;
        self.error = None;
        let (tx, rx) = oneshot::channel();
        self.pending = Some(rx);
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(job.prepare(true));
        });
        Ok(json!({"accepted":true,"id":self.id}))
    }

    fn valid(&self, s: &Sampler) -> bool {
        self.snapshot.as_ref().is_some_and(|snap| snap.current(s))
    }
    fn clear(&mut self) {
        self.preview = None;
        self.snapshot = None;
        self.status = json!({"state":"idle"});
        self.error = None;
    }
    pub fn poll(&mut self, s: &Sampler) -> Option<Result<String, String>> {
        if self.snapshot.is_some() && !self.valid(s) {
            self.clear();
            self.status = json!({"id":self.id,"state":"stale"});
            let msg = "Проект изменился. Повторите анализ.".to_string();
            self.error = Some(msg.clone());
            return Some(Err(msg));
        }
        let result = match self.pending.as_mut()?.try_recv() {
            Ok(v) => v,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("Обработка прервана")),
        };
        self.pending = None;
        self.snapshot.as_ref()?;
        Some(match result {
            Ok(p) => {
                let summary = p.summary();
                let msg = format!(
                    "Сдвигов · {}   Клипов · {}",
                    summary["changed"],
                    p.updates.len()
                );
                self.status["state"] = json!(if p.updates.is_empty() {
                    "unchanged"
                } else {
                    "ready"
                });
                self.status["analysis"] = summary;
                self.preview = Some(p);
                Ok(msg)
            }
            Err(e) => {
                self.snapshot = None;
                self.status["state"] = json!("error");
                self.status["error"] = json!(e.to_string());
                self.error = Some(e.to_string());
                Err(e.to_string())
            }
        })
    }

    pub fn apply(&mut self, s: &mut Sampler, id: u64) -> Result<Value> {
        placement::ready(s)?;
        ensure!(
            id == self.id && self.valid(s),
            "Анализ устарел. Проверьте проект и номер анализа"
        );
        let p = self.preview.as_ref().context("Сначала выполните анализ")?;
        ensure!(!p.updates.is_empty(), "Нет сдвигов для применения");
        // Clip and Waveform clones share PCM/peaks. Keep the preview on transport failure.
        s.rack
            .replace_group(p.updates.clone(), &mut s.engine)
            .map_err(anyhow::Error::msg)?;
        s.editor_tab = EditorTab::Playlist;
        s.timeline.pattern_focus = false;
        self.preview = None;
        self.snapshot = None;
        self.status["state"] = json!("applied");
        self.error = None;
        Ok(json!({"id":id,"state":"applied","clips":self.status["analysis"]["clips"]}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use project_model::{MASTER, Placement};
    fn session() -> Sampler {
        let mut s = Sampler::default();
        for lane in 0..3 {
            let mut pcm = vec![0f32; 64000];
            for time in [500, 1000, 1500] {
                let pos = 120 + (time + if lane == 0 { 80 } else { 0 }) * 16;
                for i in 0..800 {
                    let x = (i as f32 * 0.17).cos() * 0.7;
                    pcm[2 * (pos + i)] = x;
                    pcm[2 * (pos + i) + 1] = x;
                }
            }
            pcm[0] = 0.27;
            pcm[63999] = 0.31;
            let clip = Clip::from_stereo(pcm, 16000, 16000, (32000, 16000)).unwrap();
            let id = s
                .rack
                .keep_audio(format!("t{lane}"), Waveform::new(&clip, 16000), clip);
            s.rack
                .place(
                    None,
                    lane,
                    Placement {
                        start: 960,
                        length: 3600,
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
        }
        s
    }
    fn request() -> Follow {
        Follow {
            vocal: 1,
            targets: vec![2, 3],
            strength: None,
            window_ms: None,
            accents_only: false,
        }
    }
    async fn wait(e: &mut Editor, s: &Sampler) {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while e.poll(s).is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn group_has_one_undo_and_preserves_voice_trim_gain_and_hidden_samples() {
        let mut s = session();
        let initial = s.rack.playlist().clone();
        let mut editor = Editor::default();
        let id = editor.start(&s, request()).unwrap()["id"].as_u64().unwrap();
        wait(&mut editor, &s).await;
        assert_eq!(editor.status["state"], "ready");
        assert_eq!(editor.status["analysis"]["clips"], 2);
        assert_eq!(editor.status["analysis"]["verified"], 3);
        assert_eq!(editor.status["analysis"]["mean_rendered_ms"], 16.);
        assert!(editor.apply(&mut s, id + 1).is_err());
        assert_eq!(s.rack.playlist(), &initial);
        editor.apply(&mut s, id).unwrap();
        assert!(editor.apply(&mut s, id).is_err());
        let next = s.rack.playlist().clone();
        assert_eq!(initial.lanes[0], next.lanes[0]);
        for i in 1..=2 {
            let mut expected = initial.lanes[i].clips[0].clone();
            let actual = &next.lanes[i].clips[0];
            let ClipSource::Audio { asset, .. } = actual.source else {
                panic!()
            };
            let ClipSource::Audio {
                asset: ref mut original,
                ..
            } = expected.source
            else {
                panic!()
            };
            assert_ne!(asset, *original);
            *original = asset;
            assert_eq!(actual, &expected);
            let frames = s.rack.asset(asset).unwrap().1.frames();
            assert_eq!(frames[0][0], 0.27);
            assert_eq!(frames.last().unwrap()[1], 0.31);
            assert!((frames[120 + 564 * 16][0] - 0.7).abs() < 0.001);
        }
        s.rack.playlist_history(false, &mut s.engine).unwrap();
        assert_eq!(s.rack.playlist(), &initial);
        s.rack.playlist_history(true, &mut s.engine).unwrap();
        assert_eq!(s.rack.playlist(), &next);
    }

    #[tokio::test]
    async fn stale_project_and_invalid_selections_cannot_commit() {
        let mut s = session();
        let mut e = Editor::default();
        for ids in [vec![1, 2], vec![2, 2], vec![0], vec![5], vec![]] {
            assert!(
                e.start(
                    &s,
                    Follow {
                        targets: ids,
                        ..request()
                    }
                )
                .is_err()
            );
        }
        e.start(&s, request()).unwrap();
        wait(&mut e, &s).await;
        s.rack
            .nudge(Slot { lane: 0, index: 0 }, 120, &mut s.engine)
            .unwrap();
        assert!(e.apply(&mut s, e.id).is_err());
        assert!(e.poll(&s).unwrap().is_err());
        assert_eq!(e.status["state"], "stale");
        e.start(&s, request()).unwrap();
        s.project_epoch += 1;
        assert!(e.poll(&s).unwrap().is_err());
        assert_eq!(e.status["state"], "stale");
    }
}
