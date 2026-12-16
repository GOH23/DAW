use super::{INK, MINT, MUTED, button};
use ai_bridge::flash::{DEFAULT_PORT, Flash, Progress, Request};
use anyhow::{Context, Result, ensure};
use eframe::egui::{self, RichText, Ui};
use serde_json::{Value, json};
use std::path::PathBuf;
use tokio::sync::{oneshot, watch};

enum Outcome {
    Ready(String),
    Wav(PathBuf),
    Cancelled,
}

struct Job {
    update: watch::Receiver<Progress>,
    reply: oneshot::Receiver<Result<Outcome>>,
    cancel: Option<oneshot::Sender<()>>,
}

pub struct FlashPanel {
    form: Request,
    port: u16,
    job: Option<Job>,
    progress: Progress,
    state: &'static str,
    message: String,
    last_clip: Option<String>,
}

impl Default for FlashPanel {
    fn default() -> Self {
        Self {
            form: Request {
                caption: String::new(),
                lyrics: String::new(),
                duration: 30,
                bpm: Some(120),
                seed: None,
                score: String::new(),
            },
            port: std::env::var("DAW_ACE_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_PORT),
            progress: Progress::default(),
            job: None,
            state: "idle",
            message: "Подключите локальный сервис ACE Music".into(),
            last_clip: None,
        }
    }
}

impl FlashPanel {
    pub fn output(&self) -> Option<&str> {
        self.last_clip.as_deref()
    }
    pub fn can_cancel(&self) -> bool {
        self.job.as_ref().is_some_and(|j| j.cancel.is_some())
    }
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }
    pub fn status(&self) -> Value {
        json!({"model": ai_bridge::flash::MODEL, "port":self.port, "state":self.state,
            "message": self.message, "progress": self.progress, "output": self.last_clip})
    }

