use super::*;
use egui::{Align2, FontId, Rect, Sense, Stroke, StrokeKind};

pub const SIDE: Color32 = Color32::from_rgb(23, 26, 34);
pub const EDGE: Color32 = Color32::from_rgb(50, 56, 71);
pub const PALETTE: [Color32; 8] = [
    MINT,
    Color32::from_rgb(168, 147, 255),
    ACCENT,
    Color32::from_rgb(111, 185, 253),
    Color32::from_rgb(247, 141, 174),
    Color32::from_rgb(188, 214, 129),
    Color32::from_rgb(135, 184, 245),
    Color32::from_rgb(239, 151, 108),
];

pub fn style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    // Keep Latin and Cyrillic metrics unchanged. Prefer an installed CJK
    // font, with an optional kana font next to the executable for portable builds.
    let mut fonts = egui::FontDefinitions::default();
    let mut paths = vec![
        std::path::PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
        std::path::PathBuf::from("C:/Windows/Fonts/meiryo.ttc"),
        std::path::PathBuf::from("/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc"),
    ];
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
    {
        paths.push(dir.join("fonts/kana.otf"));
    }
    if let Some(data) = paths.iter().find_map(|p| std::fs::read(p).ok()) {
        fonts
            .font_data
            .insert("CJK".into(), egui::FontData::from_owned(data).into());
        for list in fonts.families.values_mut() {
            list.push("CJK".into());
        }
        ctx.set_fonts(fonts);
    }
    ctx.global_style_mut(|s| {
        s.spacing.interact_size.y = 26.;
        s.spacing.button_padding = vec2(9., 5.);
        s.spacing.item_spacing = vec2(7., 8.);
        s.spacing.slider_width = 90.;
        s.spacing.combo_height = 320.;
        s.visuals.panel_fill = SIDE;
        s.visuals.window_fill = PANEL;
        s.visuals.extreme_bg_color = BG;
        s.visuals.faint_bg_color = EDGE;
        s.visuals.selection.bg_fill = INSERT_ON;
        s.visuals.selection.stroke = Stroke::new(1., MINT);
        s.visuals.hyperlink_color = MINT;
        let w = &mut s.visuals.widgets;
        w.noninteractive.fg_stroke = Stroke::new(1., Color32::from_rgb(185, 196, 216));
        w.noninteractive.bg_stroke = Stroke::new(1., EDGE);
        w.inactive.weak_bg_fill = BUTTON_OFF;
        w.inactive.bg_fill = BUTTON_OFF;
        w.inactive.bg_stroke = Stroke::new(1., EDGE);
        w.inactive.fg_stroke = Stroke::new(1., INK);
        w.hovered.weak_bg_fill = Color32::from_rgb(56, 65, 84);
        w.hovered.bg_stroke = Stroke::new(1., MINT);
        w.active.weak_bg_fill = INSERT_ON;
        w.active.bg_stroke = Stroke::new(1., MINT);
        for state in [&mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
            state.corner_radius = 5.into();
            state.expansion = 0.;
        }
    });
}

pub fn logo(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(102., 36.), Sense::hover());
    let p = ui.painter();
    for (i, h) in [5., 11., 16., 7., 12., 6.].iter().enumerate() {
        let a = r.left_center() + vec2(2. + 5. * i as f32, 0.);
        p.line_segment([a - vec2(0., *h), a + vec2(0., *h)], (3., MINT));
    }
    p.text(
        r.left_center() + vec2(41., 0.),
        Align2::LEFT_CENTER,
        "DAW",
        FontId::proportional(23.),
        INK,
    );
}

pub fn transport_icon(ui: &mut Ui, play: bool, ready: bool) -> egui::Response {
    let response = ui.add_enabled(
        ready,
        Button::new("")
            .corner_radius(6)
            .fill(if play && ready { MINT } else { BUTTON_OFF })
            .min_size(vec2(43., 36.)),
    );
    let c = response.rect.center();
    if play {
        ui.painter().add(egui::Shape::convex_polygon(
            vec![c + vec2(-4., -7.), c + vec2(7., 0.), c + vec2(-4., 7.)],
            if ready { BG } else { MUTED },
            Stroke::NONE,
        ));
    } else {
        ui.painter().rect_filled(
            Rect::from_center_size(c, vec2(11., 11.)),
            2,
            if ready { INK } else { MUTED },
        );
    }
    response
}

