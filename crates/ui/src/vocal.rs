use crate::{ACCENT, MINT, MUTED, Sampler, placement::library_path};
use anyhow::{Context, Result, ensure};
use eframe::egui::{self, RichText, Ui};
use native_audio::audio::sync::{self, Outcome, Settings};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use studio_control::SyncVocal;
use tokio::sync::oneshot;

fn options(req: SyncVocal, bpm: f64) -> Settings {
    Settings {
        bpm,
        grid: req.grid.unwrap_or(480),
        strength: req.strength.unwrap_or(0.8),
        window_ms: req.window_ms.unwrap_or(85.),
        markers: req.markers.unwrap_or_default(),
        dry_run: req.dry_run,
    }
}
pub fn offline(req: SyncVocal, bpm: f64) -> Result<()> {
    let source = PathBuf::from(&req.clip);
    let rhythm = req.reference.as_ref().map(PathBuf::from);
    let result = sync::run(
        &studio_control::home()?,
        &source,
        rhythm.as_deref(),
        &options(req, bpm),
    )?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
fn label(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}
#[derive(Clone)]
enum Input {
    File(PathBuf),
    Playlist {
        epoch: u64,
        slot: project_model::Slot,
        placement: project_model::Placement,
        name: String,
        audio: crate::Clip,
    },
}
impl Input {
    fn selected(s: &Sampler) -> Option<Self> {
        let slot = s.rack.selection()?;
        let p = s.rack.playlist().clip(slot)?;
        let project_model::ClipSource::Audio { asset, .. } = p.source else {
            return None;
        };
        let (name, audio) = s.rack.asset(asset)?;
        Some(Self::Playlist {
            epoch: s.project_epoch,
            slot,
            placement: p.clone(),
            name: name.into(),
            audio: audio.clone(),
        })
    }
    fn current(&self, s: &Sampler) -> bool {
        match self {
            Self::File(_) => true,
            Self::Playlist {
                epoch,
                slot,
                placement,
                ..
            } => s.project_epoch == *epoch && s.rack.playlist().clip(*slot) == Some(placement),
        }
    }
    fn name(&self) -> String {
        match self {
            Self::File(p) => label(p),
            Self::Playlist { slot, name, .. } => format!("{} · {name}", slot.lane + 1),
        }
    }
    fn source(&self) -> sync::Source<'_> {
        match self {
            Self::File(p) => sync::Source::File(p),
            Self::Playlist {
                placement, audio, ..
            } => {
                let project_model::ClipSource::Audio { offset_frames, .. } = placement.source
                else {
                    unreachable!()
                };
                sync::Source::Stereo {
                    frames: audio.frames(),
                    rate: audio.rate(),
                    start: placement.start,
                    offset_frames,
                }
            }
        }
    }
    fn audition(&self, s: &mut Sampler) {
        match self {
            Self::File(p) => s.load(Some(p.clone())),
            Self::Playlist {
                placement,
                audio,
                name,
                ..
            } => {
                if !self.current(s) {
                    s.error = Some("Клип изменился".into());
                    return;
                }
                let project_model::ClipSource::Audio { asset, .. } = placement.source else {
                    return;
                };
                if let Some(e) = &mut s.engine
                    && let Err(err) = e.install(audio.clone())
                {
                    s.error = Some(err.to_string());
                    return;
                }
                s.loading = None;
                s.source = None;
                s.embedded_name = Some(name.clone());
                s.current_clip = Some(audio.clone());
                s.wave = s.rack.waveform(asset).cloned();
            }
        }
    }
    // A render can finish after a move, undo, or even a project change.
    // Replace only the original placement and preserve all of its settings.
    fn replace(&self, s: &mut Sampler, path: &Path) -> Result<(), String> {
        let Self::Playlist {
            slot,
            placement,
            audio,
            ..
        } = self
        else {
            return Err("Выберите вокал в Playlist".into());
        };
        if !self.current(s) || s.source.as_deref() != Some(path) || s.loading.is_some() {
            return Err("Исходный клип или дубль изменился".into());
        }
        let clip = s.current_clip.clone().ok_or("Откройте дубль B")?;
        if clip.rate() != audio.rate() || clip.frames().len() != audio.frames().len() {
            return Err("Длина дубля изменилась".into());
        }
        let mut next = placement.clone();
        let project_model::ClipSource::Audio { asset, .. } = &mut next.source else {
            return Err("Нужен WAV".into());
        };
        *asset = s
            .rack
            .keep_audio(label(path), s.wave.clone().ok_or("Нет формы волны")?, clip);
        s.rack.place(Some(*slot), slot.lane, next, &mut s.engine)?;
        s.editor_tab = crate::EditorTab::Playlist;
        s.timeline.pattern_focus = false;
        Ok(())
    }
}

