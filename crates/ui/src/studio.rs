use super::{BG, INK, MINT, MUTED, Sampler, agents::Agents, flash::FlashPanel};
use anyhow::{Context, Result, ensure};
use eframe::egui::{self, RichText, Ui};
use serde_json::{Value, json};
use std::path::PathBuf;
use studio_control::{Command, Remote};

pub struct Studio {
    sampler: Sampler,
    flash: FlashPanel,
    agents: Agents,
    show_agents: bool,
    remote: Option<Remote>,
    library: Vec<String>,
    notice: Option<String>,
}

impl Studio {
    pub fn new(source: Option<PathBuf>, control: bool) -> Self {
        let mut sampler = Sampler {
            source,
            ..Default::default()
        };
        sampler.connect();
        let mut studio = Self {
            sampler,
            flash: FlashPanel::default(),
            agents: Agents::default(),
            show_agents: false,
            remote: None,
            library: Vec::new(),
            notice: None,
        };
        studio.refresh();
        if control {
            studio.enable();
        }
        studio
    }

    fn enable(&mut self) {
        match Remote::enable() {
            Ok(remote) => {
                self.remote = Some(remote);
                self.notice = None;
            }
            Err(err) => self.notice = Some(err.to_string()),
        }
    }

    fn refresh(&mut self) {
        match library() {
            Ok(library) => self.library = library,
            Err(e) => self.notice = Some(e.to_string()),
        }
    }

    fn dispatch(&mut self, command: Command) -> Result<Value> {
        let s = &mut self.sampler;
        let engine = s.engine.as_ref().filter(|e| !e.failed());
        match command {
            Command::Status => {
                return Ok(json!({
                    "audio": engine.map(|e| {
                        let loop_position = e.loop_position();
                        json!({"rate":e.sample_rate(), "channels":e.channels(),
                            "position":e.position(),
                            "playing":e.position()>0 || loop_position.is_some(),
                            "loop_position":loop_position, "looping":loop_position.is_some(),
                            "xruns":e.xruns()})
                    }),
                    "loading": s.loading.is_some(), "error":s.error,
                    "clip":s.wave.as_ref().map(|_| s.source.as_ref().and_then(|p| p.file_name())
                        .and_then(|n| n.to_str()).unwrap_or("Orbit.wav")),
                    "flash":self.flash.status(),
                }));
            }
            Command::Clips => {
                self.library = library()?;
                return Ok(json!({"clips":self.library}));
            }
            Command::Open { name } => {
                ensure!(engine.is_some(), "Нет аудиовыхода");
                ensure!(s.loading.is_none(), "Идёт загрузка WAV");
                let path = studio_control::home()?.join("audio").join(&name);
                ensure!(
                    self.library.contains(&name) && path.symlink_metadata()?.is_file(),
                    "Выберите WAV из daw_clips"
                );
                s.load(Some(path));
            }
            Command::Play | Command::Stop => {
                ensure!(s.wave.is_some(), "Семпл не загружен");
                let out = s
                    .engine
                    .as_mut()
                    .filter(|e| !e.failed())
                    .context("Нет аудиовыхода")?;
                if matches!(command, Command::Play) {
                    ensure!(s.loading.is_none(), "Идёт загрузка WAV");
                    out.trigger()?;
                } else {
                    out.stop()?;
                    // Global Stop (MCP/CLI) also stops the loop in the engine;
                    // mirror that in the sequencer state shown by the window.
                    s.sequencer.stop_without_command();
                }
            }
            Command::Check => self.flash.submit(None, false)?,
            Command::Generate(req) => self.flash.submit(Some(req), false)?,
            Command::Cancel => self.flash.cancel()?,
        }
        Ok(json!({"accepted":true}))
    }

