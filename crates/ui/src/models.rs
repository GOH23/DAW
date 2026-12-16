use crate::creation::{self, Batch, KINDS};
use crate::{ACCENT, EditorTab, MINT, MUTED, Sampler, button, panel_button};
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
use studio_control::{Create, Kind, Place};
use tokio::sync::mpsc;

enum Event {
    Take(u32, u32, Output),
    Finished(Result<()>),
}
struct Take {
    index: u32,
    seed: u32,
    output: Output,
}

struct Running {
    cancel: Arc<AtomicBool>,
    bytes: Arc<AtomicU64>,
    installing: bool,
    started: Instant,
    receiver: mpsc::UnboundedReceiver<Event>,
    index: Arc<AtomicU64>,
    stems: Arc<AtomicBool>,
    total: u32,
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
    results: Vec<Take>,
    id: u64,
    task: Kind,
    takes: u32,
    bars: u32,
    use_bars: bool,
    isolate: bool,
    bar: u32,
    pub place: Option<Place>,
    external: Option<(Request, u32, bool)>,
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
            results: Vec::new(),
            id: 0,
            task: Kind::Music,
            takes: 1,
            bars: 4,
            use_bars: true,
            isolate: false,
            bar: 1,
            place: None,
            external: None,
            error: None,
            cancelled: false,
            installed: Vec::new(),
            runtime: false,
        };
        panel.refresh();
        panel.model = creation::pick(panel.task, &panel.installed);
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
        let names = |out: &Output| {
            out.files
                .iter()
                .filter_map(|p| p.file_name()?.to_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let takes = self
            .results
            .iter()
            .map(|t| {
                serde_json::json!({
                    "index":t.index,"seed":t.seed,"files":names(&t.output),"abc":t.output.abc
                })
            })
            .collect::<Vec<_>>();
        let files = self
            .results
            .iter()
            .flat_map(|t| names(&t.output))
            .collect::<Vec<_>>();
        serde_json::json!({
            "selected": self.model.id, "installed": self.installed,
            "audio_cpp": self.runtime, "state": state, "files": files,
            "abc": self.results.first().and_then(|t|t.output.abc.as_ref()),
            "takes":takes,"id":self.id,"progress":self.progress(),
            "error": self.error.as_deref().map(|_|"Ошибка модели. Подробности в студии.")
        })
    }

    pub fn progress(&self) -> Option<String> {
        let r = self.running.as_ref()?;
        let label = if r.installing {
            "Установка"
        } else if r.stems.load(Relaxed) {
            "Вокал · HTDemucs"
        } else if r.bytes.load(Relaxed) == u64::MAX {
            "Рендер"
        } else {
            "Проверка весов"
        };
        Some(format!(
            "{label}   ·   {}/{}   ·   {} с",
            r.index.load(Relaxed),
            r.total,
            r.started.elapsed().as_secs()
        ))
    }

    pub fn create(&mut self, req: &Create, input: Option<PathBuf>, bpm: f64) -> Result<u64> {
        self.refresh();
        let batch = Batch::plan(req, &self.installed, input, bpm, self.cpu)?;
        let id = self.render_batch(batch, req.kind)?;
        if let Some((job, _, _)) = &mut self.external {
            // The form adds the task-specific description at submit time.
            job.prompt = req.prompt.clone().unwrap_or_default();
        }
        Ok(id)
    }

    pub fn cpu(&self) -> bool {
        self.cpu
    }

    pub fn render_remote(&mut self, job: Request) -> Result<u64> {
        let m = job.validate()?;
        let kind = if m.native_rust() {
            Kind::Melody
        } else if m.separation() {
            Kind::Stems
        } else if !job.lyrics.trim().is_empty() {
            Kind::Vocal
        } else if creation::models(Kind::Sample).contains(&m.id) {
            Kind::Sample
        } else {
            Kind::Music
        };
        self.render_batch(Batch::single(job), kind)
    }

    fn render_batch(&mut self, batch: Batch, kind: Kind) -> Result<u64> {
        ensure!(self.running.is_none(), "Уже выполняется задача модели");
        let model = batch.job.validate()?;
        self.refresh();
        ensure!(
            self.installed.contains(&model.id),
            "Сначала скачайте в студии модель {}",
            model.id
        );
        ensure!(
            model.native_rust() || self.runtime,
            "Требуется библиотека audio.cpp"
        );
        self.model = model;
        self.task = kind;
        self.seconds = self.seconds.min(model.max_seconds());
        let draft = (batch.job.clone(), batch.takes, batch.isolate);
        self.start(Some(batch), None);
        self.external = Some(draft);
        Ok(self.id)
    }

    pub fn cancel_task(&self) {
        if let Some(render) = &self.running {
            render.cancel.store(true, Relaxed);
        }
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

    fn start(&mut self, job: Option<Batch>, file: Option<PathBuf>) {
        if self.running.is_some() {
            return;
        }
        let model = self.model;
        let cancel = Arc::new(AtomicBool::new(false));
        let bytes = Arc::new(AtomicU64::new(0));
        let index = Arc::new(AtomicU64::new(1));
        let stems = Arc::new(AtomicBool::new(false));
        let (tx, receiver) = mpsc::unbounded_channel();
        self.error = None;
        self.cancelled = false;
        self.results.clear();
        self.external = None;
        self.id += 1;
        self.running = Some(Running {
            cancel: cancel.clone(),
            bytes: bytes.clone(),
            index: index.clone(),
            stems: stems.clone(),
            installing: job.is_none(),
            total: job.as_ref().map_or(1, |b| b.takes),
            started: Instant::now(),
            receiver,
        });
        tokio::task::spawn_blocking(move || {
            let report = |take: u32, split: bool, value: Option<u64>| {
                if cancel.load(Relaxed) {
                    bail!("Задача отменена")
                }
                index.store(take.into(), Relaxed);
                stems.store(split, Relaxed);
                bytes.store(value.unwrap_or(u64::MAX), Relaxed);
                Ok(())
            };
            let run = || -> Result<()> {
                let home = studio_control::home()?;
                if let Some(batch) = job {
                    batch.run(&home, report, |i, seed, output| {
                        tx.send(Event::Take(i, seed, output))
                            .map_err(|_| anyhow::anyhow!("Студия закрыта"))
                    })
                } else {
                    model.install(&home, file.as_deref(), &mut |n| report(1, false, Some(n)))?;
                    Ok(())
                }
            };
            let _ = tx.send(Event::Finished(run()));
        });
    }

    pub fn poll(&mut self) -> Option<Result<String, String>> {
        let r = self.running.as_mut()?;
        let result = match r.receiver.try_recv() {
            Ok(Event::Take(index, seed, output)) => {
                let name = output
                    .files
                    .first()?
                    .file_name()?
                    .to_string_lossy()
                    .to_string();
                if let Some(t) = self.results.last_mut().filter(|t| t.index == index) {
                    t.output.files.extend(output.files);
                } else {
                    self.results.push(Take {
                        index,
                        seed,
                        output,
                    });
                }
                return Some(Ok(format!("Дубль {index} · {name}")));
            }
            Ok(Event::Finished(v)) => v,
            Err(mpsc::error::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("Обработчик завершился без ответа")),
        };
        let installing = r.installing;
        self.cancelled = result.is_err() && r.cancel.load(Relaxed);
        self.running = None;
        self.refresh();
        match result {
            Ok(()) if installing => Some(Ok(format!("{} · веса установлены", self.model.name))),
            Ok(()) => Some(Ok(format!(
                "{} · готово дублей {}",
                self.model.name,
                self.results.len()
            ))),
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
        let old_task = self.task;
        ui.add_enabled_ui(idle, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4., 4.);
                ui.spacing_mut().button_padding.x = 5.;
                for (kind, label) in KINDS {
                    ui.selectable_value(&mut self.task, kind, label);
                }
            });
            if old_task != self.task {
                self.refresh();
                self.model = creation::pick(self.task, &self.installed);
                self.seconds = if self.task == Kind::Sample { 2 } else { 10 };
                self.use_bars = self.task != Kind::Sample;
                self.isolate = false;
            }
            egui::ComboBox::from_id_salt("native-weights")
                .width(ui.available_width())
                .height(330.)
                .selected_text(RichText::new(self.model.name).size(14.).strong())
                .show_ui(ui, |ui| {
                    for &m in MODELS
                        .iter()
                        .filter(|m| creation::models(self.task).contains(&m.id))
                    {
                        let label = if self.installed.contains(&m.id) {
                            RichText::new(format!("{}   ·   на диске", m.name)).color(MINT)
                        } else {
                            RichText::new(m.name)
                        };
                        ui.selectable_value(&mut self.model, m, label);
                    }
                });
        });
        if old != self.model || old_task != self.task {
            self.external = None;
            self.refresh();
            self.results.clear();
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
        if let Some((job, count, isolate)) = &self.external {
            ui.collapsing(format!("Запрос MCP / CLI  ·  #{}", self.id), |ui| {
                if !job.prompt.is_empty() {
                    ui.label(&job.prompt);
                }
                if !job.lyrics.is_empty() {
                    ui.label(&job.lyrics);
                }
                if let Some(file) = job.input.as_ref().and_then(|path| path.file_name()) {
                    ui.label(file.to_string_lossy());
                } else {
                    ui.label(format!("Дублей · {count}     Seed · {}", job.seed));
                }
                if !m.native_rust() && !m.separation() {
                    ui.label(format!("{} с  ·  {:.1} BPM", job.seconds, job.bpm));
                }
                if idle && ui.button("Перенести настройки в форму").clicked()
                {
                    self.prompt = job.prompt.clone();
                    self.lyrics = job.lyrics.clone();
                    self.seconds = job.seconds.clamp(1, m.max_seconds());
                    self.use_bars = false;
                    self.seed = job.seed;
                    self.input = job.input.clone();
                    self.takes = *count;
                    self.isolate = *isolate;
                }
            });
        }
        if let Some(r) = &self.running {
            let n = r.bytes.load(Relaxed);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(self.progress().unwrap());
            });
            if n != u64::MAX {
                let total = if r.stems.load(Relaxed) {
                    native_audio::find("demucs").unwrap().size
                } else {
                    m.size
                };
                ui.add(egui::ProgressBar::new(n as f32 / total as f32).show_percentage());
            }
            if r.cancel.load(Relaxed) {
                ui.label("Отмена…");
            } else if ui.button("Отменить").clicked() {
                r.cancel.store(true, Relaxed);
            }
            self.show_results(ui, sampler);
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
            let (label, hint) = match self.task {
                Kind::Vocal => (
                    "Характер голоса и стиль",
                    "Soft alto, airy harmonies, intimate soul…",
                ),
                Kind::Sample => (
                    "Звук и фактура",
                    "Dry snare hit, short tail, tape saturation…",
                ),
                _ => ("Описание музыки", "Warm piano, deep bass, broken beat…"),
            };
            ui.label(label);
            ui.add(
                egui::TextEdit::multiline(&mut self.prompt)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text(hint),
            );
            if self.task == Kind::Vocal {
                ui.label("Текст песни");
                ui.add(
                    egui::TextEdit::multiline(&mut self.lyrics)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .hint_text("[Verse]\nСлова куплета…\n[Chorus]"),
                );
                ui.checkbox(&mut self.isolate, "Выделить вокал · HTDemucs");
            }
            if self.task != Kind::Sample {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.use_bars, true, "Такты");
                    ui.selectable_value(&mut self.use_bars, false, "Секунды");
                    ui.colored_label(MUTED, format!("{:.1} BPM", sampler.rack.bpm()));
                });
            }
            ui.horizontal(|ui| {
                if self.use_bars && self.task != Kind::Sample {
                    ui.label("Тактов");
                    ui.add(egui::DragValue::new(&mut self.bars).range(1..=128));
                    let sec = (self.bars as f64 * 240. / sampler.rack.bpm()).round();
                    ui.colored_label(MUTED, format!("≈ {sec:.0} с"));
                } else {
                    ui.label("Длина");
                    ui.add(egui::Slider::new(&mut self.seconds, 1..=m.max_seconds()).suffix(" с"));
                }
            });
        }
        if !m.separation() {
            ui.horizontal_wrapped(|ui| {
                ui.label("Дубли");
                ui.add(egui::DragValue::new(&mut self.takes).range(1..=4));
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
        let timed = !m.separation() && !m.native_rust();
        let bars = timed && self.task != Kind::Sample && self.use_bars;
        let req = Create {
            kind: self.task,
            model: Some(m.id.into()),
            prompt: timed.then(|| self.prompt.clone()),
            lyrics: (self.task == Kind::Vocal).then(|| self.lyrics.clone()),
            clip: None,
            seed: (!m.separation()).then_some(self.seed),
            seconds: (timed && !bars).then_some(self.seconds),
            bars: bars.then_some(self.bars),
            takes: (!m.separation()).then_some(self.takes),
            isolate: self.task == Kind::Vocal && self.isolate,
        };
        let input = if m.separation() {
            self.input.clone().or_else(|| sampler.source.clone())
        } else {
            None
        };
        let validation = Batch::plan(&req, &self.installed, input, sampler.rack.bpm(), self.cpu);
        let label = if m.separation() {
            "Разделить на стемы"
        } else if m.native_rust() {
            "Создать мелодию"
        } else if self.task == Kind::Vocal {
            "Создать вокал"
        } else if self.task == Kind::Sample {
            "Создать семпл"
        } else {
            "Создать музыку"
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
                    .as_ref()
                    .err()
                    .map_or_else(|| "Установите audio.cpp".into(), |e| e.to_string())
            })
            .clicked()
            && let Ok(batch) = validation
        {
            self.start(Some(batch), None);
        }
        if let Some(err) = &self.error {
            ui.colored_label(egui::Color32::LIGHT_RED, err);
        }
        self.show_results(ui, sampler);
    }
    fn show_results(&mut self, ui: &mut Ui, sampler: &mut Sampler) {
        if !self.results.is_empty() {
            ui.separator();
            ui.horizontal(|ui| {
                ui.colored_label(MINT, "В Playlist");
                ui.label("Такт");
                ui.add(egui::DragValue::new(&mut self.bar).range(1..=1024));
            });
        }
        for take in &self.results {
            ui.colored_label(
                MUTED,
                format!("Дубль {}   ·   Seed {}", take.index, take.seed),
            );
            for path in &take.output.files {
                let name = path.file_name().unwrap().to_string_lossy();
                ui.horizontal(|ui| {
                    let vocal = name.ends_with("-vocals.wav");
                    let label = if vocal { "Вокал" } else { &name };
                    if ui
                        .add_sized(
                            [ui.available_width() - 51., 28.],
                            egui::Button::new(label).truncate(),
                        )
                        .on_hover_text(format!("Загрузить в семплер · {name}"))
                        .clicked()
                        && sampler.loading.is_none()
                    {
                        sampler.load(Some(path.clone()));
                    }
                    if ui
                        .button("+")
                        .on_hover_text("Добавить на новую дорожку Playlist")
                        .clicked()
                    {
                        self.place = Some(Place {
                            name: Some(name.into_owned()),
                            bar: self.bar,
                            beat: None,
                            tick: None,
                            lane: None,
                            pattern: None,
                            gain_db: None,
                            insert: None,
                        });
                    }
                });
            }
            if let Some(abc) = &take.output.abc {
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
