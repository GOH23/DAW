use crate::MINT;
use eframe::egui::{self, RichText, Ui};
use studio_control::{Song, SongProject, Style, Voice};

pub struct Writer {
    style: Style,
    bpm: u16,
    bars: u32,
    auto_length: bool,
    ai: bool,
    brief: String,
    arrangement: String,
    seed: u32,
    backing_seed: Option<u32>,
    expression: u8,
    neural: bool,
    harmony: bool,
    voice: Option<Voice>,
    texts: [String; 4],
    drafts: [String; 4],
    editing_draft: bool,
    reuse: bool,
}

impl Default for Writer {
    fn default() -> Self {
        let style = Style::CinematicPhonk;
        Self {
            style,
            bpm: style.tempo(),
            bars: 32,
            auto_length: true,
            ai: false,
            brief: String::new(),
            arrangement: String::new(),
            seed: 7,
            backing_seed: None,
            expression: 68,
            neural: false,
            harmony: false,
            voice: None,
            texts: Default::default(),
            drafts: Default::default(),
            editing_draft: false,
            reuse: false,
        }
    }
}

impl Writer {
    pub fn remember(&mut self, plan: &serde_json::Value) {
        if let Ok(voice) = serde_json::from_value::<Voice>(plan["voice"].clone())
            && let Some(text) = plan["lyrics"].as_str()
        {
            self.drafts[voice as usize] = text.into();
        }
    }

    pub fn menu(&mut self, ui: &mut Ui) -> Option<SongProject> {
        let mut submit = None;
        let config = egui::containers::menu::MenuConfig::default()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        egui::containers::menu::MenuButton::new(RichText::new("Песня").color(MINT))
            .config(config)
            .ui(ui, |ui| {
                ui.set_width(440.);
                ui.vertical(|ui| {
                    submit = self.panel(ui);
                    if submit.is_some() {
                        ui.close();
                    }
                });
            });
        submit
    }