    fn update(&mut self) {
        self.sampler.poll();
        if let Some(path) = self.flash.poll() {
            self.refresh();
            // Never interrupt a playing or currently loading clip for an AI
            // result. A locally active loop matters while its start command is
            // still waiting for the first callback to publish `loop_position`.
            if self.sampler.loading.is_none()
                && !self.sampler.sequencer.is_active()
                && self.sampler.engine.as_ref().is_some_and(|e| {
                    !e.failed() && e.position() == 0 && e.loop_position().is_none()
                })
            {
                self.sampler.load(Some(path));
            } else {
                self.notice =
                    Some("Новый WAV в библиотеке. Выберите его для прослушивания.".into());
            }
        }
        self.agents.poll();
        for _ in 0..8 {
            let Some(call) = self.remote.as_mut().and_then(|r| r.inbox.try_recv().ok()) else {
                break;
            };
            if !call.reply.is_closed() {
                let result = self.dispatch(call.command).map_err(|err| err.to_string());
                let _ = call.reply.send(result);
            }
        }
    }

    fn assistant(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing = egui::vec2(9., 10.);
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.show_agents, false, "  ACE Music  ");
            ui.selectable_value(&mut self.show_agents, true, "  MCP / CLI  ");
            if self.remote.is_some() {
                ui.label(RichText::new("Включено").small().color(MINT));
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().id_salt(self.show_agents).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if !self.show_agents {
                self.flash.show(ui);
                return;
            }
            let mut enabled = self.remote.is_some();
            if ui.checkbox(&mut enabled, "Разрешить управление DAW").changed() {
                if enabled { self.enable(); } else { self.remote = None; }
            }
            ui.label(RichText::new("Локальные клиенты получат доступ к воспроизведению, библиотеке и генерации.").color(MUTED));
            self.agents.show(ui, self.remote.is_some());
        });
    }

    fn clips(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Библиотека WAV").color(INK).size(18.));
            if ui.button("Обновить").clicked() {
                self.refresh();
            }
            if ui
                .button("Путь к папке")
                .on_hover_text("Скопировать путь")
                .clicked()
                && let Ok(dir) = studio_control::home()
            {
                ui.ctx().copy_text(dir.join("audio").display().to_string());
            }
            if ui.button("Демо").clicked() && self.sampler.loading.is_none() {
                self.sampler.load(None);
            }
        });
        if let Some(message) = &self.notice {
            ui.colored_label(MUTED, message);
        }
        if self.library.is_empty() {
            ui.colored_label(
                MUTED,
                "Здесь появятся треки ACE Music. Выберите трек, чтобы загрузить его в семплер.",
            );
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            for name in &self.library {
                let active = self
                    .sampler
                    .source
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .is_some_and(|n| n == name.as_str());
                if ui.selectable_label(active, name).clicked()
                    && let Ok(dir) = studio_control::home()
                    && self.sampler.loading.is_none()
                {
                    self.sampler.load(Some(dir.join("audio").join(name)));
                    self.notice = None;
                }
            }
        });
    }
}

impl eframe::App for Studio {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.update();
        ctx.request_repaint_after(std::time::Duration::from_millis(80));
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        egui::Panel::right("ai")
            .default_size(376.)
            .size_range(336.0..=(ui.available_width() - 638.).max(336.))
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(29, 34, 43))
                    .inner_margin(18),
            )
            .show(ui, |ui| self.assistant(ui));
        egui::Panel::bottom("library")
            .default_size(185.)
            .size_range(112.0..=(ui.available_height() - 388.).max(112.))
            .frame(egui::Frame::new().fill(BG).inner_margin(22))
            .show(ui, |ui| self.clips(ui));
        self.sampler.show(ui);
    }
}

fn library() -> Result<Vec<String>> {
    let dir = studio_control::home()?.join("audio");
    std::fs::create_dir_all(&dir)?;
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let file = entry?;
        if file.file_type()?.is_file()
            && let Ok(name) = file.file_name().into_string()
            && name.to_ascii_lowercase().ends_with(".wav")
        {
            files.push(name);
        }
    }
    files.sort();
    Ok(files)
}
