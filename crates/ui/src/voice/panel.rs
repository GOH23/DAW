use super::*;
use crate::{
    ACCENT, INK, MINT, MUTED, Mode,
    design::{EDGE, SIDE},
};
use eframe::egui::{self, Align2, Color32, FontId, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
const BAR: u64 = 3840;
const PLAY_HINT: &str = "Текущая версия Song от видимого такта. Сначала примените черновик.";
const EDIT_HINT: &str =
    "Двойной клик добавляет ноту. Правый край меняет длину. Ctrl+Z отменяет правку.";
const MATCH_HINT: &str =
    "Заменить звук по изменённому слогу или фонемам. Выбирается запись близкой высоты и длины.";
const UNIT_HINT: &str =
    "Выберите записанный слог для замены звука. Поля текста и фонем служат для разметки.";
const MARK_HINT: &str = "Записать слог, фонемы и длину согласной в разметку выбранной исходной записи. Сам WAV сохраняется.";
fn key_name(k: u8) -> String {
    let names = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    format!("{}{}", names[k as usize % 12], k / 12 - 1)
}

impl Sampler {
    pub fn voice_panel(&mut self, ui: &mut Ui, tick: Option<f64>) {
        let mut editor = std::mem::take(&mut self.voice);
        egui::ScrollArea::vertical()
            .id_salt("voice_editor")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                editor.show(ui, self, tick);
            });
        self.voice = editor;
    }
}

