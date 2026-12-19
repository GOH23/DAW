use crate::{MINT, rack::song::lyrics};
use eframe::egui::{self, RichText, Ui};
use studio_control::{Song, SongProject, Style, Voice};
pub struct Writer {
    style: Style,
    bpm: u16,
    bars: u32,
    seed: u32,
    expression: u8,
    neural: bool,
    harmony: bool,
    voice: Option<Voice>,
    texts: [String; 4],
}
impl Default for Writer {
    fn default() -> Self {
        let style = Style::CinematicPhonk;
        Self {
            style,
            bpm: style.tempo(),
            bars: 32,
            seed: 7,
            expression: 68,
            neural: false,
            harmony: false,
            voice: None,
            texts: Voice::ALL.map(|v| lyrics::example(v).to_owned()),
        }
    }
}
impl Writer {
    pub fn menu(&mut self, ui: &mut Ui) -> Option<SongProject> {
        let mut submit = None;
        let config = egui::containers::menu::MenuConfig::default()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        egui::containers::menu::MenuButton::new(RichText::new("Песня").color(MINT))
            .config(config)
            .ui(ui, |ui| {
                ui.set_width(440.);
                ui.vertical(|ui| {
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
                        ui.label("Такты");
                        for n in [32, 48, 64] {
                            ui.selectable_value(&mut self.bars, n, n.to_string());
                        }
                        ui.colored_label(
                            MINT,
                            format!("{:.1} с", self.bars as f32 * 240. / self.bpm as f32),
                        );
                    });
                    let home = studio_control::home().ok();
                    let melody = home.as_ref().is_some_and(|p| {
                        native_audio::find("melody").is_ok_and(|m| m.installed(p))
                    });
                    let singer = home
                        .as_ref()
                        .is_some_and(|p| native_audio::singer::available(p));
                    ui.horizontal(|ui| {
                        ui.label("Seed");
                        ui.add(egui::DragValue::new(&mut self.seed));
                        if ui.button("Вариация").clicked() {
                            self.seed = self.seed.wrapping_add(1);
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
                            ui.selectable_value(&mut self.voice, Some(v), v.name());
                        }
                    });
                    if let Some(v) = self.voice {
                        ui.checkbox(&mut self.harmony, "Второй голос в припеве");
                        ui.add(egui::Slider::new(&mut self.expression, 0..=100).text("Экспрессия"));
                        ui.small("Куплет и припев по 4 строки · 4–10 слогов · текст=фонемы");
                        egui::ScrollArea::vertical()
                            .max_height(172.)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.texts[v as usize])
                                        .desired_width(425.)
                                        .desired_rows(8),
                                );
                            });
                        if !singer {
                            ui.label(
                                "Нужны CHiAKi 1.8.1 в models/Chiaki и ONNX Runtime рядом с DAW.",
                            );
                        }
                    }
                    ui.separator();
                    if ui
                        .add_enabled(
                            (self.voice.is_none() || singer) && (!self.neural || melody),
                            egui::Button::new("Создать и открыть проект"),
                        )
                        .clicked()
                    {
                        let song = Song {
                            style: self.style,
                            bars: Some(self.bars),
                            bpm: Some(self.bpm),
                            seed: Some(self.seed),
                            neural: self.neural,
                            harmony: self.voice.is_some() && self.harmony,
                            voice: self.voice,
                            lyrics: self.voice.map(|v| self.texts[v as usize].clone()),
                            expression: self.voice.map(|_| self.expression),
                        };
                        submit = Some(SongProject {
                            song,
                            create: true,
                            open: true,
                        });
                        ui.close();
                    }
                });
            });
        submit
    }
}
