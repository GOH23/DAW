//! R4 Piano Roll: pure state/geometry and the eframe panel for the selected
//! Channel Rack channel.
//!
//! The pattern in `Project.patterns` is the single source of truth. This module
//! keeps only transient editor state ([`PianoRollState`]: selected note index in
//! `Pattern::notes`, in-progress drag preview, velocity draft and the ABC import
//! editor). Mutations are performed by the controller methods on
//! [`ChannelRack`] in `rack.rs`, each of which is one atomic history command:
//!
//! * drags only change [`DragState::preview`] until pointer release, when a
//!   single `PatternEdit::UpdateNote` is committed;
//! * a click on an empty 1/16 grid cell appends a default note (`AddNote`);
//! * a click on a note selects it; Delete/Backspace or the delete button issues
//!   one `RemoveNote`;
//! * the velocity slider commits one `UpdateNote` when the gesture ends;
//! * `Импорт ABC` parses supported ABC and merges it into the SAME `Pattern`
//!   via one `PatternEdit::ImportChannel`.
//!
//! The mapping helpers and gesture math are pure and unit-tested below without
//! an egui context; the window itself is not exercised by automated tests.

use crate::rack::{ChannelRack, RackTransport};
use crate::sequencer::{BAR_TICKS, STEP_TICKS};
use crate::{ACCENT, BG, INK, MINT, MUTED, PANEL, panel_button};
use eframe::egui::scroll_area::{DragScroll, ScrollSource};
use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, FontId, Layout, Pos2, Rect, RichText, ScrollArea,
    Sense, Stroke, StrokeKind, TextEdit, Ui, pos2, vec2,
};
use project_model::{ChannelId, Note, Tick};

/// Lowest MIDI key shown in the scrollable pitch range (`C-1`, key 0).
pub const LOW_KEY: u8 = 0;
/// Highest MIDI key shown in the scrollable pitch range (`G9`, key 127).
pub const HIGH_KEY: u8 = 127;
/// Number of semitone rows in the grid: every valid MIDI key is reachable so
/// imported supported ABC and clamped moves always stay visible/selectable.
pub const KEY_ROWS: usize = 128;
/// Height of one semitone row in pixels.
pub const ROW_HEIGHT: f32 = 14.0;
/// Width of the piano key label column in pixels.
pub const KEY_LABEL_WIDTH: f32 = 42.0;
/// Width of a note's right-edge resize grip / hit zone in pixels.
pub const RESIZE_HANDLE_WIDTH: f32 = 7.0;
/// Default velocity for a newly created Piano Roll note (matches
/// `PatternEdit::ToggleStep`).
pub const DEFAULT_VELOCITY: u8 = 100;
/// Number of 1/16 columns in one bar, derived from `PPQ` via `BAR_TICKS` and
/// `STEP_TICKS` (16 in 4/4).
pub const GRID_COLUMNS: usize = (BAR_TICKS / STEP_TICKS) as usize;

const _: () = {
    assert!(GRID_COLUMNS == 16);
    assert!(GRID_COLUMNS == project_model::STEP_COUNT);
    assert!(KEY_ROWS == HIGH_KEY as usize - LOW_KEY as usize + 1);
};

/// Snapped grid position under the pointer.
///
/// `column` is the 1/16 column index (0..16 inside the grid; values outside
/// are kept, clamped to a bounded range, so drags can clamp at the bar edges).
/// `key` is the MIDI pitch under the pointer, top row = [`HIGH_KEY`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GridPos {
    pub column: i32,
    pub key: i32,
}

/// What a pointer drag on a note changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragMode {
    /// Move in 1/16 columns and semitone rows.
    Move,
    /// Change length in 1/16 steps from the right edge.
    Resize,
}

/// In-progress note gesture. `preview` is what the grid paints; it is never
/// written to the project until the pointer is released and a single
/// `UpdateNote` is committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DragState {
    /// Index into `Pattern::notes` (the note's channel is the selected one).
    pub index: usize,
    pub mode: DragMode,
    /// Snapped grid cell where the pointer press started.
    pub pointer_start: GridPos,
    /// Note fields captured at pointer press.
    pub original: Note,
    /// Candidate note for the current pointer position.
    pub preview: Note,
}

impl DragState {
    pub fn new(index: usize, mode: DragMode, pointer: GridPos, note: Note) -> Self {
        Self {
            index,
            mode,
            pointer_start: pointer,
            original: note.clone(),
            preview: note,
        }
    }

    /// Recompute `preview` for `pointer` without touching the project or
    /// history. `pattern_length` is the current bar length in ticks.
    pub fn update(&mut self, pointer: GridPos, pattern_length: Tick) {
        self.preview = match self.mode {
            DragMode::Move => {
                moved_note(&self.original, self.pointer_start, pointer, pattern_length)
            }
            DragMode::Resize => {
                resized_note(&self.original, self.pointer_start, pointer, pattern_length)
            }
        };
    }

    /// Whether releasing right now would change the note (a no-op drag commits
    /// nothing).
    pub fn changed(&self) -> bool {
        self.preview != self.original
    }
}

/// Transient Piano Roll editor state kept next to the rack.
///
/// Everything here is UI/controller state, not musical data: the notes live in
/// the single `Project.patterns` entry.
#[derive(Clone, Debug)]
pub struct PianoRollState {
    /// Selected note index into `Pattern::notes`, validated to belong to the
    /// selected channel whenever it is read.
    pub(crate) selected_note: Option<usize>,
    /// Active drag preview, if the pointer is down on a note.
    pub(crate) drag: Option<DragState>,
    /// Whether the ABC import editor replaces the grid.
    pub(crate) import_open: bool,
    /// Multiline ABC text buffer (kept while switching channels, cleared when
    /// the selected channel disappears).
    pub(crate) import_text: String,
    /// Last import outcome or error, shown in the panel footer.
    pub(crate) import_message: Option<String>,
    /// Velocity value while a slider gesture is still in progress; committed
    /// as one `UpdateNote` when the gesture ends.
    pub(crate) velocity_draft: Option<u8>,
    /// One-shot request to bring the selected/imported pitch row into view.
    pub(crate) scroll_to_note: bool,
}

impl Default for PianoRollState {
    fn default() -> Self {
        Self {
            selected_note: None,
            drag: None,
            import_open: false,
            import_text: String::new(),
            import_message: None,
            velocity_draft: None,
            scroll_to_note: true,
        }
    }
}

impl PianoRollState {
    pub fn selected_note(&self) -> Option<usize> {
        self.selected_note
    }

    /// Active gesture; `drag.preview` is the candidate note painted during a
    /// drag while the Pattern and history stay untouched.
    pub fn drag(&self) -> Option<&DragState> {
        self.drag.as_ref()
    }

    pub fn import_open(&self) -> bool {
        self.import_open
    }

    pub fn import_message(&self) -> Option<&str> {
        self.import_message.as_deref()
    }

