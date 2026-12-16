//! Control-thread mixer surface. Both the toolbar and the console consume one
//! set of held peaks, even when either view is hidden.
use super::*;
use audio_engine::mixer::{BUSES, INSERTS, MAX_DB, MIN_DB};
use design::{EDGE, PALETTE, SIDE};
use egui::{Align2, FontId, Rect, Sense, StrokeKind};
use project_model::ClipSource;
use serde_json::{Value, json};
use studio_control::MixEdit;

const RED: Color32 = Color32::from_rgb(255, 111, 126);
type Meters = [[f32; 2]; BUSES];

pub struct Desk {
    fx: u8,
    pub db: Meters,
    high: Meters,
}
impl Default for Desk {
    fn default() -> Self {
        Self {
            fx: 1,
            db: [[MIN_DB; 2]; BUSES],
            high: [[MIN_DB; 2]; BUSES],
        }
    }
}
impl Desk {
    pub fn update(&mut self, ui: &Ui, engine: Option<&AudioEngine>) {
        let peaks = engine.map_or([[0.; 2]; BUSES], AudioEngine::take_mixer_peaks);
        let release = ui.input(|i| i.stable_dt) * 28.;
        for (bus, pair) in peaks.into_iter().enumerate() {
            for (i, p) in pair.into_iter().enumerate() {
                let db = 20. * p.max(0.001).log10();
                self.db[bus][i] = db.max(self.db[bus][i] - release).max(MIN_DB);
                self.high[bus][i] = db.max(self.high[bus][i]);
            }
        }
    }
}

pub fn bus_name(id: u8) -> String {
    if id == 0 {
        "Master".into()
    } else {
        format!("Insert {id}")
    }
}
pub fn route_menu(ui: &mut Ui, id: &str, bus: &mut u8) {
    egui::ComboBox::from_id_salt(id)
        .width(92.)
        .selected_text(bus_name(*bus))
        .show_ui(ui, |ui| {
            for i in 0..=INSERTS as u8 {
                ui.selectable_value(bus, i, bus_name(i));
            }
        })
        .response
        .on_hover_text("Выход в микшер · F9");
}

struct Strip {
    id: u8,
    title: String,
    gain: f32,
    pan: f32,
    muted: bool,
    solo: bool,
    suppressed: bool,
    color: Color32,
}
impl Sampler {
    pub fn mixer_status(&self) -> Value {
        let mixer = self.rack.mixer();
        let db_pair = |p: [f32; 2]| p.map(|v| (v as f64 * 10.).round() / 10.);
        let param = |v: f32| (v as f64 * 1e6).round() / 1e6;
        let channels=self.rack.rows().iter().map(|row|json!({
            "channel":row.channel().0,"name":row.source(),"insert":self.rack.bus(row.channel())
        })).collect::<Vec<_>>();
        let mut buses = vec![
            json!({"insert":0,"gain_db":param(mixer.master_db),"mute":mixer.master_muted,
            "meter_dbfs":db_pair(self.desk.db[0]),"peak_dbfs":db_pair(self.desk.high[0])}),
        ];
        for (id, bus) in &mixer.inserts {
            let i = id.0 as usize;
            buses.push(
                json!({"insert":i,"gain_db":param(bus.gain_db),"pan":param(bus.pan),"mute":bus.muted,
                "solo":bus.solo,"meter_dbfs":db_pair(self.desk.db[i]),"peak_dbfs":db_pair(self.desk.high[i])}),
            );
        }
        json!({"effects":mixer.effects,"channels":channels,"buses":buses,"visible":self.editor_tab==EditorTab::Mixer})
    }

