#![forbid(unsafe_code)]

mod agents;
mod flash;
mod rack;
mod sequencer;
mod studio;
mod waveform;

use clap::Parser;
use studio_control::Profile;

use audio_engine::{AudioEngine, Clip, decode_wav, load_wav};
use eframe::egui::{self, Align, Button, Color32, Key, Layout, RichText, Ui, pos2, vec2};
use project_model::ChannelId;
use rack::{ChannelRack, may_autoload_generated};
use sequencer::{STEP_COUNT, step_at};
use std::{
    io::Cursor,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};
use waveform::Waveform;

const BG: Color32 = Color32::from_rgb(22, 25, 32);
const INK: Color32 = Color32::from_rgb(235, 239, 248);
const MUTED: Color32 = Color32::from_rgb(158, 170, 192);
const MINT: Color32 = Color32::from_rgb(91, 226, 189);
const PANEL: Color32 = Color32::from_rgb(48, 55, 69);
const BUTTON_OFF: Color32 = Color32::from_rgb(36, 42, 54);
const ACCENT: Color32 = Color32::from_rgb(255, 170, 97);
/// Filled state of an assigned insert button: a muted mint that stays readable
/// against the mint text.
const INSERT_ON: Color32 = Color32::from_rgb(35, 70, 63);

#[derive(Parser)]
#[command(name = "daw", about = "Rust DAW · ACE Music V1 Flash · MCP")]
struct Options {
    /// Enable local MCP and CLI access to this window.
    #[arg(long)]
    control: bool,
    #[command(subcommand)]
    mode: Option<Mode>,
    /// Optional WAV to load on startup.
    wav: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
enum Mode {
    /// Serve the MCP protocol on stdin/stdout.
    Mcp,
    /// Print configuration for an external client.
    Config { client: Profile },
    /// Control the open DAW and print JSON.
    Ctl {
        #[command(subcommand)]
        command: studio_control::Command,
    },
}

#[tokio::main(worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    let opts = Options::parse();
    match opts.mode {
        Some(Mode::Mcp) => studio_control::serve().await?,
        Some(Mode::Config { client }) => println!("{}", client.config()?),
        Some(Mode::Ctl { command }) => println!("{}", studio_control::call(command).await?),
        None => gui(opts.wav, opts.control).map_err(|e| anyhow::anyhow!("{e}"))?,
    }
    Ok(())
}

fn gui(wav: Option<PathBuf>, control: bool) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1110.0, 720.0])
            .with_min_inner_size([990.0, 620.0]),
        ..Default::default()
    };
    eframe::run_native(
        "DAW · Studio",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            Ok(Box::new(studio::Studio::new(wav, control)))
        }),
    )
}

struct Prepared {
    source: Option<PathBuf>,
    wave: Waveform,
    clip: Clip,
}

#[derive(Default)]
struct Sampler {
    engine: Option<AudioEngine>,
    /// Channel Rack: project channels, their step rows and the local loop flag.
    rack: ChannelRack,
    /// Cheap shared handle to the currently loaded WAV. The add-channel button
    /// clones it into a new row (the legacy engine clip and the waveform were
    /// built from the same buffer); cleared on reconnect together with the
    /// rack so a clip at the old device rate can never become a row.
    current_clip: Option<Clip>,
    source: Option<PathBuf>,
    wave: Option<Waveform>,
    loading: Option<Receiver<Result<Prepared, String>>>,
    error: Option<String>,
}

impl Sampler {
    fn connect(&mut self) {
        // A reconnect may pick a device with another sample rate. Start a fresh
        // rack/project instead of installing rows decoded for the old rate; the
        // current WAV is reloaded below and becomes the first channel again
        // with the R2 default steps once it finishes loading. The old engine
        // (and its private rack) is dropped here on the control thread.
        self.rack = ChannelRack::default();
        self.current_clip = None;
        self.engine = None;
        self.wave = None;
        self.loading = None;
        match AudioEngine::open() {
            Ok(engine) => {
                self.engine = Some(engine);
                self.load(self.source.clone());
            }
            Err(err) => self.error = Some(format!("Нет аудиовыхода · {err}")),
        }
    }

