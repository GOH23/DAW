//! Portable session: versioned header, interleaved stereo float assets, SHA-256.
//! Names are labels only. Loading never resolves paths from the document.
use super::*;
use crate::Waveform;
use anyhow::{Context, Result, ensure};
use project_model::{ClipSource, Instrument};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, Write},
    path::Path,
};
use tempfile::NamedTempFile;

const MAGIC: &[u8; 8] = b"DAW7\r\n\x1a\n";
const MAX_HEADER: usize = 16 << 20;
const MAX_PCM: u64 = 2 << 30;
const AUDIO: u64 = 1 << 63;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VocalTake {
    pub original: AssetId,
    pub score: native_audio::audio::singing::Score,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Asset {
    name: String,
    frames: u64,
    original: (u64, u32),
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Header {
    project: Project,
    mode: Mode,
    pattern: PatternId,
    selected: Option<ChannelId>,
    rows: Vec<ChannelId>,
    rate: u32,
    assets: BTreeMap<AssetId, Asset>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    vocals: BTreeMap<AssetId, VocalTake>,
}
pub struct Session {
    pub header: Header,
    clips: BTreeMap<AssetId, Clip>,
}

impl ChannelRack {
    pub fn vocal_take(&self, id: AssetId) -> Option<&VocalTake> {
        self.arrangement.vocals.get(&id)
    }

    pub fn commit_vocal(
        &mut self,
        slot: project_model::Slot,
        take: VocalTake,
        clip: Clip,
        wave: Waveform,
        transport: &mut dyn RackTransport,
    ) -> Result<()> {
        let mut next = self
            .playlist()
            .clip(slot)
            .context("Вокальный клип удалён")?
            .clone();
        let ClipSource::Audio { ref mut asset, .. } = next.source else {
            anyhow::bail!("Выберите WAV");
        };
        let (name, original) = self.asset(take.original).context("Исходник не найден")?;
        ensure!(
            self.vocal_take(*asset).map_or(*asset, |t| t.original) == take.original
                && self.vocal_take(take.original).is_none()
                && original.rate() == clip.rate()
                && original.frames().len() == clip.frames().len(),
            "Исходник изменился"
        );
        take.score.validate(clip.frames().len(), clip.rate())?;
        *asset = self.keep_audio(format!("Vox · {name}"), wave, clip);
        self.arrangement.vocals.insert(*asset, take);
        self.place(Some(slot), slot.lane, next, transport)
            .map_err(anyhow::Error::msg)
    }

    pub fn session(&self) -> Session {
        let mut clips = BTreeMap::new();
        let mut assets = BTreeMap::new();
        let mut add = |id, name: &str, clip: &Clip| {
            assets.insert(
                id,
                Asset {
                    name: name.into(),
                    frames: clip.frames().len() as u64,
                    original: clip.source_length(),
                },
            );
            clips.insert(id, clip.clone());
        };
        for row in &self.rows {
            add(row.asset, &row.source, &row.clip)
        }
        let mut used = self
            .playlist()
            .lanes
            .iter()
            .flat_map(|l| &l.clips)
            .filter_map(|p| match p.source {
                ClipSource::Audio { asset, .. } => Some(asset),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let vocals = self
            .arrangement
            .vocals
            .iter()
            .filter(|(k, _)| used.contains(k))
            .map(|(k, t)| (*k, t.clone()))
            .collect::<BTreeMap<_, _>>();
        used.extend(vocals.values().map(|t| t.original));
        for id in used {
            if let Some((name, clip)) = self.asset(id) {
                add(id, name, clip)
            }
        }
        let rate = clips.values().next().map_or(48000, Clip::rate);
        Session {
            header: Header {
                project: self.project.clone(),
                mode: self.mode(),
                pattern: self.pattern_id,
                selected: self.selected,
                rows: self.rows.iter().map(|r| r.channel).collect(),
                rate,
                assets,
                vocals,
            },
            clips,
        }
    }

    pub fn engine_rack(&self) -> Result<Rack> {
        Ok(self
            .prospective_rack(None)
            .with_mix(Mix::compile(&self.project)?))
    }
    pub fn preview(&self) -> Option<(String, Clip, Waveform)> {
        let (name, clip) = self
            .rows
            .iter()
            .find(|r| Some(r.channel) == self.selected)
            .or(self.rows.first())
            .map(|r| (r.source.clone(), r.clip.clone()))
            .or_else(|| {
                self.asset(*self.arrangement.assets.keys().next()?)
                    .map(|(n, c)| (n.to_owned(), c.clone()))
            })?;
        let wave = Waveform::new(&clip, clip.rate());
        Some((name, clip, wave))
    }
}

fn digest(file: &mut File, len: u64) -> Result<[u8; 32]> {
    file.rewind()?;
    let mut sha = Sha256::new();
    ensure!(
        std::io::copy(&mut file.take(len), &mut sha)? == len,
        "Неполный файл проекта"
    );
    Ok(sha.finalize().into())
}

pub fn publish(temp: NamedTempFile, path: &Path, replace: bool) -> Result<()> {
    temp.as_file().sync_all()?;
    if replace {
        temp.persist(path)?;
    } else {
        temp.persist_noclobber(path)?;
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}
pub fn temporary(path: &Path) -> Result<NamedTempFile> {
    Ok(NamedTempFile::new_in(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?)
}
impl Header {
    fn validate(&self) -> Result<u64> {
        let p = &self.project;
        ensure!(
            (20.0..=300.).contains(&p.bpm) && (8000..=384000).contains(&self.rate),
            "Некорректный темп или частота"
        );
        ensure!(
            p.mixer.inserts.len() == SEEDED_INSERTS
                && p.channels.len() == self.rows.len()
                && p.patterns.contains_key(&self.pattern)
                && self.selected.is_none_or(|id| p.channels.contains_key(&id)),
            "Повреждена стойка"
        );
        Mix::compile(p)?;
        let mut ids = BTreeSet::new();
        let mut used = BTreeSet::new();
        for id in &self.rows {
            ensure!(id.0 != 0 && ids.insert(id), "Повтор канала");
            let ch = p.channels.get(id).context("Не найден канал")?;
            let Instrument::Sampler(asset) = ch.instrument else {
                anyhow::bail!("Неизвестный инструмент")
            };
            ensure!(
                (1..AUDIO - 1).contains(&asset.0) && used.insert(asset),
                "Повреждён семпл"
            );
        }
        for (id, pattern) in &p.patterns {
            ensure!(
                id.0 > 0
                    && pattern.length == BAR_TICKS
                    && pattern.notes.iter().all(|n| ids.contains(&n.channel)
                        && n.start < BAR_TICKS
                        && n.length > 0
                        && n.length <= BAR_TICKS - n.start),
                "Проверьте ноты паттерна"
            );
            Plan::compile(pattern, p.bpm, self.rate)?;
        }
        ensure!(
            (1..=1024).contains(&p.playlist.lanes.len()),
            "Проверьте число дорожек"
        );
        for lane in &p.playlist.lanes {
            let mut end = 0;
            let mut ordered = lane.clips.iter().collect::<Vec<_>>();
            ordered.sort_by_key(|c| c.start);
            for c in ordered {
                ensure!(c.length > 0 && c.start >= end, "Клипы пересекаются");
                end = c.end().context("Длина клипа")?;
                ensure!(end <= 1024 * BAR_TICKS, "Слишком длинная аранжировка");
                if let ClipSource::Audio {
                    asset,
                    offset_frames,
                    ..
                } = c.source
                {
                    ensure!(
                        asset.0 > AUDIO
                            && asset.0 < u64::MAX
                            && self
                                .assets
                                .get(&asset)
                                .is_some_and(|a| offset_frames < a.frames),
                        "Проверьте WAV в Playlist"
                    );
                    used.insert(asset);
                }
            }
        }
        for (&id, take) in &self.vocals {
            ensure!(
                id.0 > AUDIO
                    && used.contains(&id)
                    && take.original.0 > AUDIO
                    && take.original.0 < u64::MAX
                    && !self.vocals.contains_key(&take.original),
                "Некорректная ссылка вокала"
            );
            let rendered = self.assets.get(&id).context("Нет вокальной дорожки")?;
            let src = self
                .assets
                .get(&take.original)
                .context("Нет исходника вокала")?;
            ensure!(
                src.frames == rendered.frames && src.original == rendered.original,
                "Длины дублей различаются"
            );
            take.score.validate(src.frames as usize, self.rate)?;
            used.insert(take.original);
        }
        ensure!(
            self.assets.keys().copied().eq(used),
            "Состав звуков не совпадает с проектом"
        );
        let mut bytes = 0;
        for a in self.assets.values() {
            ensure!((1..=29040000).contains(&a.frames), "Слишком длинный семпл");
            bytes += a.frames * 8;
            ensure!(bytes <= MAX_PCM, "Суммарный размер звука больше 2 ГиБ");
        }
        Ok(bytes)
    }
}
impl Session {
    pub fn save(&self, path: &Path, replace: bool) -> Result<()> {
        self.header.validate()?;
        let data = serde_json::to_vec(&self.header)?;
        ensure!(data.len() <= MAX_HEADER, "Слишком большой проект");
        let mut temp = temporary(path)?;
        {
            let mut writer = BufWriter::with_capacity(256 * 1024, temp.as_file_mut());
            writer.write_all(MAGIC)?;
            writer.write_all(&(data.len() as u32).to_le_bytes())?;
            writer.write_all(&data)?;
            for clip in self.clips.values() {
                ensure!(
                    clip.rate() == self.header.rate,
                    "Частоты семплов не совпадают"
                );
                for v in clip.frames().iter().flatten() {
                    writer.write_all(&v.to_le_bytes())?
                }
            }
            writer.flush()?;
        }
        let file = temp.as_file_mut();
        let size = file.stream_position()?;
        let hash = digest(file, size)?;
        file.write_all(&hash)?;
        publish(temp, path, replace)
    }
    pub fn load(path: &Path, output: Option<u32>) -> Result<Self> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        ensure!(
            (44..=MAX_PCM + MAX_HEADER as u64 + 44).contains(&len),
            "Размер проекта вне допустимых границ"
        );
        let mut fixed = [0; 12];
        file.read_exact(&mut fixed)?;
        ensure!(&fixed[..8] == MAGIC, "Неизвестная версия проекта");
        let size = u32::from_le_bytes(fixed[8..].try_into()?) as usize;
        ensure!(
            size <= MAX_HEADER && size as u64 <= len - 44,
            "Повреждён заголовок"
        );
        let hash = digest(&mut file, len - 32)?;
        let mut stored = [0; 32];
        file.read_exact(&mut stored)?;
        ensure!(stored == hash, "Контрольная сумма проекта не совпадает");
        file.rewind()?;
        file.read_exact(&mut fixed)?;
        let mut data = vec![0; size];
        file.read_exact(&mut data)?;
        let header: Header = serde_json::from_slice(&data)?;
        let bytes = header.validate()?;
        ensure!(bytes + size as u64 + 44 == len, "Потеряны семплы");
        let rate = output.unwrap_or(header.rate);
        ensure!(
            bytes * u64::from(rate) <= MAX_PCM * u64::from(header.rate),
            "Недостаточно места для смены частоты"
        );
        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let mut clips = BTreeMap::new();
        for (&id, desc) in &header.assets {
            let mut data = vec![0.; desc.frames as usize * 2];
            for v in &mut data {
                let mut b = [0; 4];
                reader.read_exact(&mut b)?;
                *v = f32::from_le_bytes(b);
            }
            clips.insert(
                id,
                Clip::from_stereo(data, header.rate, rate, desc.original)?,
            );
        }
        Self { header, clips }.convert(rate)
    }
    pub fn convert(mut self, rate: u32) -> Result<Self> {
        let old = self.header.rate;
        if old != rate {
            for (id, clip) in &mut self.clips {
                *clip = clip.at_rate(rate)?;
                self.header.assets.get_mut(id).context("Нет звука")?.frames =
                    clip.frames().len() as u64;
            }
            for lane in &mut self.header.project.playlist.lanes {
                for c in &mut lane.clips {
                    if let ClipSource::Audio {
                        offset_frames,
                        asset,
                        ..
                    } = &mut c.source
                    {
                        *offset_frames =
                            ((*offset_frames as f64 * rate as f64 / old as f64).round() as u64)
                                .min(self.header.assets[asset].frames - 1);
                    }
                }
            }
            self.header.rate = rate;
        }
        self.header.validate()?;
        if self.header.project.playlist.length() > 0 {
            self.plan(true, None)?;
        }
        Ok(self)
    }
    pub fn restore(self) -> Result<ChannelRack> {
        let h = self.header;
        let mut r = ChannelRack {
            project: h.project,
            pattern_id: h.pattern,
            selected: h.selected,
            ..Default::default()
        };
        r.arrangement.mode = h.mode;
        r.arrangement.vocals = h.vocals;
        for channel in h.rows {
            let ch = &r.project.channels[&channel];
            let Instrument::Sampler(asset) = ch.instrument else {
                anyhow::bail!("Неизвестный инструмент")
            };
            let clip = self.clips[&asset].clone();
            r.rows.push(RackRow {
                channel,
                asset,
                name: ch.name.clone(),
                source: h.assets[&asset].name.clone(),
                clip,
                steps: Default::default(),
            });
            r.next_serial = r.next_serial.max(asset.0 + 1);
        }
        for (id, clip) in self.clips.into_iter().filter(|(a, _)| a.0 > AUDIO) {
            r.arrangement.next_audio = r.arrangement.next_audio.max(id.0 - AUDIO);
            r.arrangement.previews.insert(
                id,
                (h.assets[&id].name.clone(), Waveform::new(&clip, h.rate)),
            );
            r.arrangement.assets.insert(id, clip);
        }
        r.resync_steps();
        Ok(r)
    }
    pub fn rate(&self) -> u32 {
        self.header.rate
    }
    pub fn song(&self) -> bool {
        self.header.mode == Mode::Song
    }
    pub fn lanes(&self) -> impl Iterator<Item = usize> + '_ {
        self.header
            .project
            .playlist
            .lanes
            .iter()
            .enumerate()
            .filter(|(_, l)| !l.muted && !l.clips.is_empty())
            .map(|(i, _)| i)
    }
    pub fn plan(&self, song: bool, lane: Option<usize>) -> Result<(Rack, Plan)> {
        let mut p = self.header.project.clone();
        let mut rack = Rack::new().with_mix(Mix::compile(&p)?);
        for (&id, ch) in &p.channels {
            if let Instrument::Sampler(asset) = ch.instrument {
                rack.insert(
                    id,
                    self.clips.get(&asset).context("Семпл не найден")?.clone(),
                );
            }
        }
        if let Some(i) = lane {
            for (n, l) in p.playlist.lanes.iter_mut().enumerate() {
                l.muted |= i != n;
            }
        }
        let plan = if song {
            Plan::compile_song(&p, &rack, &self.clips, self.rate())?
        } else {
            Plan::compile(&p.patterns[&self.header.pattern], p.bpm, self.rate())?
        };
        Ok((rack, plan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export;
    use project_model::{MASTER, Placement};
    use studio_control::OutputKind;
    fn session() -> Session {
        let mut r = ChannelRack::default();
        let mut offline = None;
        r.starter(crate::factory::kit(48000).unwrap(), &mut offline)
            .unwrap();
        r.set_bpm(174.2, &mut offline).unwrap();
        r.set_mode(Mode::Song, &mut offline).unwrap();
        let clip = crate::factory::kit(48000).unwrap().remove(0);
        let id = r.keep_audio("Строка".into(), Waveform::new(&clip, 48000), clip);
        for start in [BAR_TICKS, 0] {
            r.place(
                None,
                3,
                Placement {
                    start,
                    length: 960,
                    source: ClipSource::Audio {
                        asset: id,
                        offset_frames: 240,
                        gain_db: -2,
                        insert: MASTER,
                    },
                },
                &mut offline,
            )
            .unwrap();
        }
        r.session()
    }
    #[test]
    fn cancelled_render_leaves_previous_wav_intact_and_removes_staging_files() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("mix.wav");
        std::fs::write(&path, b"previous").unwrap();
        let stop = export::Cancel::default();
        stop.request();
        let snap = session();
        for (f, p) in [
            (OutputKind::Wav, path.clone()),
            (OutputKind::Stems, d.path().join("tracks")),
        ] {
            let error = export::render(&snap, &p, f, true, true, &stop).unwrap_err();
            assert!(error.to_string().contains("отменён"));
            assert_eq!(std::fs::read(&path).unwrap(), b"previous");
            assert_eq!(d.path().read_dir().unwrap().count(), 1);
        }
    }
    #[test]
    fn portable_project_roundtrip_keeps_mix_and_unordered_clips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("песня.daw");
        let s = session();
        s.save(&path, false).unwrap();
        let next = Session::load(&path, None)
            .unwrap()
            .restore()
            .unwrap()
            .session();
        assert_eq!(s.header, next.header);
        for (a, b) in s.clips.values().zip(next.clips.values()) {
            assert!(a.frames() == b.frames());
        }
        let mut exports = vec![];
        for (n, item) in [&s, &next].into_iter().enumerate() {
            let out = dir.path().join(format!("{n}.wav"));
            let report = export::run(item, &out, OutputKind::Wav, true, false).unwrap();
            assert_eq!(report["mix"]["frames"], 529047);
            assert!(report["mix"]["peak_dbfs"].as_f64().unwrap() > -40.);
            assert!(export::run(item, &out, OutputKind::Wav, true, false).is_err());
            exports.push(std::fs::read(out).unwrap());
        }
        assert!(exports[0] == exports[1]);
        let stems = dir.path().join("stem");
        let result = export::run(&next, &stems, OutputKind::Stems, true, false).unwrap();
        assert_eq!(result["stems"].as_array().unwrap().len(), 4);
        let converted = Session::load(&path, Some(44100)).unwrap();
        assert_eq!(converted.plan(true, None).unwrap().1.frames(), 486062);
        let ClipSource::Audio { offset_frames, .. } =
            converted.header.project.playlist.lanes[3].clips[0].source
        else {
            panic!()
        };
        assert_eq!(offset_frames, 221);
    }
    #[test]
    fn corrupt_or_incomplete_sessions_never_replace_a_good_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.daw");
        let mut s = session();
        s.save(&path, false).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        s.header.project.playlist.lanes[3].clips[1].start = BAR_TICKS;
        assert!(s.save(&path, true).is_err());
        assert!(std::fs::read(&path).unwrap() == bytes);
        bytes[33] ^= 8;
        std::fs::write(&path, &bytes).unwrap();
        assert!(Session::load(&path, None).is_err());
        std::fs::write(&path, &bytes[..80]).unwrap();
        assert!(Session::load(&path, None).is_err());
    }
}