    pub fn mix_actions(&mut self, ui: &mut Ui) {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let narrow = ui.available_width() < 260.;
            if narrow {
                ui.spacing_mut().button_padding.x = 5.;
            }
            if ui
                .button(if narrow {
                    "Сброс пиков"
                } else {
                    "Сбросить пики"
                })
                .on_hover_text("Очистить максимумы всех шин")
                .clicked()
            {
                self.desk.high = [[MIN_DB; 2]; BUSES];
            }
            for (redo, name, hint) in [
                (true, "Повтор", "Повторить · Ctrl+Y"),
                (false, "Отмена", "Отменить · Ctrl+Z"),
            ] {
                if ui
                    .add_enabled(self.rack.mix_available(redo), Button::new(name))
                    .on_hover_text(hint)
                    .clicked()
                {
                    self.error = self.rack.recall_mix(redo, &mut self.engine).err();
                }
            }
        });
    }

    fn strips(&self) -> Vec<Strip> {
        let mixer = self.rack.mixer();
        let any_solo = mixer.inserts.values().any(|b| b.solo);
        let mut strips = Vec::new();
        for (id, bus) in &mixer.inserts {
            let mut sources = Vec::<&str>::new();
            let mut seen = std::collections::BTreeSet::new();
            for row in self.rack.rows() {
                if self.rack.bus(row.channel()) as u64 == id.0 {
                    seen.insert(row.source());
                    sources.push(row.source());
                }
            }
            for lane in &self.rack.playlist().lanes {
                for clip in &lane.clips {
                    if let ClipSource::Audio { insert, asset, .. } = clip.source
                        && insert == *id
                        && let Some((name, _)) = self.rack.asset(asset)
                        && seen.insert(name)
                    {
                        sources.push(name);
                    }
                }
            }
            let title = match sources.as_slice() {
                [] => "Свободно".into(),
                [one] => one.trim_end_matches(".wav").into(),
                [one, rest @ ..] => format!("{}  +{}", one.trim_end_matches(".wav"), rest.len()),
            };
            strips.push(Strip {
                id: id.0 as u8,
                title,
                gain: bus.gain_db,
                pan: bus.pan,
                muted: bus.muted,
                solo: bus.solo,
                suppressed: any_solo && !bus.solo,
                color: PALETTE[id.0 as usize - 1],
            });
        }
        strips.push(Strip {
            id: 0,
            title: "Stereo Out".into(),
            gain: mixer.master_db,
            pan: 0.,
            muted: mixer.master_muted,
            solo: false,
            suppressed: false,
            color: MINT,
        });
        strips
    }

    fn effects(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Шина");
            route_menu(ui, "fx-bus", &mut self.desk.fx);
            let mut fx = self.rack.mixer().effects[self.desk.fx as usize];
            let old = fx;
            ui.checkbox(&mut fx.bypass, "Обход");
            ui.checkbox(&mut fx.limiter, "Лимитер");
            if ui.button("Сброс FX").clicked() {
                fx = Default::default();
            }
            ui.end_row();
            for (title, v) in [("НЧ", &mut fx.bass_db), ("ВЧ", &mut fx.treble_db)] {
                ui.label(title);
                ui.add(
                    egui::DragValue::new(v)
                        .speed(0.1)
                        .range(-12.0..=12.)
                        .suffix(" дБ"),
                );
            }
            for (title, v) in [
                ("Компрессия", &mut fx.compressor),
                ("Эхо", &mut fx.delay),
                ("Реверберация", &mut fx.room),
            ] {
                ui.label(title);
                ui.add(
                    egui::DragValue::new(v)
                        .speed(0.01)
                        .range(0.0..=1.)
                        .fixed_decimals(2),
                );
            }
            ui.label("Сайдчейн");
            egui::ComboBox::from_id_salt("key")
                .selected_text(if fx.sidechain == 0 {
                    "Свой".into()
                } else {
                    bus_name(fx.sidechain)
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut fx.sidechain, 0, "Свой");
                    for key in 1..=4 {
                        if key != self.desk.fx {
                            ui.selectable_value(&mut fx.sidechain, key, bus_name(key));
                        }
                    }
                });
            if old != fx {
                let edit = MixEdit {
                    insert: self.desk.fx,
                    bass_db: Some(fx.bass_db),
                    treble_db: Some(fx.treble_db),
                    compressor: Some(fx.compressor),
                    delay: Some(fx.delay),
                    room: Some(fx.room),
                    limiter: Some(fx.limiter),
                    bypass: Some(fx.bypass),
                    sidechain: Some(fx.sidechain),
                    ..Default::default()
                };
                self.error = self
                    .rack
                    .edit_mix(
                        &edit,
                        ui.input(|i| i.pointer.primary_down()),
                        &mut self.engine,
                    )
                    .err();
            }
        });
    }
    pub fn show_mixer(&mut self, ui: &mut Ui) {
        ui.collapsing(
            "FX   ·   Эквалайзер, динамика и пространство",
            |ui| self.effects(ui),
        );
        if !ui.input(|i| i.pointer.primary_down()) {
            self.rack.end_mix_gesture();
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("ВЫХОД").size(11.).strong().color(MUTED));
            if let Some(mut channel) = self.rack.selected_channel() {
                egui::ComboBox::from_id_salt("mixer-source")
                    .width(166.)
                    .truncate()
                    .selected_text(self.rack.selected_label().unwrap_or_default())
                    .show_ui(ui, |ui| {
                        for (i, r) in self.rack.rows().iter().enumerate() {
                            ui.selectable_value(
                                &mut channel,
                                r.channel(),
                                format!("{}. {}", i + 1, r.source()),
                            );
                        }
                    });
                if Some(channel) != self.rack.selected_channel() {
                    self.rack.select_channel(channel);
                }
                let (arrow, _) = ui.allocate_exact_size(vec2(16., 20.), Sense::hover());
                ui.painter()
                    .arrow(arrow.left_center(), vec2(16., 0.), (1.5, MUTED));
                let mut bus = self.rack.bus(channel);
                route_menu(ui, "mixer-out", &mut bus);
                if bus != self.rack.bus(channel) {
                    self.error = self
                        .rack
                        .edit_mix(
                            &MixEdit {
                                insert: bus,
                                channel: Some(channel.0),
                                ..Default::default()
                            },
                            false,
                            &mut self.engine,
                        )
                        .err();
                }
            } else {
                ui.label("Стойка пуста");
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let solo = self
                    .rack
                    .mixer()
                    .inserts
                    .values()
                    .filter(|b| b.solo)
                    .count();
                if solo > 0
                    && ui
                        .button(
                            RichText::new(format!("SOLO  ×{solo}"))
                                .strong()
                                .color(ACCENT),
                        )
                        .on_hover_text("Снять все Solo")
                        .clicked()
                {
                    self.error = self.rack.clear_solo(&mut self.engine).err();
                }
                if ui.available_width() > 228. {
                    ui.label(
                        RichText::new("Двойной клик  ·  вернуть в ноль")
                            .size(12.)
                            .color(MUTED),
                    );
                }
            });
        });
        let (area, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let gap = 8.;
        let w = (area.width() - gap * BUSES as f32) / BUSES as f32;
        for (index, strip) in self.strips().into_iter().enumerate() {
            let i = strip.id as usize;
            let x = area.left() + (w + gap) * index as f32 + if i == 0 { gap } else { 0. };
            let rect = Rect::from_min_size(pos2(x, area.top()), vec2(w, area.height()));
            let response = ui.push_id(("bus", i), |ui| {
                strip.draw(ui, rect, self.desk.db[i], &mut self.desk.high[i])
            });
            if let Some((edit, dragging)) = response.inner {
                self.error = self.rack.edit_mix(&edit, dragging, &mut self.engine).err();
            }
        }
    }
}