#[derive(Default)]
pub struct Editor {
    input: Option<Input>,
    rhythm: Option<Input>,
    settings: Settings,
    pending: Option<oneshot::Receiver<Result<Outcome>>>,
    result: Option<Outcome>,
    bar: u64,
    source: Option<Input>,
    id: u64,
    pub status: Value,
    error: Option<String>,
}
impl Editor {
    pub fn remote(&mut self, req: SyncVocal, library: &[String], bpm: f64) -> Result<Value> {
        ensure!(self.pending.is_none(), "Идёт синхронизация");
        let input = library_path(library, &req.clip)?;
        let rhythm = req
            .reference
            .as_deref()
            .map(|n| library_path(library, n))
            .transpose()?;
        self.input = Some(Input::File(input));
        self.rhythm = rhythm.map(Input::File);
        self.settings = options(req, bpm);
        self.start()
    }
    fn start(&mut self) -> Result<Value> {
        let home = studio_control::home()?;
        let source = self.input.clone().context("Выберите вокал")?;
        let rhythm = self.rhythm.clone();
        let settings = self.settings.clone();
        self.id += 1;
        self.source = Some(source.clone());
        self.status = json!({"id":self.id,"state":"running","clip":source.name(),"reference":rhythm.as_ref().map(Input::name)});
        self.error = None;
        self.result = None;
        self.bar = 1;
        let (tx, rx) = oneshot::channel();
        self.pending = Some(rx);
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(sync::run_sources(
                &home,
                source.source(),
                rhythm.as_ref().map(Input::source),
                &settings,
            ));
        });
        Ok(json!({"accepted":true,"id":self.id}))
    }
    pub fn poll(&mut self) -> Option<Result<String, String>> {
        let r = match self.pending.as_mut()?.try_recv() {
            Ok(v) => v,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("Обработка прервана")),
        };
        self.pending = None;
        Some(match r {
            Ok(out) => {
                let file = out.file.as_deref().map(label);
                self.status = json!({"id":self.id,"state":"complete","clip":self.status["clip"],"reference":self.status["reference"],
                    "bpm":out.bpm,"estimated_bpm":out.estimated_bpm,"dry_run":out.dry_run,"file":file,
                    "before":out.before,"after":out.after,"detected":out.detected,"matched":out.points.len(),
                    "notes":&out.notes[..out.notes.len().min(64)],"note_count":out.notes.len(),
                    "points":&out.points[..out.points.len().min(128)]});
                let text = file.unwrap_or_else(|| format!("Точек · {}", out.points.len()));
                self.result = Some(out);
                Ok(text)
            }
            Err(e) => {
                self.status["state"] = json!("error");
                self.status["error"] = json!("Проверьте WAV, окно и порядок точек");
                self.error = Some(e.to_string());
                Err(e.to_string())
            }
        })
    }
    fn picker(ui: &mut Ui, which: &str, file: &mut Option<Input>, names: &[String], default: &str) {
        ui.horizontal(|ui| {
            let title = file
                .as_ref()
                .map(Input::name)
                .unwrap_or_else(|| default.into());
            egui::ComboBox::from_id_salt(which)
                .width((ui.available_width() - 91.).max(100.))
                .truncate()
                .selected_text(title)
                .show_ui(ui, |ui| {
                    if ui.selectable_label(file.is_none(), default).clicked() {
                        *file = None;
                    }
                    for name in names {
                        if ui
                            .selectable_label(
                                matches!(file,Some(Input::File(p)) if label(p)==*name),
                                name,
                            )
                            .clicked()
                        {
                            *file = library_path(names, name).ok().map(Input::File);
                        }
                    }
                });
            if ui.button("Файл…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("WAV", &["wav"])
                    .pick_file()
            {
                *file = Some(Input::File(p));
            }
        });
    }
    pub fn show(&mut self, ui: &mut Ui, s: &mut Sampler, names: &[String]) -> Option<String> {
        let mut place = None;
        ui.label(RichText::new("Вокал и бит").strong().size(16.));
        ui.label(RichText::new("Для двух клипов Playlist учитываются их позиции. Для внешних WAV совместите начало файлов.").small().color(MUTED));
        let selected = Input::selected(s);
        let valid = self.input.iter().chain(&self.rhythm).all(|x| x.current(s));
        if !valid {
            ui.colored_label(ACCENT, "Клип изменился. Выберите его заново.");
        }
        ui.add_enabled_ui(self.pending.is_none(),|ui|{
            ui.horizontal(|ui|{
                ui.label("Вокал");
                if ui.add_enabled(s.source.is_some(),egui::Button::new("Из семплера")).clicked(){self.input=s.source.clone().map(Input::File);}
                if ui.add_enabled(selected.is_some(),egui::Button::new("Из Playlist")).on_hover_text("Выделите клип WAV в Playlist").clicked(){self.input=selected.clone();}
            });
            Self::picker(ui,"lead",&mut self.input,names,"Выберите WAV");
            ui.horizontal(|ui|{
                ui.label("Ритм");
                if ui.add_enabled(selected.is_some(),egui::Button::new("Из Playlist")).on_hover_text("Выделите клип ударных").clicked(){self.rhythm=selected;}
            });
            Self::picker(ui,"reference",&mut self.rhythm,names,"Сетка проекта");
            ui.horizontal_wrapped(|ui|{
                ui.strong(format!("{} BPM",s.rack.bpm()));
                if self.rhythm.is_none(){
                    for (g,t) in [(960,"1/4"),(480,"1/8"),(240,"1/16"),(120,"1/32")]{ui.selectable_value(&mut self.settings.grid,g,t);}
                }
            });
            ui.add(egui::Slider::new(&mut self.settings.strength,0.0..=1.).text("Сила"));
            ui.add(egui::Slider::new(&mut self.settings.window_ms,1.0..=250.).suffix(" мс").text("Окно"));
            if self.rhythm.is_none(){
                egui::CollapsingHeader::new("Ручные точки · мс = тик").show(ui,|ui|{
                    ui.small("960 тиков на долю. Для полной привязки задайте силу 1. Пустое поле включает автопоиск.");
                    ui.add(egui::TextEdit::multiline(&mut self.settings.markers).desired_rows(2).desired_width(f32::INFINITY).hint_text("470=960, 1040=1920"));
                    if ui.small_button("Очистить").clicked(){self.settings.markers.clear();}
                });
            }
            ui.horizontal(|ui|{
                for (preview,title) in [(true,"Найти точки"),(false,"Создать копию")]{
                    if ui.add_enabled(valid && self.input.is_some(),crate::button(title,ui.available_width().min(132.),!preview)).clicked(){
                        self.settings.dry_run=preview;
                        self.settings.bpm=s.rack.bpm();
                        if self.rhythm.is_some(){self.settings.markers.clear();}
                        if let Err(e)=self.start(){self.error=Some(e.to_string());}
                    }
                }
            });
        });
        if self.pending.is_some() {
            ui.spinner();
        }
        if let Some(e) = &self.error {
            ui.colored_label(ACCENT, e);
        }
        if let Some(out) = &self.result {
            ui.separator();
            ui.colored_label(
                MINT,
                format!(
                    "{} из {} атак  ·  {} BPM",
                    out.points.len(),
                    out.detected,
                    out.bpm
                ),
            );
            if let Some(b) = out.estimated_bpm {
                ui.small(format!("Оценка темпа ударных ≈ {b} BPM"));
            }
            ui.small("Вход, мс           Цель, мс          Сдвиг");
            egui::ScrollArea::vertical()
                .id_salt("landmarks")
                .max_height(122.)
                .show(ui, |ui| {
                    for p in &out.points {
                        ui.monospace(format!(
                            "{:>8.1}   {:>8.1}    {:+6.1}",
                            p.source_ms, p.target_ms, p.delta_ms
                        ));
                    }
                });
            if ui
                .small_button("В ручные точки сетки")
                .on_hover_text("Округлить до тика и редактировать")
                .clicked()
            {
                self.settings.markers = out
                    .points
                    .iter()
                    .map(|p| format!("{}={}", p.source_ms, p.tick))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.settings.strength = 1.;
                self.rhythm = None;
            }
            if let Some(last) = out.notes.last() {
                ui.collapsing(
                    format!("Мелодия · {} нот", out.notes.len()),
                    |ui| {
                        ui.small("Один голос · первые 120 с · 4/4");
                        let ticks = crate::sequencer::BAR_TICKS;
                        let bars = (last.start + last.length).div_ceil(ticks);
                        ui.add(egui::Slider::new(&mut self.bar, 1..=bars).text("Такт"));
                        let from = (self.bar - 1) * ticks;
                        let (r, _) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), 74.),
                            egui::Sense::hover(),
                        );
                        let painter = ui.painter_at(r);
                        for i in 0..=4 {
                            let x = r.left() + r.width() * i as f32 / 4.;
                            painter.vline(x, r.y_range(), egui::Stroke::new(0.6, MUTED));
                        }
                        let mut has_notes = false;
                        for n in &out.notes {
                            let start = n.start.max(from);
                            let end = (n.start + n.length).min(from + ticks);
                            if end <= start {
                                continue;
                            }
                            has_notes = true;
                            let x =
                                |t: u64| r.left() + r.width() * (t - from) as f32 / ticks as f32;
                            let y = r.bottom() - (n.key as f32 - 34.) * 1.35;
                            painter.hline(x(start)..=x(end), y, egui::Stroke::new(3., MINT));
                        }
                        if ui
                            .add_enabled(
                                has_notes && s.rack.selected_channel().is_some(),
                                egui::Button::new("Заменить ноты канала в Piano Roll"),
                            )
                            .on_hover_text("Только выбранный канал · отмена по Ctrl+Z")
                            .clicked()
                        {
                            match s.rack.import_voice(&out.notes, self.bar - 1, &mut s.engine) {
                                Ok(_) => {
                                    s.editor_tab = crate::EditorTab::PianoRoll;
                                    s.error = None;
                                }
                                Err(e) => s.error = Some(e),
                            }
                        }
                    },
                );
            }
            if let Some(path) = &out.file {
                ui.horizontal(|ui| {
                    if ui.button("Открыть A").clicked()
                        && let Some(source) = &self.source
                    {
                        source.audition(s);
                    }
                    if ui.button("Открыть B").clicked() {
                        s.load(Some(path.clone()));
                    }
                });
                ui.small("Пробел — прослушать открытый дубль");
                if let Some(source @ Input::Playlist { .. }) = &self.source {
                    let ready = source.current(s)
                        && s.source.as_ref() == Some(path)
                        && s.loading.is_none()
                        && s.rack.bpm() == out.bpm;
                    if ui
                        .add_enabled(ready, egui::Button::new("Заменить исходный клип на B"))
                        .on_hover_text("Откройте B при исходном темпе · отмена по Ctrl+Z")
                        .clicked()
                    {
                        s.error = source.replace(s, path).err();
                    }
                }
                if ui.button("+ Копию в Playlist").clicked() {
                    place = Some(label(path));
                }
            }
        }
        place
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use project_model::{ClipSource, MASTER, Placement};
    #[test]
    fn playlist_replacement_preserves_trim_route_and_undo_and_rejects_stale_positions() {
        let mut s = Sampler::default();
        let audio = crate::factory::kit(48000).unwrap().remove(0);
        let wave = crate::Waveform::new(&audio, 48000);
        let asset = s.rack.keep_audio("old".into(), wave.clone(), audio.clone());
        let p = Placement {
            start: 960,
            length: 120,
            source: ClipSource::Audio {
                asset,
                offset_frames: 100,
                gain_db: -6,
                insert: MASTER,
            },
        };
        s.rack.place(None, 0, p.clone(), &mut s.engine).unwrap();
        let original = Input::selected(&s).unwrap();
        let slot = s.rack.selection().unwrap();
        let file = Path::new("aligned.wav");
        s.current_clip = Some(crate::factory::kit(48000).unwrap().remove(0));
        s.wave = Some(wave);
        s.source = Some(file.to_owned());
        original.replace(&mut s, file).unwrap();
        let placed = s.rack.playlist().clip(slot).unwrap();
        let ClipSource::Audio { asset: new, .. } = placed.source else {
            panic!()
        };
        assert_ne!(asset, new);
        let mut expected = p.clone();
        if let ClipSource::Audio { asset, .. } = &mut expected.source {
            *asset = new;
        }
        assert_eq!(placed, &expected);
        assert!(original.replace(&mut s, file).is_err());
        s.rack.playlist_history(false, &mut s.engine).unwrap();
        assert_eq!(s.rack.playlist().clip(slot), Some(&p));
        s.rack.nudge(slot, 1, &mut s.engine).unwrap();
        assert!(original.replace(&mut s, file).is_err());
    }
}
