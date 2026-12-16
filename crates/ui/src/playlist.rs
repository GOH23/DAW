//! Playlist interaction and drawing. Gestures preview a single placement and
//! commit once on release. The arrangement itself lives in the project.
use super::*;
use crate::{
    design::{EDGE, PALETTE, SIDE},
    rack::RackTransport,
    sequencer::{BAR_TICKS, ClipClock, STEP_TICKS},
};
use egui::{Align2, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, StrokeKind};
use project_model::{ClipSource, MASTER, PPQ, Placement, Slot, Tick};

const LABEL: f32 = 120.;
const MAX_BARS: u64 = 1024;
#[derive(Clone, Copy, PartialEq)]
enum Tool {
    Move,
    Left,
    Right,
}

struct Drag {
    slot: Slot,
    tool: Tool,
    origin: Pos2,
    original: Placement,
    preview: Placement,
    lane: usize,
}

pub struct WavDrop(pub String, pub Clip, pub Waveform);

pub struct Timeline {
    pub pattern_focus: bool,
    pub use_wav: bool,
    drag: Option<Drag>,
    first: Tick,
    bars: u64,
    grid: Tick,
    pin: bool,
    follow: bool,
    reveal: Option<usize>,
}

impl Default for Timeline {
    fn default() -> Self {
        Self {
            use_wav: false,
            pattern_focus: false,
            drag: None,
            first: 0,
            bars: 8,
            grid: PPQ,
            pin: true,
            follow: true,
            reveal: None,
        }
    }
}

#[derive(Clone, Copy)]
struct Scale {
    first: Tick,
    pixels: f32,
    clock: ClipClock,
    grid: Tick,
}

impl Scale {
    fn x(self, left: f32, tick: Tick) -> f32 {
        left + (tick as f64 - self.first as f64) as f32 * self.pixels
    }
    fn tick(self, x: f32) -> Tick {
        self.first + (x.max(0.) / self.pixels) as Tick
    }
    fn drag(self, p: &Placement, tool: Tool, dx: f32, rack: &ChannelRack) -> Placement {
        let mut next = p.clone();
        let delta = (dx / (self.pixels * self.grid as f32)).round() as i64 * self.grid as i64;
        let end = p.start + p.length;
        let (offset, remain) = match p.source {
            ClipSource::Pattern { id, offset } => (offset, rack.patterns()[&id].length - offset),
            ClipSource::Audio {
                asset,
                offset_frames,
                ..
            } => {
                let Some((_, clip)) = rack.asset(asset) else {
                    return next;
                };
                let offset = (offset_frames as f64 / self.clock.frames_per_tick()).round() as Tick;
                (
                    offset,
                    self.clock
                        .wav_ticks(p.start, clip.frames().len() as u64 - offset_frames),
                )
            }
        };
        let min = self.grid.min(p.length);
        match tool {
            Tool::Move => {
                next.start = p
                    .start
                    .saturating_add_signed(delta)
                    .min(MAX_BARS * BAR_TICKS - p.length)
            }
            Tool::Right => {
                if delta != 0 {
                    next.length = p
                        .length
                        .saturating_add_signed(delta)
                        .clamp(min.min(remain), remain.min(MAX_BARS * BAR_TICKS - p.start));
                }
            }
            Tool::Left => {
                let start = p.start.saturating_add_signed(delta).clamp(
                    p.start.saturating_sub(offset),
                    (end - min).min(p.start + remain - 1),
                );
                next.start = start;
                next.length = end - start;
                match &mut next.source {
                    ClipSource::Pattern { offset, .. } => *offset = (*offset + start) - p.start,
                    ClipSource::Audio { offset_frames, .. } => {
                        if start >= p.start {
                            *offset_frames += self.clock.frame(start) - self.clock.frame(p.start)
                        } else {
                            *offset_frames = offset_frames
                                .saturating_sub(self.clock.frame(p.start) - self.clock.frame(start))
                        }
                    }
                }
            }
        }
        next
    }
}

