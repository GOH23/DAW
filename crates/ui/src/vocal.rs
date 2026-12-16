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
#[derive(Default)]
pub struct Editor {
    input: Option<PathBuf>,
    rhythm: Option<PathBuf>,
    settings: Settings,
    pending: Option<oneshot::Receiver<Result<Outcome>>>,
    result: Option<Outcome>,
    source: Option<PathBuf>,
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
        self.input = Some(input);
        self.rhythm = rhythm;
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
        self.status = json!({"id":self.id,"state":"running","clip":label(&source),"reference":rhythm.as_deref().map(label)});
        self.error = None;
        self.result = None;
        let (tx, rx) = oneshot::channel();
        self.pending = Some(rx);
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(sync::run(&home, &source, rhythm.as_deref(), &settings));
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
    fn picker(
        ui: &mut Ui,
        which: &str,
        file: &mut Option<PathBuf>,
        names: &[String],
        default: &str,
    ) {
        ui.horizontal(|ui| {
            let title = file.as_deref().map(label).unwrap_or_else(|| default.into());
            egui::ComboBox::from_id_salt(which)
                .width((ui.available_width() - 68.).max(100.))
                .selected_text(title)
                .show_ui(ui, |ui| {
                    ui.selectable_value(file, None, default);
                    for name in names {
                        if ui
                            .selectable_label(
                                file.as_deref().is_some_and(|p| label(p) == *name),
                                name,
                            )
                            .clicked()
                        {
                            *file = library_path(names, name).ok();
                        }
                    }
                });
            if ui.button("Файл…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("WAV", &["wav"])
                    .pick_file()
            {
                *file = Some(p);
            }
        });
    }
    pub fn show(&mut self, ui: &mut Ui, s: &mut Sampler, names: &[String]) -> Option<String> {
        let mut place = None;
        ui.label(RichText::new("Вокал и бит").strong().size(16.));
        ui.label(RichText::new("Совместите начало файлов. Для затакта или протяжных гласных уточните точки вручную.").small().color(MUTED));
        ui.add_enabled_ui(self.pending.is_none(),|ui|{
            ui.horizontal(|ui|{
                ui.label("Вокал");
                if ui.add_enabled(s.source.is_some(),egui::Button::new("Из семплера")).clicked(){self.input=s.source.clone();}
            });
            Self::picker(ui,"lead",&mut self.input,names,"Выберите WAV");
            ui.label("Ритм");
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
                    if ui.add_enabled(self.input.is_some(),crate::button(title,ui.available_width().min(132.),!preview)).clicked(){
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
            if let Some(path) = &out.file {
                ui.horizontal(|ui| {
                    if ui.button("Открыть A").clicked() {
                        s.load(self.source.clone());
                    }
                    if ui.button("Открыть B").clicked() {
                        s.load(Some(path.clone()));
                    }
                });
                ui.small("Пробел — прослушать открытый дубль");
                if ui.button("+ Копию в Playlist").clicked() {
                    place = Some(label(path));
                }
            }
        }
        place
    }
}