impl Editor {
    fn show(&mut self, ui: &mut Ui, s: &mut Sampler, tick: Option<f64>) {
        let mut list = vec![];
        for (i, lane) in s.rack.playlist().lanes.iter().enumerate() {
            for (j, p) in lane.clips.iter().enumerate() {
                if let ClipSource::Audio { asset, .. } = p.source
                    && let Some((name, _)) = s.rack.asset(asset)
                {
                    let label = format!("{} · {}    /    т. {}", i + 1, name, p.start / BAR + 1);
                    list.push((
                        Slot { lane: i, index: j },
                        label,
                        s.rack.vocal_take(asset).is_some(),
                    ));
                }
            }
        }
        if list.is_empty() {
            ui.heading("Вокальный Piano Roll");
            if self.dirty(&s.rack) && ui.button("Сбросить черновик удалённого клипа").clicked()
            {
                self.reset();
            }
            ui.label("Добавьте вокальный WAV в Playlist, затем выберите его здесь.");
            return;
        }
        let current = self
            .target
            .as_ref()
            .filter(|t| t.current(s))
            .map(|t| t.slot);
        let selected = s
            .rack
            .selection()
            .filter(|id| list.iter().any(|a| a.0 == *id));
        let dirty = self.dirty(&s.rack);
        let busy = self.pending.is_some();
        let fallback = list.iter().find(|x| x.2).unwrap_or(&list[0]).0;
        let mut slot = if dirty {
            current.unwrap_or(fallback)
        } else {
            selected.or(current).unwrap_or(fallback)
        };
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(!busy, |ui| {
                egui::ComboBox::from_id_salt("voice_lane")
                    .width(ui.available_width().min(300.))
                    .truncate()
                    .selected_text(list.iter().find(|x| x.0 == slot).map_or("Клип", |x| &x.1))
                    .show_ui(ui, |ui| {
                        for (id, name, _) in &list {
                            if ui
                                .add_enabled(!dirty, egui::Button::selectable(*id == slot, name))
                                .clicked()
                            {
                                slot = *id;
                            }
                        }
                    });
            });
            if busy {
                ui.spinner();
                ui.label("Готовлю вокал");
            } else if dirty {
                ui.colored_label(ACCENT, "Черновик");
            } else if let Some(t) = s.rack.playlist().clip(slot)
                && let ClipSource::Audio { asset, .. } = t.source
                && let Some(v) = s.rack.vocal_take(asset)
            {
                ui.colored_label(MINT, format!("Нот · {}", v.score.notes.len()));
                ui.small(format!("{} BPM", v.score.bpm));
            }
        });
        let Ok(target) = Target::new(&s.rack, slot, s.project_epoch) else {
            return;
        };
        if self.target.as_ref() != Some(&target) {
            if dirty {
                ui.colored_label(ACCENT, "Клип изменился. Черновик нельзя применить.");
                if ui.button("Сбросить черновик").clicked() {
                    self.load(s, target, 0);
                }
                return;
            }
            s.rack.select_slot(Some(slot));
            let index = if self.target.as_ref().is_some_and(|t| t.slot == slot) {
                self.selected
            } else {
                0
            };
            self.load(s, target.clone(), index);
        }
        if let Some(e) = &self.error {
            ui.colored_label(ACCENT, e);
        }
        if self.draft.is_none() {
            ui.add_space(10.);
            ui.heading("Мелодия из записи");
            ui.label("Выберите отдельный голос. Анализ первых 120 с найдёт устойчивые ноты и сохранит исходный WAV. Текст и фонемы можно вписать вручную.");
            if ui
                .add_enabled(!busy, crate::button("Распознать ноты", 168., true))
                .clicked()
                && let Err(e) = self.start(s, target, None, 0)
            {
                self.error = Some(e.to_string());
            }
            return;
        }
        let mut score = self.draft.take().unwrap();
        let (_, clip) = s.rack.asset(target.asset()).expect("listed audio clip");
        let rate = clip.rate();
        let limit = (clip.frames().len() as f64 * score.bpm * 16. / rate as f64).round() as u64;
        let ClipSource::Audio { offset_frames, .. } = target.position.source else {
            unreachable!()
        };
        let origin =
            target.position.start as f64 - offset_frames as f64 * target.bpm * 16. / rate as f64;
        let bpm = score.bpm;
        let to_song = |t: u64| (origin + t as f64 * target.bpm / bpm).round().max(0.) as u64;
        let local = tick.map(|p| (p - origin) * score.bpm / target.bpm);
        let mut reset = false;
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button("<")
                    .on_hover_text("Предыдущий фрагмент")
                    .clicked()
                {
                    self.bar = self.bar.saturating_sub(self.bars);
                }
                let mut bar = self.bar + 1;
                ui.add(
                    egui::DragValue::new(&mut bar)
                        .prefix("Такт ")
                        .range(1..=limit.div_ceil(BAR).max(1)),
                )
                .on_hover_text("От начала исходного WAV");
                self.bar = bar - 1;
                if ui.button(">").clicked() {
                    self.bar = (self.bar + self.bars).min(limit.saturating_sub(1) / BAR);
                }
                ui.selectable_value(&mut self.bars, 2, "2 т.");
                ui.selectable_value(&mut self.bars, 4, "4 т.");
                egui::ComboBox::from_id_salt("voice_snap")
                    .width(66.)
                    .selected_text(format!("1/{}", BAR / self.snap))
                    .show_ui(ui, |ui| {
                        for q in [960, 480, 240, 120, 60] {
                            ui.selectable_value(&mut self.snap, q, format!("1/{}", BAR / q));
                        }
                    });
                if ui.button("К ноте").clicked() {
                    self.focus_note(&score);
                }
                if ui.button("Ниже").clicked() {
                    self.center = self.center.saturating_sub(5).max(24);
                }
                if ui.button("Выше").clicked() {
                    self.center = (self.center + 5).min(100);
                }
                if ui.button("Слушать").on_hover_text(PLAY_HINT).clicked() {
                    let at = to_song(self.bar * BAR).max(target.position.start);
                    self.error = if at >= target.position.end().unwrap_or_default() {
                        Some("Такт за границей клипа".into())
                    } else {
                        s.rack.play_from(Mode::Song, at, &mut s.engine).err()
                    };
                }
                if ui.button("Стоп").clicked() {
                    s.stop_loop();
                }
            });
            let phrase = score
                .notes
                .iter()
                .filter(|n| n.start >= self.bar * BAR && n.start < (self.bar + self.bars) * BAR)
                .map(|n| n.text.as_str())
                .collect::<String>();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("SONG   {:02}", 1 + to_song(self.bar * BAR) / BAR))
                        .color(MUTED)
                        .monospace(),
                );
                ui.separator();
                ui.add(
                    egui::Label::new(
                        RichText::new(if phrase.is_empty() {
                            "Слоги"
                        } else {
                            &phrase
                        })
                        .size(18.)
                        .color(INK),
                    )
                    .truncate(),
                );
            });
            self.grid(
                ui,
                &mut score,
                limit,
                local,
                s.rack.waveform(target.asset()),
                rate,
            );
            self.inspector(ui, &mut score, limit);
            ui.separator();
            let changed = s
                .rack
                .vocal_take(target.asset())
                .is_some_and(|t| t.score != score);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(changed, crate::button("Применить", 120., true))
                    .clicked()
                    && let Err(e) =
                        self.start(s, target.clone(), Some(score.clone()), self.selected)
                {
                    self.error = Some(e.to_string());
                }
                reset = ui
                    .add_enabled(changed, egui::Button::new("Сбросить"))
                    .clicked();
                ui.small(EDIT_HINT);
            });
        });
        if reset {
            self.load(s, target, self.selected);
        } else {
            self.draft = Some(score);
        }
    }

    fn focus_note(&mut self, score: &Score) {
        if let Some(n) = score.notes.get(self.selected) {
            self.bar = n.start / BAR;
            self.center = n.key;
        }
    }

    fn grid(
        &mut self,
        ui: &mut Ui,
        d: &mut Score,
        limit: u64,
        playhead: Option<f64>,
        wave: Option<&Waveform>,
        rate: u32,
    ) {
        let h = (ui.available_height() - 223.).clamp(286., 580.);
        let (outer, hit) =
            ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click_and_drag());
        let r = Rect::from_min_max(outer.min + vec2(47., 72.), outer.max);
        let paint = ui.painter_at(outer);
        paint.rect_filled(outer, 5., SIDE);
        let start = BAR * self.bar;
        let width = BAR * self.bars;
        let px = r.width() / width as f32;
        let high = (self.center + 7).clamp(38, 100);
        let dy = r.height() / 15.;
        let x = |t: u64| r.left() + (t as f32 - start as f32) * px;
        let y = |k: u8| r.top() + (high as f32 - k as f32) * dy;
        // Match the last applied PCM against the draft's beat grid. Sampling
        // cached peaks here keeps painting independent of the WAV length.
        if let Some(wave) = wave {
            let mid = outer.top() + 48.;
            paint.text(
                pos2(outer.left() + 22., mid),
                Align2::CENTER_CENTER,
                "WAV",
                FontId::monospace(11.),
                MUTED,
            );
            paint.hline(r.x_range(), mid, Stroke::new(1., EDGE));
            let selected = d.notes.get(self.selected);
            let per_pixel = width as f64 / r.width().max(1.) as f64;
            let frame = |t: f64| (t * rate as f64 / (16. * d.bpm)) as usize;
            for i in 0..r.width() as usize {
                let t = start as f64 + i as f64 * per_pixel;
                let Some(v) = wave.draw_peak(frame(t), frame(t + per_pixel)) else {
                    break;
                };
                let active = selected
                    .is_some_and(|n| t >= n.start as f64 && t < (n.start + n.length) as f64);
                let a = 21. * v.sqrt().min(1.);
                paint.vline(
                    r.left() + i as f32,
                    mid - a..=mid + a,
                    Stroke::new(
                        1.,
                        if active {
                            ACCENT
                        } else {
                            MINT.gamma_multiply(0.7)
                        },
                    ),
                );
            }
        }
        for k in high - 14..=high {
            let black = matches!(k % 12, 1 | 3 | 6 | 8 | 10);
            let area = Rect::from_min_size(pos2(outer.left(), y(k)), vec2(outer.width(), dy));
            paint.rect_filled(
                area,
                0.,
                if black {
                    Color32::from_rgb(15, 19, 27)
                } else {
                    Color32::from_rgb(25, 30, 40)
                },
            );
            paint.rect_filled(
                Rect::from_min_size(area.min, vec2(45., dy - 1.)),
                2.,
                if black {
                    SIDE
                } else {
                    Color32::from_rgb(43, 51, 66)
                },
            );
            paint.text(
                pos2(area.left() + 22., area.center().y),
                Align2::CENTER_CENTER,
                key_name(k),
                FontId::monospace(11.),
                if k % 12 == 0 { MINT } else { INK },
            );
            if k % 12 == 0 {
                paint.hline(r.x_range(), area.bottom(), Stroke::new(1., EDGE));
            }
        }
        for i in 0..=width / 240 {
            let t = start + i * 240;
            let col = if i % 16 == 0 {
                MUTED
            } else if i % 4 == 0 {
                Color32::from_rgb(68, 79, 99)
            } else {
                EDGE
            };
            paint.vline(
                x(t),
                r.y_range(),
                Stroke::new(if i % 4 == 0 { 1. } else { 0.45 }, col),
            );
            if i % 4 == 0 {
                paint.text(
                    pos2(x(t) + 5., outer.top() + 13.),
                    Align2::LEFT_CENTER,
                    format!("{:02}.{}", t / BAR + 1, t % BAR / 960 + 1),
                    FontId::monospace(11.),
                    if i % 16 == 0 { INK } else { MUTED },
                );
            }
        }
        let painter = paint.with_clip_rect(r.intersect(ui.clip_rect()));
        if x(limit) < r.right() {
            painter.rect_filled(
                Rect::from_min_max(pos2(x(limit), r.top()), r.max),
                0.,
                Color32::from_black_alpha(125),
            );
        }
        let pointer = hit.interact_pointer_pos();
        let mut found = false;
        for (i, n) in d.notes.iter().enumerate() {
            if n.start + n.length <= start
                || n.start >= start + width
                || n.key > high
                || n.key < high - 14
            {
                continue;
            }
            let rect = Rect::from_min_size(
                pos2(x(n.start) + 1., y(n.key) + 1.),
                vec2((n.length as f32 * px - 2.).max(3.), dy - 2.),
            );
            if (hit.clicked() || hit.drag_started())
                && let Some(p) = ui.input(|a| a.pointer.press_origin()).or(pointer)
                && rect.contains(p)
            {
                found = true;
                self.selected = i;
                if hit.drag_started() {
                    self.drag = Some((i, n.clone(), rect.right() - p.x < 8.));
                }
            }
            let color = if i == self.selected { ACCENT } else { MINT };
            painter.rect_filled(rect, 3., color);
            let ink = Color32::from_rgb(16, 43, 48);
            if n.vibrato > 0 {
                let mut last = None;
                for j in 0..=72 {
                    let f = j as f32 / 72.;
                    let phase = f * n.length as f32 / (16. * d.bpm as f32)
                        * n.speed as f32
                        * std::f32::consts::TAU;
                    let p = pos2(
                        rect.left() + rect.width() * f,
                        rect.center().y
                            + phase.sin() * rect.height() * 0.32 * (n.vibrato as f32 / 45.).min(1.),
                    );
                    if let Some(q) = last {
                        painter
                            .line_segment([q, p], Stroke::new(1.3, Color32::from_black_alpha(72)));
                    }
                    last = Some(p);
                }
            }
            if rect.width() > 14. {
                let text = if rect.width() > 108. && !n.text.is_empty() && !n.phones.is_empty() {
                    format!("{}   [{}]   {}", n.text, n.phones, key_name(n.key))
                } else if !n.text.is_empty() {
                    n.text.clone()
                } else if !n.phones.is_empty() {
                    n.phones.clone()
                } else {
                    key_name(n.key)
                };
                let clipped = painter.with_clip_rect(rect.intersect(r).intersect(ui.clip_rect()));
                clipped.text(
                    pos2(rect.left() + 4., rect.center().y),
                    Align2::LEFT_CENTER,
                    text,
                    FontId::proportional((dy - 5.).clamp(10., 15.)),
                    ink,
                );
                clipped.vline(
                    rect.right() - 3.,
                    rect.y_range().shrink(4.),
                    Stroke::new(1., Color32::from_black_alpha(70)),
                );
            }
        }
        if let Some(p) = playhead {
            let x = x(p.max(0.) as u64);
            if r.left() <= x && x <= r.right() {
                paint.vline(
                    x,
                    outer.top() + 24. ..=r.bottom(),
                    Stroke::new(1.7, Color32::WHITE),
                );
            }
        }
        let grid = self.snap as i64;
        if let Some(delta) = hit.total_drag_delta()
            && let Some((i, ref n, resize)) = self.drag
            && i < d.notes.len()
        {
            let dt = (delta.x / px / grid as f32).round() as i64 * grid;
            let left = if i == 0 {
                0
            } else {
                d.notes[i - 1].start + d.notes[i - 1].length
            };
            let right = d.notes.get(i + 1).map_or(limit, |v| v.start);
            let note = &mut d.notes[i];
            if resize {
                let max = right.saturating_sub(n.start);
                note.length = n
                    .length
                    .saturating_add_signed(dt)
                    .clamp(self.snap.min(max), max);
            } else {
                note.start = n
                    .start
                    .saturating_add_signed(dt)
                    .clamp(left, right.saturating_sub(n.length).max(left));
                let base = d.units[n.unit].key;
                note.key = (n.key as i32 - (delta.y / dy).round() as i32)
                    .clamp((base - 12).max(24) as i32, (base + 12).min(100) as i32)
                    as u8;
            }
        }
        if hit.drag_stopped() {
            self.drag = None;
        }
        if hit.double_clicked()
            && !found
            && let Some(p) = pointer
            && r.contains(p)
        {
            let t = start + ((p.x - r.left()) / px / self.snap as f32).floor() as u64 * self.snap;
            let key = high - (((p.y - r.top()) / dy) as u8).min(14);
            let at = d.notes.partition_point(|n| n.start < t);
            let end = d.notes.get(at).map_or(limit, |n| n.start);
            if end >= t + self.snap
                && (at == 0 || d.notes[at - 1].start + d.notes[at - 1].length <= t)
            {
                let source = d.notes.get(self.selected).map_or(0, |n| n.unit);
                let mut n = Note::from_unit(source, &d.units[source]);
                n.key = key.clamp((n.key - 12).max(24), (n.key + 12).min(100));
                n.start = t;
                n.length = self.snap.max(480).min(end - t);
                d.notes.insert(at, n);
                self.selected = at;
            }
        }
    }

    fn inspector(&mut self, ui: &mut Ui, d: &mut Score, limit: u64) {
        if d.notes.is_empty() {
            ui.small("Двойной клик по сетке добавит слог.");
            return;
        }
        self.selected = self.selected.min(d.notes.len() - 1);
        let mut ix = self.selected + 1;
        ui.horizontal_wrapped(|ui| {
            ui.label("Нота");
            if ui.button("‹").clicked() {
                ix = ix.saturating_sub(1).max(1);
            }
            ui.add(egui::DragValue::new(&mut ix).range(1..=d.notes.len()));
            if ui.button("›").clicked() {
                ix = (ix + 1).min(d.notes.len());
            }
            if ix != self.selected + 1 {
                self.selected = ix - 1;
                self.focus_note(d);
            }
            let n = &mut d.notes[self.selected];
            ui.separator();
            ui.label("Слог");
            ui.add(
                egui::TextEdit::singleline(&mut n.text)
                    .desired_width(68.)
                    .hint_text("そ"),
            );
            ui.label("Фонемы");
            ui.add(
                egui::TextEdit::singleline(&mut n.phones)
                    .desired_width(80.)
                    .hint_text("s o"),
            );
            let u = &d.units[n.unit];
            let by_phone = !n.phones.is_empty() && n.phones != u.phones;
            let by_text = !n.text.is_empty() && n.text != u.text;
            let alt = d
                .units
                .iter()
                .enumerate()
                .filter(|(_, candidate)| {
                    n.key.abs_diff(candidate.key) <= 12
                        && (by_phone || by_text)
                        && (!by_phone || n.phones == candidate.phones)
                        && (!by_text || n.text == candidate.text)
                })
                .min_by_key(|(_, candidate)| {
                    (
                        n.key.abs_diff(candidate.key),
                        n.length.abs_diff(candidate.length),
                    )
                });
            if ui
                .add_enabled(alt.is_some(), egui::Button::new("Подобрать"))
                .on_hover_text(MATCH_HINT)
                .clicked()
                && let Some((j, u)) = alt
            {
                n.use_unit(j, u);
            }
            egui::ComboBox::from_id_salt("sample_unit")
                .width(173.)
                .truncate()
                .selected_text(format!(
                    "Запись {} · {}",
                    n.unit + 1,
                    d.units[n.unit].phones
                ))
                .show_ui(ui, |ui| {
                    for (j, u) in d.units.iter().enumerate() {
                        if ui
                            .selectable_label(
                                n.unit == j,
                                format!(
                                    "{}   {}    {}    {}",
                                    j + 1,
                                    u.text,
                                    u.phones,
                                    key_name(u.key)
                                ),
                            )
                            .clicked()
                        {
                            n.use_unit(j, u);
                            n.key = n.key.clamp(u.key - 12, u.key + 12);
                        }
                    }
                })
                .response
                .on_hover_text(UNIT_HINT);
            let u = &mut d.units[n.unit];
            let changed = n.text != u.text || n.phones != u.phones || n.pickup_ms != u.pickup_ms;
            if ui
                .add_enabled(changed, egui::Button::new("Разметить"))
                .on_hover_text(MARK_HINT)
                .clicked()
            {
                u.text.clone_from(&n.text);
                u.phones.clone_from(&n.phones);
                u.pickup_ms = n.pickup_ms;
            }
        });
        let i = self.selected;
        let left = if i > 0 {
            d.notes[i - 1].start + d.notes[i - 1].length
        } else {
            0
        };
        let right = d.notes.get(i + 1).map_or(limit, |n| n.start);
        let n = &mut d.notes[i];
        let base = d.units[n.unit].key;
        let mut del = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Высота");
            ui.colored_label(ACCENT, key_name(n.key));
            ui.add(
                egui::DragValue::new(&mut n.key).range((base - 12).max(24)..=(base + 12).min(100)),
            );
            ui.add(
                egui::DragValue::new(&mut n.cents)
                    .range(-100..=100)
                    .suffix(" ct"),
            );
            ui.label("Старт");
            ui.add(
                egui::DragValue::new(&mut n.start)
                    .range(left..=right.saturating_sub(n.length).max(left))
                    .speed(4.),
            );
            ui.label("Длина");
            let max = right.saturating_sub(n.start);
            let min = ((d.bpm * 0.16).ceil() as u64).min(n.length).min(max);
            ui.add(
                egui::DragValue::new(&mut n.length)
                    .range(min..=max)
                    .speed(4.),
            );
            ui.label("Согласная");
            ui.add(
                egui::DragValue::new(&mut n.pickup_ms)
                    .range(0..=250)
                    .suffix(" мс"),
            );
            if ui.button("Удалить").clicked() {
                del = true;
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Вибрато");
            ui.add(egui::Slider::new(&mut n.vibrato, 0..=150).suffix(" ct"));
            ui.add(
                egui::DragValue::new(&mut n.speed)
                    .range(2.0..=10.)
                    .speed(0.05)
                    .suffix(" Гц"),
            );
            ui.label("Дыхание");
            ui.add(egui::Slider::new(&mut n.breath, 0..=100).suffix(" %"));
            ui.label("Уровень");
            ui.add(
                egui::DragValue::new(&mut n.gain_db)
                    .range(-36..=12)
                    .suffix(" дБ"),
            );
        });
        if del {
            d.notes.remove(i);
            self.selected = i.min(d.notes.len().saturating_sub(1));
        }
    }
}