// Allocate the upper half to the most useful range (-12..+6 dB).
fn unit(db: f32) -> f32 {
    let db = db.clamp(MIN_DB, MAX_DB);
    if db < -12. {
        (db - MIN_DB) / 96.
    } else {
        0.5 + (db + 12.) / 36.
    }
}
fn db_at(x: f32) -> f32 {
    if x < 0.5 {
        MIN_DB + 96. * x
    } else {
        -12. + 36. * (x - 0.5)
    }
}
fn label(db: f32) -> String {
    if db <= MIN_DB {
        "−INF".into()
    } else {
        format!("{db:+.1}")
    }
}

impl Strip {
    fn draw(
        &self,
        ui: &mut Ui,
        r: Rect,
        levels: [f32; 2],
        high: &mut [f32; 2],
    ) -> Option<(MixEdit, bool)> {
        let p = ui.painter().clone();
        let master = self.id == 0;
        let x = r.center().x;
        let y = r.top();
        let tint = self.color;
        let dim = self.suppressed || self.muted;
        let pad = 10.;
        let inner = r.shrink(pad).width();
        let mut edit = MixEdit {
            insert: self.id,
            ..Default::default()
        };
        let mut drag = false;
        p.rect_filled(
            r,
            8,
            if master {
                Color32::from_rgb(29, 43, 48)
            } else {
                PANEL
            },
        );
        p.rect_stroke(
            r,
            8,
            (1., if master { INSERT_ON } else { EDGE }),
            StrokeKind::Inside,
        );
        p.rect_filled(
            Rect::from_min_size(r.min + vec2(pad, 9.), vec2(inner, 3.)),
            2,
            if dim { EDGE } else { tint },
        );
        let header = if master {
            "MASTER".into()
        } else {
            format!("INSERT  {:02}", self.id)
        };
        p.text(
            pos2(x, y + 30.),
            Align2::CENTER_CENTER,
            header,
            FontId::monospace(12.),
            if dim { MUTED } else { tint },
        );
        let name = Rect::from_center_size(pos2(x, y + 52.), vec2(inner, 20.));
        p.with_clip_rect(name.intersect(ui.clip_rect())).text(
            name.center(),
            Align2::CENTER_CENTER,
            &self.title,
            FontId::proportional(14.),
            if dim { MUTED } else { INK },
        );
        ui.interact(name, ui.scope_id().with("title"), Sense::hover())
            .on_hover_text(&self.title);
        let toggle = |ui: &mut Ui, rect, text: &str, on: bool, c: Color32| {
            ui.put(
                rect,
                Button::new(RichText::new(text).size(12.).strong().color(if on {
                    BG
                } else {
                    INK
                }))
                .fill(if on { c } else { BUTTON_OFF }),
            )
        };
        let sw = if master { inner } else { (inner - 6.) / 2. };
        let m = Rect::from_min_size(pos2(r.left() + pad, y + 71.), vec2(sw, 26.));
        if toggle(ui, m, if master { "MUTE" } else { "M" }, self.muted, RED)
            .on_hover_text("Выключить звук")
            .clicked()
        {
            edit.mute = Some(!self.muted);
        }
        if !master
            && toggle(ui, m.translate(vec2(sw + 6., 0.)), "S", self.solo, ACCENT)
                .on_hover_text("Соло · можно включить на нескольких шинах")
                .clicked()
        {
            edit.solo = Some(!self.solo);
        }
        let compact = r.height() < 502.;
        let pan_height = if compact { 54. } else { 82. };
        let knob = Rect::from_min_size(pos2(r.left() + pad, y + 100.), vec2(inner, pan_height));
        let pan_label = if self.pan == 0. {
            "C".into()
        } else {
            format!(
                "{} {:02.0}",
                if self.pan < 0. { "L" } else { "R" },
                self.pan.abs() * 100.
            )
        };
        if master {
            let over = high.iter().any(|&db| db > 0.);
            let center = knob.center();
            p.text(
                center - vec2(0., 11.),
                Align2::CENTER_CENTER,
                if over { "CLIP" } else { "L       R" },
                FontId::monospace(11.),
                if over { RED } else { MUTED },
            );
            for (i, db) in levels.iter().enumerate() {
                p.text(
                    center + vec2(if i == 0 { -24. } else { 24. }, 9.),
                    Align2::CENTER_CENTER,
                    label(*db),
                    FontId::monospace(13.),
                    if *db > 0. { RED } else { tint },
                );
            }
        } else {
            let response = ui
                .interact(knob, ui.scope_id().with("pan"), Sense::click_and_drag())
                .on_hover_text("Баланс L / R · тяните вбок или вверх · двойной клик в центр")
                .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            if response.double_clicked() {
                edit.pan = Some(0.);
            } else if response.dragged() {
                let delta = response.drag_delta();
                edit.pan = Some((self.pan + (delta.x - delta.y) * 0.01).clamp(-1., 1.));
                drag = true;
            }
            let radius = if compact { 12. } else { 20. };
            let c = knob.center() - vec2(0., 8.);
            p.circle_filled(c, radius - 2., BG);
            let pt = |pan: f32, rad: f32| {
                let a = pan * 2.35;
                c + vec2(a.sin(), -a.cos()) * rad
            };
            for i in -15..15 {
                let t = i as f32 / 15.;
                let u = (i + 1) as f32 / 15.;
                let on = (t >= 0. && t < self.pan) || (u <= 0. && u > self.pan);
                p.line_segment(
                    [pt(t, radius), pt(u, radius)],
                    (2.5, if on { tint } else { EDGE }),
                );
            }
            p.line_segment(
                [pt(self.pan, radius * 0.32), pt(self.pan, radius - 2.)],
                (2., if response.hovered() { tint } else { INK }),
            );
            p.text(
                knob.center_bottom() - vec2(0., 10.),
                Align2::CENTER_CENTER,
                format!("PAN  {pan_label}"),
                FontId::monospace(11.),
                MUTED,
            );
        }

        let top = knob.bottom() + 15.;
        let bottom = (r.bottom() - 84.).max(top + 50.);
        let at = |db| bottom - unit(db) * (bottom - top);
        let rail = x - inner * 0.29;
        let vu = x + inner * 0.31;
        let bar = (inner * 0.087).clamp(6., 12.);
        let thickness = (inner * 0.37).min(42.);
        p.rect_filled(
            Rect::from_min_max(pos2(rail - 3., top), pos2(rail + 3., bottom)),
            3,
            BG,
        );
        for db in [
            6., 3., 0., -3., -6., -9., -12., -18., -24., -30., -36., -48., -60.,
        ] {
            if bottom - top < 232. && matches!(db, 3. | -3. | -9. | -18. | -30.) {
                continue;
            }
            if bottom - top < 158. && matches!(db, -6. | -36.) {
                continue;
            }
            let ty = at(db);
            let color = if db == 0. { INK } else { MUTED };
            p.line_segment(
                [pos2(rail + 6., ty), pos2(rail + thickness * 0.47, ty)],
                (1., if db == 0. { INK } else { EDGE }),
            );
            p.text(
                pos2(x + 2., ty),
                Align2::CENTER_CENTER,
                if db > 0. {
                    format!("+{db}")
                } else {
                    format!("{db}")
                },
                FontId::monospace(10.),
                color,
            );
        }
        for (ch, db) in levels.into_iter().enumerate() {
            let cx = vu + (ch as f32 - 0.5) * (bar + 3.);
            let center = pos2(cx, (top + bottom) * 0.5);
            let trough = Rect::from_center_size(center, vec2(bar, bottom - top));
            p.rect_filled(trough, 2, BG);
            for (a, b, color) in [(MIN_DB, -9., MINT), (-9., 0., ACCENT), (0., MAX_DB, RED)] {
                if db > a {
                    p.rect_filled(
                        Rect::from_min_max(
                            pos2(trough.left(), at(db.min(b))),
                            pos2(trough.right(), at(a)),
                        ),
                        0,
                        color,
                    );
                }
            }
            for i in 1..((bottom - top) / 5.) as usize {
                let y = bottom - i as f32 * 5.;
                p.line_segment([pos2(trough.left(), y), pos2(trough.right(), y)], (1., BG));
            }
            if high[ch] > MIN_DB {
                let y = at(high[ch]);
                p.line_segment(
                    [pos2(trough.left(), y), pos2(trough.right(), y)],
                    (2., if high[ch] > 0. { RED } else { INK }),
                );
            }
        }
        let zone = Rect::from_min_max(pos2(r.left() + 3., top - 12.), pos2(x - 3., bottom + 12.));
        let response = ui
            .interact(zone, ui.scope_id().with("gain"), Sense::click_and_drag())
            .on_hover_text("Уровень · двойной клик 0 дБ")
            .on_hover_cursor(egui::CursorIcon::ResizeVertical);
        if response.double_clicked() {
            edit.gain_db = Some(0.);
        } else if (response.dragged() || response.clicked())
            && let Some(pos) = response.interact_pointer_pos()
        {
            let db = db_at(((bottom - pos.y) / (bottom - top)).clamp(0., 1.));
            edit.gain_db = Some(if db.abs() < 0.25 {
                0.
            } else {
                (db * 10.).round() / 10.
            });
            drag = response.dragged();
        }
        let cap = Rect::from_center_size(pos2(rail, at(self.gain)), vec2(thickness, 24.));
        p.rect_filled(cap.translate(vec2(0., 3.)), 4, BG);
        p.rect_filled(
            cap,
            4,
            if response.hovered() || response.dragged() {
                tint
            } else if dim {
                MUTED
            } else {
                INK
            },
        );
        p.line_segment([cap.left_center(), cap.right_center()], (2., SIDE));
        let peak = high[0].max(high[1]);
        let readout = Rect::from_center_size(pos2(x, r.bottom() - 54.), vec2(inner, 20.));
        p.text(
            readout.center(),
            Align2::CENTER_CENTER,
            if self.muted {
                "MUTED".into()
            } else if self.suppressed {
                "SOLO CUT".into()
            } else {
                format!("↑ {} dB", label(peak))
            },
            FontId::monospace(11.),
            if peak > 0. { RED } else { MUTED },
        );
        if ui
            .interact(readout, ui.scope_id().with("peak"), Sense::click())
            .on_hover_text("Сброс пика шины")
            .clicked()
        {
            *high = [MIN_DB; 2];
        }
        let mut gain = self.gain;
        let db = ui
            .put(
                Rect::from_center_size(pos2(x, r.bottom() - 24.), vec2(inner.min(100.), 28.)),
                egui::DragValue::new(&mut gain)
                    .speed(0.1)
                    .range(MIN_DB..=MAX_DB)
                    .fixed_decimals(1)
                    .suffix(" dB"),
            )
            .on_hover_text("Введите точный уровень · −60 дБ выключает звук");
        if db.changed() {
            edit.gain_db = Some(gain);
            drag = db.dragged();
        }
        (edit.pan.is_some() || edit.gain_db.is_some() || edit.mute.is_some() || edit.solo.is_some())
            .then_some((edit, drag))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fader_scale_matches_labels_and_round_trips() {
        for db in -600..=60 {
            let gain = db as f32 / 10.;
            assert!((db_at(unit(gain)) - gain).abs() < 0.00001);
        }
        assert_eq!(unit(MIN_DB), 0.);
        assert_eq!(unit(-12.), 0.5);
        assert_eq!(unit(MAX_DB), 1.);
    }
}
