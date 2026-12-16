//! Small template browser in the project toolbar.
use crate::{ACCENT, MINT, MUTED, design::EDGE, rack::genre::accents};
use eframe::egui::{self, RichText, Ui, vec2};
use studio_control::{Beat, Genre, GenreProject};

pub struct Browser {
    genre: Genre,
    bars: u32,
    bpm: u16,
    seed: u32,
}
impl Default for Browser {
    fn default() -> Self {
        let genre = Genre::default();
        Self {
            genre,
            bpm: genre.bpm(),
            bars: 16,
            seed: 7,
        }
    }
}
impl Browser {
    pub fn menu(&mut self, ui: &mut Ui) -> Option<GenreProject> {
        let mut submit = None;
        let config = egui::containers::menu::MenuConfig::default()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        egui::containers::menu::MenuButton::new(RichText::new("Жанры").color(MINT))
            .config(config)
            .ui(ui, |ui| {
                ui.set_width(364.);
                ui.vertical(|ui| {
                    ui.add_space(6.);
                    ui.heading("Бразильский фанк");
                    ui.small("Паттерны и семплы   /   Локально   /   Без моделей");
                    ui.separator();
                    for style in Genre::ALL {
                        let selected = style == self.genre;
                        ui.horizontal(|ui| {
                            if ui
                                .add_sized(
                                    [182., 29.],
                                    egui::Button::selectable(selected, style.name()),
                                )
                                .clicked()
                            {
                                self.genre = style;
                                self.bpm = style.bpm();
                            }
                            ui.label(
                                RichText::new(format!("{} BPM", style.bpm()))
                                    .monospace()
                                    .color(if selected { MINT } else { MUTED }),
                            );
                            let (r, _) =
                                ui.allocate_exact_size(vec2(96., 16.), egui::Sense::hover());
                            for (row, steps) in accents(style).iter().enumerate() {
                                let color = if row == 0 { MINT } else { ACCENT };
                                for step in 0..16 {
                                    let area = egui::Rect::from_min_size(
                                        r.min + vec2(step as f32 * 6., row as f32 * 9.),
                                        vec2(4., 6.),
                                    );
                                    ui.painter().rect_filled(
                                        area,
                                        1.,
                                        if steps.contains(&step) { color } else { EDGE },
                                    );
                                }
                            }
                        });
                    }
                    ui.add_space(5.);
                    ui.label(RichText::new(self.genre.description()).color(MINT));
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label("Такты");
                        for n in [4, 8, 16, 32] {
                            ui.selectable_value(&mut self.bars, n, n.to_string());
                        }
                        ui.colored_label(
                            MUTED,
                            format!("{:.1} с", self.bars as f32 * 240. / self.bpm as f32),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::DragValue::new(&mut self.bpm)
                                .range(80..=200)
                                .suffix(" BPM"),
                        );
                        ui.label("Seed");
                        ui.add(egui::DragValue::new(&mut self.seed));
                        if ui.button("Вариация").clicked() {
                            self.seed = self.seed.wrapping_add(1);
                        }
                    });
                    ui.small(if self.bars <= 8 {
                        "Луп · повторяющиеся такты связаны"
                    } else {
                        "Аранжировка · вступление, дроп и финал"
                    });
                    ui.add_space(5.);
                    if ui
                        .add(crate::button(
                            "Создать и открыть проект",
                            ui.available_width(),
                            true,
                        ))
                        .clicked()
                    {
                        submit = Some(GenreProject {
                            beat: Beat {
                                genre: self.genre,
                                bars: Some(self.bars),
                                bpm: Some(self.bpm),
                                seed: Some(self.seed),
                            },
                            create: true,
                            open: true,
                        });
                        ui.close();
                    }
                    ui.small("Новый файл в projects. Правки сохранятся в recovery.");
                    ui.add_space(4.);
                });
            });
        submit
    }
}