    /// Forget note-level transient state: selection, drag, velocity draft and
    /// the last import message. The ABC text/panel toggle are kept.
    pub(crate) fn clear_note_state(&mut self) {
        self.selected_note = None;
        self.drag = None;
        self.velocity_draft = None;
        self.import_message = None;
    }

    /// Full reset when the selected channel disappears: also closes and clears
    /// the import editor.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Human-readable MIDI key name with the conventional octave numbering where
/// key 60 is `C4`.
pub fn key_name(key: u8) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let octave = i32::from(key) / 12 - 1;
    format!("{}{}", NAMES[usize::from(key % 12)], octave)
}

/// Whether the key is one of the five black keys of an octave.
pub fn is_black_key(key: u8) -> bool {
    matches!(key % 12, 1 | 3 | 6 | 8 | 10)
}

/// Map a pointer position in screen pixels to the snapped grid cell under it.
///
/// `grid_left`/`grid_top` are the top-left of the first (highest) cell: key
/// [`HIGH_KEY`] sits in the first row, lower pitches in following rows. Values
/// outside the grid are allowed (bounded) so drags can clamp at the bar edges;
/// non-finite input maps to the origin cell.
pub fn pointer_to_grid(
    position: [f32; 2],
    grid_left: f32,
    grid_top: f32,
    column_width: f32,
    row_height: f32,
) -> GridPos {
    let column = if column_width > 0.0 && position[0].is_finite() {
        (position[0] - grid_left) / column_width
    } else {
        0.0
    };
    let row = if row_height > 0.0 && position[1].is_finite() {
        (position[1] - grid_top) / row_height
    } else {
        0.0
    };
    GridPos {
        column: column.clamp(-1024.0, 1024.0).floor() as i32,
        key: (i32::from(HIGH_KEY) - row.clamp(-256.0, 256.0).floor() as i32).clamp(-128, 255),
    }
}

/// Horizontal pixel span `(x_offset_from_grid_left, width)` of a note inside
/// the 1/16 grid. Tick positions are mapped continuously (so notes imported at
/// non-step ticks and with non-step lengths are drawn faithfully) and long
/// notes keep a usable minimum width.
pub fn note_span(note: &Note, column_width: f32) -> (f32, f32) {
    let step = STEP_TICKS as f64;
    let offset = ((note.start as f64 / step) as f32) * column_width;
    let length = ((note.length as f64 / step) as f32) * column_width;
    (offset, (length - 2.0).max(6.0))
}

/// Default note created by clicking an empty grid cell: snapped 1/16 start,
/// one 1/16 long, velocity 100. `None` when the cell is outside the 16 columns
/// or the key is not a valid MIDI key.
pub fn default_note(channel: ChannelId, column: usize, key: u8) -> Option<Note> {
    if column >= GRID_COLUMNS || key > HIGH_KEY {
        return None;
    }
    Some(Note {
        channel,
        start: (column as Tick).saturating_mul(STEP_TICKS),
        length: STEP_TICKS,
        key,
        velocity: DEFAULT_VELOCITY,
    })
}

/// Candidate note after moving `original` from `pointer_start` to `pointer`.
///
/// Start snaps to 1/16 columns only when the pointer crosses a column
/// boundary (a pure click or a vertical drag never re-snaps an imported
/// off-grid tick); key moves by semitone rows. Start is clamped to the bar so
/// `start + length <= pattern_length`, and key to `0..=127`. Length, velocity
/// and channel are preserved.
pub fn moved_note(
    original: &Note,
    pointer_start: GridPos,
    pointer: GridPos,
    pattern_length: Tick,
) -> Note {
    let column_delta = i64::from(pointer.column) - i64::from(pointer_start.column);
    let start = if column_delta == 0 {
        original.start
    } else {
        let max_column = (pattern_length.saturating_sub(original.length) / STEP_TICKS) as i64;
        let base_column = (original.start / STEP_TICKS) as i64;
        let column = base_column
            .saturating_add(column_delta)
            .clamp(0, max_column);
        (column as Tick).saturating_mul(STEP_TICKS)
    };
    let row_delta = i64::from(pointer.key) - i64::from(pointer_start.key);
    let key = (i64::from(original.key).saturating_add(row_delta)).clamp(0, 127) as u8;
    Note {
        channel: original.channel,
        start,
        length: original.length,
        key,
        velocity: original.velocity,
    }
}

/// Candidate note after dragging the right edge of `original` from
/// `pointer_start` to `pointer`.
///
/// A zero horizontal delta leaves the length exactly untouched (so clicking
/// the grip is a no-op even for off-grid imported lengths). A real horizontal
/// drag of `n` columns first moves the length by `n * STEP_TICKS` ticks; the
/// resulting candidate is then rounded to the nearest multiple of
/// `STEP_TICKS` (`240` ticks, ties round up), clamped to at least one step
/// (`240`) and to the largest whole-step length that still ends inside the bar
/// (`max_snapped`). Consequently every real resize lands on the 1/16 grid even
/// when the original came from an ABC note such as `c/2` (120 ticks) or
/// `c3/8` (180 ticks). If less than one step fits before the bar end at the
/// note's start, the original length is kept. Key, start, velocity and channel
/// are preserved.
pub fn resized_note(
    original: &Note,
    pointer_start: GridPos,
    pointer: GridPos,
    pattern_length: Tick,
) -> Note {
    let column_delta = i64::from(pointer.column) - i64::from(pointer_start.column);
    if column_delta == 0 {
        return original.clone();
    }
    let max_length = pattern_length.saturating_sub(original.start);
    let max_snapped = (max_length / STEP_TICKS) * STEP_TICKS;
    if max_snapped < STEP_TICKS {
        return original.clone();
    }
    let delta_ticks = column_delta.unsigned_abs().saturating_mul(STEP_TICKS);
    let candidate = if column_delta > 0 {
        original.length.saturating_add(delta_ticks)
    } else {
        original.length.saturating_sub(delta_ticks)
    };
    // Snap the candidate to the 1/16 grid, not the original length: a candidate
    // of 360 (120 + 240) becomes 480, 540 becomes 480, 600 becomes 720.
    // Saturating add/divide-then-multiply keeps huge candidates panic-free.
    let snapped = (candidate.saturating_add(STEP_TICKS / 2) / STEP_TICKS) * STEP_TICKS;
    let length = snapped.clamp(STEP_TICKS, max_snapped);
    Note {
        length,
        ..original.clone()
    }
}

/// Screen rectangle of a note for the given grid geometry, or `None` for a key
/// outside the displayed range (the model rejects those anyway).
fn note_rect(note: &Note, content_rect: Rect, grid_left: f32, column_width: f32) -> Option<Rect> {
    if note.key > HIGH_KEY {
        return None;
    }
    let row = (HIGH_KEY - note.key) as f32;
    let top = content_rect.top() + row * ROW_HEIGHT + 1.0;
    let (offset, width) = note_span(note, column_width);
    Some(Rect::from_min_size(
        pos2(grid_left + offset + 1.0, top),
        vec2(width, ROW_HEIGHT - 2.0),
    ))
}