    fn panel(&mut self, ui: &mut Ui) -> Option<SongProject> {
        let home = studio_control::home().ok();
        let melody = home
            .as_ref()
            .is_some_and(|p| native_audio::find("melody").is_ok_and(|m| m.installed(p)));
        let singer = home
            .as_ref()
            .is_some_and(|p| native_audio::singer::available(p));
        ui.heading("Новая песня");
        ui.horizontal_wrapped(|ui| {
            for style in Style::ALL {
                if ui
                    .selectable_value(&mut self.style, style, style.name())
                    .changed()
                {
                    self.bpm = style.tempo();
                }
            }
        });
        ui.horizontal(|ui| {
            ui.add(
                egui::DragValue::new(&mut self.bpm)
                    .range(80..=190)
                    .suffix(" BPM"),
            );
            ui.checkbox(&mut self.auto_length, "Длина по тексту");
            if !self.auto_length {
                ui.add(
                    egui::DragValue::new(&mut self.bars)
                        .range(1..=512)
                        .suffix(" такт."),
                );
                ui.colored_label(
                    MINT,
                    format!("{:.1} с", self.bars as f32 * 240. / self.bpm as f32),
                );
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Seed");
            if ui.add(egui::DragValue::new(&mut self.seed)).changed() {
                self.backing_seed = None;
            }
            if ui.button("Вариация").clicked() {
                self.seed = self.seed.wrapping_add(1);
                self.backing_seed = None;
                self.reuse = false;
            }
            ui.add_enabled(
                melody || self.neural,
                egui::Checkbox::new(&mut self.neural, "Melody RNN"),
            )
            .on_disabled_hover_text("Установите melody в разделе моделей");
        });
        ui.separator();
        ui.label("Вокал   /   CHiAKi · DiffSinger");
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.voice, None, "Без вокала");
            for v in Voice::ALL {
                if ui
                    .selectable_value(&mut self.voice, Some(v), v.name())
                    .changed()
                {
                    self.reuse = false;
                    self.editing_draft = false;
                }
            }
        });
        let ready = if let Some(v) = self.voice {
            self.vocals(ui, v, singer)
        } else {
            ui.small("Оставьте поле пустым для автоматической аранжировки.");
            ui.add(
                egui::TextEdit::multiline(&mut self.arrangement)
                    .desired_width(425.)
                    .desired_rows(3)
                    .hint_text("[Вступление bars=4 layers=keys,pad]"),
            );
            true
        };
        let writing = self.ai && self.voice.is_some();
        if !writing {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button("Новый бит")
                    .on_hover_text("Сменить ритм и инструментальную мелодию")
                    .clicked()
                {
                    self.backing_seed =
                        Some(self.backing_seed.unwrap_or(self.seed).wrapping_add(1));
                }
                ui.label(format!("№ {}", self.backing_seed.unwrap_or(self.seed)));
                if self.voice.is_some() {
                    ui.checkbox(&mut self.reuse, "Дубли из открытой песни")
                        .on_hover_text(
                            "Нужны те же ноты, такты и темп. При несовпадении студия остановится.",
                        );
                }
            });
        }
        ui.collapsing("Секции и инструменты", |ui| {
            ui.small("[Соло bars=6 energy=80 chords=1,6,3,7 layers=drums,bass,lead]. Другие партии — perc, keys и pad. Секции без слов задают инструментальные паузы.");
        });
        ui.separator();
        if !ui
            .add_enabled(
                ready && (!self.neural || melody),
                egui::Button::new("Создать и открыть проект"),
            )
            .clicked()
        {
            return None;
        }
        let song = Song {
            style: self.style,
            bars: (!self.auto_length).then_some(self.bars),
            bpm: Some(self.bpm),
            seed: Some(self.seed),
            backing_seed: self.backing_seed,
            neural: self.neural,
            harmony: self.voice.is_some() && self.harmony,
            voice: self.voice,
            brief: writing.then(|| self.brief.clone()),
            lyrics: match self.voice {
                Some(_) if writing => None,
                Some(v) if self.editing_draft => Some(self.drafts[v as usize].clone()),
                Some(v) => Some(self.texts[v as usize].clone()),
                None => (!self.arrangement.trim().is_empty()).then(|| self.arrangement.clone()),
            },
            expression: self.voice.map(|_| self.expression),
        };
        Some(SongProject {
            song,
            reuse_vocals: self.voice.is_some() && !writing && self.reuse,
            create: true,
            open: true,
        })
    }

    fn vocals(&mut self, ui: &mut Ui, voice: Voice, singer: bool) -> bool {
        let index = voice as usize;
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(!self.ai && !self.editing_draft, "Мой текст")
                .clicked()
            {
                self.ai = false;
                self.editing_draft = false;
            }
            ui.selectable_value(&mut self.ai, true, "Сочинить по описанию");
            if (!self.drafts[index].is_empty() || self.editing_draft)
                && ui
                    .selectable_label(!self.ai && self.editing_draft, "Текст ИИ")
                    .clicked()
            {
                self.ai = false;
                self.editing_draft = true;
            }
            ui.checkbox(&mut self.harmony, "Второй голос");
        });
        ui.add_enabled(
            self.ai || !self.reuse,
            egui::Slider::new(&mut self.expression, 0..=100).text("Экспрессия"),
        );
        if !singer && (self.ai || !self.reuse) {
            ui.label("Нужны CHiAKi 1.8.1 в models/Chiaki и ONNX Runtime рядом с DAW.");
        }
        if self.ai {
            ui.small("Описание получит локальная языковая модель на этом компьютере.");
            egui::ScrollArea::vertical()
                .max_height(130.)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.brief)
                            .desired_width(425.)
                            .desired_rows(4)
                            .hint_text("Сюжет, настроение, развитие трека и слова припева…"),
                    );
                });
            return singer && !self.brief.trim().is_empty();
        }
        ui.small(match voice {
            Voice::En => "Для обычных слов нужен cmudict.dict. Можно ввести фонемы.",
            Voice::Ja => "Запишите слова каной или укажите фонемы.",
            Voice::Ru => {
                "Можно ставить ударения. Для точных нот используйте текст=фонемы@MIDI,начало,конец."
            }
            Voice::El => "Произношение приближённое, через испанские фонемы.",
        });
        let sheet = if self.editing_draft {
            &mut self.drafts[index]
        } else {
            &mut self.texts[index]
        };
        egui::ScrollArea::vertical()
            .max_height(165.)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(sheet)
                        .desired_width(425.)
                        .desired_rows(6)
                        .hint_text(
                            "[Куплет energy=44]\nСлова песни…\n[Припев energy=93 harmony=on]",
                        ),
                );
            });
        let n = sheet
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('['))
            .count();
        ui.small(format!("Строк с вокалом · {n}"));
        (singer || self.reuse) && n > 0
    }
}
