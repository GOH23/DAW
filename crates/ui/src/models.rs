use crate::{ACCENT, EditorTab, INK, MINT, MUTED, Sampler, button, panel_button};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{self, RichText, Ui};
use native_audio::{MODELS, Model, Output, Request};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Instant,
};
use tokio::sync::oneshot;

struct Running {
    cancel: Arc<AtomicBool>,
    bytes: Arc<AtomicU64>,
    installing: bool,
    started: Instant,
    receiver: oneshot::Receiver<Result<Option<Output>>>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.cancel.store(true, Relaxed);
    }
}

pub struct Models {
    model: Model,
    prompt: String,
    lyrics: String,
    seed: u32,
    seconds: u32,
    input: Option<PathBuf>,
    cpu: bool,
    running: Option<Running>,
    output: Output,
    error: Option<String>,
    cancelled: bool,
    installed: Vec<&'static str>,
    runtime: bool,
}
impl Default for Models {
    fn default() -> Self {
        let mut panel = Self {
            model: MODELS[0],
            prompt: String::new(),
            lyrics: String::new(),
            seed: 7,
            seconds: 10,
            input: None,
            cpu: false,
            running: None,
            output: Output::default(),
            error: None,
            cancelled: false,
            installed: Vec::new(),
            runtime: false,
        };
        panel.refresh();
        panel
    }
}
impl Models {
    fn refresh(&mut self) {
        self.runtime = native_audio::library_path().is_ok_and(|p| p.is_file());
        self.installed = studio_control::home()
            .map(|h| {
                MODELS
                    .iter()
                    .filter(|m| m.installed(&h))
                    .map(|m| m.id)
                    .collect()
            })
            .unwrap_or_default();
    }
    pub fn status(&self) -> serde_json::Value {
        let state = match &self.running {
            Some(j) if j.installing => "installing",
            Some(_) => "rendering",
            None if self.error.is_some() => "error",
            None if self.cancelled => "cancelled",
            _ => "idle",
        };
        let files = self
            .output
            .files
            .iter()
            .filter_map(|p| p.file_name()?.to_str())
            .collect::<Vec<_>>();
        serde_json::json!({
            "selected": self.model.id, "installed": self.installed,
            "audio_cpp": self.runtime, "state": state, "files": files, "abc": self.output.abc
        })
    }

    pub fn cpu(&self) -> bool {
        self.cpu
    }

    pub fn render_remote(&mut self, job: Request) -> Result<()> {
        ensure!(self.running.is_none(), "Уже выполняется задача модели");
        let model = job.validate()?;
        self.refresh();
        ensure!(
            self.installed.contains(&model.id),
            "Сначала скачайте модель в студии"
        );
        ensure!(
            model.native_rust() || self.runtime,
            "Требуется библиотека audio.cpp"
        );
        self.model = model;
        self.seconds = self.seconds.min(model.max_seconds());
        self.start(Some(job), None);
        Ok(())
    }

    pub fn cancel_render(&self) -> Result<()> {
        let render = self
            .running
            .as_ref()
            .filter(|job| !job.installing)
            .context("Нет активного рендера")?;
        render.cancel.store(true, Relaxed);
        Ok(())
    }