    pub fn submit(&mut self, request: Option<Request>, launch: bool) -> Result<()> {
        ensure!(self.job.is_none(), "ACE Music уже выполняет задачу");
        if let Some(req) = &request {
            req.validate()?;
        }
        let audio = studio_control::home()?.join("audio");
        let port = self.port;
        let (tx, reply) = oneshot::channel();
        let (progress_tx, update) = watch::channel(Progress::default());
        let (cancel, stop) = oneshot::channel();
        let generating = request.is_some();
        if let Some(req) = &request {
            self.form = req.clone();
        }
        self.state = if generating { "generating" } else { "checking" };
        self.message = if launch {
            "Запуск acemusic…"
        } else {
            "Подключение…"
        }
        .into();
        self.progress = Progress::default();
        self.last_clip = None;
        self.job = Some(Job {
            update,
            reply,
            cancel: generating.then_some(cancel),
        });
        tokio::spawn(async move {
            let result = async {
                if launch {
                    let output = tokio::process::Command::new("acemusic")
                        .args([
                            "service",
                            "start",
                            "--model",
                            "flash",
                            "--port",
                            &port.to_string(),
                        ])
                        .kill_on_drop(true)
                        .output()
                        .await
                        .context("Установите acemusic и добавьте его в PATH")?;
                    ensure!(
                        output.status.success(),
                        "acemusic · {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    );
                }
                let service = Flash::new(port)?;
                let Some(req) = request else {
                    return service.check().await.map(Outcome::Ready);
                };
                let result = service
                    .generate(&req, &audio, stop, |progress| {
                        let _ = progress_tx.send(progress);
                    })
                    .await?;
                Ok(result.map_or(Outcome::Cancelled, Outcome::Wav))
            }
            .await;
            let _ = tx.send(result);
        });
        Ok(())
    }

    pub fn cancel(&mut self) -> Result<()> {
        let signal = self
            .job
            .as_mut()
            .and_then(|j| j.cancel.take())
            .context("Нет активной генерации")?;
        signal
            .send(())
            .map_err(|_| anyhow::anyhow!("Задача уже завершена"))?;
        self.state = "cancelling";
        self.message = "Остановка…".into();
        Ok(())
    }

    pub fn poll(&mut self) -> Option<PathBuf> {
        let job = self.job.as_mut()?;
        if job.update.has_changed().unwrap_or(true) {
            self.progress = job.update.borrow_and_update().clone();
            if self.state == "generating" {
                self.message = match self.progress.stage.as_str() {
                    "created" | "queued" => "В очереди",
                    "first_window" => "Первый фрагмент",
                    "music" => "Музыкальные токены",
                    "dit" => "Синтез аудио",
                    "wav" => "Загрузка WAV",
                    _ => "Генерация",
                }
                .into();
            }
        }
        let result = match job.reply.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("Соединение с задачей прервано")),
        };
        self.progress = job.update.borrow().clone();
        self.job = None;
        match result {
            Ok(Outcome::Wav(path)) => {
                self.last_clip = path.file_name().map(|s| s.to_string_lossy().into_owned());
                self.state = "complete";
                self.message = format!(
                    "WAV сохранён · seed {}",
                    self.progress
                        .seed
                        .map_or_else(|| "—".into(), |n| n.to_string())
                );
                return Some(path);
            }
            Ok(Outcome::Ready(info)) => {
                self.state = "ready";
                self.message = info;
            }
            Ok(Outcome::Cancelled) => {
                self.state = "cancelled";
                self.message = "Генерация остановлена".into();
            }
            Err(error) => {
                self.state = "failed";
                self.message = format!("{error:#}");
            }
        }
        None
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let idle = self.job.is_none();
        ui.label(RichText::new("ACE Music V1 Flash").size(21.).color(INK));
        ui.label(RichText::new("Локальная генерация   /   48 кГц   /   Стерео").color(MUTED));
        ui.add_space(6.);
        ui.add_enabled_ui(idle, |ui| {
            ui.label("Описание музыки");
            ui.add(
                egui::TextEdit::multiline(&mut self.form.caption)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("Жанр, настроение, инструменты, вокал…"),
            );
            ui.label("Текст песни");
            ui.add(
                egui::TextEdit::multiline(&mut self.form.lyrics)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY)
                    .hint_text("Оставьте пустым для инструментала"),
            );
            ui.horizontal(|ui| {
                ui.label("Длина");
                ui.add(
                    egui::DragValue::new(&mut self.form.duration)
                        .range(1..=600)
                        .suffix(" с"),
                );
                let mut tempo = self.form.bpm.is_some();
                if ui.checkbox(&mut tempo, "BPM").changed() {
                    self.form.bpm = tempo.then_some(120);
                }
                if let Some(bpm) = &mut self.form.bpm {
                    ui.add(egui::DragValue::new(bpm).range(1..=300));
                }
            });
            ui.horizontal(|ui| {
                let mut fixed = self.form.seed.is_some();
                if ui.checkbox(&mut fixed, "Задать seed").changed() {
                    self.form.seed = fixed.then_some(42);
                }
                if let Some(seed) = &mut self.form.seed {
                    ui.add(egui::DragValue::new(seed));
                }
            });
            ui.collapsing("Своя партитура ABC", |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut self.form.score)
                        .code_editor()
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
            });
        });
        if idle {
            let valid = self.form.validate();
            if ui
                .add_enabled(
                    valid.is_ok(),
                    button("Сгенерировать WAV", ui.available_width(), true),
                )
                .on_disabled_hover_text(valid.err().map(|e| e.to_string()).unwrap_or_default())
                .clicked()
            {
                let result = self.submit(Some(self.form.clone()), false);
                self.display_error(result);
            }
        } else {
            if let Some(value) = self.progress.fraction {
                ui.add(egui::ProgressBar::new(value).show_percentage());
            } else {
                ui.spinner();
            }
            if self.state == "generating" && ui.button("Отменить генерацию").clicked()
            {
                let result = self.cancel();
                self.display_error(result);
            }
        }
        let color = match self.state {
            "failed" => egui::Color32::LIGHT_RED,
            "ready" | "complete" => MINT,
            _ => MUTED,
        };
        ui.label(RichText::new(&self.message).color(color));
        ui.separator();
        ui.add_enabled_ui(idle, |ui| {
            ui.horizontal(|ui| {
                ui.label("127.0.0.1");
                ui.add(egui::DragValue::new(&mut self.port).range(1..=65535));
                if ui.button("Проверить").clicked() {
                    let result = self.submit(None, false);
                    self.display_error(result);
                }
            });
            if ui
                .button("Запустить сервис")
                .on_hover_text("acemusic service start --model flash")
                .clicked()
            {
                let result = self.submit(None, true);
                self.display_error(result);
            }
        });
        ui.collapsing("Первый запуск Flash", |ui| {
            ui.label("Установите официальный acemusic, добавьте его в PATH и загрузите веса для этого компьютера. Затем запустите сервис.");
            if ui.button("Скопировать команду загрузки").clicked() {
                ui.ctx().copy_text("acemusic download --model flash --source huggingface".into());
            }
            if ui.button("Скопировать ссылку на установку").clicked() {
                ui.ctx().copy_text("https://github.com/ACE-Music/ACE-Music-V1-Flash/blob/main/docs/INSTALL.md".into());
            }
        });
    }

    fn display_error(&mut self, result: Result<()>) {
        if let Err(e) = result {
            self.message = e.to_string();
            self.state = "failed";
        }
    }
}