impl Timeline {
    pub fn reveal(&mut self, tick: Tick, lane: usize) {
        self.pattern_focus = false;
        self.first = tick / (self.bars * BAR_TICKS) * self.bars * BAR_TICKS;
        self.reveal = Some(lane);
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn active_step(&self, rack: &ChannelRack, tick: Tick) -> Option<usize> {
        rack.playlist()
            .lanes
            .iter()
            .filter(|l| !l.muted)
            .flat_map(|l| &l.clips)
            .find_map(|p| match p.source {
                ClipSource::Pattern { id, offset }
                    if id == rack.pattern_id() && (p.start..p.end()?).contains(&tick) =>
                {
                    Some(((offset + tick - p.start) / STEP_TICKS) as usize)
                }
                _ => None,
            })
    }

    pub fn key_actions(
        &mut self,
        ui: &mut Ui,
        rack: &mut ChannelRack,
        engine: &mut dyn RackTransport,
        error: &mut Option<String>,
        undo: bool,
        redo: bool,
    ) {
        if self.dragging() {
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                self.drag = None
            }
            return;
        }
        if undo || redo {
            *error = rack.playlist_history(redo, engine).err();
        } else if let Some(slot) = rack.selection() {
            if ui.input(|i| i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace)) {
                *error = rack.delete_clip(slot, engine).err();
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::D)) {
                *error = duplicate(rack, slot, engine).err()
            } else if let Some(delta) = ui.input_mut(|input| {
                // Use the event's modifiers: Shift can be released before
                // the next repaint. egui matches Alt even with extra Shift.
                let alt = egui::Modifiers::ALT;
                for (mods, ms) in [(alt | egui::Modifiers::SHIFT, 10.), (alt, 1.)] {
                    let ticks = sequencer::ticks_for_ms(ms, rack.bpm()).max(1);
                    if input.consume_key(mods, Key::ArrowLeft) {
                        return Some(-ticks);
                    }
                    if input.consume_key(mods, Key::ArrowRight) {
                        return Some(ticks);
                    }
                }
                None
            }) {
                self.pattern_focus = false;
                *error = rack.nudge(slot, delta, engine).err();
            }
        }
    }

    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.;
            ui.selectable_value(&mut self.use_wav, false, "Паттерн")
                .on_hover_text("Щёлкните в пустом месте, чтобы поставить выбранный паттерн");
            ui.selectable_value(&mut self.use_wav, true, "WAV")
                .on_hover_text("Вставлять текущий WAV из семплера");
            ui.separator();
            egui::ComboBox::from_id_salt("snap")
                .width(66.)
                .selected_text(snap_name(self.grid))
                .show_ui(ui, |ui| {
                    for value in [BAR_TICKS, PPQ, PPQ / 2, STEP_TICKS, PPQ / 8, PPQ / 16, 1] {
                        ui.selectable_value(&mut self.grid, value, snap_name(value));
                    }
                })
                .response
                .on_hover_text("Привязка клипов к сетке");
            ui.separator();
            if ui
                .button("<")
                .on_hover_text("К предыдущим тактам")
                .clicked()
            {
                self.first = self
                    .first
                    .saturating_sub((self.bars / 2).max(1) * BAR_TICKS);
                self.follow = false;
            }
            if ui.button(">").on_hover_text("К следующим тактам").clicked() {
                self.first += (self.bars / 2).max(1) * BAR_TICKS;
                self.follow = false;
            }
            if ui.button("−").on_hover_text("Уменьшить масштаб").clicked() {
                self.bars = (self.bars * 2).min(16)
            }
            if ui.button("+").on_hover_text("Увеличить масштаб").clicked() {
                self.bars = (self.bars / 2).max(1)
            }
            self.first = self.first.min((MAX_BARS - self.bars) * BAR_TICKS);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.toggle_value(&mut self.pin, "Rack")
                    .on_hover_text("Закрепить стойку под Playlist при достаточной высоте окна");
                ui.toggle_value(&mut self.follow, "Следить")
                    .on_hover_text("Следовать за воспроизведением");
                if ui.available_width() > 99. {
                    ui.label(
                        RichText::new(format!(
                            "Такты {}–{}",
                            self.first / BAR_TICKS + 1,
                            self.first / BAR_TICKS + self.bars
                        ))
                        .color(MUTED)
                        .size(12.),
                    );
                }
            });
        });
    }
}

fn snap_name(grid: Tick) -> &'static str {
    match grid {
        BAR_TICKS => "Такт",
        PPQ => "1/4",
        STEP_TICKS => "1/16",
        1 => "1 тик",
        t if t == PPQ / 16 => "1/64",
        t if t == PPQ / 8 => "1/32",
        _ => "1/8",
    }
}

fn duplicate(
    rack: &mut ChannelRack,
    slot: Slot,
    engine: &mut dyn RackTransport,
) -> Result<(), String> {
    let mut p = rack.playlist().clip(slot).ok_or("Клип не найден")?.clone();
    p.start += p.length;
    rack.place(None, slot.lane, p, engine)
}

fn source_name(rack: &ChannelRack, p: &Placement) -> String {
    match p.source {
        ClipSource::Pattern { id, .. } => rack.patterns().get(&id).map(|p| p.name.clone()),
        ClipSource::Audio { asset, .. } => rack
            .asset(asset)
            .map(|(name, _)| name.trim_end_matches(".wav").into()),
    }
    .unwrap_or_else(|| "Источник недоступен".into())
}