    fn start(&mut self, job: Option<Request>, file: Option<PathBuf>) {
        if self.running.is_some() {
            return;
        }
        let model = self.model;
        let cancel = Arc::new(AtomicBool::new(false));
        let bytes = Arc::new(AtomicU64::new(0));
        let (tx, receiver) = oneshot::channel();
        self.error = None;
        self.cancelled = false;
        self.output = Output::default();
        self.running = Some(Running {
            cancel: cancel.clone(),
            bytes: bytes.clone(),
            installing: job.is_none(),
            started: Instant::now(),
            receiver,
        });
        tokio::task::spawn_blocking(move || {
            let report = |value: Option<u64>| {
                if cancel.load(Relaxed) {
                    bail!("Задача отменена")
                }
                bytes.store(value.unwrap_or(u64::MAX), Relaxed);
                Ok(())
            };
            let run = || -> Result<Option<Output>> {
                let home = studio_control::home()?;
                if let Some(request) = job {
                    Ok(Some(native_audio::run(&home, &request, report)?))
                } else {
                    model.install(&home, file.as_deref(), &mut |n| report(Some(n)))?;
                    Ok(None)
                }
            };
            let _ = tx.send(run());
        });
    }
    pub fn poll(&mut self) -> Option<Result<String, String>> {
        let r = self.running.as_mut()?;
        let result = match r.receiver.try_recv() {
            Ok(v) => v,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("Обработчик завершился без ответа")),
        };
        self.cancelled = result.is_err() && r.cancel.load(Relaxed);
        self.running = None;
        self.refresh();
        match result {
            Ok(Some(out)) => {
                self.output = out;
                Some(Ok("Рендер завершён · WAV в библиотеке".into()))
            }
            Ok(None) => Some(Ok(format!("{} · веса установлены", self.model.name))),
            Err(_) if self.cancelled => Some(Err("Задача отменена".into())),
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                Some(Err(format!("{} · {e}", self.model.name)))
            }
        }
    }
    pub fn show(&mut self, ui: &mut Ui, sampler: &mut Sampler) {
        let idle = self.running.is_none();
        let old = self.model;
        ui.label(
            RichText::new("Локальная модель")
                .strong()
                .size(17.)
                .color(INK),
        );
        ui.add_enabled_ui(idle, |ui| {
            egui::ComboBox::from_id_salt("native-weights")
                .width(ui.available_width())
                .height(330.)
                .selected_text(RichText::new(self.model.name).size(14.).strong())
                .show_ui(ui, |ui| {
                    for &m in MODELS {
                        let label = if self.installed.contains(&m.id) {
                            RichText::new(format!("{}   ·   на диске", m.name)).color(MINT)
                        } else {
                            RichText::new(m.name)
                        };
                        ui.selectable_value(&mut self.model, m, label);
                    }
                });
        });
        if old != self.model {
            self.refresh();
            self.output = Output::default();
            self.error = None;
            self.cancelled = false;
            self.seconds = self.seconds.min(self.model.max_seconds());
        }
        let m = self.model;
        let installed = self.installed.contains(&m.id);
        let ready = self.runtime || m.native_rust();
        let size = if m.size >= 1_000_000_000 {
            format!("{:.2} ГБ", m.size as f64 / 1e9)
        } else {
            format!("{:.1} МБ", m.size as f64 / 1e6)
        };
        ui.horizontal(|ui| {
            let (label, color) = if installed {
                ("На диске", MINT)
            } else {
                ("Нет весов", MUTED)
            };
            ui.colored_label(color, label);
            ui.label(
                RichText::new(format!(
                    "{}   ·   {size}",
                    if m.native_rust() { "Rust" } else { "GGUF" }
                ))
                .color(MUTED)
                .size(12.),
            );
        });
        if !ready {
            ui.colored_label(ACCENT, "Установите библиотеку audio.cpp рядом с DAW.");
            ui.hyperlink_to(
                "Инструкция по установке",
                "https://github.com/GOH23/DAW/blob/main/docs/native.md",
            );
        }
        if idle {
            if !installed {
                ui.horizontal(|ui| {
                    if ui
                        .add(panel_button(
                            &format!("Скачать   ·   {size}"),
                            ui.available_width() - 92.,
                            true,
                        ))
                        .clicked()
                    {
                        self.start(None, None);
                    }
                    if ui.add(panel_button("Из файла", 82., false)).clicked() {
                        self.import_file();
                    }
                });
            }
            ui.collapsing("Файлы и лицензия", |ui| {
                ui.hyperlink_to("Источник весов", m.link());
                ui.hyperlink_to("Условия использования", m.license());
                ui.label(
                    RichText::new(m.source.rsplit('/').next().unwrap())
                        .small()
                        .color(MUTED),
                );
                if ui.button("Скопировать SHA-256").clicked() {
                    ui.ctx().copy_text(m.sha256.to_owned())
                }
                if ui.button("Скопировать путь").clicked()
                    && let Ok(dir) = studio_control::home()
                {
                    ui.ctx().copy_text(m.path(&dir).display().to_string())
                }
                if installed && ui.button("Проверить и заменить из файла").clicked()
                {
                    self.import_file();
                }
                if ui.button("Обновить список").clicked() {
                    self.refresh();
                }
            });
        }
        ui.separator();
        if let Some(r) = &self.running {
            let n = r.bytes.load(Relaxed);
            let state = if r.installing {
                "Загрузка весов"
            } else if n == u64::MAX {
                "Рендер"
            } else {
                "Проверка SHA-256"
            };
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("{state}   ·   {} с", r.started.elapsed().as_secs()));
            });
            if n != u64::MAX {
                ui.add(egui::ProgressBar::new(n as f32 / m.size as f32).show_percentage());
            }
            if r.cancel.load(Relaxed) {
                ui.label("Отмена…");
            } else if ui.button("Отменить").clicked() {
                r.cancel.store(true, Relaxed);
            }
            return;
        }
        if m.separation() {
            ui.label("Исходный WAV");
            let current = self.input.as_ref().or(sampler.source.as_ref());
            ui.label(
                RichText::new(
                    current
                        .and_then(|p| p.file_name()?.to_str())
                        .unwrap_or("Выберите файл до 5 минут"),
                )
                .color(MUTED),
            );
            if ui.button("Выбрать WAV…").clicked()
                && let Some(file) = rfd::FileDialog::new()
                    .add_filter("WAV", &["wav"])
                    .pick_file()
            {
                self.input = Some(file)
            }
            if self.input.is_some() && ui.button("Брать из семплера").clicked() {
                self.input = None
            }
            ui.label("Отдельные WAV для вокала, ударных, баса и остальных инструментов.");
        } else if m.native_rust() {
            ui.label("Мелодия на один такт");
            ui.label(
                RichText::new(format!(
                    "4/4   ·   {:.1} BPM   ·   WAV + ноты ABC",
                    sampler.rack.bpm()
                ))
                .color(MUTED),
            );
        } else {
            ui.label("Описание");
            ui.add(
                egui::TextEdit::multiline(&mut self.prompt)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY)
                    .hint_text("Warm piano, deep bass, broken beat…"),
            );
            if m.vocals() {
                ui.label("Текст песни");
                ui.add(
                    egui::TextEdit::multiline(&mut self.lyrics)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .hint_text("Пусто для инструментала"),
                );
            }
            ui.horizontal(|ui| {
                ui.label("Длительность");
                ui.add(egui::Slider::new(&mut self.seconds, 1..=m.max_seconds()).suffix(" с"));
            });
        }
        if !m.separation() {
            ui.horizontal(|ui| {
                ui.label("Seed");
                ui.add(egui::DragValue::new(&mut self.seed));
                if ui.button("Новый").clicked() {
                    self.seed = self.seed.wrapping_mul(1664525).wrapping_add(1013904223);
                }
            });
        }
        if !m.native_rust() {
            ui.horizontal(|ui| {
                ui.label("Вычисления");
                ui.selectable_value(&mut self.cpu, false, "Авто");
                ui.selectable_value(&mut self.cpu, true, "CPU");
            });
        }
        let req = Request {
            id: m.id.into(),
            prompt: if m.native_rust() || m.separation() {
                String::new()
            } else {
                self.prompt.clone()
            },
            lyrics: if m.vocals() {
                self.lyrics.clone()
            } else {
                String::new()
            },
            seed: self.seed,
            bpm: sampler.rack.bpm(),
            seconds: self.seconds,
            cpu: self.cpu,
            input: if m.separation() {
                self.input.clone().or_else(|| sampler.source.clone())
            } else {
                None
            },
        };
        let validation = req.validate();
        let label = if m.separation() {
            "Разделить на стемы"
        } else if m.native_rust() {
            "Создать мелодию"
        } else {
            "Сгенерировать WAV"
        };
        if ui
            .add_enabled(
                ready && installed && validation.is_ok(),
                button(label, ui.available_width(), true),
            )
            .on_disabled_hover_text(if !installed {
                "Сначала загрузите веса".into()
            } else {
                validation
                    .err()
                    .map_or_else(|| "Установите audio.cpp".into(), |e| e.to_string())
            })
            .clicked()
        {
            self.start(Some(req), None);
        }
        if let Some(err) = &self.error {
            ui.colored_label(egui::Color32::LIGHT_RED, err);
        }
        if !self.output.files.is_empty() {
            ui.separator();
            ui.colored_label(MINT, "Готово   ·   WAV в библиотеке");
            for path in &self.output.files {
                if ui
                    .button(path.file_name().unwrap().to_string_lossy())
                    .clicked()
                    && sampler.loading.is_none()
                {
                    sampler.load(Some(path.clone()));
                }
            }
        }
        if let Some(abc) = &self.output.abc {
            ui.monospace(abc);
            if ui.button("Копировать ABC").clicked() {
                ui.ctx().copy_text(abc.clone())
            }
            if ui
                .add_enabled(
                    sampler.rack.selected_channel().is_some(),
                    egui::Button::new("Заменить ноты в Piano Roll"),
                )
                .on_hover_text("Выбранный канал · отмена по Ctrl+Z")
                .clicked()
            {
                match sampler.rack.apply_abc(abc, &mut sampler.engine) {
                    Ok(_) => {
                        sampler.editor_tab = EditorTab::PianoRoll;
                        sampler.rack.piano_mut().import_open = false;
                        sampler.error = None;
                    }
                    Err(e) => sampler.error = Some(e),
                }
            }
        }
    }
    fn import_file(&mut self) {
        if let Some(p) = rfd::FileDialog::new()
            .add_filter(
                "Веса",
                &[if self.model.native_rust() {
                    "f32"
                } else {
                    "gguf"
                }],
            )
            .pick_file()
        {
            self.start(None, Some(p));
        }
    }
}