/// Draw the Piano Roll for `rack.selected_channel()` inside a bounded panel.
///
/// The panel keeps the R3 surface style (`PANEL` card) and fits the shared
/// transport/tab bar and the global hint above/below it: header with Undo/Redo
/// and the ABC toggle, one info/velocity row, the scrollable 128-key × 16-column
/// grid, and a one-line footer. While the ABC editor is open it replaces the
/// grid so the multiline field stays readable at the 990×620 minimum window.
pub fn show(
    ui: &mut Ui,
    rack: &mut ChannelRack,
    transport: &mut dyn RackTransport,
    error: &mut Option<String>,
    current_step: Option<usize>,
) {
    let title = match rack.selected_label() {
        Some(label) => format!("Piano Roll · {label}"),
        None => "Piano Roll".to_owned(),
    };
    egui::Frame::new()
        .fill(PANEL)
        .corner_radius(8)
        .inner_margin(10)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(8., 6.);
            header(ui, rack, transport, error, &title);
            if rack.piano().import_open() {
                import_editor(ui, rack, transport, error);
            } else {
                info_row(ui, rack, transport, error);
                grid(ui, rack, transport, error, current_step);
            }
        });
}

fn header(
    ui: &mut Ui,
    rack: &mut ChannelRack,
    transport: &mut dyn RackTransport,
    error: &mut Option<String>,
    title: &str,
) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            vec2((ui.available_width() - 324.).max(90.), 30.),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(RichText::new(title).strong().size(15.).color(INK)).truncate(),
                )
                .on_hover_text(format!(
                    "{title}\nСетка 1/16 · MIDI 0–127 · прокрутка колесом мыши"
                ));
            },
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let open = rack.piano().import_open();
            let import = ui
                .add(panel_button("Импорт ABC", 112., open))
                .on_hover_text(
                    "Открыть/закрыть импорт ABC. Поддерживаемый ABC вливается в тот же \
                     Pattern (только выбранный канал), одна команда отмены; \
                     K:G, триоли, лиги, несколько голосов и пустой текст отклоняются.",
                );
            if import.clicked() {
                let piano = rack.piano_mut();
                piano.import_open = !piano.import_open;
                piano.import_message = None;
            }
            let redo = ui
                .add_enabled(rack.can_redo(), panel_button("Повторить", 92., false))
                .on_hover_text("Повторить последнее отменённое действие · Ctrl+Y или Ctrl+Shift+Z");
            if redo.clicked() {
                let result = rack.redo(transport);
                *error = result.err();
            }
            let undo = ui
                .add_enabled(rack.can_undo(), panel_button("Отменить", 92., false))
                .on_hover_text("Отменить последнее действие Piano Roll / шага · Ctrl+Z");
            if undo.clicked() {
                let result = rack.undo(transport);
                *error = result.err();
            }
        });
    });
}

/// Info line, velocity slider and delete button. Velocity is committed as one
/// `UpdateNote` only when the slider gesture ends, so dragging the slider from
/// 100 to 60 is a single undo step.
fn info_row(
    ui: &mut Ui,
    rack: &mut ChannelRack,
    transport: &mut dyn RackTransport,
    error: &mut Option<String>,
) {
    let selected = rack.selected_note();
    let mut delete_clicked = false;
    let mut commit_velocity: Option<u8> = None;
    ui.horizontal(|ui| {
        match &selected {
            Some((_, note)) => {
                ui.label(
                    RichText::new(format!(
                        "{} · тик {} · длина {}",
                        key_name(note.key),
                        note.start,
                        note.length
                    ))
                    .size(12.)
                    .color(INK),
                )
                .on_hover_text(
                    "Выбранная нота выбранного канала. Тяните её для переноса по сетке \
                     1/16 и полутонам; правый край — изменение длины. Другие каналы не \
                     отображаются и не изменяются.",
                );
            }
            None => {
                ui.label(
                    RichText::new("Нота не выбрана · клик по пустой клетке создаёт ноту")
                        .size(12.)
                        .color(MUTED),
                );
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let delete = ui
                .add_enabled(selected.is_some(), panel_button("Удалить", 78., false))
                .on_hover_text("Удалить выбранную ноту одним шагом отмены · Delete / Backspace");
            if delete.clicked() {
                delete_clicked = true;
            }
            let current = selected
                .as_ref()
                .map_or(DEFAULT_VELOCITY, |(_, note)| note.velocity);
            let draft = rack.piano().velocity_draft.unwrap_or(current);
            let mut value = i32::from(draft);
            // Slider only (no numeric text entry): one complete drag gesture
            // becomes exactly one UpdateNote / undo step on release. The value
            // is shown by our own label so no partial typed number can commit.
            let response = ui
                .scope(|ui| {
                    ui.spacing_mut().slider_width = 88.0;
                    ui.add_enabled(
                        selected.is_some(),
                        egui::Slider::new(&mut value, 1..=127)
                            .text("Velocity")
                            .show_value(false)
                            .step_by(1.0),
                    )
                })
                .inner;
            if response.changed() {
                // Preview only: the pattern and history are untouched until the
                // gesture ends.
                rack.piano_mut().velocity_draft = Some(value.clamp(1, 127) as u8);
            }
            let shown = rack.piano().velocity_draft.unwrap_or(current);
            ui.label(
                RichText::new(format!("{shown:3}"))
                    .monospace()
                    .size(12.)
                    .color(if selected.is_some() { INK } else { MUTED }),
            )
            .on_hover_text("Velocity выбранной ноты, 1–127. Значение применяется одним шагом отмены после отпускания ползунка.");
            let pending = rack.piano().velocity_draft;
            let pointer_down = ui.input(|input| input.pointer.any_down());
            if response.drag_stopped() || (pending.is_some() && !pointer_down) {
                commit_velocity = pending;
            }
        });
    });
    if delete_clicked {
        let result = rack.remove_selected_note(transport);
        *error = result.err();
    }
    if let Some(velocity) = commit_velocity {
        let result = rack.set_selected_velocity(velocity, transport);
        *error = result.err();
    }
}

const ABC_EXAMPLE: &str = "X:1\nM:4/4\nL:1/8\nK:C\n\"C\"[CEG]2 z2 c/2 c3/2 G2 |";

