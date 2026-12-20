//! Single writer for project files, background loads, recovery and local recording.
use crate::{
    ChannelRack, EditorTab, MINT, MUTED, Sampler, export,
    rack::session::{Header, Session},
};
use anyhow::{Context, Result, ensure};
use audio_engine::input::Recorder;
use eframe::egui::{self, RichText, Ui};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use studio_control::{OutputKind, ProjectAction};
use tokio::sync::oneshot;

enum Finished {
    Open(
        Box<ChannelRack>,
        Option<PathBuf>,
        Option<studio_control::Genre>,
        Option<Value>,
    ),
    Save(Box<Header>, PathBuf, bool),
    Output(Value, PathBuf),
}
enum NewProject {
    Beat(crate::rack::genre::Recipe, studio_control::Genre),
    Song(Box<crate::rack::song::Plan>, bool),
    Brief(studio_control::Song, String),
}
pub struct Files {
    writer: crate::songwriter::Writer,
    genres: crate::genres::Browser,
    pub opened_genre: Option<studio_control::Genre>,
    path: Option<PathBuf>,
    last_output: Option<PathBuf>,
    clean: Option<Header>,
    recovered: Option<Header>,
    recovery: Option<PathBuf>,
    pending: Option<oneshot::Receiver<Result<Finished>>>,
    pub opening: bool,
    id: u64,
    pub status: Value,
    job_status: Value,
    cancel: Option<export::Cancel>,
    song_progress: Option<std::sync::mpsc::Receiver<(usize, usize)>>,
    next_auto: Instant,
    pub closing: bool,
    pub recorder: Option<Recorder>,
    recorded: Option<PathBuf>,
    message: String,
    error: bool,
}
impl Default for Files {
    fn default() -> Self {
        Self {
            genres: Default::default(),
            writer: Default::default(),
            opened_genre: None,
            path: None,
            last_output: None,
            clean: None,
            recovered: None,
            recovery: None,
            pending: None,
            opening: false,
            id: 0,
            job_status: Value::Null,
            cancel: None,
            song_progress: None,
            status: json!({"state":"idle","id":0}),
            next_auto: Instant::now() + Duration::from_secs(30),
            closing: false,
            recorder: None,
            recorded: None,
            message: String::new(),
            error: false,
        }
    }
}
fn home(group: &str) -> Result<PathBuf> {
    let d = studio_control::home()?.join(group);
    std::fs::create_dir_all(&d)?;
    Ok(d)
}
fn fresh(group: &str, ext: &str) -> Result<PathBuf> {
    Ok(home(group)?.join(format!(
        "Studio-{}-{}.{ext}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
        std::process::id()
    )))
}
fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}
impl Sampler {
    pub fn rate(&self) -> u32 {
        self.engine.as_ref().map_or(48000, |e| e.sample_rate())
    }
    pub fn mount(&mut self, rack: ChannelRack) -> Result<()> {
        let preview = rack.preview();
        if let Some(e) = self.engine.as_mut().filter(|e| !e.failed()) {
            e.stop()?;
            e.set_rack(rack.engine_rack()?)?;
            if let Some((_, clip, _)) = &preview {
                e.install(clip.clone())?;
            }
        }
        self.project_epoch += 1;
        self.voice.reset();
        self.rack = rack;
        self.starter = false;
        self.loading = None;
        self.source = None;
        self.embedded_name = preview.as_ref().map(|x| x.0.clone());
        (self.current_clip, self.wave) = preview.map(|(_, c, w)| (c, w)).unzip();
        self.desk = Default::default();
        self.timeline = Default::default();
        self.editor_tab = EditorTab::Playlist;
        self.error = None;
        Ok(())
    }
}
impl Files {
    fn start(
        &mut self,
        action: &str,
        task: impl FnOnce() -> Result<Finished> + Send + 'static,
    ) -> Result<Value> {
        ensure!(self.pending.is_none(), "Дождитесь работы с проектом");
        self.id += 1;
        self.job_status = json!({"id":self.id,"action":action,"state":"running"});
        self.message = format!("{action}…");
        self.error = false;
        let (tx, rx) = oneshot::channel();
        self.pending = Some(rx);
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(task());
        });
        Ok(json!({"accepted":true,"id":self.id}))
    }
    pub fn genre(&mut self, s: &Sampler, req: studio_control::GenreProject) -> Result<Value> {
        let recipe = crate::rack::genre::Recipe::new(req.beat)?;
        self.generate(
            s,
            req.create,
            req.open,
            NewProject::Beat(recipe, req.beat.genre),
        )
    }
    pub fn song(&mut self, s: &Sampler, req: studio_control::SongProject) -> Result<Value> {
        let mut song = req.song;
        ensure!(
            !req.reuse_vocals
                || (song.voice.is_some() && song.lyrics.is_some() && song.brief.is_none()),
            "Для использования дублей нужны язык и совпадающая партитура"
        );
        let new = if let Some(brief) = song.brief.take() {
            ensure!(
                song.lyrics.is_none()
                    && song.voice.is_some()
                    && !brief.trim().is_empty()
                    && brief.len() <= 8192,
                "Для описания нужен язык вокала, без готового текста"
            );
            crate::rack::song::Plan::new(song.clone())?;
            NewProject::Brief(song, brief)
        } else {
            ensure!(
                !req.create || song.voice.is_none() || song.lyrics.is_some(),
                "Передайте текст или описание песни"
            );
            NewProject::Song(
                Box::new(crate::rack::song::Plan::new(song)?),
                req.reuse_vocals,
            )
        };
        self.generate(s, req.create, req.open, new)
    }
    fn generate(
        &mut self,
        s: &Sampler,
        create: bool,
        open: bool,
        project: NewProject,
    ) -> Result<Value> {
        ensure!(!open || create, "Для открытия укажите create");
        let (preview, genre, action) = match &project {
            NewProject::Beat(recipe, g) => (recipe.preview(), Some(*g), "Жанры"),
            NewProject::Song(plan, reuse) => {
                let mut preview = plan.preview();
                preview["reuse_vocals"] = json!(reuse);
                (preview, None, "Песня")
            }
            NewProject::Brief(song, _) => (
                json!({"name":song.style.name(),"style":song.style,"voice":song.voice,
                "local_writer":true,"deferred_until_create":true}),
                None,
                "Песня · ИИ",
            ),
        };
        let mut report = preview.clone();
        if !create {
            return Ok(preview);
        }
        ensure!(
            !self.opening && !self.closing && self.pending.is_none(),
            "Дождитесь работы с проектом"
        );
        let mut backup = None;
        if open {
            s.voice_ready()?;
            crate::placement::ready(s)?;
            ensure!(
                self.recorder.is_none() && s.loading.is_none(),
                "Завершите запись или загрузку"
            );
            let previous = s.rack.session();
            if self.changed(&previous.header) && self.clean.is_some() {
                backup = Some((previous, self.recovery_path()?));
            }
        }
        let prior = if matches!(project, NewProject::Song(_, true)) {
            s.voice_ready()?;
            Some(s.rack.session())
        } else {
            None
        };
        let rate = s.rate();
        let mut path = fresh("projects", "daw")?;
        path.set_file_name(format!(
            "{}-{}",
            preview["name"].as_str().unwrap_or(action),
            name(&path)
        ));
        let stop = export::Cancel::default();
        let token = stop.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut ticket = self.start(action, move || {
            let progress = |current, total| {
                ensure!(!token.cancelled(), "Создание песни отменено");
                let _ = tx.send((current, total));
                Ok(())
            };
            let from_brief = matches!(project, NewProject::Brief(..));
            let rack = match project {
                NewProject::Beat(recipe, _) => recipe.build(rate)?,
                NewProject::Song(plan, _) => {
                    let source = prior.map(Session::restore).transpose()?;
                    plan.assemble(rate, source.as_ref(), progress)?
                }
                NewProject::Brief(mut song, brief) => {
                    song.lyrics = Some(crate::rack::song::write(&song, &brief, || {
                        token.cancelled()
                    })?);
                    let plan = crate::rack::song::Plan::new(song)?;
                    report = plan.preview();
                    plan.render(rate, progress)?
                }
            };
            ensure!(!token.cancelled(), "Создание песни отменено");
            if let Some((old, file)) = backup {
                old.save(&file, true)?;
            }
            rack.session().save(&path, false)?;
            if open {
                Ok(Finished::Open(
                    Box::new(rack),
                    Some(path),
                    genre,
                    from_brief.then_some(report),
                ))
            } else {
                Ok(Finished::Output(report, path))
            }
        })?;
        if genre.is_none() {
            self.cancel = Some(stop);
            self.song_progress = Some(rx);
        }
        self.opening = open;
        self.status = self.job_status.clone();
        ticket["plan"] = preview;
        Ok(ticket)
    }
    pub fn remote(&mut self, s: &Sampler, req: ProjectAction) -> Result<Value> {
        s.voice_ready()?;
        ensure!(
            !self.closing && !self.opening,
            "Закрытие или загрузка проекта"
        );
        ensure!(
            !req.pattern || !matches!(req.action, OutputKind::Save | OutputKind::Stems),
            "Для этого действия не нужен Pattern"
        );
        let save = req.action == OutputKind::Save;
        let path = fresh(
            if save { "projects" } else { "exports" },
            req.action.extension(),
        )?;
        let snap = s.rack.session();
        let stop = export::Cancel::default();
        let token = stop.clone();
        let ticket = self.start("Копия MCP", move || {
            let report = export::render(&snap, &path, req.action, !req.pattern, false, &token)?;
            Ok(Finished::Output(report, path))
        })?;
        if !save {
            self.cancel = Some(stop);
        }
        self.status = self.job_status.clone();
        Ok(ticket)
    }
    fn recovery_path(&mut self) -> Result<PathBuf> {
        if self.recovery.is_none() {
            self.recovery = Some(fresh("recovery", "daw")?);
        }
        Ok(self.recovery.clone().unwrap())
    }
    fn changed(&self, h: &Header) -> bool {
        self.clean.as_ref() != Some(h) && self.recovered.as_ref() != Some(h)
    }
    pub fn open(&mut self, s: &Sampler, path: Option<PathBuf>, recovery: bool) -> Result<()> {
        s.voice_ready()?;
        ensure!(self.recorder.is_none(), "Сначала завершите запись");
        let rate = s.rate();
        let before = s.rack.session();
        let backup = if self.clean.is_some() && self.changed(&before.header) {
            Some(self.recovery_path()?)
        } else {
            None
        };
        self.start("Открытие", move || {
            let next = if let Some(file) = &path {
                Session::load(file, Some(rate))?.restore()?
            } else {
                ChannelRack::default()
            };
            if let Some(file) = backup {
                before.save(&file, true)?;
            }
            Ok(Finished::Open(
                Box::new(next),
                if recovery { None } else { path },
                None,
                None,
            ))
        })?;
        self.opening = true;
        Ok(())
    }
    fn save(&mut self, s: &Sampler, ask: bool, auto: bool) -> Result<()> {
        if !auto {
            s.voice_ready()?;
        }
        let snap = s.rack.session();
        let path = if auto {
            if !self.changed(&snap.header) {
                return Ok(());
            }
            self.recovery_path()?
        } else if let Some(path) = self.path.clone().filter(|_| !ask) {
            path
        } else {
            let Some(mut file) = rfd::FileDialog::new()
                .set_file_name("Studio.daw")
                .add_filter("DAW", &["daw"])
                .save_file()
            else {
                return Ok(());
            };
            if file.extension().is_none() {
                file.set_extension("daw");
                ensure!(!file.exists(), "Такой файл уже существует");
            }
            ensure!(
                file.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("daw")),
                "Укажите расширение .daw"
            );
            file
        };
        self.start(
            if auto {
                "Автосохранение"
            } else {
                "Сохранение"
            },
            move || {
                snap.save(&path, true)?;
                Ok(Finished::Save(Box::new(snap.header), path, auto))
            },
        )?;
        Ok(())
    }
    fn export(&mut self, s: &Sampler, kind: OutputKind) -> Result<()> {
        s.voice_ready()?;
        let session = s.rack.session();
        let ext = kind.extension();
        let path = if kind == OutputKind::Stems {
            let Some(dir) = rfd::FileDialog::new().pick_folder() else {
                return Ok(());
            };
            dir.join(name(&fresh("exports", "stems")?))
        } else {
            let Some(mut file) = rfd::FileDialog::new()
                .add_filter(ext, &[ext])
                .set_file_name(format!("Mix.{ext}"))
                .save_file()
            else {
                return Ok(());
            };
            if file.extension().is_none() {
                file.set_extension(ext);
                ensure!(!file.exists(), "Такой файл уже существует");
            }
            ensure!(
                file.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(ext)),
                "Ожидалось расширение .{ext}"
            );
            file
        };
        let stop = export::Cancel::default();
        let token = stop.clone();
        self.start("Экспорт", move || {
            let report = export::render(&session, &path, kind, session.song(), true, &token)?;
            Ok(Finished::Output(report, path))
        })?;
        self.cancel = Some(stop);
        Ok(())
    }
    fn finish(&mut self, s: &mut Sampler, result: Finished) -> Result<()> {
        let path = match result {
            Finished::Open(r, path, genre, report) => {
                s.mount(*r)?;
                if let Some(report) = report {
                    self.writer.remember(&report);
                    self.job_status["report"] = report;
                }
                self.opened_genre = genre;
                self.path = path;
                self.clean = Some(s.rack.session().header);
                self.recovered = None;
                self.recovery = None;
                self.message = "Проект открыт".into();
                self.path.clone()
            }
            Finished::Save(header, file, auto) => {
                if auto {
                    self.recovered = Some(*header);
                    self.message = "Есть резервная копия".into();
                } else {
                    self.clean = Some(*header);
                    self.path = Some(file.clone());
                    self.message = "Сохранено".into();
                }
                Some(file)
            }
            Finished::Output(info, path) => {
                self.message = if info["mix"]["near_limit_samples"].as_u64().unwrap_or(0) > 0 {
                    "Экспорт готов · пики у предела".into()
                } else {
                    format!("Готово · {}", name(&path))
                };
                self.job_status["report"] = info;
                Some(path)
            }
        };
        self.job_status["state"] = json!("complete");
        self.job_status["file"] = json!(path.as_deref().map(name));
        self.last_output = path;
        Ok(())
    }
    pub fn fail(&mut self, e: anyhow::Error) {
        self.message = format!("{e:#}");
        self.error = true;
        self.closing = false;
    }
    pub fn poll(&mut self, s: &mut Sampler) -> bool {
        if let Some((completed, total)) = self
            .song_progress
            .as_ref()
            .and_then(|rx| rx.try_iter().last())
        {
            self.job_status["progress"] =
                json!({"rendered_phrases":completed,"total_phrases":total});
            self.status = self.job_status.clone();
            self.message = if total > 0 {
                format!("Вокал · {completed} из {total}")
            } else {
                "Аранжировка".into()
            };
        }
        if let Some(rx) = &mut self.pending {
            let done = match rx.try_recv() {
                Ok(v) => Some(v),
                Err(oneshot::error::TryRecvError::Empty) => None,
                Err(_) => Some(Err(anyhow::anyhow!("Обработчик проекта прерван"))),
            };
            if let Some(done) = done {
                self.pending = None;
                let song = self.song_progress.take().is_some();
                self.opening = false;
                let cancelled = self.cancel.take().is_some_and(|c| c.cancelled());
                if done.is_err() && cancelled {
                    self.job_status["state"] = json!("cancelled");
                    self.message = if song {
                        "Создание песни отменено"
                    } else {
                        "Экспорт отменён"
                    }
                    .into();
                } else if let Err(e) = done.and_then(|out| self.finish(s, out)) {
                    self.job_status["state"] = json!("error");
                    self.job_status["error"] =
                        json!("Проверьте проект, место на диске и кодек в DAW");
                    self.fail(e);
                }
                // Background recovery and local saves must not displace a CLI ticket.
                if self.job_status["id"] == self.status["id"] {
                    self.status = self.job_status.clone();
                }
            }
        }
        if let Some(done) = self.recorder.as_mut().and_then(Recorder::poll) {
            self.recorder = None;
            match done {
                Ok(t) => {
                    self.error = t.interrupted;
                    self.message = format!(
                        "{} · {:.1} с · {}",
                        if t.interrupted {
                            "Вход прерван"
                        } else {
                            "Записано"
                        },
                        t.seconds,
                        name(&t.path)
                    );
                    self.recorded = Some(t.path);
                    return true;
                }
                Err(e) => self.fail(e),
            }
        }
        if self.clean.is_none() && !self.opening && s.loading.is_none() && !s.starter {
            self.clean = Some(s.rack.session().header);
        }
        false
    }
    pub fn maintain(&mut self, ctx: &egui::Context, s: &Sampler, inserting: bool) {
        if ctx.input(|i| i.viewport().close_requested()) {
            if let Err(e) = s.voice_ready() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.fail(e);
                return;
            }
            if self.pending.is_none()
                && !inserting
                && self.recorder.is_none()
                && (self.clean.is_none() || !self.changed(&s.rack.session().header))
            {
                return;
            }
            if let Some(rec) = &self.recorder {
                rec.stop();
            }
            self.closing = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if self.pending.is_some() || inserting || s.loading.is_some() {
            return;
        }
        if self.closing || Instant::now() >= self.next_auto {
            self.next_auto = Instant::now() + Duration::from_secs(30);
            if let Err(e) = self.save(s, false, true) {
                self.fail(e);
                return;
            }
            if self.closing && self.pending.is_none() && self.recorder.is_none() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
    pub fn bar(&mut self, ui: &mut Ui, s: &mut Sampler, inserting: bool) {
        let enabled = self.pending.is_none() && !inserting && s.loading.is_none() && !self.closing;
        let mut action = None;
        let mut beat = None;
        let mut song = None;
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.;
            ui.spacing_mut().button_padding = egui::vec2(8., 3.);
            ui.add_enabled_ui(enabled, |ui| {
                if !ui.ctx().text_edit_focused() {
                    ui.input_mut(|i| {
                        for (mods, key, op) in [
                            (
                                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                                egui::Key::S,
                                1,
                            ),
                            (egui::Modifiers::COMMAND, egui::Key::S, 0),
                            (egui::Modifiers::COMMAND, egui::Key::O, 2),
                        ] {
                            if i.consume_key(mods, key) {
                                action = Some(op);
                            }
                        }
                    });
                }
                ui.menu_button("Проект", |ui| {
                    for (n, title) in [
                        (4, "Новый проект"),
                        (2, "Открыть…     Ctrl+O"),
                        (0, "Сохранить     Ctrl+S"),
                        (1, "Сохранить как…"),
                        (3, "Восстановить копию…"),
                    ] {
                        if ui.button(title).clicked() {
                            action = Some(n);
                            ui.close();
                        }
                    }
                });
                beat = self.genres.menu(ui);
                song = self.writer.menu(ui);
                if ui.button("Сохранить").clicked() {
                    action = Some(0);
                }
                ui.menu_button("Экспорт", |ui| {
                    ui.weak(if s.rack.mode() == crate::Mode::Song {
                        "Вся аранжировка"
                    } else {
                        "Текущий паттерн"
                    });
                    for (n, title) in [
                        (5, "WAV  ·  24 бит"),
                        (6, "FLAC"),
                        (7, "MP3  ·  320 кбит/с"),
                        (8, "Мастер WAV  ·  −14 LUFS"),
                        (9, "Дорожки Song  ·  WAV"),
                    ] {
                        if ui.button(title).clicked() {
                            action = Some(n);
                            ui.close();
                        }
                    }
                });
            });
            ui.separator();
            if let Some(rec) = &self.recorder {
                let (seconds, peak) = rec.meter();
                if ui
                    .button(
                        RichText::new(format!("Стоп REC  {seconds:.1} с"))
                            .color(egui::Color32::LIGHT_RED),
                    )
                    .clicked()
                {
                    rec.stop();
                }
                ui.add(egui::ProgressBar::new(peak.sqrt()).desired_width(68.));
            } else if ui
                .add_enabled(
                    enabled,
                    egui::Button::new(RichText::new("REC  Запись").color(egui::Color32::LIGHT_RED)),
                )
                .on_hover_text("Записать вход по умолчанию в новый WAV")
                .clicked()
            {
                match home("audio").and_then(Recorder::start) {
                    Ok(rec) => {
                        self.recorder = Some(rec);
                        self.error = false;
                    }
                    Err(e) => self.fail(e),
                }
            }
            if let Some(path) = self.recorded.clone()
                && ui
                    .add_enabled(enabled, egui::Button::new("В семплер"))
                    .on_hover_text(name(&path))
                    .clicked()
            {
                s.load(Some(path));
            }
            ui.separator();
            // Keep REC stationary as an export completes under the pointer.
            if let Some(stop) = &self.cancel
                && ui
                    .add_enabled(
                        !stop.cancelled(),
                        egui::Button::new(if self.song_progress.is_some() {
                            "Отменить песню"
                        } else {
                            "Отменить экспорт"
                        }),
                    )
                    .clicked()
            {
                stop.request();
            }
            let title = self
                .path
                .as_deref()
                .map(name)
                .unwrap_or_else(|| "Без имени".into());
            ui.add(egui::Label::new(RichText::new(title).color(MINT)).truncate())
                .on_hover_text(
                    self.path
                        .as_ref()
                        .map_or(String::new(), |p| p.display().to_string()),
                );
            if let Some(path) = &self.last_output
                && ui
                    .small_button("Путь")
                    .on_hover_text(path.display().to_string())
                    .clicked()
            {
                ui.ctx().copy_text(path.display().to_string());
            }
            if self.pending.is_some() {
                ui.spinner();
            }
            ui.add(
                egui::Label::new(RichText::new(&self.message).color(if self.error {
                    egui::Color32::LIGHT_RED
                } else {
                    MUTED
                }))
                .truncate(),
            )
            .on_hover_text(&self.message);
        });
        if let Some(req) = song
            && enabled
            && let Err(e) = self.song(s, req)
        {
            self.fail(e);
        }
        if let Some(req) = beat
            && enabled
            && let Err(e) = self.genre(s, req)
        {
            self.fail(e);
        }
        if let Some(n) = action
            && enabled
            && let Err(e) = self.action(s, n)
        {
            self.fail(e);
        }
    }
    fn action(&mut self, s: &Sampler, n: usize) -> Result<()> {
        match n {
            0 | 1 => self.save(s, n == 1, false),
            2 | 3 => {
                let mut dialog = rfd::FileDialog::new().add_filter("DAW", &["daw"]);
                if n == 3 {
                    dialog = dialog.set_directory(home("recovery")?);
                }
                if let Some(file) = dialog.pick_file() {
                    self.open(s, Some(file), n == 3)?;
                }
                Ok(())
            }
            4 => self.open(s, None, false),
            _ => self.export(
                s,
                *[
                    OutputKind::Wav,
                    OutputKind::Flac,
                    OutputKind::Mp3,
                    OutputKind::Master,
                    OutputKind::Stems,
                ]
                .get(n - 5)
                .context("Неизвестный формат")?,
            ),
        }
    }
}