fn tool_at(rect: Rect, x: f32) -> Tool {
    let edge = (rect.width() * 0.22).min(7.);
    if x < rect.left() + edge {
        Tool::Left
    } else if x > rect.right() - edge {
        Tool::Right
    } else {
        Tool::Move
    }
}

fn draw_clip(
    ui: &Ui,
    rack: &ChannelRack,
    p: &Placement,
    rect: Rect,
    scale: Scale,
    selected: bool,
    muted: bool,
) {
    let paint = ui.painter();
    let color = match p.source {
        ClipSource::Pattern { id, .. } => PALETTE[(id.0 as usize - 1) % PALETTE.len()],
        ClipSource::Audio { insert: MASTER, .. } => PALETTE[6],
        ClipSource::Audio { insert, .. } => PALETTE[(insert.0 as usize - 1) % PALETTE.len()],
    };
    let tint = if muted {
        MUTED.gamma_multiply(0.5)
    } else {
        color
    };
    let border = if selected {
        Stroke::new(1.7, INK)
    } else {
        Stroke::new(1., tint.gamma_multiply(0.7))
    };
    paint.rect(
        rect,
        4,
        tint.gamma_multiply(if selected { 0.32 } else { 0.18 }),
        border,
        StrokeKind::Inside,
    );
    let r = rect.shrink(2.);
    if !r.is_positive() {
        return;
    }
    let painter = paint.with_clip_rect(paint.clip_rect().intersect(r));
    let name = source_name(rack, p);
    painter.text(
        pos2(r.left().max(painter.clip_rect().left()) + 4., r.top() + 1.),
        Align2::LEFT_TOP,
        name,
        FontId::proportional(11.),
        tint,
    );
    let mut body = r.shrink2(vec2(3., 1.));
    body.min.y += 15.;
    if !body.is_positive() {
        return;
    }
    let painter = painter.with_clip_rect(body.intersect(painter.clip_rect()));
    match p.source {
        ClipSource::Pattern { id, offset } => {
            if let Some(pattern) = rack.patterns().get(&id) {
                for n in &pattern.notes {
                    let x = rect.left() + (n.start as f64 - offset as f64) as f32 * scale.pixels;
                    let row = rack
                        .rows()
                        .iter()
                        .position(|row| row.channel() == n.channel)
                        .unwrap_or_default();
                    let f = (row as f32 + 0.5 - (n.key as f32 - 60.) * 0.055)
                        / rack.len().max(1) as f32;
                    let y = body.top() + body.height() * f.clamp(0.05, 0.95);
                    let width = (n.length as f32 * scale.pixels - 1.).max(2.);
                    painter.rect_filled(
                        Rect::from_min_size(pos2(x + 1., y - 1.), vec2(width, 2.)),
                        0,
                        tint,
                    );
                }
            }
        }
        ClipSource::Audio {
            asset,
            offset_frames,
            ..
        } => {
            if let Some(wave) = rack.waveform(asset) {
                let bounds = body.intersect(painter.clip_rect());
                let frames_per_pixel = scale.clock.frames_per_tick() / scale.pixels as f64;
                let frame = |x: f32| {
                    ((x - rect.left()) as f64 * frames_per_pixel) as usize + offset_frames as usize
                };
                let mut x = bounds.left();
                while x < bounds.right() {
                    // Include the audio under the inset at both edges so an
                    // attack at frame zero is not hidden by the clip border.
                    let start = if x <= body.left() {
                        offset_frames as usize
                    } else {
                        frame(x)
                    };
                    let end = frame(if x + 2. >= body.right() {
                        rect.right()
                    } else {
                        x + 2.
                    });
                    if let Some(peak) = wave.draw_peak(start, end) {
                        let h = (peak.sqrt() * body.height() * 0.48).max(0.5);
                        painter.line_segment(
                            [pos2(x, body.center().y - h), pos2(x, body.center().y + h)],
                            (1.4, tint),
                        );
                    }
                    x += 2.;
                }
            }
        }
    }
}

impl Sampler {
    fn put_source(&mut self, lane: usize, start: Tick, scale: Scale) -> Result<(), String> {
        let (source, length) = if self.timeline.use_wav {
            if self.loading.is_some() {
                return Err("Дождитесь загрузки WAV".into());
            }
            let clip = self.current_clip.clone().ok_or("Сначала откройте WAV")?;
            let length = scale.clock.wav_ticks(start, clip.frames().len() as u64);
            let name = wav_label(self.source.as_deref());
            let wave = self.wave.clone().ok_or("Сначала откройте WAV")?;
            let asset = self.rack.keep_audio(name, wave, clip);
            (
                ClipSource::Audio {
                    asset,
                    offset_frames: 0,
                    gain_db: 0,
                    insert: MASTER,
                },
                length,
            )
        } else {
            (
                ClipSource::Pattern {
                    id: self.rack.pattern_id(),
                    offset: 0,
                },
                BAR_TICKS,
            )
        };
        self.rack.place(
            None,
            lane,
            Placement {
                start,
                length,
                source,
            },
            &mut self.engine,
        )
    }