fn import_editor(
    ui: &mut Ui,
    rack: &mut ChannelRack,
    transport: &mut dyn RackTransport,
    error: &mut Option<String>,
) {
    // The text field takes the room the grid would use; buttons and footer
    // stay pinned below it so nothing overflows the bounded panel.
    let text_height = (ui.available_height() - 60.0).max(56.0);
    ui.add_sized(
        [ui.available_width(), text_height],
        TextEdit::multiline(&mut rack.piano_mut().import_text)
            .code_editor()
            .desired_rows(4)
            .desired_width(f32::INFINITY)
            .hint_text(ABC_EXAMPLE),
    );
    let mut apply_clicked = false;
    let mut close_clicked = false;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("ABC → тот же Pattern · только выбранный канал")
                .size(11.)
                .color(MUTED),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.add(panel_button("Закрыть", 86., false)).clicked() {
                close_clicked = true;
            }
            let apply = ui.add(panel_button("Применить", 108., true)).on_hover_text(
                "Разобрать ABC и заменить ноты выбранного канала в текущем Pattern \
                     (одна команда отмены). Другие каналы сохраняются; новые аккорды \
                     добавляются в Pattern. При ошибке паттерн, история и план не меняются.",
            );
            if apply.clicked() {
                apply_clicked = true;
            }
        });
    });
    if close_clicked {
        let piano = rack.piano_mut();
        piano.import_open = false;
        piano.import_message = None;
    }
    if apply_clicked {
        let text = rack.piano().import_text.clone();
        match rack.apply_abc(&text, transport) {
            Ok(_) => {
                // Show the merged grid after a successful (or no-op) import;
                // `apply_abc` leaves the outcome message for the footer.
                *error = None;
                rack.piano_mut().import_open = false;
            }
            Err(err) => *error = Some(err),
        }
    }
    footer(
        ui,
        rack,
        "Поддерживается: K:C/K:Am, 4/4, L:1/8…; ноты A–G/a–g, паузы z, аккорды [..], подписи \"…\"",
        error.is_some(),
    );
}

fn grid(
    ui: &mut Ui,
    rack: &mut ChannelRack,
    transport: &mut dyn RackTransport,
    error: &mut Option<String>,
    current_step: Option<usize>,
) {
    // Header + info row above and the 18 px footer below are already reserved.
    let grid_height = (ui.available_height() - 24.0).max(48.0);
    // Keep the pitch in the middle of the viewport when the rack opens or
    // the window changes height. Preserve manual scrolling between frames.
    let viewport = egui::Id::unique("piano_viewport");
    let previous = ui.data(|d| d.get_temp::<(f32, f32)>(viewport));
    let mut area = ScrollArea::vertical();
    if let Some((height, offset)) = previous
        && (height - grid_height).abs() >= 0.5
    {
        area = area.vertical_scroll_offset((offset + (height - grid_height) * 0.5).max(0.));
    }
    let output = area
        .id_salt("piano_roll_grid")
        .max_height(grid_height)
        .auto_shrink([false, false])
        // Dragging a note must never scroll the pitch area (even on a
        // touch-capable desktop); the wheel and scroll bar still scroll.
        .scroll_source(ScrollSource {
            drag: DragScroll::Never,
            ..ScrollSource::default()
        })
        .show(ui, |ui| {
            grid_contents(ui, rack, transport, error, current_step);
        });
    ui.data_mut(|d| d.insert_temp(viewport, (grid_height, output.state.clamped_offset().y)));
    footer(
        ui,
        rack,
        "Тяните ноту для переноса     ·     Правый край меняет длину     ·     Esc отменяет перенос",
        error.is_some(),
    );
}

fn footer(ui: &mut Ui, rack: &ChannelRack, hint: &str, error_present: bool) {
    let message = rack.piano().import_message().map(str::to_owned);
    let (text, color) = match &message {
        Some(message) => (
            message.clone(),
            if error_present {
                Color32::LIGHT_RED
            } else {
                ACCENT
            },
        ),
        None => (hint.to_owned(), MUTED),
    };
    let label = ui.add(egui::Label::new(RichText::new(&text).size(11.).color(color)).truncate());
    if message.is_some() {
        label.on_hover_text(text);
    }
}