pub fn bar(ui: &mut Ui, s: &mut Sampler, left: &mut bool, right: &mut bool) {
    s.desk.update(ui, s.engine.as_ref());
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing = vec2(8., 4.);
        let wide = ui.max_rect().width() >= 1148.;
        logo(ui);
        ui.separator();
        if ui
            .add(tab_button("Библиотека", 103., *left && (wide || !*right)))
            .clicked()
        {
            *left = !*left || (!wide && *right);
            if *left && !wide {
                *right = false;
            }
        }
        ui.add_space(7.);
        s.controls(ui);
        let active = s.rack.is_active();
        let device = s.engine.as_ref().filter(|e| !e.failed());
        let position = device.map_or(0, |e| {
            e.loop_position().unwrap_or_else(|| e.position() as u64)
        });
        let ms = position * 1000 / device.map_or(48000, |e| e.sample_rate() as u64);
        ui.label(
            RichText::new(format!(
                "{:02}:{:02}.{:03}",
                ms / 60000,
                (ms / 1000) % 60,
                ms % 1000
            ))
            .monospace()
            .size(19.)
            .color(if active || position != 0 { MINT } else { INK }),
        );
        ui.separator();
        let mut tempo = s.rack.bpm();
        let change = ui
            .add(
                egui::DragValue::new(&mut tempo)
                    .speed(0.1)
                    .range(sequencer::BPM_MIN..=sequencer::BPM_MAX)
                    .max_decimals(3)
                    .suffix(" BPM"),
            )
            .on_hover_text("Темп проекта · тяните или введите число. WAV сохраняют свою скорость. При ускорении конец клипа может обрезаться.")
            .changed();
        if ui.max_rect().width() > 1030. {
            ui.label(RichText::new("4/4").monospace().color(MUTED));
        }
        let ok = device.is_some();
        let mut mode = s.rack.mode();
        ui.spacing_mut().item_spacing.x = 4.;
        ui.selectable_value(&mut mode, Mode::Pattern, "Pattern")
            .on_hover_text("Повторять выбранный паттерн");
        ui.selectable_value(&mut mode, Mode::Song, "Song")
            .on_hover_text("Повторять весь Playlist");
        ui.spacing_mut().item_spacing.x = 8.;
        if ui.max_rect().width() > 1140. {
            ui.label(
                RichText::new(if active { "ИГРАЕТ" } else { "СТОП" })
                    .size(11.)
                    .color(if active { MINT } else { MUTED }),
            );
        }
        let room = ui.available_width() - 261.;
        if room > 132. {
            ui.separator();
            meter(ui, s, room.min(280.));
        }
        if change {
            s.set_bpm(tempo);
        }
        if mode != s.rack.mode() {
            s.error = s.rack.set_mode(mode, &mut s.engine).err();
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.add(tab_button("Студия ИИ", 102., *right)).clicked() {
                *right = !*right;
                if *right && !wide {
                    *left = false;
                }
            }
            if ok {
                if ui
                    .add_enabled(
                        s.loading.is_none(),
                        panel_button("Открыть WAV", 113., false),
                    )
                    .clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("WAV", &["wav"])
                        .pick_file()
                {
                    s.load(Some(path));
                }
            } else if ui.button("Подключить выход").clicked() {
                s.connect();
            }
        });
    });
}

fn meter(ui: &mut Ui, s: &mut Sampler, width: f32) {
    let (r, response) = ui.allocate_exact_size(vec2(width, 32.), Sense::hover());
    response.on_hover_text("Пиковый уровень стереошины · dBFS");
    let p = ui.painter();
    for (i, db) in s.desk.db[0].into_iter().enumerate() {
        let y = r.top() + 9. + 14. * i as f32;
        p.text(
            pos2(r.left(), y),
            Align2::LEFT_CENTER,
            if i == 0 { "L" } else { "R" },
            FontId::monospace(11.),
            MUTED,
        );
        let width = r.width() - 58.;
        let n = (width / 5.) as usize;
        for bar in 0..n {
            let frac = bar as f32 / n as f32;
            let tick = frac * 60. - 60.;
            let color = if db <= tick {
                EDGE
            } else if tick >= -3. {
                Color32::LIGHT_RED
            } else if tick >= -12. {
                ACCENT
            } else {
                MINT
            };
            p.rect_filled(
                Rect::from_min_size(
                    pos2(r.left() + 15. + frac * width, y - 4.),
                    vec2(width / n as f32 - 1., 8.),
                ),
                1,
                color,
            );
        }
        let label = if db <= -60. {
            "-INF".into()
        } else {
            format!("{:.1}", db)
        };
        p.text(
            pos2(r.right(), y),
            Align2::RIGHT_CENTER,
            label,
            FontId::monospace(11.),
            if db >= 0. { Color32::LIGHT_RED } else { MUTED },
        );
    }
}