    pub fn show_playlist(
        &mut self,
        ui: &mut Ui,
        tick: Option<f64>,
        step: Option<usize>,
        rate: u32,
    ) {
        let pin = self.timeline.pin && !self.rack.is_empty() && ui.available_height() >= 456.;
        let space = ui.available_height();
        let rack_h = if pin {
            (space - 300.).clamp(128., 197.)
        } else {
            0.
        };
        let height = space - rack_h - if pin { 10. } else { 0. };
        egui::Frame::new()
            .fill(PANEL)
            .inner_margin(10)
            .corner_radius(7)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(6., 6.);
                self.timeline.header(ui);
                let display = self.timeline.bars * BAR_TICKS;
                if self.timeline.follow
                    && !self.timeline.dragging()
                    && let Some(tick) = tick
                {
                    let at = tick as Tick;
                    if at < self.timeline.first || at >= self.timeline.first + display {
                        self.timeline.first = at / display * display;
                    }
                }
                let grid_h = (height - 124.).max(100.).floor();
                let scale = Scale {
                    first: self.timeline.first,
                    pixels: (ui.available_width() - LABEL - 10.) / display as f32,
                    clock: ClipClock {
                        bpm: self.rack.bpm(),
                        rate,
                    },
                    grid: self.timeline.grid,
                };
                let (r, ruler) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 18.), Sense::click());
                if let Some(pos) = ruler.hover_pos().filter(|pos| pos.x >= r.left() + LABEL) {
                    let at = scale.tick(pos.x - r.left() - LABEL) / scale.grid * scale.grid;
                    if at < self.rack.playlist().length() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        if ruler.clicked() {
                            self.error =
                                self.rack.play_from(Mode::Song, at, &mut self.engine).err();
                        }
                        ruler.on_hover_text(format!(
                            "Запустить Song · такт {} · доля {} · тик {}",
                            at / BAR_TICKS + 1,
                            at % BAR_TICKS / PPQ + 1,
                            at % PPQ
                        ));
                    }
                }
                let total = self.rack.playlist().length().div_ceil(BAR_TICKS);
                ui.painter().text(
                    r.left_center() + vec2(4., 0.),
                    Align2::LEFT_CENTER,
                    format!("SONG   ·   {total}"),
                    FontId::monospace(11.),
                    MUTED,
                );
                for bar in 0..self.timeline.bars {
                    let x = r.left() + LABEL + bar as f32 * BAR_TICKS as f32 * scale.pixels;
                    ui.painter().text(
                        pos2(x + 5., r.center().y),
                        Align2::LEFT_CENTER,
                        format!("{:02}", self.timeline.first / BAR_TICKS + bar + 1),
                        FontId::monospace(12.),
                        INK,
                    );
                }
                let lane_height = (grid_h / self.rack.playlist().lanes.len().max(1) as f32)
                    .floor()
                    .clamp(42., 90.);
                let mut ruler_bottom = r.bottom();
                egui::ScrollArea::vertical()
                    .id_salt("song-tracks")
                    .max_height(grid_h)
                    .auto_shrink([false, false])
                    .scroll_source(egui::scroll_area::ScrollSource {
                        drag: egui::scroll_area::DragScroll::Never,
                        ..Default::default()
                    })
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.;
                        let width = ui.available_width();
                        let (canvas, hit) = ui.allocate_exact_size(
                            vec2(width, self.rack.playlist().lanes.len() as f32 * lane_height),
                            Sense::click_and_drag(),
                        );
                        if let Some(lane) = self.timeline.reveal.take() {
                            ui.scroll_to_rect(
                                Rect::from_min_size(
                                    canvas.min + vec2(0., lane as f32 * lane_height),
                                    vec2(width, lane_height),
                                ),
                                None,
                            );
                        }
                        self.draw_lanes(ui, canvas, lane_height, scale, hit);
                        ruler_bottom = canvas.bottom().min(ui.clip_rect().bottom());
                    });
                if let Some(tick) = tick {
                    let x = scale.x(r.left() + LABEL, tick as Tick);
                    if (r.left() + LABEL..=r.right()).contains(&x) {
                        let top = pos2(x, r.top());
                        ui.painter()
                            .line_segment([top, pos2(x, ruler_bottom)], (1.4, ACCENT));
                        ui.painter().add(egui::Shape::convex_polygon(
                            vec![top + vec2(-5., 0.), top + vec2(5., 0.), top + vec2(0., 6.)],
                            ACCENT,
                            Stroke::NONE,
                        ));
                    }
                }
                self.playlist_actions(ui);
            });
        if pin {
            self.sequence_panel(ui, step, rack_h);
        }
    }

    fn playlist_actions(&mut self, ui: &mut Ui) {
        let slot = self.rack.selection();
        let selected = slot.and_then(|s| self.rack.playlist().clip(s));
        let pattern = selected.is_some_and(|p| matches!(p.source, ClipSource::Pattern { .. }));
        let wav = selected
            .filter(|p| matches!(p.source, ClipSource::Audio { .. }))
            .cloned();
        let hint = self
            .timeline
            .drag
            .as_ref()
            .map(|d| &d.preview)
            .or(selected)
            .map(|p| {
                format!(
                    "Такт {} · доля {} · тик {}   |   {:.3} с   |   {} · {:.2} доли",
                    p.start / BAR_TICKS + 1,
                    1 + p.start % BAR_TICKS / PPQ,
                    p.start % PPQ,
                    p.start as f64 * 60. / (self.rack.bpm() * PPQ as f64),
                    source_name(&self.rack, p),
                    p.length as f64 / PPQ as f64
                )
            })
            .unwrap_or_else(|| {
                if self.timeline.use_wav {
                    "Клик по сетке добавит текущий WAV".into()
                } else {
                    "Клик по сетке добавит паттерн".into()
                }
            });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.;
            let compact = ui.available_width() < 700.;
            if compact {
                ui.spacing_mut().button_padding.x = 4.;
            }
            if ui.button("+ Трек").clicked() {
                self.timeline.pattern_focus = false;
                self.error = self.rack.add_lane(&mut self.engine).err()
            }
            for (redo, name) in [(false, "Отмена"), (true, "Повтор")] {
                if ui
                    .add_enabled(self.rack.history_available(redo), Button::new(name))
                    .clicked()
                {
                    self.timeline.pattern_focus = false;
                    self.error = self.rack.playlist_history(redo, &mut self.engine).err();
                }
            }
            ui.separator();
            if ui
                .add_enabled(
                    slot.is_some(),
                    Button::new(if compact {
                        "Дубль"
                    } else {
                        "Повторить клип"
                    }),
                )
                .on_hover_text("Связанный повтор справа · Ctrl+D")
                .clicked()
                && let Some(s) = slot
            {
                self.timeline.pattern_focus = false;
                self.error = duplicate(&mut self.rack, s, &mut self.engine).err()
            }
            if let Some(s) = slot {
                ui.menu_button("Сдвиг", |ui| {
                    ui.label("Раньше  /  позже");
                    for ms in [None, Some(1.), Some(10.), Some(50.)] {
                        ui.horizontal(|ui| {
                            for (sign, direction) in [(-1, "−"), (1, "+")] {
                                let (amount, label) = ms.map_or((1, "1 тик".to_owned()), |ms| {
                                    (
                                        sequencer::ticks_for_ms(ms, self.rack.bpm()).max(1),
                                        format!("{ms} мс"),
                                    )
                                });
                                if ui.button(format!("{direction}{label}")).clicked() {
                                    self.timeline.pattern_focus = false;
                                    self.error =
                                        self.rack.nudge(s, sign * amount, &mut self.engine).err();
                                    ui.close();
                                }
                            }
                        });
                    }
                })
                .response
                .on_hover_text("Alt + ← / → · на 1 мс, с Shift · на 10 мс. Округление до тика.");
            }
            if let (Some(s), Some(mut p)) = (slot, wav)
                && let ClipSource::Audio {
                    gain_db, insert, ..
                } = &mut p.source
            {
                let before = (*gain_db, *insert);
                egui::ComboBox::from_id_salt("clip-trim-db")
                    .width(74.)
                    .selected_text(format!("{} дБ", gain_db))
                    .show_ui(ui, |ui| {
                        for db in [0, -1, -3, -6, -9, -12, -15, -18, -24, -36, -48] {
                            ui.selectable_value(gain_db, db, format!("{db} дБ"));
                        }
                    })
                    .response
                    .on_hover_text("Уровень этого клипа WAV");
                let mut bus = insert.0 as u8;
                super::mixer::route_menu(ui, "clip-insert", &mut bus);
                *insert = project_model::InsertId(bus.into());
                if (*gain_db, *insert) != before {
                    self.timeline.pattern_focus = false;
                    self.error = self.rack.place(Some(s), s.lane, p, &mut self.engine).err();
                }
            } else if ui
                .add_enabled(pattern, Button::new("Независимый"))
                .on_hover_text("Сделать независимым · создать новый паттерн для этого клипа")
                .clicked()
                && let Some(s) = slot
            {
                self.timeline.pattern_focus = false;
                self.error = self.rack.make_unique(s, &mut self.engine).err();
            }
            if ui
                .add_enabled(slot.is_some(), Button::new("Удалить"))
                .clicked()
                && let Some(s) = slot
            {
                self.timeline.pattern_focus = false;
                self.error = self.rack.delete_clip(s, &mut self.engine).err();
            }
        });
        let help = format!(
            "{hint}    ·    Тяните за края для обрезки    ·    Двойной клик открывает ноты"
        );
        ui.add(egui::Label::new(RichText::new(&help).size(11.5).color(MUTED)).truncate())
            .on_hover_text(help);
    }
    fn draw_lanes(&mut self, ui: &mut Ui, canvas: Rect, h: f32, scale: Scale, hit: egui::Response) {
        let count = self.rack.playlist().lanes.len();
        let lane_rect = |i: usize| {
            Rect::from_min_size(canvas.min + vec2(0., h * i as f32), vec2(canvas.width(), h))
        };
        let mute = |i: usize| {
            Rect::from_center_size(
                lane_rect(i).left_center() + vec2(LABEL - 19., 0.),
                vec2(26., 24.),
            )
        };
        let left = canvas.left() + LABEL;
        let right = left + self.timeline.bars as f32 * BAR_TICKS as f32 * scale.pixels;
        let grid = Rect::from_min_max(pos2(left, canvas.top()), pos2(right, canvas.bottom()));
        let block = |lane: usize, p: &Placement| {
            let x = scale.x(left, p.start);
            let width = (p.length as f32 * scale.pixels - 2.).max(3.);
            Rect::from_min_size(
                pos2(x + 1., lane_rect(lane).top() + 2.),
                vec2(width, h - 4.),
            )
        };
        let lane_at = |pos: Pos2| (((pos.y - canvas.top()) / h) as usize).min(count - 1);
        let pick = |rack: &ChannelRack, pos: Pos2| {
            if !grid.contains(pos) {
                return None;
            }
            let lane = lane_at(pos);
            rack.playlist().lanes[lane]
                .clips
                .iter()
                .enumerate()
                .find_map(|(index, p)| {
                    let rect = block(lane, p);
                    rect.expand(1.)
                        .contains(pos)
                        .then(|| (Slot { lane, index }, tool_at(rect, pos.x)))
                })
        };
        let drop_point = hit.dnd_hover_payload::<WavDrop>().and_then(|wav| {
            let pos = ui.input(|i| i.pointer.hover_pos())?;
            if !grid.contains(pos) {
                return None;
            }
            let start = scale.tick(pos.x - left) / scale.grid * scale.grid;
            Some((wav, lane_at(pos), start))
        });
        if hit.clicked() || hit.secondary_clicked() || hit.drag_started() || drop_point.is_some() {
            self.timeline.pattern_focus = false;
        }
        if let Some((wav, lane, start)) = &drop_point
            && hit.dnd_release_payload::<WavDrop>().is_some()
        {
            let length = scale.clock.wav_ticks(*start, wav.1.frames().len() as u64);
            let asset = self
                .rack
                .keep_audio(wav.0.clone(), wav.2.clone(), wav.1.clone());
            let source = ClipSource::Audio {
                asset,
                offset_frames: 0,
                gain_db: 0,
                insert: MASTER,
            };
            self.error = self
                .rack
                .place(
                    None,
                    *lane,
                    Placement {
                        start: *start,
                        length,
                        source,
                    },
                    &mut self.engine,
                )
                .err();
        }
        let pointer = hit.interact_pointer_pos().or_else(|| hit.hover_pos());
        if let Some(pos) = pointer
            && !self.timeline.dragging()
        {
            if let Some((_, tool)) = pick(&self.rack, pos) {
                ui.ctx().set_cursor_icon(if tool == Tool::Move {
                    CursorIcon::Grab
                } else {
                    CursorIcon::ResizeHorizontal
                });
            } else if mute(lane_at(pos)).contains(pos) {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand)
            } else if grid.contains(pos) {
                ui.ctx().set_cursor_icon(CursorIcon::Crosshair)
            }
        }
        if hit.drag_started()
            && let Some(origin) = ui.input(|i| i.pointer.press_origin())
            && let Some((slot, tool)) = pick(&self.rack, origin)
        {
            self.rack.select_slot(Some(slot));
            let original = self.rack.playlist().clip(slot).unwrap().clone();
            self.timeline.drag = Some(Drag {
                slot,
                tool,
                origin,
                preview: original.clone(),
                original,
                lane: slot.lane,
            });
        }
        if let Some(drag) = &mut self.timeline.drag
            && let Some(pos) = pointer
        {
            drag.preview = scale.drag(&drag.original, drag.tool, pos.x - drag.origin.x, &self.rack);
            if drag.tool == Tool::Move {
                drag.lane = lane_at(pos);
            }
            ui.ctx().set_cursor_icon(if drag.tool == Tool::Move {
                CursorIcon::Grabbing
            } else {
                CursorIcon::ResizeHorizontal
            });
        }
        if hit.drag_stopped()
            && let Some(drag) = self.timeline.drag.take()
        {
            if pointer.is_some_and(|p| grid.contains(p) && ui.clip_rect().contains(p)) {
                self.error = self
                    .rack
                    .place(Some(drag.slot), drag.lane, drag.preview, &mut self.engine)
                    .err();
            }
        } else if !ui.input(|i| i.pointer.primary_down()) {
            self.timeline.drag = None;
        }
        if (hit.clicked() || hit.secondary_clicked())
            && let Some(pos) = pointer
        {
            let lane = lane_at(pos);
            if mute(lane).contains(pos) {
                self.error = self.rack.mute_lane(lane, &mut self.engine).err();
            } else if let Some((slot, _)) = pick(&self.rack, pos) {
                self.rack.select_slot(Some(slot));
                if hit.secondary_clicked() {
                    self.error = self.rack.delete_clip(slot, &mut self.engine).err();
                } else if let ClipSource::Pattern { id, .. } =
                    self.rack.playlist().clip(slot).unwrap().source
                {
                    self.error = self.rack.switch_pattern(id, &mut self.engine).err();
                    if hit.double_clicked() && !self.rack.is_empty() {
                        if self.rack.selected_channel_notes().is_empty()
                            && let Some(ch) = self
                                .rack
                                .pattern()
                                .and_then(|p| p.notes.first())
                                .map(|n| n.channel)
                        {
                            self.rack.select_channel(ch);
                        }
                        self.editor_tab = EditorTab::PianoRoll;
                    }
                }
            } else if grid.contains(pos) && hit.clicked() {
                let start = scale.tick(pos.x - left) / scale.grid * scale.grid;
                self.error = self.put_source(lane, start, scale).err()
            } else {
                self.rack.select_slot(None);
            }
        }

        let painter = ui.painter().clone();
        let mut clipped = ui.new_child(egui::UiBuilder::new().max_rect(grid));
        clipped.set_clip_rect(grid.intersect(ui.clip_rect()));
        for (i, lane) in self.rack.playlist().lanes.iter().enumerate() {
            let row = lane_rect(i);
            if !ui.is_rect_visible(row) {
                continue;
            }
            let color = if lane.muted {
                MUTED
            } else {
                PALETTE[match i {
                    1 => 2,
                    2 => 1,
                    other => other % PALETTE.len(),
                }]
            };
            painter.rect_filled(row, 0, if i % 2 == 0 { BG } else { SIDE });
            painter.rect_filled(
                Rect::from_min_size(row.min, vec2(LABEL - 2., h - 1.)),
                3,
                BUTTON_OFF,
            );
            painter.rect_filled(Rect::from_min_size(row.min, vec2(3., h - 1.)), 2, color);
            painter.text(
                row.left_center() + vec2(10., 0.),
                Align2::LEFT_CENTER,
                &lane.name,
                FontId::proportional(13.),
                if lane.muted { MUTED } else { INK },
            );
            painter.rect_filled(mute(i), 4, if lane.muted { ACCENT } else { SIDE });
            painter.text(
                mute(i).center(),
                Align2::CENTER_CENTER,
                "M",
                FontId::monospace(12.),
                if lane.muted { BG } else { INK },
            );
            let divisions = match self.timeline.bars {
                1 => (BAR_TICKS / scale.grid).clamp(16, 64),
                2 => (BAR_TICKS / scale.grid).clamp(16, 32),
                4 => 16,
                _ => 4,
            };
            for j in 0..=self.timeline.bars * divisions {
                let x = left + j as f32 * BAR_TICKS as f32 * scale.pixels / divisions as f32;
                let stroke = if j % divisions == 0 {
                    EDGE
                } else if (j * 4) % divisions == 0 {
                    EDGE.gamma_multiply(0.74)
                } else {
                    EDGE.gamma_multiply(0.39)
                };
                painter.line_segment([pos2(x, row.top()), pos2(x, row.bottom())], (1., stroke));
            }
            painter.line_segment([pos2(left, row.bottom()), row.right_bottom()], (1., EDGE));
            for (index, p) in lane.clips.iter().enumerate() {
                let slot = Slot { lane: i, index };
                let rect = block(i, p);
                if rect.intersects(grid) {
                    let moving = self.timeline.drag.as_ref().is_some_and(|d| d.slot == slot);
                    draw_clip(
                        &clipped,
                        &self.rack,
                        p,
                        rect,
                        scale,
                        self.rack.selection() == Some(slot),
                        lane.muted || moving,
                    );
                }
            }
        }
        if let Some((wav, lane, start)) = drop_point {
            let width =
                scale.clock.wav_ticks(start, wav.1.frames().len() as u64) as f32 * scale.pixels;
            let pos = pos2(scale.x(left, start), lane_rect(lane).top() + 2.);
            let rect = Rect::from_min_size(pos, vec2(width, h - 4.));
            clipped.painter().rect(
                rect,
                4,
                PALETTE[6].gamma_multiply(0.35),
                Stroke::new(1.5, INK),
                StrokeKind::Inside,
            );
            clipped.painter().text(
                rect.left_center() + vec2(4., 0.),
                Align2::LEFT_CENTER,
                &wav.0,
                FontId::proportional(12.),
                INK,
            );
        } else if let Some(d) = &self.timeline.drag {
            draw_clip(
                &clipped,
                &self.rack,
                &d.preview,
                block(d.lane, &d.preview),
                scale,
                true,
                false,
            );
        } else if let Some(pos) = hit.hover_pos()
            && grid.contains(pos)
            && pick(&self.rack, pos).is_none()
        {
            let tick = scale.tick(pos.x - left) / scale.grid * scale.grid;
            let x = scale.x(left, tick);
            let row = lane_rect(lane_at(pos));
            painter.line_segment([pos2(x, row.top()), pos2(x, row.bottom())], (1., MINT));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scale() -> Scale {
        Scale {
            first: 0,
            pixels: 0.1,
            clock: ClipClock {
                bpm: 120.,
                rate: 48000,
            },
            grid: STEP_TICKS,
        }
    }
    #[test]
    fn drag_preserves_source_and_both_crop_handles_are_reversible() {
        let rack = ChannelRack::default();
        let p = Placement {
            start: PPQ,
            length: BAR_TICKS,
            source: ClipSource::Pattern {
                id: rack.pattern_id(),
                offset: 0,
            },
        };
        let left = scale().drag(&p, Tool::Left, 96., &rack);
        assert_eq!(left.start, 2 * PPQ);
        assert_eq!(left.end(), p.end());
        assert!(matches!(
            left.source,
            ClipSource::Pattern { offset: PPQ, .. }
        ));
        assert_eq!(scale().drag(&left, Tool::Left, -200., &rack), p);
        let right = scale().drag(&left, Tool::Right, -96., &rack);
        assert_eq!(right.length, 2 * PPQ);
        assert_eq!(scale().drag(&right, Tool::Right, 200., &rack), left);
        let moved = scale().drag(&right, Tool::Move, -999., &rack);
        assert_eq!(moved.start, 0);
        assert_eq!(moved.source, left.source);
    }
    #[test]
    fn repeated_crops_at_fractional_tempo_preserve_the_same_source_frame() {
        let mut rack = ChannelRack::default();
        let clip = crate::factory::kit(48000).unwrap().remove(0);
        let scale = Scale {
            pixels: 1.,
            grid: 1,
            clock: ClipClock {
                bpm: 174.2,
                rate: 48000,
            },
            ..scale()
        };
        let start = 2 * BAR_TICKS + 137;
        let p = Placement {
            start,
            length: scale.clock.wav_ticks(start, clip.frames().len() as u64),
            source: ClipSource::Audio {
                asset: rack.keep_audio("keys".into(), Waveform::new(&clip, 48000), clip),
                offset_frames: 0,
                gain_db: 0,
                insert: MASTER,
            },
        };
        let mut next = p.clone();
        for _ in 0..100 {
            next = scale.drag(&next, Tool::Left, 1., &rack);
        }
        assert_eq!(next, scale.drag(&p, Tool::Left, 100., &rack));
        assert_eq!(scale.drag(&next, Tool::Left, -100., &rack), p);
    }

    #[test]
    fn wav_crop_is_in_output_frames_and_cannot_extend_past_the_file() {
        let mut rack = ChannelRack::default();
        let clip = crate::factory::kit(48000).unwrap().remove(0);
        let length = scale().clock.wav_ticks(PPQ, clip.frames().len() as u64);
        let asset = rack.keep_audio("keys".into(), Waveform::new(&clip, 48000), clip);
        let p = Placement {
            start: PPQ,
            length,
            source: ClipSource::Audio {
                asset,
                offset_frames: 0,
                gain_db: 0,
                insert: MASTER,
            },
        };
        let cut = scale().drag(&p, Tool::Left, 47., &rack);
        assert_eq!(cut.start, PPQ + STEP_TICKS * 2);
        assert!(matches!(
            cut.source,
            ClipSource::Audio {
                offset_frames: 12000,
                ..
            }
        ));
        assert_eq!(scale().drag(&cut, Tool::Left, -48., &rack), p);
        assert_eq!(scale().drag(&cut, Tool::Right, 1200., &rack), cut);
    }
}