    fn load(&mut self, source: Option<PathBuf>) {
        let Some(engine) = &self.engine else { return };
        let rate = engine.sample_rate();
        let (tx, rx) = mpsc::channel();
        self.loading = Some(rx);
        self.error = None;
        std::thread::spawn(move || {
            let result = match &source {
                Some(path) => load_wav(path, rate),
                None => decode_wav(
                    Box::new(Cursor::new(&include_bytes!("../assets/Orbit.wav")[..])),
                    rate,
                ),
            }
            .map(|clip| Prepared {
                wave: Waveform::new(&clip, rate),
                source,
                clip,
            })
            .map_err(|e| format!("Ошибка WAV · {e:#}"));
            let _ = tx.send(result);
        });
    }

    fn poll(&mut self) {
        let Some(engine) = &mut self.engine else {
            return;
        };
        engine.collect_retired();
        if engine.failed() {
            self.error = Some("Потеряно соединение с аудиоустройством".into());
            // A failed device cannot keep playing its rack loop; clear only the
            // local flag. Reconnect rebuilds a fresh rack for the new rate.
            self.rack.stop_without_command();
            return;
        }
        let Some(rx) = &self.loading else { return };
        let received = match rx.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("Загрузка прервана".to_string()),
            Ok(result) => result,
        };
        self.loading = None;
        match received {
            Ok(prepared) => self.accept_loaded(prepared),
            Err(err) => self.error = Some(err),
        }
    }

    /// Install a finished decode as the current/manual WAV (legacy clip) and,
    /// when the rack is still empty, as its first channel with the R2 default
    /// steps. Additional channels are added explicitly with the add button.
    fn accept_loaded(&mut self, prepared: Prepared) {
        let Prepared { source, wave, clip } = prepared;
        let Some(engine) = self.engine.as_mut() else {
            self.error = Some("Нет аудиовыхода".into());
            return;
        };
        // Clone is cheap (shared PCM); the legacy install consumes one handle
        // and the current handle/row keep the buffer alive for the rack.
        if let Err(err) = engine.install(clip.clone()) {
            self.error = Some(err.to_string());
            return;
        }
        self.source = source;
        self.wave = Some(wave);
        self.current_clip = Some(clip.clone());
        self.error = None;
        if self.rack.is_empty() && !self.rack.is_active() {
            let label = wav_label(self.source.as_deref());
            if let Err(err) = self.rack.add_default_channel(label, clip, &mut self.engine) {
                self.error = Some(err);
            }
        }
    }

    /// Whether a finished ACE generation may be auto-loaded into the sampler.
    /// A locally active Channel Rack loop suppresses it even before the engine
    /// publishes `loop_position`; ordinary loading, a manual voice or failed
    /// output also suppress it.
    fn can_autoload_generated(&self) -> bool {
        let engine = self.engine.as_ref();
        may_autoload_generated(
            self.loading.is_some(),
            self.rack.is_active(),
            engine.is_some_and(|engine| !engine.failed()),
            engine.map_or(0, AudioEngine::position),
            engine.and_then(AudioEngine::loop_position),
        )
    }

    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(32.0, 30.0), egui::Sense::hover());
            for (i, h) in [8., 21., 14., 28., 12.].into_iter().enumerate() {
                let x = rect.left() + 2.0 + 6.0 * i as f32;
                let y = rect.center().y;
                ui.painter()
                    .line_segment([pos2(x, y - h * 0.5), pos2(x, y + h * 0.5)], (3., MINT));
            }
            ui.label(RichText::new("DAW").strong().size(22.).color(INK));
            ui.label(RichText::new(" /  Семплер").size(17.).color(MUTED));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(engine) = &self.engine
                    && !engine.failed()
                {
                    if ui
                        .add_enabled(self.loading.is_none(), button("Открыть WAV", 140., false))
                        .clicked()
                        && let Some(file) = rfd::FileDialog::new()
                            .add_filter("WAV", &["wav"])
                            .pick_file()
                    {
                        self.load(Some(file));
                    }
                } else if ui.add(button("Подключить выход", 172., false)).clicked() {
                    self.connect();
                }
            });
        });
    }

    /// Manual sampler transport (Play / Stop / Space / Esc), unchanged from R2.
    /// Play/Trigger never stops the rack loop; Stop and Esc send the engine's
    /// global `Stop` and only clear the rack's local flag after it is accepted.
    fn controls(&mut self, ui: &mut Ui, active: bool) {
        let Some(engine) = &mut self.engine else {
            return;
        };
        let ready = self.wave.is_some() && !engine.failed();
        let editing = ui.ctx().text_edit_focused();
        let trigger = !editing
            && ui.input_mut(|input| {
                let fresh = input.events.iter().any(|e| {
                    matches!(
                        e,
                        egui::Event::Key {
                            key: Key::Space,
                            pressed: true,
                            repeat: false,
                            ..
                        }
                    )
                });
                input.consume_key(egui::Modifiers::NONE, Key::Space) && fresh
            });
        let stop = !editing && ui.input(|input| input.key_pressed(Key::Escape));
        let mut advance = false;
        let mut halting = false;
        ui.horizontal(|ui| {
            let label = if active {
                "     С начала"
            } else {
                "     Играть"
            };
            let play = ui.add_enabled(ready, button(label, 140., true));
            let halt = ui.add_enabled(ready, button("     Стоп", 106., false));
            let center = play.rect.left_center() + vec2(27., 0.);
            ui.painter().add(egui::Shape::convex_polygon(
                vec![
                    center + vec2(-4., -6.),
                    center + vec2(6., 0.),
                    center + vec2(-4., 6.),
                ],
                BG,
                egui::Stroke::NONE,
            ));
            let square = egui::Rect::from_center_size(
                halt.rect.left_center() + vec2(24., 0.),
                vec2(10., 10.),
            );
            ui.painter()
                .rect_filled(square, 1, if ready { INK } else { MUTED });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let text = format!(
                    "{} Hz   /   {} ch   /   XRUN {}",
                    engine.sample_rate(),
                    engine.channels(),
                    engine.xruns()
                );
                ui.label(RichText::new(text).monospace().color(MUTED));
            });
            if ready && (play.clicked() || trigger || halt.clicked() || stop) {
                halting = halt.clicked() || stop;
                advance = true;
            }
        });
        if advance {
            let result = if halting {
                engine.stop()
            } else {
                engine.trigger()
            };
            let ok = result.is_ok();
            self.error = result.err().map(|err| err.to_string());
            if ok && halting {
                // Global Stop/Esc silences every voice and the loop in the
                // engine; clear the rack's local running flag only on success.
                self.rack.stop_without_command();
            }
        }
    }

    fn toggle_step(&mut self, channel: ChannelId, index: usize) {
        let result = self.rack.toggle_step(channel, index, &mut self.engine);
        self.error = result.err();
    }

    fn set_bpm(&mut self, bpm: f64) {
        let result = self.rack.set_bpm(bpm, &mut self.engine);
        self.error = result.err();
    }

    fn start_loop(&mut self) {
        let result = self.rack.start(&mut self.engine);
        self.error = result.err();
    }

    fn stop_loop(&mut self) {
        let result = self.rack.stop(&mut self.engine);
        self.error = result.err();
    }

    fn add_current_channel(&mut self) {
        let Some(clip) = self.current_clip.clone() else {
            self.error = Some("Семпл не загружен".into());
            return;
        };
        let result =
            self.rack
                .add_channel(wav_label(self.source.as_deref()), clip, &mut self.engine);
        self.error = result.err();
    }

    fn remove_channel(&mut self, channel: ChannelId) {
        let result = self.rack.remove_channel(channel, &mut self.engine);
        self.error = result.err();
    }

    fn assign_insert(&mut self, channel: ChannelId) {
        let result = self.rack.assign_insert(channel);
        self.error = result.err();
    }

    /// FL-style Channel Rack panel: global BPM + loop start/stop, one row per
    /// WAV channel with its own 16 step switches, insert and remove buttons.
    /// All actions are collected as indices/ids and applied after drawing; the
    /// state methods live in `rack.rs` and are unit-tested with a fake transport.
    fn sequence_panel(&mut self, ui: &mut Ui, loop_position: Option<u64>, sample_rate: u32) {
        let active = self.rack.is_active();
        let bpm = self.rack.bpm();
        let engine_ok = self.engine.as_ref().is_some_and(|engine| !engine.failed());
        let current_wav = wav_label(self.source.as_deref());
        let can_add = engine_ok && self.current_clip.is_some() && self.loading.is_none() && !active;
        let can_edit_rack = engine_ok && !active;
        let at_max = self.rack.len() >= audio_engine::MAX_RACK_CHANNELS;
        let current = loop_position.map(|position| step_at(position, bpm, sample_rate));
        // Height left for the scrollable rows after the frame chrome, the
        // footer and the key hint. Five rows fit at 1110x720; extra rows scroll,
        // and the minimum 990x620 window keeps a smaller scrollable area.
        let rack_scroll = (ui.available_height() - 132.0).clamp(72.0, 240.0);

        let mut toggled: Option<(ChannelId, usize)> = None;
        let mut assign_clicked: Option<ChannelId> = None;
        let mut remove_clicked: Option<ChannelId> = None;
        let mut add_clicked = false;
        let mut edited_bpm: Option<f64> = None;
        let mut start_clicked = false;
        let mut stop_clicked = false;

        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(8)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(8., 6.);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Channel Rack").strong().size(16.).color(INK))
                        .on_hover_text(
                            "FL-style стойка: у каждого WAV-канала свои 16 шагов 1/16 \
                         (PPQ 960 → шаг 240 тиков); такт 4/4 = 3840 тиков",
                        );
                    ui.label(
                        RichText::new(format!("1/16 = {} тиков", sequencer::STEP_TICKS))
                            .size(11.)
                            .color(MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let label = if active {
                            "Остановить цикл"
                        } else {
                            "Запустить цикл"
                        };
                        let hover = if active {
                            "Остановить перебор шагов; обычное прослушивание WAV продолжится"
                        } else if !engine_ok {
                            "Подключите аудиовыход"
                        } else if self.rack.is_empty() {
                            "Добавьте WAV в стойку: загрузите WAV или нажмите «+ WAV в стойку»"
                        } else {
                            "Один такт 4/4 с шага 1: включённые шаги запускают свои WAV-каналы"
                        };
                        let response = ui
                            .add_enabled(engine_ok, panel_button(label, 132., !active))
                            .on_hover_text(hover);
                        if response.clicked() {
                            if active {
                                stop_clicked = true;
                            } else {
                                start_clicked = true;
                            }
                        }
                        ui.add_space(2.);
                        let mut value = bpm;
                        let drag = ui
                            .add(
                                egui::DragValue::new(&mut value)
                                    .speed(0.5)
                                    .range(sequencer::BPM_MIN..=sequencer::BPM_MAX)
                                    .max_decimals(1)
                                    .suffix(" BPM"),
                            )
                            .on_hover_text(
                                "Темп 20–300 BPM; при запущенном цикле изменение пересобирает такт",
                            );
                        if drag.changed() {
                            edited_bpm = Some(value);
                        }
                        ui.add_space(2.);
                        let add_hover = if active {
                            "Остановите цикл, чтобы изменить состав стойки".to_string()
                        } else if self.loading.is_some() {
                            "Идёт загрузка WAV".to_string()
                        } else if !engine_ok {
                            "Нет аудиовыхода".to_string()
                        } else if self.current_clip.is_none() {
                            "Загрузите WAV в семплер".to_string()
                        } else if at_max {
                            format!(
                                "Максимум {} каналов — удалите канал, чтобы добавить новый",
                                audio_engine::MAX_RACK_CHANNELS
                            )
                        } else {
                            format!(
                                "Добавить текущий WAV «{current_wav}» как ещё один канал стойки"
                            )
                        };
                        let add = ui
                            .add_enabled(can_add, panel_button("+ WAV в стойку", 108., false))
                            .on_hover_text(add_hover);
                        if add.clicked() {
                            add_clicked = true;
                        }
                    });
                });

                egui::ScrollArea::vertical()
                    .id_salt("channel_rack")
                    .max_height(rack_scroll)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = vec2(4., 4.);
                        if self.rack.is_empty() {
                            ui.add_space(4.);
                            ui.label(
                                RichText::new(
                                    "Стойка пуста · загрузите WAV, и он станет первым каналом, \
                                     или нажмите «+ WAV в стойку»",
                                )
                                .size(13.)
                                .color(MUTED),
                            );
                            return;
                        }
                        for (row_index, row) in self.rack.rows().iter().enumerate() {
                            let channel = row.channel();
                            let steps = *row.steps();
                            let assigned = self.rack.insert_label(channel);
                            let insert_text =
                                assigned.clone().unwrap_or_else(|| "Назначить".into());
                            let label = format!("{}. {}", row_index + 1, row.source());
                            let label_hover = format!(
                                "{} · {} · asset #{}",
                                row.name(),
                                row.source(),
                                row.asset().0
                            );
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing = vec2(4., 0.);
                                ui.add_sized(
                                    [112.0, 26.0],
                                    egui::Label::new(RichText::new(label).size(12.5).color(INK))
                                        .truncate(),
                                )
                                .on_hover_text(label_hover);
                                let insert_hover = match &assigned {
                                    Some(name) => {
                                        format!("{name} уже назначен · повторный клик сохранит его")
                                    }
                                    None => "Назначить первый свободный Insert \
                                             (Project::route_to_free_insert)"
                                        .to_string(),
                                };
                                let insert_button = Button::new(
                                    RichText::new(insert_text)
                                        .size(12.)
                                        .color(if assigned.is_some() { MINT } else { INK }),
                                )
                                .fill(if assigned.is_some() {
                                    INSERT_ON
                                } else {
                                    BUTTON_OFF
                                })
                                .stroke(egui::Stroke::NONE)
                                .corner_radius(4)
                                .min_size(vec2(96., 26.));
                                if ui.add(insert_button).on_hover_text(insert_hover).clicked() {
                                    assign_clicked = Some(channel);
                                }
                                let remove_button = Button::new(
                                    RichText::new("×").size(15.).color(if can_edit_rack {
                                        INK
                                    } else {
                                        MUTED
                                    }),
                                )
                                .fill(BUTTON_OFF)
                                .stroke(egui::Stroke::NONE)
                                .corner_radius(4)
                                .min_size(vec2(24., 26.));
                                let remove_hover = if active {
                                    "Остановите цикл, чтобы изменить состав стойки".to_string()
                                } else if !engine_ok {
                                    "Нет аудиовыхода".to_string()
                                } else {
                                    format!(
                                        "Удалить «{}» из стойки и освободить Insert",
                                        row.source()
                                    )
                                };
                                if ui
                                    .add_enabled(can_edit_rack, remove_button)
                                    .on_hover_text(remove_hover)
                                    .clicked()
                                {
                                    remove_clicked = Some(channel);
                                }
                                // Compact step switches fill the remaining row
                                // width: 16 equal buttons with a 2 px gap. The
                                // zero horizontal padding lets the two-digit
                                // numbers fit in ~18 px at the minimum window.
                                let gap = 2.0;
                                ui.spacing_mut().button_padding = vec2(0., 2.);
                                ui.spacing_mut().item_spacing.x = gap;
                                let width = ((ui.available_width()
                                    - gap * (STEP_COUNT as f32 - 1.0))
                                    / STEP_COUNT as f32)
                                    .clamp(14.0, 30.0);
                                for (index, &on) in steps.iter().enumerate() {
                                    let is_current = active && current == Some(index);
                                    let (fg, fill) =
                                        if on { (BG, MINT) } else { (MUTED, BUTTON_OFF) };
                                    let stroke = if is_current {
                                        egui::Stroke::new(2.0, ACCENT)
                                    } else {
                                        egui::Stroke::NONE
                                    };
                                    let button = Button::new(
                                        RichText::new(format!("{}", index + 1)).size(11.).color(fg),
                                    )
                                    .fill(fill)
                                    .stroke(stroke)
                                    .corner_radius(3)
                                    .min_size(vec2(width, 26.));
                                    let hint = format!(
                                        "{} · шаг {}: {} — нажмите, чтобы {}",
                                        row.source(),
                                        index + 1,
                                        if on {
                                            "включён"
                                        } else {
                                            "выключен"
                                        },
                                        if on {
                                            "выключить"
                                        } else {
                                            "включить"
                                        }
                                    );
                                    if ui.add(button).on_hover_text(hint).clicked() {
                                        toggled = Some((channel, index));
                                    }
                                }
                            });
                        }
                    });

                ui.horizontal(|ui| {
                    let enabled_total = self.rack.enabled_steps();
                    let status = match (active, current) {
                        (true, Some(step)) => RichText::new(format!(
                            "Играет · шаг {} из {STEP_COUNT} · шагов: {enabled_total}",
                            step + 1
                        ))
                        .size(12.)
                        .color(MINT),
                        (true, None) => {
                            RichText::new(format!("Цикл запускается… · шагов: {enabled_total}"))
                                .size(12.)
                                .color(MUTED)
                        }
                        (false, _) if self.rack.is_empty() => {
                            RichText::new("Остановлен · стойка пуста")
                                .size(12.)
                                .color(MUTED)
                        }
                        (false, _) => RichText::new(format!(
                            "Остановлен · каналов: {} · шагов: {enabled_total}",
                            self.rack.len()
                        ))
                        .size(12.)
                        .color(MUTED),
                    };
                    ui.label(status);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (used, total) = self.rack.insert_usage();
                        let step_ms = 60_000.0 / bpm.max(1.0) / 4.0;
                        ui.label(
                            RichText::new(format!("Insert {used}/{total} · {step_ms:.0} мс/шаг"))
                                .size(11.)
                                .color(MUTED),
                        );
                    });
                });
            });

        if let Some((channel, index)) = toggled {
            self.toggle_step(channel, index);
        }
        if let Some(channel) = assign_clicked {
            self.assign_insert(channel);
        }
        if add_clicked {
            self.add_current_channel();
        }
        if let Some(channel) = remove_clicked {
            self.remove_channel(channel);
        }
        if let Some(bpm) = edited_bpm {
            self.set_bpm(bpm);
        }
        if start_clicked {
            self.start_loop();
        }
        if stop_clicked {
            self.stop_loop();
        }
    }

    fn show(&mut self, ui: &mut Ui) {
        if self.loading.is_none()
            && let Some(path) =
                ui.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_owned()))
        {
            self.load(Some(path));
        }
        let position = self.engine.as_ref().map_or(0, AudioEngine::position);
        let loop_position = self.engine.as_ref().and_then(AudioEngine::loop_position);
        let sample_rate = self
            .engine
            .as_ref()
            .map_or(48_000, AudioEngine::sample_rate);
        let wait = if position > 0 || loop_position.is_some() || self.loading.is_some() {
            16
        } else {
            80
        };
        ui.ctx().request_repaint_after(Duration::from_millis(wait));
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(24))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(12., 8.);
                self.header(ui);
                ui.add_space(10.);
                let name = self
                    .source
                    .as_deref()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy())
                    .unwrap_or("Orbit.wav  ·  Демо".into());
                let title = if self.loading.is_some() {
                    "Загрузка…"
                } else {
                    &name
                };
                ui.add(egui::Label::new(RichText::new(title).size(20.).color(INK)).truncate());
                // The waveform yields height to the manual controls, the
                // Channel Rack panel and the hint; at the 990x620 minimum it
                // stays a compact 56 px strip and the rack rows scroll inside
                // their own bounded area (five rows fit at 1110x720).
                let wave_height = (ui.available_height() - 360.0).clamp(56.0, 160.0);
                waveform::draw(ui, self.wave.as_ref(), position, wave_height);
                ui.add_space(6.);
                self.controls(ui, position > 0 || loop_position.is_some());
                ui.add_space(8.);
                self.sequence_panel(ui, loop_position, sample_rate);
                ui.add_space(6.);
                let hint = if let Some(message) = &self.error {
                    RichText::new(message).color(Color32::LIGHT_RED)
                } else {
                    RichText::new(
                        "Пробел — запуск с начала      Esc — стоп      WAV можно перетащить в окно",
                    )
                    .color(MUTED)
                };
                ui.add(egui::Label::new(hint.size(14.)).truncate());
            });
    }
}

/// Display name of the current WAV for channel labels and tooltips.
fn wav_label(source: Option<&Path>) -> String {
    source
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Orbit.wav".into())
}

fn button(label: &str, width: f32, primary: bool) -> Button<'_> {
    let (fg, bg) = if primary { (BG, MINT) } else { (INK, PANEL) };
    Button::new(RichText::new(label).size(16.).color(fg))
        .fill(bg)
        .stroke(egui::Stroke::NONE)
        .corner_radius(6)
        .min_size(vec2(width, 38.))
}

/// Compact button for the Channel Rack panel. Secondary buttons use the darker
/// `BUTTON_OFF` fill so they stay visible on the `PANEL` surface.
fn panel_button(label: &str, width: f32, primary: bool) -> Button<'_> {
    let (fg, bg) = if primary {
        (BG, MINT)
    } else {
        (INK, BUTTON_OFF)
    };
    Button::new(RichText::new(label).size(13.).color(fg))
        .fill(bg)
        .stroke(egui::Stroke::NONE)
        .corner_radius(5)
        .min_size(vec2(width, 30.))
}