pub fn badge(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(11.).strong().color(MUTED));
}

pub fn sound_row(ui: &mut Ui, label: &str, active: bool, color: Color32) -> bool {
    let (r, res) = ui.allocate_exact_size(vec2(ui.available_width(), 31.), Sense::click());
    let p = ui.painter();
    if active || res.hovered() {
        p.rect_filled(r, 5, if active { INSERT_ON } else { BUTTON_OFF });
    }
    for (i, h) in [2., 5., 8., 3., 5.].into_iter().enumerate() {
        let c = r.left_center() + vec2(11. + i as f32 * 3., 0.);
        p.line_segment([c - vec2(0., h), c + vec2(0., h)], (1.7, color));
    }
    let text = p.layout_no_wrap(
        label.trim_end_matches(".wav").into(),
        FontId::proportional(13.),
        if active { MINT } else { INK },
    );
    p.with_clip_rect(r.shrink(2.).intersect(ui.clip_rect()))
        .galley(r.left_center() + vec2(34., -text.size().y * 0.5), text, INK);
    res.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(label)
        .clicked()
}

impl Sampler {
    pub fn sequence_panel(&mut self, ui: &mut Ui, current: Option<usize>, max_h: f32) {
        let mut toggled = None;
        let mut remove = None;
        let mut insert = None;
        let all_assigned = self.rack.insert_usage().0 >= rack::SEEDED_INSERTS;
        let mut choose = None;
        let mut expand = false;
        let mut add = false;
        let active = self.rack.is_active();
        let can_edit = !active && self.engine.as_ref().is_some_and(|e| !e.failed());
        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(7)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(4., 4.);
                let controls = if ui.available_width() > 660. {
                    231.
                } else {
                    195.
                };
                let width = ui.available_width();
                let step_width = (width - controls - 3. * 5.) / 16.;
                let cell = |left: f32, i: usize| {
                    left + controls + step_width * i as f32 + (i / 4) as f32 * 5.
                };
                let (r, _) = ui.allocate_exact_size(vec2(width, 18.), Sense::hover());
                let p = ui.painter();
                p.text(
                    r.left_center() + vec2(7., 0.),
                    Align2::LEFT_CENTER,
                    "КАНАЛ",
                    FontId::proportional(10.5),
                    MUTED,
                );
                p.text(
                    r.left_center() + vec2(controls - 75., 0.),
                    Align2::CENTER_CENTER,
                    "МИКШЕР",
                    FontId::proportional(10.5),
                    MUTED,
                );
                for i in 0..STEP_COUNT {
                    let highlighted = current == Some(i);
                    let col = if highlighted {
                        ACCENT
                    } else if i.is_multiple_of(4) {
                        INK
                    } else {
                        MUTED
                    };
                    p.text(
                        pos2(cell(r.left(), i) + (step_width - 3.) / 2., r.center().y),
                        Align2::CENTER_CENTER,
                        format!("{:02}", i + 1),
                        FontId::monospace(11.),
                        col,
                    );
                }
                egui::ScrollArea::vertical()
                    .id_salt("tracks")
                    .max_height((max_h - 50.).max(40.))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        if self.rack.is_empty() {
                            ui.colored_label(
                                MUTED,
                                "Выберите WAV в библиотеке и добавьте его в стойку.",
                            );
                        }
                        for (idx, row) in self.rack.rows().iter().enumerate() {
                            let ch = row.channel();
                            let color = PALETTE[idx];
                            let selected = self.rack.selected_channel() == Some(ch);
                            let (r, _) = ui.allocate_exact_size(vec2(width, 33.), Sense::hover());
                            let label = Rect::from_min_size(r.min, vec2(controls - 112., 33.));
                            let hit = ui
                                .interact(
                                    label,
                                    ui.scope_id().with(("channel", ch.0)),
                                    Sense::click(),
                                )
                                .on_hover_text(format!(
                                    "{} · {} · #{}\nКлик для выбора, двойной клик для Piano Roll",
                                    row.name(),
                                    row.source(),
                                    row.asset().0
                                ));
                            if hit.clicked() {
                                choose = Some(ch);
                                expand = hit.double_clicked();
                            }
                            let p = ui.painter();
                            p.rect_filled(
                                label,
                                4,
                                if selected || hit.hovered() {
                                    BUTTON_OFF
                                } else {
                                    SIDE
                                },
                            );
                            p.rect_filled(Rect::from_min_size(label.min, vec2(3., 33.)), 2, color);
                            p.with_clip_rect(label.shrink(1.).intersect(ui.clip_rect()))
                                .text(
                                    label.left_center() + vec2(10., 0.),
                                    Align2::LEFT_CENTER,
                                    row.source().trim_end_matches(".wav"),
                                    FontId::proportional(12.5),
                                    if selected { color } else { INK },
                                );
                            let assigned = self.rack.insert_label(ch);
                            let ins = Rect::from_min_size(
                                r.min + vec2(controls - 108., 2.),
                                vec2(74., 29.),
                            );
                            if ui
                                .put(
                                    ins,
                                    Button::new(
                                        RichText::new(assigned.as_deref().unwrap_or("+ Insert"))
                                            .size(12.)
                                            .color(if assigned.is_some() { MINT } else { MUTED }),
                                    )
                                    .fill(if assigned.is_some() { INSERT_ON } else { BG }),
                                )
                                .on_hover_text(if assigned.is_some() || all_assigned {
                                    "Открыть микшер · F9"
                                } else {
                                    "Назначить свободный канал микшера"
                                })
                                .clicked()
                            {
                                insert = Some(ch);
                            }
                            let x = Rect::from_min_size(
                                r.min + vec2(controls - 30., 2.),
                                vec2(24., 29.),
                            );
                            if ui
                                .put(x, Button::new("×").fill(SIDE))
                                .on_hover_text(if can_edit {
                                    "Удалить канал"
                                } else {
                                    "Остановите цикл для изменения стойки"
                                })
                                .clicked()
                                && can_edit
                            {
                                remove = Some(ch);
                            }
                            for (i, &on) in row.steps().iter().enumerate() {
                                let rect = Rect::from_min_size(
                                    pos2(cell(r.left(), i), r.top() + 2.),
                                    vec2(step_width - 3., 29.),
                                );
                                let response = ui
                                    .interact(
                                        rect,
                                        ui.scope_id().with(("step", ch.0, i)),
                                        Sense::click(),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(format!("{} · шаг {}", row.source(), i + 1));
                                if response.clicked() {
                                    toggled = Some((ch, i));
                                }
                                let stroke = if current == Some(i) {
                                    Stroke::new(2., INK)
                                } else if response.hovered() {
                                    Stroke::new(1., color)
                                } else {
                                    Stroke::NONE
                                };
                                let fill = if on {
                                    color
                                } else if i / 4 % 2 == 0 {
                                    Color32::from_rgb(50, 56, 73)
                                } else {
                                    Color32::from_rgb(39, 44, 58)
                                };
                                ui.painter().rect(rect, 4, fill, stroke, StrokeKind::Inside);
                                if on {
                                    ui.painter().rect_filled(
                                        Rect::from_center_size(
                                            rect.center_bottom() - vec2(0., 5.),
                                            vec2(rect.width() * 0.43, 2.),
                                        ),
                                        1,
                                        BG.gamma_multiply(0.35),
                                    );
                                }
                            }
                        }
                        if self.rack.is_empty() && ui.button("Добавить текущий WAV").clicked()
                        {
                            add = true;
                        }
                    });
            });
        if let Some(ch) = choose {
            self.rack.select_channel(ch);
            if expand {
                self.editor_tab = EditorTab::PianoRoll;
            }
        }
        if let Some((ch, i)) = toggled {
            self.toggle_step(ch, i);
        }
        if let Some(ch) = insert {
            self.assign_insert(ch);
        }
        if let Some(ch) = remove {
            self.remove_channel(ch);
        }
        if add {
            self.add_current_channel();
        }
    }
}
