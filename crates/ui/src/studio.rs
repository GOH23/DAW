use super::{
    INK, MINT, MUTED, Sampler,
    activity::{self, Activity},
    agents::Agents,
    design::{self, PALETTE, SIDE},
    factory,
    flash::FlashPanel,
    models::Models,
    placement::{self, Inserts},
    tab_button,
};
use anyhow::{Context, Result, ensure};
use eframe::egui::{self, RichText, Ui};
use serde_json::{Value, json};
use std::path::PathBuf;
use studio_control::{Command, Remote};

pub struct Studio {
    sampler: Sampler,
    files: crate::project::Files,
    flash: FlashPanel,
    agents: Agents,
    pane: usize,
    models: Models,
    lab: crate::lab::Lab,
    vocal: crate::vocal::Editor,
    follow: crate::follow::Editor,
    follow_tab: bool,
    left: bool,
    right: bool,
    search: String,
    remote: Option<Remote>,
    activity: Activity,
    inserts: Inserts,
    flash_bar: u32,
    auto_control: bool,
    library: Vec<String>,
    notice: Option<String>,
}

impl Studio {
    pub fn new(source: Option<PathBuf>, control: bool, single: bool) -> Self {
        let mut source = source;
        let file = source.take_if(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("daw")));
        let mut sampler = Sampler {
            starter: !single && source.is_none() && file.is_none(),
            source,
            ..Default::default()
        };
        sampler.connect();
        let mut files = crate::project::Files::default();
        if let Some(path) = file {
            sampler.loading = None;
            if let Err(e) = files.open(&sampler, Some(path), false) {
                files.fail(e);
            }
        }
        let mut studio = Self {
            files,
            sampler,
            flash: FlashPanel::default(),
            agents: Agents::default(),
            pane: 0,
            models: Models::default(),
            lab: Default::default(),
            vocal: Default::default(),
            follow: Default::default(),
            follow_tab: false,
            left: true,
            right: true,
            search: String::new(),
            remote: None,
            activity: Activity::default(),
            inserts: Inserts::default(),
            flash_bar: 1,
            auto_control: studio_control::home().is_ok_and(|dir| dir.join("start-mcp").is_file()),
            library: Vec::new(),
            notice: None,
        };
        studio.refresh();
        if control || studio.auto_control {
            studio.enable();
        }
        studio
    }

    fn enable(&mut self) {
        match Remote::enable() {
            Ok(remote) => {
                self.remote = Some(remote);
                self.activity
                    .record("DAW", "Сервер MCP запущен", "Локальный сеанс", false);
                self.notice = None;
            }
            Err(err) => self.notice = Some(err.to_string()),
        }
    }

    fn remember_control(&mut self, value: bool) {
        let save = || -> Result<()> {
            let flag = studio_control::home()?.join("start-mcp");
            if value {
                std::fs::File::create_new(flag)?;
            } else if let Err(e) = std::fs::remove_file(flag)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
            Ok(())
        };
        match save() {
            Ok(()) => self.auto_control = value,
            Err(e) => self.notice = Some(format!("Не удалось изменить автозапуск MCP · {e}")),
        }
    }

    fn refresh(&mut self) {
        match library() {
            Ok(library) => self.library = library,
            Err(e) => self.notice = Some(e.to_string()),
        }
    }

    fn dispatch(&mut self, command: Command, client: &str) -> Result<Value> {
        ensure!(
            !(self.files.opening || self.files.closing)
                || matches!(command, Command::Status | Command::Clips),
            "Идёт смена проекта"
        );
        let s = &mut self.sampler;
        let engine = s.engine.as_ref().filter(|e| !e.failed());
        match command {
            Command::Song(req) => {
                ensure!(
                    !req.open || !self.inserts.busy(),
                    "Дождитесь загрузки клипа"
                );
                return self.files.song(s, req);
            }
            Command::Genre(req) => {
                ensure!(
                    !req.open || !self.inserts.busy(),
                    "Дождитесь загрузки клипа"
                );
                return self.files.genre(s, req);
            }
            Command::Vocal(req) => return s.voice_request(req),
            Command::Notes(req) => return crate::notes::dispatch(s, req),
            Command::Project(req) => {
                placement::ready(s)?;
                ensure!(!self.inserts.busy(), "Дождитесь загрузки клипа");
                return self.files.remote(s, req);
            }
            Command::Arrangement(page) => {
                return Ok(placement::arrangement(s, page.offset.unwrap_or_default()));
            }
            Command::Place(req) => return self.inserts.start(req, s, &self.library, Some(client)),
            Command::Nudge(req) => return placement::nudge(s, req),
            Command::Tempo(req) => {
                placement::ready(s)?;
                s.rack
                    .set_bpm(req.bpm, &mut s.engine)
                    .map_err(anyhow::Error::msg)?;
                return Ok(json!({"accepted":true, "bpm":s.rack.bpm()}));
            }
            Command::Follow(req) => {
                let ticket = self.follow.start(s, req)?;
                self.follow_tab = true;
                return Ok(ticket);
            }
            Command::ApplyFollow(req) => return self.follow.apply(s, req.id),
            Command::Sync(req) => return self.vocal.remote(req, &self.library, s.rack.bpm()),
            Command::Audio(req) => {
                let path = placement::library_path(&self.library, &req.clip)?;
                return self.lab.start(path, req, s.rack.bpm());
            }
            Command::Dequeue(t) => {
                self.models.dequeue(t.ticket)?;
                return Ok(json!({"cancelled":t.ticket}));
            }
            Command::Enqueue(req) => {
                let input = req
                    .clip
                    .as_deref()
                    .map(|n| placement::library_path(&self.library, n))
                    .transpose()?;
                return self.models.enqueue(&req, input, s.rack.bpm());
            }
            Command::Create(req) => {
                let input = req
                    .clip
                    .as_ref()
                    .map(|name| placement::library_path(&self.library, name))
                    .transpose()?;
                return self.models.create(&req, input, s.rack.bpm());
            }
            Command::Mixer(edit) => {
                anyhow::ensure!(
                    !s.starter && !(s.loading.is_some() && s.rack.is_empty()),
                    "Дождитесь загрузки стойки"
                );
                s.rack
                    .edit_mix(&edit, false, &mut s.engine)
                    .map_err(anyhow::Error::msg)?;
                if edit.show {
                    s.editor_tab = super::EditorTab::Mixer;
                }
                return Ok(json!({"accepted":true,"mixer":s.mixer_status()}));
            }
            Command::Status => {
                return Ok(json!({
                    "project":self.files.status,
                    "recording":self.files.recorder.is_some(),
                    "audio": engine.map(|e| {
                        let loop_position = e.loop_position();
                        json!({"rate":e.sample_rate(), "channels":e.channels(),
                            "position":e.position(),
                            "playing":e.position()>0 || loop_position.is_some(),
                            "loop_position":loop_position, "looping":loop_position.is_some(),
                            "xruns":e.xruns()})
                    }),
                    "loading": s.loading.is_some()||self.files.opening, "error":s.error,
                    "clip":s.wave.as_ref().map(|_| s.source.as_ref().and_then(|p| p.file_name())
                        .and_then(|n| n.to_str()).unwrap_or("Orbit.wav")),
                    // R3 summary only: the existing `audio` fields keep their
                    // engine meaning; `rack` is the studio-side Channel Rack
                    // intent. `active` is set once start_loop is accepted,
                    // possibly before the first callback publishes loop_position.
                    "rack": {
                        "channels": s.rack.len(),
                        "enabled_steps": s.rack.enabled_steps(),
                        "active": s.rack.is_active(),
                        "bpm": s.rack.bpm(),
                    },
                    "mixer":s.mixer_status(),
                    "flash":self.flash.status(),
                    "playlist": {
                        "mode": if s.rack.mode()==super::Mode::Song {"song"}else{"pattern"},
                        "pattern": s.rack.pattern_id().0,
                        "patterns": s.rack.patterns().len(),
                        "length_ticks": s.rack.playlist().length(),
                        "lanes": s.rack.playlist().lanes.iter().map(|lane|json!({
                            "name":lane.name,"muted":lane.muted,"clips":lane.clips.len()
                        })).collect::<Vec<_>>(),
                    },
                    "native":self.models.status(),
                    "audio_lab":self.lab.status(),
                    "vocal_sync":self.vocal.status,
                    "vocal_roll":s.voice.status,
                    "follow":self.follow.status,
                    "placement":self.inserts.status,
                }));
            }
            Command::Clips => {
                self.library = library()?;
                return Ok(json!({"clips":self.library}));
            }
            Command::Open { name } => {
                ensure!(engine.is_some(), "Нет аудиовыхода");
                ensure!(s.loading.is_none(), "Идёт загрузка WAV");
                let path = placement::library_path(&self.library, &name)?;
                s.load(Some(path));
            }
            Command::Transport(req) => {
                let mode = match req.mode {
                    studio_control::Playback::Pattern => super::Mode::Pattern,
                    studio_control::Playback::Song => super::Mode::Song,
                };
                let tick = placement::position(req.bar.unwrap_or(1), req.beat, req.tick)?;
                s.rack
                    .play_from(mode, tick, &mut s.engine)
                    .map_err(anyhow::Error::msg)?;
            }
            Command::Play | Command::Stop => {
                let out = s
                    .engine
                    .as_mut()
                    .filter(|e| !e.failed())
                    .context("Нет аудиовыхода")?;
                if matches!(command, Command::Play) {
                    ensure!(s.wave.is_some(), "Семпл не загружен");
                    ensure!(s.loading.is_none(), "Идёт загрузка WAV");
                    out.trigger()?;
                } else {
                    out.stop()?;
                    // Global Stop (MCP/CLI) stops every voice and the loop in
                    // the engine. Mirror that in the Channel Rack's local
                    // running flag only after the command was accepted; a
                    // refused stop leaves the rack marked active.
                    s.rack.stop_without_command();
                }
            }
            Command::NativeRender(request) => {
                let input = request
                    .clip
                    .as_ref()
                    .map(|name| placement::library_path(&self.library, name))
                    .transpose()?;
                let id = self.models.render_remote(native_audio::Request {
                    id: request.model,
                    input,
                    prompt: request.prompt.unwrap_or_default(),
                    lyrics: request.lyrics.unwrap_or_default(),
                    seed: request.seed.unwrap_or(7),
                    seconds: request.seconds.unwrap_or(10),
                    bpm: s.rack.bpm(),
                    cpu: self.models.cpu(),
                    generation: Default::default(),
                })?;
                return Ok(json!({"accepted":true,"id":id}));
            }
            Command::NativeCancel => self.models.cancel_render()?,
            Command::Check => self.flash.submit(None, false)?,
            Command::Generate(req) => self.flash.submit(Some(req), false)?,
            Command::Cancel => self.flash.cancel()?,
        }
        Ok(json!({"accepted":true}))
    }

    fn update(&mut self) {
        self.sampler.poll();
        if self.files.poll(&mut self.sampler) {
            self.refresh();
        }
        if let Some(genre) = self.files.opened_genre.take() {
            self.models.genre = Some(genre);
        }
        if let Some((client, result)) = self.inserts.poll(&mut self.sampler) {
            match result {
                Ok(msg) => self.activity.record(&client, "Клип добавлен", &msg, false),
                Err(err) => {
                    self.activity
                        .record(&client, "Вставка отменена", &err.to_string(), true)
                }
            }
        }
        let was_running = self.flash.busy();
        if let Some(path) = self.flash.poll() {
            self.refresh();
            // Never interrupt a playing or currently loading clip for an AI
            // result. The helper also blocks while the Channel Rack loop is
            // locally active and its start command is still waiting for the
            // first callback to publish `loop_position` (R2 lead fix).
            if self.sampler.can_autoload_generated() {
                self.sampler.load(Some(path));
            } else {
                self.notice =
                    Some("Новый WAV в библиотеке. Выберите его для прослушивания.".into());
            }
        }
        if was_running && !self.flash.busy() {
            let status = self.flash.status();
            self.activity.record(
                "ACE API",
                status["message"].as_str().unwrap_or("Готово"),
                status["output"].as_str().unwrap_or(""),
                status["state"] == "failed",
            );
        }
        if let Some(result) = self.sampler.voice_poll() {
            self.activity.record(
                "Вокал",
                "Piano Roll",
                result.as_ref().unwrap_or_else(|e| e),
                result.is_err(),
            );
        }
        if let Some(result) = self.follow.poll(&self.sampler) {
            self.activity.record(
                "Playlist",
                "Бит за вокалом",
                result.as_ref().unwrap_or_else(|e| e),
                result.is_err(),
            );
        }
        if let Some(result) = self.vocal.poll() {
            if result.is_ok() {
                self.refresh();
            }
            self.activity.record(
                "Вокал",
                "Привязка к биту",
                result.as_ref().unwrap_or_else(|e| e),
                result.is_err(),
            );
        }
        if let Some(result) = self.lab.poll() {
            if result.is_ok() {
                self.refresh();
            }
            let error = result.is_err();
            let text = result.unwrap_or_else(|e| e);
            self.activity.record("WAV", "Обработка", &text, error);
            self.notice = Some(text);
        }
        if let Some(result) = self.models.poll() {
            if result.is_ok() {
                self.refresh();
            }
            let error = result.is_err();
            let text = result.unwrap_or_else(|e| e);
            self.activity.record(
                "Модели",
                if error {
                    "Рендер остановлен"
                } else {
                    "Задача модели"
                },
                &text,
                error,
            );
            self.notice = Some(text);
        }
        self.agents.poll();
        self.activity.clients(
            self.remote
                .as_ref()
                .map(Remote::clients)
                .unwrap_or_default(),
        );
        for _ in 0..8 {
            let Some(call) = self.remote.as_mut().and_then(|r| r.inbox.try_recv().ok()) else {
                break;
            };
            if !call.reply.is_closed() {
                let (title, mut detail) = activity::describe(&call.command);
                let inspected = matches!(
                    call.command,
                    Command::Status | Command::Clips | Command::Arrangement(_)
                );
                let result = self
                    .dispatch(call.command, &call.client)
                    .map_err(|err| err.to_string());
                if let Err(message) = &result {
                    detail = format!("{message} · {detail}");
                }
                self.activity
                    .record(&call.client, title, &detail, result.is_err());
                if !inspected {
                    self.notice = None;
                }

                let _ = call.reply.send(result);
            }
        }
    }

    fn remote_panel(&mut self, ui: &mut Ui) {
        let mut enabled = self.remote.is_some();
        ui.horizontal(|ui| {
            if ui.checkbox(&mut enabled, "Сервер MCP").changed() {
                if enabled {
                    self.enable();
                } else {
                    self.remote = None;
                    self.inserts.revoke();
                    self.models.revoke_queue();
                    self.agents.stop();
                    self.activity.record("DAW", "Доступ отключён", "", false);
                    if self.auto_control {
                        self.remember_control(false)
                    }
                }
            }
            ui.colored_label(MUTED, "Только локально");
        });
        if self.remote.is_some() {
            self.activity.connections(ui);
        } else {
            ui.colored_label(MUTED,"При включении клиенты вашего пользователя смогут управлять звуком, читать библиотеку, запускать модели и добавлять клипы.");
        }
        if self.remote.is_some() || self.auto_control {
            let mut automatic = self.auto_control;
            if ui
                .checkbox(&mut automatic, "Запускать MCP вместе с DAW")
                .changed()
            {
                self.remember_control(automatic)
            }
        }
        if let Some(label) = self.models.progress() {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label(label);
                if ui.small_button("Отмена").clicked() {
                    self.models.cancel_task();
                }
            });
        }
        if self.flash.busy() {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label(
                    self.flash.status()["message"]
                        .as_str()
                        .unwrap_or("ACE Music"),
                );
                if self.flash.can_cancel() && ui.small_button("Отменить ACE").clicked() {
                    let _ = self.flash.cancel();
                }
            });
        }
        ui.horizontal(|ui| {
            for (i, label) in ["Журнал", "Запрос", "Подключить"].iter().enumerate()
            {
                ui.selectable_value(&mut self.activity.tab, i, *label);
            }
        });
        ui.separator();
    }

    fn flash_panel(&mut self, ui: &mut Ui) {
        self.flash.show(ui);
        if let Some(name) = self.flash.output() {
            ui.horizontal(|ui| {
                ui.label("Такт");
                ui.add(egui::DragValue::new(&mut self.flash_bar).range(1..=1024));
                if ui.button("+ В Playlist").clicked() {
                    self.models.place = Some(studio_control::Place {
                        name: Some(name.into()),
                        bar: self.flash_bar,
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
    }

    fn assistant(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing = egui::vec2(6., 10.);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Студия ИИ").size(18.).strong().color(INK));
            if self.remote.is_some() {
                ui.colored_label(MINT, "MCP включён");
            }
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.;
            ui.spacing_mut().button_padding.x = 4.;
            let w = (ui.available_width() - 12.) / 5.;
            for (i, title) in [
                (0, "Модели"),
                (3, "WAV"),
                (4, "Бит"),
                (1, "ACE"),
                (2, "MCP"),
            ] {
                if ui.add(tab_button(title, w, self.pane == i)).clicked() {
                    self.pane = i;
                }
            }
        });
        ui.separator();
        if self.pane == 2 {
            self.remote_panel(ui);
        }
        egui::ScrollArea::vertical()
            .id_salt(("ai", self.pane, self.activity.tab))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing = egui::vec2(7., 10.);
                match self.pane {
                    0 => self.models.show(ui, &mut self.sampler),
                    1 => self.flash_panel(ui),
                    4 => {
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.follow_tab, false, "Вокал под бит");
                            ui.selectable_value(&mut self.follow_tab, true, "Бит за вокалом");
                        });
                        if self.follow_tab {
                            self.follow.show(ui, &mut self.sampler);
                            return;
                        }
                        if let Some(file) = self.vocal.show(ui, &mut self.sampler, &self.library) {
                            self.models.queue_place(file);
                        }
                        self.models.destination(ui);
                    }
                    3 => {
                        if ui.button("Вокал и бит  ·  несколько точек").clicked()
                        {
                            self.pane = 4;
                        }
                        if let Some(name) = self.lab.show(ui, &mut self.sampler) {
                            self.models.queue_place(name);
                        }
                        self.models.destination(ui);
                    }
                    _ if self.activity.tab == 0 => self.activity.show(ui),
                    _ => self
                        .agents
                        .show(ui, self.remote.is_some(), self.activity.tab == 2),
                }
            });
        if let Some(path) = self.models.lab_input.take() {
            if self.lab.busy() {
                self.notice = Some("Дождитесь обработки WAV".into());
            } else {
                self.lab.select(Some(path));
                self.pane = 3;
            }
        }
        if let Some(req) = self.models.place.take() {
            match self
                .inserts
                .start(req, &mut self.sampler, &self.library, None)
            {
                Ok(_) => self.notice = None,
                Err(err) => self.notice = Some(err.to_string()),
            }
        }
    }

    fn clips(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing = egui::vec2(6., 9.);
        ui.label(RichText::new("Библиотека").size(18.).strong().color(INK));
        ui.add(
            egui::TextEdit::singleline(&mut self.search)
                .hint_text("Поиск по WAV…")
                .desired_width(f32::INFINITY)
                .margin(egui::Margin::symmetric(8, 7)),
        );
        ui.separator();
        let query = self.search.to_lowercase();
        let mut load = None;
        egui::ScrollArea::vertical()
            .id_salt("library")
            .max_height((ui.available_height() - 44.).max(60.))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 3.;
                design::badge(ui, "НАБОР СТУДИИ");
                let current = self.sampler.source.as_ref();
                if "orbit.wav".contains(&query)
                    && design::sound_row(
                        ui,
                        "Orbit.wav",
                        current.is_none() && self.sampler.clip_name() == "Orbit.wav",
                        MINT,
                    )
                {
                    load = Some(None);
                }
                for (i, (name, _)) in factory::SOUNDS.iter().enumerate() {
                    let matching = current
                        .and_then(|p| p.file_stem())
                        .is_some_and(|s| s == *name);
                    if format!("{name}.wav").to_lowercase().contains(&query)
                        && design::sound_row(ui, name, matching, PALETTE[i])
                    {
                        match factory::sample(i) {
                            Ok(p) => load = Some(Some(p)),
                            Err(e) => self.notice = Some(e.to_string()),
                        }
                    }
                }
                ui.add_space(12.);
                ui.separator();
                ui.add_space(8.);
                design::badge(ui, &format!("МОИ ФАЙЛЫ    {}", self.library.len()));
                if self.library.is_empty() {
                    ui.add_space(5.);
                    ui.label(
                        RichText::new("Здесь появятся рендеры и ваши WAV.")
                            .size(12.)
                            .color(MUTED),
                    );
                }
                for name in &self.library {
                    if !name.to_lowercase().contains(&query) {
                        continue;
                    }
                    let active = current
                        .and_then(|p| p.file_name())
                        .is_some_and(|n| n == name.as_str());
                    if design::sound_row(ui, name, active, PALETTE[3])
                        && let Ok(home) = studio_control::home()
                    {
                        load = Some(Some(home.join("audio").join(name)));
                    }
                }
            });
        if let Some(path) = load
            && self.sampler.loading.is_none()
        {
            if self.sampler.engine.as_ref().is_some_and(|e| !e.failed()) {
                self.sampler.load(path);
                self.notice = None;
            } else {
                self.notice = Some("Подключите аудиовыход".to_owned());
            }
        }
        ui.horizontal(|ui| {
            if ui.button("Обновить").clicked() {
                self.refresh();
            }
            if ui
                .button("Путь")
                .on_hover_text("Скопировать путь к библиотеке WAV")
                .clicked()
                && let Ok(dir) = studio_control::home()
            {
                ui.ctx().copy_text(dir.join("audio").display().to_string());
            }
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal_centered(|ui| {
            let device = self.sampler.engine.as_ref().filter(|e| !e.failed());
            let (used, total) = self.sampler.rack.insert_usage();
            if let Some(e) = device {
                ui.label(
                    RichText::new(format!(
                        "{} Гц    /    {} кан.    /    XRUN {}",
                        e.sample_rate(),
                        e.channels(),
                        e.xruns()
                    ))
                    .size(12.)
                    .color(MINT),
                );
            } else {
                ui.colored_label(super::ACCENT, "Нет вывода");
            }
            ui.separator();
            if self.remote.is_some() {
                if ui.selectable_label(self.right && self.pane==2 && self.activity.tab==0,"MCP").on_hover_text("Журнал действий").clicked(){
                    self.right=true;
                    self.pane=2;
                    self.activity.tab=0;
                }
                ui.separator();
            }
            let progress=self.models.progress();
            let event=self.remote.as_ref().and_then(|_|self.activity.latest());
            if let Some(msg) = self.sampler.error.as_ref().or(progress.as_ref()).or(self.notice.as_ref()).or(event.as_ref()) {
                let color = if self.sampler.error.is_some() {
                    egui::Color32::LIGHT_RED
                } else {
                    INK
                };
                ui.add(egui::Label::new(RichText::new(msg).color(color).size(12.)).truncate())
                    .on_hover_text(msg);
            } else {
                ui.label(
                    RichText::new(
                        "Enter   Цикл      Пробел   Семпл      Esc   Стоп      Ctrl+Z   Отмена      Ctrl+Y   Повтор",
                    )
                    .color(MUTED)
                    .size(12.),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("Insert   {used} / {total}"))
                            .size(12.)
                            .color(MUTED),
                    );
                });
            }
        });
    }
}
impl eframe::App for Studio {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.update();
        self.files.maintain(ctx, &self.sampler, self.inserts.busy());
        ctx.request_repaint_after(std::time::Duration::from_millis(80));
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let wide = ui.available_width() >= 1180.;
        let strip = || {
            egui::Frame::new()
                .fill(SIDE)
                .inner_margin(egui::Margin::symmetric(16, 0))
        };
        egui::Panel::top("project")
            .exact_size(38.)
            .resizable(false)
            .frame(strip())
            .show(ui, |ui| {
                self.files.bar(ui, &mut self.sampler, self.inserts.busy());
            });
        if self.files.opening || self.files.closing {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.centered_and_justified(|ui| ui.spinner());
            });
            return;
        }
        egui::Panel::top("transport")
            .exact_size(62.)
            .resizable(false)
            .frame(strip())
            .show(ui, |ui| {
                design::bar(ui, &mut self.sampler, &mut self.left, &mut self.right)
            });
        egui::Panel::bottom("status")
            .exact_size(32.)
            .resizable(false)
            .frame(strip())
            .show(ui, |ui| self.status_bar(ui));
        if self.left && (wide || !self.right) {
            egui::Panel::left("samples")
                .exact_size(196.)
                .resizable(false)
                .frame(egui::Frame::new().fill(SIDE).inner_margin(13))
                .show(ui, |ui| self.clips(ui));
        }
        if self.right {
            let max = (ui.available_width() - 630.).max(318.);
            egui::Panel::right("ai")
                .default_size(338.)
                .size_range(318.0..=max)
                .frame(egui::Frame::new().fill(SIDE).inner_margin(15))
                .show(ui, |ui| self.assistant(ui));
        }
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
