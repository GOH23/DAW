use super::*;
use crate::{
    ACCENT, MINT, MUTED,
    design::{EDGE, SIDE},
};
use eframe::egui::{self, RichText, Ui};

fn lanes(s: &Sampler) -> Vec<(u32, String)> {
    s.rack
        .playlist()
        .lanes
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            if l.clips.is_empty()
                || l.clips
                    .iter()
                    .any(|c| !matches!(c.source, ClipSource::Audio { .. }))
            {
                return None;
            }
            let ClipSource::Audio { asset, .. } = l.clips[0].source else {
                return None;
            };
            let name = s.rack.asset(asset)?.0;
            Some((i as u32 + 1, format!("{} · {}", i + 1, name)))
        })
        .collect()
}

fn picker(ui: &mut Ui, title: &str, items: &[(u32, String)], current: &mut u32, exclude: u32) {
    let label = items
        .iter()
        .find(|(i, _)| i == current)
        .map_or("Выберите дорожку", |(_, s)| s.as_str());
    ui.label(RichText::new(title).color(MUTED));
    egui::ComboBox::from_id_salt(title)
        .width(ui.available_width() - 2.)
        .truncate()
        .selected_text(label)
        .show_ui(ui, |ui| {
            for (i, s) in items {
                if *i != exclude {
                    ui.selectable_value(current, *i, s);
                }
            }
        });
}
impl Editor {
    pub fn show(&mut self, ui: &mut Ui, s: &mut Sampler) {
        let items = lanes(s);
        ui.strong("Общий ритм инструментов");
        ui.small("Голос остаётся на месте. Бас и гитары можно двигать вместе с ударными.");
        if items.len() < 2 {
            ui.colored_label(
                ACCENT,
                "Добавьте в Playlist отдельные WAV-дорожки вокала и ударных.",
            );
            return;
        }
        let mut req = self.req.clone();
        let mut guide = req.targets.first().copied().unwrap_or_default();
        let mut extra = req.targets.iter().skip(1).copied().collect::<Vec<_>>();
        let busy = self.pending.is_some();
        ui.add_enabled_ui(!busy, |ui| {
            picker(ui, "Вокал · без правок", &items, &mut req.vocal, 0);
            if guide == req.vocal || !items.iter().any(|(i, _)| *i == guide) {
                guide = 0;
            }
            picker(ui, "Ритм · ведущая дорожка", &items, &mut guide, req.vocal);
            extra.retain(|i| *i != req.vocal && *i != guide && items.iter().any(|(id, _)| id == i));
            if guide != 0 && items.len() > 2 {
                ui.collapsing(
                    format!("Вместе с ритмом · {}", extra.len()),
                    |ui| {
                        for (id, name) in &items {
                            if *id == guide || *id == req.vocal {
                                continue;
                            }
                            let mut active = extra.contains(id);
                            if ui.checkbox(&mut active, name).changed() {
                                if active {
                                    extra.push(*id)
                                } else {
                                    extra.retain(|i| i != id)
                                }
                            }
                        }
                    },
                );
            }
            req.targets = if guide == 0 {
                vec![]
            } else {
                std::iter::once(guide).chain(extra).collect()
            };
            ui.add(egui::Slider::new(req.strength.get_or_insert(0.8), 0.0..=1.).text("Сила"));
            ui.add(
                egui::Slider::new(req.window_ms.get_or_insert(110.), 1.0..=250.)
                    .suffix(" мс")
                    .text("Окно"),
            );
            ui.checkbox(&mut req.accents_only, "Только акценты")
                .on_hover_text("Выраженные по громкости слоги и начала фраз");
            if self.req != req {
                self.clear();
                self.req = req.clone();
            }
            if ui
                .add_enabled(
                    guide != 0 && items.iter().any(|(i, _)| *i == req.vocal),
                    crate::button("Найти сдвиги", ui.available_width(), self.preview.is_none()),
                )
                .clicked()
                && let Err(e) = self.start(s, req)
            {
                self.error = Some(e.to_string());
            }
        });
        if busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Анализ и подготовка копий");
            });
        }
        if let Some(err) = &self.error {
            ui.colored_label(ACCENT, err);
        }
        if self.status["state"] == "applied" {
            ui.colored_label(MINT, "Применено · Ctrl+Z в Playlist для отмены");
        }
        let Some(p) = &self.preview else {
            return;
        };
        let a = &self.status["analysis"];
        ui.separator();
        ui.strong(format!(
            "Атаки слогов ≈ {}   ·   Акценты ≈ {}",
            a["syllable_count"], a["accent_count"]
        ));
        if let Some(b) = p.plan.estimated_bpm {
            ui.small(format!("Ритм ≈ {b} BPM   ·   Проект {} BPM", s.rack.bpm()));
        }
        if p.updates.is_empty() {
            ui.small("Нет сдвигов. Проверьте силу, окно и пересечение дорожек.");
            return;
        }
        ui.colored_label(
            MINT,
            format!("{} сдвигов   ·   {} клипов", a["changed"], p.updates.len()),
        );
        let window = self.req.window_ms.unwrap_or(110.) as f32;
        let before = &a["mean_before_ms"];
        if let Some(mean) = a["mean_rendered_ms"].as_f64() {
            ui.label(format!("Среднее отклонение  {before} мс  /  {mean} мс"))
                .on_hover_text(
                    "Исходник / обработанная копия. Повторный анализ всех сопоставленных ударов.",
                );
        } else {
            ui.colored_label(
                ACCENT,
                format!("Повторно найдено {} из {}", a["verified"], a["matched"]),
            );
        }
        ui.small(format!(
            "Расчёт {} мс   ·   Проверено точек {}",
            a["mean_planned_ms"], a["verified"]
        ));
        ui.horizontal(|ui| {
            ui.colored_label(ACCENT, format!("Раньше  −{window}"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.colored_label(MINT, format!("+{window}  Позже"));
            });
        });
        let (r, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 52.), egui::Sense::hover());
        let paint = ui.painter_at(r);
        paint.rect_filled(r, 5., SIDE);
        paint.vline(r.center().x, r.y_range(), egui::Stroke::new(1., EDGE));
        let mut bins = [0u32; 31];
        for m in &p.plan.moves {
            if m.shift_ms != 0. {
                bins[(15. + m.shift_ms as f32 / window * 15.)
                    .round()
                    .clamp(0., 30.) as usize] += 1;
            }
        }
        let max = bins.iter().max().copied().unwrap_or(1).max(1) as f32;
        let w = r.width() / 31.;
        for (i, count) in bins.iter().enumerate() {
            let h = *count as f32 / max * 44.;
            paint.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(r.left() + i as f32 * w + 1., r.bottom() - h - 2.),
                    egui::vec2(w - 2., h),
                ),
                1.,
                if i < 15 { ACCENT } else { MINT },
            );
        }
        ui.small("Такт   ·   Доля   ·   Сдвиг, мс");
        egui::ScrollArea::vertical()
            .id_salt("follow_moves")
            .max_height(105.)
            .show(ui, |ui| {
                for m in p.plan.moves.iter().filter(|m| m.shift_ms != 0.) {
                    let t = format!(
                        "{:>3}   {:>4.2}   {:+6.1}   {}",
                        m.tick / 3840 + 1,
                        1. + (m.tick % 3840) as f64 / 960.,
                        m.shift_ms,
                        if m.accent { "акцент" } else { "слог" }
                    );
                    if ui
                        .selectable_label(false, RichText::new(t).monospace())
                        .on_hover_text(format!("Ритм {} мс · голос {} мс", m.beat_ms, m.voice_ms))
                        .clicked()
                    {
                        s.editor_tab = EditorTab::Playlist;
                        s.timeline.reveal(m.tick, (guide - 1) as usize);
                    }
                }
            });
        ui.horizontal(|ui| {
            if ui
                .add(crate::button("Применить", ui.available_width() - 86., true))
                .clicked()
                && let Err(e) = self.apply(s, self.id)
            {
                self.error = Some(e.to_string());
            }
            if ui.button("Сброс").clicked() {
                self.clear();
            }
        });
    }
}