/// One frame of the scrollable grid: hit testing, drag preview, click-to-add,
/// auto-scroll and painting. Pointer state is handled before painting so the
/// preview follows the pointer within the same frame.
fn grid_contents(
    ui: &mut Ui,
    rack: &mut ChannelRack,
    transport: &mut dyn RackTransport,
    error: &mut Option<String>,
    current_step: Option<usize>,
) {
    let content_width = (ui.available_width() - 12.0).max(260.0);
    let column_width = ((content_width - KEY_LABEL_WIDTH) / GRID_COLUMNS as f32).max(20.0);
    let content_height = KEY_ROWS as f32 * ROW_HEIGHT;
    let (content_rect, response) =
        ui.allocate_exact_size(vec2(content_width, content_height), Sense::click_and_drag());
    let grid_left = content_rect.left() + KEY_LABEL_WIDTH;
    let grid_width = column_width * GRID_COLUMNS as f32;
    let grid_right = grid_left + grid_width;
    let clip = ui.clip_rect();
    let pointer = ui.input(|input| input.pointer.interact_pos());
    let pressed = ui.input(|input| input.pointer.primary_pressed());
    let down = ui.input(|input| input.pointer.primary_down());
    let in_grid = |pos: Pos2| {
        pos.x >= grid_left
            && pos.x <= grid_right
            && pos.y >= content_rect.top()
            && pos.y <= content_rect.bottom()
            && clip.contains(pos)
    };
    let to_grid = |pos: Pos2| {
        pointer_to_grid(
            [pos.x, pos.y],
            grid_left,
            content_rect.top(),
            column_width,
            ROW_HEIGHT,
        )
    };

    // 1. Continue an ongoing note gesture or start one on pointer press.
    let notes_before = rack.selected_channel_notes();
    let dragging = rack.piano().drag().is_some();
    if dragging {
        if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            // Esc (which also stops the global transport when not typing)
            // abandons the preview without committing anything.
            rack.cancel_drag();
        } else {
            if let Some(pos) = pointer {
                rack.drag_to(to_grid(pos));
            }
            if !down {
                let result = rack.finish_drag(transport);
                *error = result.err();
            }
        }
    } else if pressed
        && let Some(pos) = pointer
        && in_grid(pos)
    {
        let grid_pos = to_grid(pos);
        // Topmost note under the pointer; the right-edge zone starts a resize,
        // the rest of the body starts a move.
        let mut hit: Option<(usize, bool)> = None;
        for (index, note) in notes_before.iter().rev() {
            if let Some(rect) = note_rect(note, content_rect, grid_left, column_width)
                && rect.contains(pos)
            {
                let resize = pos.x >= rect.right() - RESIZE_HANDLE_WIDTH;
                hit = Some((*index, resize));
                break;
            }
        }
        if let Some((index, resize)) = hit {
            // Selecting the note first keeps hover/selection state consistent
            // even if a gesture cannot start; both begin_* validate again.
            rack.select_note(index);
            if resize {
                rack.begin_resize(index, grid_pos);
            } else {
                rack.begin_move(index, grid_pos);
            }
        }
    }

    // 2. A click (press + release without dragging) on an empty grid cell
    //    creates a default note there. Clicking a note only selects it (the
    //    press began a move gesture whose release is a no-op).
    if response.clicked()
        && let Some(pos) = response.interact_pointer_pos()
        && in_grid(pos)
    {
        let occupied = notes_before.iter().any(|(_, note)| {
            note_rect(note, content_rect, grid_left, column_width)
                .is_some_and(|rect| rect.contains(pos))
        });
        if !occupied {
            let grid_pos = to_grid(pos);
            if grid_pos.column >= 0
                && (grid_pos.column as usize) < GRID_COLUMNS
                && (0..=i32::from(HIGH_KEY)).contains(&grid_pos.key)
            {
                match rack.add_note(grid_pos.column as usize, grid_pos.key as u8, transport) {
                    Ok(_) => *error = None,
                    Err(err) => *error = Some(err),
                }
            }
        }
    }

    // 3. Refresh the data painted this frame (a drag may just have committed).
    let notes = rack.selected_channel_notes();
    let drag = rack.piano().drag().cloned();
    let selected = rack.piano().selected_note();

    // Cursor affordance: resize/grab over notes and while dragging.
    if let Some(active) = &drag {
        ui.ctx().set_cursor_icon(match active.mode {
            DragMode::Move => CursorIcon::Grabbing,
            DragMode::Resize => CursorIcon::ResizeHorizontal,
        });
    } else if response.hovered()
        && let Some(pos) = response.hover_pos()
        && in_grid(pos)
        && let Some((_, resize)) = notes.iter().rev().find_map(|(_, note)| {
            note_rect(note, content_rect, grid_left, column_width).and_then(|rect| {
                rect.contains(pos)
                    .then(|| (note.key, pos.x >= rect.right() - RESIZE_HANDLE_WIDTH))
            })
        })
    {
        ui.ctx().set_cursor_icon(if resize {
            CursorIcon::ResizeHorizontal
        } else {
            CursorIcon::Grab
        });
    }

    // 4. One-shot auto-scroll: after a channel switch, import, undo/redo or
    //    the first frame, centre the relevant pitch row (all 128 keys are
    //    reachable by wheel/scroll bar in any case).
    if rack.piano().scroll_to_note {
        rack.piano_mut().scroll_to_note = false;
        let key = drag
            .as_ref()
            .map(|active| active.preview.key)
            .or_else(|| {
                selected.and_then(|index| {
                    notes
                        .iter()
                        .find(|(candidate, _)| *candidate == index)
                        .map(|(_, note)| note.key)
                })
            })
            .or_else(|| {
                let pitches = notes.iter().map(|(_, note)| note.key);
                let low = pitches.clone().min()?;
                let high = pitches.max()?;
                Some(low + (high - low) / 2)
            })
            .unwrap_or(60);
        let row = (HIGH_KEY.saturating_sub(key)) as f32;
        let target = Rect::from_min_size(
            pos2(grid_left, content_rect.top() + row * ROW_HEIGHT),
            vec2(grid_width, ROW_HEIGHT),
        );
        ui.scroll_to_rect(target, Some(Align::Center));
    }

    // 5. Paint: rows, key labels, column lines, playhead column, notes.
    let painter = ui.painter();
    painter.rect_filled(content_rect, 4, Color32::from_rgb(16, 19, 26));
    let key_col = Color32::from_rgb(23, 27, 36);
    let key_col_root = Color32::from_rgb(35, 42, 56);
    let white_row = Color32::from_rgb(26, 31, 41);
    let black_row = Color32::from_rgb(19, 22, 30);
    let dim_label = Color32::from_rgb(112, 122, 140);
    let label_font = FontId::monospace(9.5);
    let label_font_small = FontId::monospace(8.5);
    for key in LOW_KEY..=HIGH_KEY {
        let y = content_rect.top() + (HIGH_KEY - key) as f32 * ROW_HEIGHT;
        let root = key % 12 == 0;
        let label_bg = if root { key_col_root } else { key_col };
        painter.rect_filled(
            Rect::from_min_size(
                pos2(content_rect.left(), y),
                vec2(KEY_LABEL_WIDTH, ROW_HEIGHT),
            ),
            0,
            label_bg,
        );
        painter.rect_filled(
            Rect::from_min_size(pos2(grid_left, y), vec2(grid_width, ROW_HEIGHT)),
            0,
            if is_black_key(key) {
                black_row
            } else {
                white_row
            },
        );
        if root {
            painter.text(
                pos2(content_rect.left() + 4.0, y + ROW_HEIGHT * 0.5),
                Align2::LEFT_CENTER,
                key_name(key),
                label_font.clone(),
                INK,
            );
        } else {
            painter.text(
                pos2(content_rect.left() + 9.0, y + ROW_HEIGHT * 0.5),
                Align2::LEFT_CENTER,
                key_name(key),
                label_font_small.clone(),
                dim_label,
            );
        }
    }
    // Column lines: every 1/16, stronger on each quarter-note beat.
    for column in 0..=GRID_COLUMNS {
        let x = grid_left + column as f32 * column_width;
        let beat = column % 4 == 0;
        let color = if beat {
            Color32::from_rgb(66, 74, 92)
        } else {
            Color32::from_rgb(37, 43, 56)
        };
        painter.line_segment(
            [pos2(x, content_rect.top()), pos2(x, content_rect.bottom())],
            Stroke::new(if beat { 1.2 } else { 0.6 }, color),
        );
    }
    // Playhead: highlight the column of the current 1/16 step while looping.
    if let Some(step) = current_step.filter(|step| *step < GRID_COLUMNS) {
        let x = grid_left + step as f32 * column_width;
        painter.rect_filled(
            Rect::from_min_size(
                pos2(x, content_rect.top()),
                vec2(column_width, content_height),
            ),
            0,
            Color32::from_rgba_unmultiplied(255, 170, 97, 18),
        );
        painter.line_segment(
            [pos2(x, content_rect.top()), pos2(x, content_rect.bottom())],
            Stroke::new(1.5, ACCENT),
        );
    }
    let drag_index = drag.as_ref().map(|active| active.index);
    for (index, note) in &notes {
        let shown = if Some(*index) == drag_index {
            drag.as_ref().map_or(note, |active| &active.preview)
        } else {
            note
        };
        let Some(rect) = note_rect(shown, content_rect, grid_left, column_width) else {
            continue;
        };
        let active = selected == Some(*index) || drag_index == Some(*index);
        let fill = if active { ACCENT } else { MINT };
        let outline = if active {
            Stroke::new(1.5, INK)
        } else {
            Stroke::new(1.0, Color32::from_rgb(16, 40, 35))
        };
        painter.rect(rect, 3, fill, outline, StrokeKind::Inside);
        // Resize affordance: a contrasting grip on the right edge of every
        // note; the selected/dragged note additionally gets a square handle.
        painter.rect_filled(
            Rect::from_min_max(
                pos2(rect.right() - 3.0, rect.top() + 2.0),
                pos2(rect.right() - 0.5, rect.bottom() - 2.0),
            ),
            1,
            if active {
                BG
            } else {
                Color32::from_rgb(20, 70, 60)
            },
        );
        if active {
            let handle =
                Rect::from_center_size(pos2(rect.right() - 1.0, rect.center().y), vec2(6.0, 8.0));
            painter.rect(handle, 2, INK, Stroke::new(1.0, BG), StrokeKind::Inside);
        }
        if rect.width() >= 26.0 {
            painter.text(
                pos2(rect.left() + 4.0, rect.center().y),
                Align2::LEFT_CENTER,
                key_name(shown.key),
                FontId::monospace(9.5),
                BG,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(start: Tick, length: Tick, key: u8, velocity: u8) -> Note {
        Note {
            channel: ChannelId(1),
            start,
            length,
            key,
            velocity,
        }
    }

    #[test]
    fn import_example_is_a_valid_one_bar_score() {
        let pattern = midi_utils::abc_to_pattern(ABC_EXAMPLE, ChannelId(1)).unwrap();
        assert_eq!(pattern.length, BAR_TICKS);
        assert_eq!(pattern.notes.len(), 6);
        assert_eq!(pattern.chords, [(0, "C".to_string())]);
    }

    #[test]
    fn key_names_cover_the_midi_range_and_black_keys_are_correct() {
        assert_eq!(key_name(0), "C-1");
        assert_eq!(key_name(60), "C4");
        assert_eq!(key_name(61), "C#4");
        assert_eq!(key_name(69), "A4");
        assert_eq!(key_name(72), "C5");
        assert_eq!(key_name(127), "G9");
        // One octave of pitch classes starting from middle C.
        let octave: Vec<String> = (60..72).map(key_name).collect();
        assert_eq!(
            octave,
            vec![
                "C4", "C#4", "D4", "D#4", "E4", "F4", "F#4", "G4", "G#4", "A4", "A#4", "B4"
            ]
        );
        let black: Vec<u8> = (60..72).filter(|key| is_black_key(*key)).collect();
        assert_eq!(black, vec![61, 63, 66, 68, 70]);
        assert!(!is_black_key(60));
        assert!(!is_black_key(64));
    }

    #[test]
    fn pointer_mapping_snaps_to_sixteenth_columns_and_semitone_rows() {
        // 16 columns of 30 px starting at x = 42; 128 rows of 14 px from y = 100.
        let (left, top, col_w, row_h) = (42.0, 100.0, 30.0, ROW_HEIGHT);
        let at = |x: f32, y: f32| pointer_to_grid([x, y], left, top, col_w, row_h);
        assert_eq!(
            at(42.0, 100.0),
            GridPos {
                column: 0,
                key: 127
            }
        );
        assert_eq!(
            at(42.0 + 30.0 * 3.0 + 29.9, 100.0 + 13.9),
            GridPos {
                column: 3,
                key: 127
            }
        );
        // One row lower is one semitone lower; entering column 4 changes only x.
        assert_eq!(
            at(42.0 + 30.0 * 4.0, 100.0 + 14.0),
            GridPos {
                column: 4,
                key: 126
            }
        );
        // Middle C row: 127 - 60 = 67 rows down.
        assert_eq!(
            at(42.0 + 30.0 * 8.0 + 1.0, 100.0 + 67.0 * 14.0 + 2.0),
            GridPos { column: 8, key: 60 }
        );
        // Lowest key row.
        assert_eq!(
            at(42.0 + 30.0 * 15.0 + 29.0, 100.0 + 127.0 * 14.0 + 13.0),
            GridPos { column: 15, key: 0 }
        );
        // Left/above the grid yields a negative column and an above-range key
        // (kept bounded, so the controller clamps the drag instead of panicking).
        assert_eq!(
            at(41.9, 99.9),
            GridPos {
                column: -1,
                key: 128
            }
        );
        assert_eq!(
            at(12.0, 100.0 - 14.0 * 200.0),
            GridPos {
                column: -1,
                key: 255
            }
        );
        // Far right/below are bounded too.
        assert_eq!(
            at(1.0e9, 100.0 + 14.0 * 10_000.0),
            GridPos {
                column: 1024,
                key: -128
            }
        );
        assert_eq!(
            pointer_to_grid([f32::NAN, f32::INFINITY], left, top, col_w, row_h),
            GridPos {
                column: 0,
                key: 127
            }
        );
        // Degenerate geometry never panics or divides by zero.
        assert_eq!(
            pointer_to_grid([10.0, 10.0], 0.0, 0.0, 0.0, 0.0),
            GridPos {
                column: 0,
                key: 127
            }
        );
    }

    #[test]
    fn default_note_snaps_to_the_clicked_cell() {
        for column in 0..GRID_COLUMNS {
            let created = default_note(ChannelId(7), column, 63).expect("cell inside grid");
            assert_eq!(
                created,
                Note {
                    channel: ChannelId(7),
                    start: column as Tick * 240,
                    length: 240,
                    key: 63,
                    velocity: 100,
                }
            );
        }
        assert_eq!(default_note(ChannelId(7), 0, 60).unwrap().start, 0);
        assert_eq!(default_note(ChannelId(7), 8, 60).unwrap().start, 1_920);
        assert_eq!(default_note(ChannelId(7), 15, 60).unwrap().start, 3_600);
        assert_eq!(default_note(ChannelId(7), 0, 0).unwrap().key, 0);
        assert_eq!(default_note(ChannelId(7), 0, 127).unwrap().key, 127);
        assert!(default_note(ChannelId(7), 16, 60).is_none());
        assert!(default_note(ChannelId(7), usize::MAX, 60).is_none());
        assert!(default_note(ChannelId(7), 0, 128).is_none());
    }

    #[test]
    fn note_span_maps_ticks_continuously_and_keeps_a_minimum_width() {
        let col = 30.0;
        // One 1/16 note at column 4: x = 120, width = 30 - 2 = 28.
        assert_eq!(note_span(&note(960, 240, 60, 100), col), (120.0, 28.0));
        // A note at tick 0 starts at the grid origin.
        assert_eq!(note_span(&note(0, 240, 60, 100), col), (0.0, 28.0));
        // Longer-than-step note: 3 steps -> 90 px span, 88 px bar.
        assert_eq!(note_span(&note(0, 720, 60, 100), col), (0.0, 88.0));
        // Half-step imported note: x = 15, 15 px long -> 13 px bar.
        assert_eq!(note_span(&note(120, 120, 60, 100), col), (15.0, 13.0));
        // Quarter-step imported note: 7.5 px long -> clamps to the 6 px minimum.
        assert_eq!(note_span(&note(120, 60, 60, 100), col), (15.0, 6.0));
        // Off-grid imported tick/length still maps proportionally.
        let (x, w) = note_span(&note(180, 300, 60, 100), col);
        assert!((x - 22.5).abs() < 1e-4);
        assert!((w - 35.5).abs() < 1e-4);
    }

    #[test]
    fn moved_note_snaps_time_and_pitch_and_clamps_to_the_bar() {
        let original = note(240, 480, 60, 100);
        let start = GridPos { column: 1, key: 60 };
        // No pointer movement: exact original fields, including velocity.
        assert_eq!(moved_note(&original, start, start, 3_840), original);
        // Three columns right = +720 ticks; two semitones up.
        let moved = moved_note(&original, start, GridPos { column: 4, key: 62 }, 3_840);
        assert_eq!(
            moved,
            Note {
                channel: ChannelId(1),
                start: 960,
                length: 480,
                key: 62,
                velocity: 100,
            }
        );
        // Dragging past the right edge clamps start so start + length = bar end.
        let right = moved_note(
            &original,
            start,
            GridPos {
                column: 100,
                key: 60,
            },
            3_840,
        );
        assert_eq!(right.start, 3_360, "3840 - 480");
        assert_eq!(right.start + right.length, 3_840);
        // A wider note clamps earlier.
        let wide = note(0, 960, 60, 100);
        let wide_right = moved_note(
            &wide,
            GridPos { column: 0, key: 60 },
            GridPos {
                column: 100,
                key: 60,
            },
            3_840,
        );
        assert_eq!(wide_right.start, 2_880);
        assert_eq!(wide_right.start + wide_right.length, 3_840);
        // Dragging before the bar clamps to tick 0.
        let left = moved_note(
            &original,
            start,
            GridPos {
                column: -50,
                key: 60,
            },
            3_840,
        );
        assert_eq!(left.start, 0);
        // Pitch clamps to valid MIDI keys while keeping the time change.
        let high = moved_note(
            &original,
            start,
            GridPos {
                column: 2,
                key: 500,
            },
            3_840,
        );
        assert_eq!((high.start, high.key), (480, 127));
        let low = moved_note(
            &original,
            start,
            GridPos {
                column: 2,
                key: -500,
            },
            3_840,
        );
        assert_eq!((low.start, low.key), (480, 0));
        // A vertical-only drag keeps an imported off-grid start untouched.
        let off_grid = note(120, 240, 60, 90);
        let vertical = moved_note(
            &off_grid,
            GridPos { column: 0, key: 60 },
            GridPos { column: 0, key: 62 },
            3_840,
        );
        assert_eq!(vertical.start, 120, "no horizontal movement -> no re-snap");
        assert_eq!(vertical.key, 62);
        assert_eq!(vertical.velocity, 90);
        // Crossing a column boundary snaps the off-grid start to the grid.
        let snapped = moved_note(
            &off_grid,
            GridPos { column: 0, key: 60 },
            GridPos { column: 1, key: 60 },
            3_840,
        );
        assert_eq!(snapped.start, 240);
        // Clamp uses the full-length bar even when the note starts mid-bar.
        let late = note(3_360, 240, 60, 100);
        let late_moved = moved_note(
            &late,
            GridPos {
                column: 14,
                key: 60,
            },
            GridPos {
                column: 15,
                key: 60,
            },
            3_840,
        );
        assert_eq!(late_moved.start, 3_600);
        assert_eq!(late_moved.start + late_moved.length, 3_840);
    }

    #[test]
    fn resized_note_snaps_to_steps_min_240_and_never_passes_the_bar() {
        let original = note(0, 240, 60, 100);
        let start = GridPos { column: 0, key: 60 };
        // Zero horizontal delta: no-op even if the key row changed.
        assert_eq!(
            resized_note(&original, start, GridPos { column: 0, key: 40 }, 3_840),
            original
        );
        // Two columns wider: 240 + 480 = 720; key/start/velocity untouched.
        let wider = resized_note(&original, start, GridPos { column: 2, key: 40 }, 3_840);
        assert_eq!(
            wider,
            Note {
                channel: ChannelId(1),
                start: 0,
                length: 720,
                key: 60,
                velocity: 100,
            }
        );
        // Shrinking below one step clamps to the 240-tick minimum.
        let big = note(0, 960, 60, 100);
        let minus = resized_note(
            &big,
            GridPos { column: 3, key: 60 },
            GridPos {
                column: -10,
                key: 60,
            },
            3_840,
        );
        assert_eq!(minus.length, 240);
        // Dragging past the bar clamps to the end of the pattern.
        let max = resized_note(
            &original,
            start,
            GridPos {
                column: 200,
                key: 60,
            },
            3_840,
        );
        assert_eq!(max.length, 3_840);
        assert_eq!(max.start + max.length, 3_840);
        // A note starting mid-bar can only grow to the bar end.
        let mid = note(2_880, 240, 60, 100);
        let mid_max = resized_note(
            &mid,
            GridPos {
                column: 12,
                key: 60,
            },
            GridPos {
                column: 40,
                key: 60,
            },
            3_840,
        );
        assert_eq!(mid_max.length, 960);
        assert_eq!(mid_max.start + mid_max.length, 3_840);
        // A note already touching the bar end cannot grow further.
        let end = note(3_600, 240, 60, 100);
        let end_more = resized_note(
            &end,
            GridPos {
                column: 15,
                key: 60,
            },
            GridPos {
                column: 20,
                key: 60,
            },
            3_840,
        );
        assert_eq!(end_more.length, 240);

        // Imported off-grid length: clicking the grip is a no-op, while a real
        // move rounds the candidate to the nearest whole 1/16 step (ties up)
        // with the 240 minimum, so the result is always a multiple of 240.
        let short = note(0, 60, 60, 96);
        assert_eq!(
            resized_note(&short, start, GridPos { column: 0, key: 60 }, 3_840).length,
            60
        );
        // 60 + 240 = 300 -> nearest step 480? No: 300 is 1.25 steps -> 240.
        assert_eq!(
            resized_note(&short, start, GridPos { column: 1, key: 60 }, 3_840).length,
            240,
            "60 + 240 = 300 rounds to 240, never stays off-grid at 300"
        );
        // 60 + 480 = 540 -> 2.25 steps -> 480.
        assert_eq!(
            resized_note(&short, start, GridPos { column: 2, key: 60 }, 3_840).length,
            480
        );
        assert_eq!(
            resized_note(
                &short,
                start,
                GridPos {
                    column: -1,
                    key: 60
                },
                3_840
            )
            .length,
            240,
            "real resize enforces the 240 min"
        );

        // Lead regression literals for off-grid imported lengths. Candidate is
        // original.length + delta*240; it is then rounded to the nearest
        // 240-multiple (x.5 steps round up) and clamped to [240, max_snapped].
        let off_grid = |length: Tick| note(0, length, 60, 96);
        let resize = |length: Tick, columns: i32| {
            resized_note(
                &off_grid(length),
                GridPos { column: 0, key: 60 },
                GridPos {
                    column: columns,
                    key: 60,
                },
                3_840,
            )
            .length
        };
        // 120-tick ABC c/2: +1 col -> 360 -> 480; +2 -> 600 -> 720; -1 -> 240.
        assert_eq!(resize(120, 1), 480);
        assert_eq!(resize(120, 2), 720);
        assert_eq!(resize(120, -1), 240);
        assert_eq!(resize(120, -5), 240);
        // 300 ticks: +1 -> 540 -> 480; +2 -> 780 -> 720; -1 -> 60 -> 240.
        assert_eq!(resize(300, 1), 480);
        assert_eq!(resize(300, 2), 720);
        assert_eq!(resize(300, -1), 240);
        assert_eq!(resize(300, -2), 240);
        // 360 ticks: +1 -> 600 -> 720; +2 -> 840 -> 960; -1 -> 120 -> 240.
        assert_eq!(resize(360, 1), 720);
        assert_eq!(resize(360, 2), 960);
        assert_eq!(resize(360, -1), 240);
        assert_eq!(resize(360, -2), 240);
        for (length, columns) in [
            (60, 1),
            (60, -1),
            (120, 1),
            (120, -1),
            (180, 1),
            (180, -1),
            (300, 1),
            (300, -1),
            (360, 1),
            (360, -1),
            (420, 1),
            (420, -1),
        ] {
            let result = resize(length, columns);
            assert_eq!(
                result % STEP_TICKS,
                0,
                "{length} {columns:+} -> {result} must be on the 1/16 grid"
            );
            assert!(
                (STEP_TICKS..=3_840).contains(&result),
                "{length} {columns:+} -> {result} out of range"
            );
        }
        // On-grid lengths still move exactly one step per column.
        assert_eq!(resize(240, 1), 480);
        assert_eq!(resize(240, -1), 240);
        assert_eq!(resize(480, -1), 240);

        // Max-bar clamp with off-grid imported lengths: the rounded candidate
        // is still capped at max_snapped = floor((3840 - start) / 240) * 240,
        // never producing a non-grid length or an end past the bar.
        let max_bar = |start_tick: Tick, length: Tick, columns: i32| {
            let original = note(start_tick, length, 60, 96);
            let resized = resized_note(
                &original,
                GridPos { column: 0, key: 60 },
                GridPos {
                    column: columns,
                    key: 60,
                },
                3_840,
            );
            (resized.start, resized.length)
        };
        // start 3600: only 240 ticks remain -> max_snapped 240.
        assert_eq!(max_bar(3_600, 120, 1), (3_600, 240));
        assert_eq!(max_bar(3_600, 120, -1), (3_600, 240));
        assert_eq!(max_bar(3_600, 120, 10), (3_600, 240));
        // start 3480: 360 ticks remain -> max_snapped 240;
        // +1: 300 + 240 = 540 -> 480 -> clamped to 240.
        assert_eq!(max_bar(3_480, 300, 1), (3_480, 240));
        assert_eq!(max_bar(3_480, 300, -1), (3_480, 240));
        // start 3360: 480 ticks remain -> max_snapped 480;
        // +1 from 360: 600 -> 720 -> clamped to 480 (ends exactly at the bar).
        assert_eq!(max_bar(3_360, 360, 1), (3_360, 480));
        assert_eq!(max_bar(3_360, 360, -1), (3_360, 240));
        // start 3360, length 300: +1: 540 -> 480; -1: 60 -> 240.
        assert_eq!(max_bar(3_360, 300, 1), (3_360, 480));
        assert_eq!(max_bar(3_360, 300, -1), (3_360, 240));
        for (start_tick, length, columns) in [
            (3_600, 120, 1),
            (3_480, 300, 1),
            (3_360, 360, 1),
            (3_360, 300, 1),
        ] {
            let (start, result) = max_bar(start_tick, length, columns);
            assert_eq!(result % STEP_TICKS, 0);
            assert!(start + result <= 3_840);
        }
        // Less than one step remains before the bar end: resizing is refused
        // rather than producing an invalid note past the bar.
        let squeezed = note(3_720, 120, 60, 100);
        assert_eq!(
            resized_note(
                &squeezed,
                GridPos {
                    column: 15,
                    key: 60
                },
                GridPos {
                    column: 30,
                    key: 60
                },
                3_840,
            ),
            squeezed
        );
        // The bar length limits a non-3840 pattern too.
        let shorter_bar = resized_note(
            &original,
            start,
            GridPos {
                column: 200,
                key: 60,
            },
            1_920,
        );
        assert_eq!(shorter_bar.length, 1_920);
    }

    #[test]
    fn drag_state_tracks_preview_and_reports_real_changes_only() {
        let original = note(240, 240, 60, 100);
        let start = GridPos { column: 1, key: 60 };
        let mut drag = DragState::new(3, DragMode::Move, start, original.clone());
        assert_eq!(drag.index, 3);
        assert_eq!(drag.mode, DragMode::Move);
        assert_eq!(drag.preview, original);
        assert!(!drag.changed(), "a fresh drag is a no-op");
        drag.update(start, 3_840);
        assert!(!drag.changed());
        drag.update(GridPos { column: 2, key: 60 }, 3_840);
        assert!(drag.changed());
        assert_eq!(drag.preview.start, 480);
        assert_eq!(
            drag.preview,
            moved_note(&original, start, GridPos { column: 2, key: 60 }, 3_840)
        );
        // Moving back to the starting cell makes it a no-op again.
        drag.update(start, 3_840);
        assert!(!drag.changed());

        let mut resize = DragState::new(0, DragMode::Resize, start, original.clone());
        resize.update(GridPos { column: 3, key: 62 }, 3_840);
        assert!(resize.changed());
        assert_eq!(resize.preview.length, 720);
        assert_eq!(resize.preview.key, 60, "resize ignores the pitch row");
        resize.update(start, 3_840);
        assert!(!resize.changed());
    }

    #[test]
    fn piano_state_clears_note_transient_state_and_resets_on_channel_loss() {
        let mut state = PianoRollState::default();
        assert_eq!(state.selected_note(), None);
        assert!(state.drag().is_none());
        assert!(!state.import_open());
        assert!(state.import_message().is_none());
        assert!(
            state.scroll_to_note,
            "first frame should centre the default pitch"
        );
        state.selected_note = Some(2);
        state.drag = Some(DragState::new(
            2,
            DragMode::Move,
            GridPos::default(),
            note(240, 240, 60, 100),
        ));
        state.velocity_draft = Some(80);
        state.import_open = true;
        state.import_text = "K:C\nC".into();
        state.import_message = Some("msg".into());
        state.scroll_to_note = false;

        state.clear_note_state();
        assert_eq!(state.selected_note(), None);
        assert!(state.drag().is_none());
        assert!(state.import_message().is_none());
        assert_eq!(
            state.import_text, "K:C\nC",
            "text and toggle survive channel edits"
        );
        assert!(state.import_open());
        assert_eq!(state.velocity_draft, None);
        assert!(!state.scroll_to_note);

        state.reset();
        assert!(!state.import_open());
        assert!(state.import_text.is_empty());
        assert!(state.scroll_to_note);
    }
}
