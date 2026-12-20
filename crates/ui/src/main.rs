#![forbid(unsafe_code)]

mod activity;
mod agents;
mod creation;
mod design;
mod export;
mod factory;
mod flash;
mod follow;
mod genres;
mod lab;
mod mixer;
mod model_cli;
mod models;
mod notes;
mod piano_roll;
mod placement;
mod playlist;
mod project;
mod rack;
mod sequencer;
mod songwriter;
mod studio;
mod vocal;
mod voice;
mod waveform;

use clap::Parser;
use studio_control::Profile;

use audio_engine::{AudioEngine, Clip, decode_wav, load_wav};
use eframe::egui::{self, Align, Button, Color32, Key, Layout, RichText, Ui, pos2, vec2};
use project_model::ChannelId;
use rack::{ChannelRack, Mode, may_autoload_generated};
use sequencer::{STEP_COUNT, step_at};
use std::{
    io::Cursor,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};
use waveform::Waveform;

const BG: Color32 = Color32::from_rgb(16, 18, 24);
const INK: Color32 = Color32::from_rgb(235, 239, 249);
const MUTED: Color32 = Color32::from_rgb(152, 163, 187);
const MINT: Color32 = Color32::from_rgb(86, 225, 193);
const PANEL: Color32 = Color32::from_rgb(28, 32, 42);
const BUTTON_OFF: Color32 = Color32::from_rgb(42, 48, 63);
const ACCENT: Color32 = Color32::from_rgb(255, 184, 110);
/// Filled state of an assigned insert button: a muted mint that stays readable
/// against the mint text.
const INSERT_ON: Color32 = Color32::from_rgb(35, 70, 63);

#[derive(Parser)]
#[command(name = "daw", about = "Rust DAW · ACE Music V1 Flash · MCP")]
struct Options {
    /// Skip the starter kit and use a single sampler row.
    #[arg(long)]
    single: bool,
    /// Enable local MCP and CLI access to this window.
    #[arg(long)]
    control: bool,
    #[command(subcommand)]
    mode: Option<CliMode>,
    /// Optional WAV or .daw project to load on startup.
    wav: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
enum CliMode {
    /// Generate a new editable Brazilian beat project, or print a preview.
    Genre(rack::genre::Offline),
    /// Build a complete multitrack song, or print a preview.
    Song(rack::song::Offline),
    /// Time-align a local vocal WAV offline. Paths can be relative or absolute.
    Sync {
        #[command(flatten)]
        request: studio_control::SyncVocal,
        #[arg(long, default_value_t = 120.)]
        bpm: f64,
    },
    /// Read or import a vocal score in a local project, without a sound device.
    Vocal(voice::Offline),
    /// Analyze a .daw project. With --output write an aligned copy, leaving vocals fixed.
    Follow(follow::Offline),
    /// Render a portable project without a sound device.
    Export(export::Bounce),
    /// Download, check and run native models.
    Model {
        #[command(subcommand)]
        command: model_cli::Action,
    },
    #[command(hide = true)]
    ModelWorker,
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
        Some(CliMode::Genre(req)) => req.run()?,
        Some(CliMode::Song(req)) => tokio::task::spawn_blocking(move || req.run()).await??,
        Some(CliMode::Vocal(req)) => req.run()?,
        Some(CliMode::Follow(req)) => req.run()?,
        Some(CliMode::Sync { request, bpm }) => vocal::offline(request, bpm)?,
        Some(CliMode::Export(req)) => req.execute()?,
        Some(CliMode::ModelWorker) => native_audio::worker(&studio_control::home()?)?,
        Some(CliMode::Model { command }) => {
            tokio::task::spawn_blocking(move || model_cli::execute(command)).await??
        }
        Some(CliMode::Mcp) => studio_control::serve().await?,
        Some(CliMode::Config { client }) => println!("{}", client.config()?),
        Some(CliMode::Ctl { command }) => println!("{}", studio_control::call(command).await?),
        None => gui(opts.wav, opts.control, opts.single).map_err(|e| anyhow::anyhow!("{e}"))?,
    }
    Ok(())
}

fn gui(wav: Option<PathBuf>, control: bool, single: bool) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1350.0, 830.0])
            .with_min_inner_size([990.0, 620.0]),
        ..Default::default()
    };
    eframe::run_native(
        "DAW · Studio",
        options,
        Box::new(move |cc| {
            design::style(&cc.egui_ctx);
            Ok(Box::new(studio::Studio::new(wav, control, single)))
        }),
    )
}

struct Prepared {
    kit: Vec<Clip>,
    source: Option<PathBuf>,
    wave: Waveform,
    clip: Clip,
}

/// The Mixer uses the waveform space for taller faders. The shared transport stays visible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EditorTab {
    #[default]
    Rack,
    PianoRoll,
    Voice,
    Playlist,
    Mixer,
}

#[derive(Default)]
struct Sampler {
    project_epoch: u64,
    starter: bool,
    desk: mixer::Desk,
    voice: voice::Editor,
    engine: Option<AudioEngine>,
    /// Channel Rack: project channels, pattern-backed steps, history and the
    /// local loop flag.
    rack: ChannelRack,
    /// Active lower editor tab (Channel Rack by default, Piano Roll on demand).
    editor_tab: EditorTab,
    timeline: playlist::Timeline,
    /// Cheap shared handle to the currently loaded WAV. The add-channel button
    /// clones it into a new row (the legacy engine clip and the waveform were
    /// built from the same buffer); cleared on reconnect together with the
    /// rack so a clip at the old device rate can never become a row.
    current_clip: Option<Clip>,
    embedded_name: Option<String>,
    source: Option<PathBuf>,
    wave: Option<Waveform>,
    loading: Option<Receiver<Result<Prepared, String>>>,
    error: Option<String>,
}

impl Sampler {
    fn clip_name(&self) -> String {
        self.embedded_name
            .clone()
            .unwrap_or_else(|| wav_label(self.source.as_deref()))
    }

    fn connect(&mut self) {
        // Release the previous stream before opening the device. A failed
        // attempt must not discard the user's project or offline edits.
        self.rack.stop_without_command();
        self.engine = None;
        self.loading = None;
        match AudioEngine::open() {
            Ok(engine) => {
                // A new stream may have a different sample rate. Rebuild the
                // rack only once we actually have a replacement output.
                if self.project_epoch > 0
                    || !self.rack.is_empty()
                    || self.rack.playlist().length() > 0
                {
                    let rate = engine.sample_rate();
                    let staged = self.rack.session().convert(rate).and_then(|v| v.restore());
                    if let Err(e) = staged.and_then(|r| {
                        self.engine = Some(engine);
                        self.mount(r)
                    }) {
                        self.engine = None;
                        self.error = Some(e.to_string());
                    }
                } else {
                    self.project_epoch += 1;
                    self.engine = Some(engine);
                    self.load(self.source.clone());
                }
            }
            Err(err) => {
                if self.project_epoch == 0 {
                    self.project_epoch += 1;
                    self.load(self.source.clone());
                }
                self.error = Some(format!("Нет аудиовыхода · {err}"));
            }
        }
    }

    fn load(&mut self, source: Option<PathBuf>) {
        let rate = self.rate();
        let (tx, rx) = mpsc::channel();
        self.loading = Some(rx);
        self.error = None;
        let starter = std::mem::take(&mut self.starter) && source.is_none();
        std::thread::spawn(move || {
            let result = match &source {
                Some(path) => load_wav(path, rate),
                None => decode_wav(
                    Box::new(Cursor::new(&include_bytes!("../assets/Orbit.wav")[..])),
                    rate,
                ),
            }
            .and_then(|clip| {
                Ok(Prepared {
                    kit: if starter { factory::kit(rate)? } else { vec![] },
                    wave: Waveform::new(&clip, rate),
                    source,
                    clip,
                })
            })
            .map_err(|e| format!("Ошибка WAV · {e:#}"));
            let _ = tx.send(result);
        });
    }

    fn poll(&mut self) {
        if let Some(engine) = &mut self.engine {
            engine.collect_retired();
            if engine.failed() {
                self.error = Some("Потеряно соединение с аудиоустройством".into());
                // A failed device cannot keep playing its rack loop; clear only the
                // local flag. Reconnect rebuilds a fresh rack for the new rate.
                self.rack.stop_without_command();
                return;
            }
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
        let Prepared {
            source,
            wave,
            clip,
            kit,
        } = prepared;
        if let Some(engine) = self.engine.as_mut()
            && let Err(err) = engine.install(clip.clone())
        {
            self.error = Some(err.to_string());
            return;
        }
        self.embedded_name = None;
        self.source = source;
        self.wave = Some(wave);
        self.current_clip = Some(clip.clone());
        self.error = None;
        if self.rack.is_empty() && !self.rack.is_active() {
            if !kit.is_empty() {
                if let Err(e) = self.rack.starter(kit, &mut self.engine) {
                    self.error = Some(e);
                } else {
                    self.editor_tab = EditorTab::Playlist;
                    self.error = self.rack.set_mode(Mode::Song, &mut self.engine).err();
                }
                return;
            }
            let label = self.clip_name();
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

    fn controls(&mut self, ui: &mut Ui) {
        let dragging = self.rack.piano().drag().is_some() || self.timeline.dragging();
        let ready = self.wave.is_some() && self.engine.as_ref().is_some_and(|e| !e.failed());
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
        let stop = escape_stops_manual(
            editing,
            dragging,
            ui.input(|input| input.key_pressed(Key::Escape)),
        );
        let play =
            design::transport_icon(ui, true, self.engine.as_ref().is_some_and(|e| !e.failed()))
                .on_hover_text("Запустить или остановить выбранный режим · Enter");
        let halt =
            design::transport_icon(ui, false, ready).on_hover_text("Остановить всё   ·   Esc");
        let halting = halt.clicked() || stop;
        if !halting && (play.clicked() || (!editing && ui.input(|i| i.key_pressed(Key::Enter)))) {
            if self.rack.is_active() {
                self.stop_loop()
            } else {
                self.start_loop()
            }
        }
        if (halting || (ready && trigger))
            && let Some(engine) = &mut self.engine
        {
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
        self.timeline.pattern_focus = true;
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
        let result = self
            .rack
            .add_channel(self.clip_name(), clip, &mut self.engine);
        self.error = result.err();
    }

    fn remove_channel(&mut self, channel: ChannelId) {
        let result = self.rack.remove_channel(channel, &mut self.engine);
        self.error = result.err();
    }

    fn assign_insert(&mut self, channel: ChannelId) {
        self.rack.select_channel(channel);
        if self.rack.bus(channel) > 0 || self.rack.insert_usage().0 >= rack::SEEDED_INSERTS {
            self.editor_tab = EditorTab::Mixer;
        } else {
            self.error = self.rack.connect_free(channel, &mut self.engine).err();
        }
    }

    /// Keyboard shortcuts for the pattern history and note deletion. They are
    /// ignored while a text edit has focus (ABC import field or a DragValue in
    /// text-entry mode), so typing never triggers undo/redo or deletes a note;
    /// the manual Space/Esc handler uses the same `text_edit_focused` guard.
    /// `Ctrl+Shift+Z` is consumed before `Ctrl+Z` because egui ignores extra
    /// Shift for logical matching.
    fn handle_shortcuts(&mut self, ui: &mut Ui, piano_visible: bool) {
        if ui.ctx().text_edit_focused() {
            return;
        }
        let piano_tab = piano_visible
            && self.rack.selected_note().is_some()
            && !self.rack.piano().import_open();
        let (undo, redo, delete) = ui.input_mut(|input| {
            let redo_shift_z =
                input.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::Z);
            let redo_y = input.consume_key(egui::Modifiers::COMMAND, Key::Y);
            let undo = input.consume_key(egui::Modifiers::COMMAND, Key::Z);
            // Delete/Backspace remove the selected note only in the Piano Roll
            // tab; elsewhere they keep their ordinary (no-op) behaviour.
            let delete = piano_tab
                && (input.consume_key(egui::Modifiers::NONE, Key::Delete)
                    || input.consume_key(egui::Modifiers::NONE, Key::Backspace));
            (undo, redo_shift_z || redo_y, delete)
        });
        if self.editor_tab == EditorTab::Voice {
            if undo || redo {
                self.voice_history(redo);
            }
            return;
        }
        if self.editor_tab == EditorTab::Mixer {
            if undo || redo {
                self.error = self.rack.recall_mix(redo, &mut self.engine).err();
            }
            return;
        }
        if self.editor_tab == EditorTab::Playlist
            && !(self.timeline.pattern_focus && (undo || redo))
        {
            self.timeline.key_actions(
                ui,
                &mut self.rack,
                &mut self.engine,
                &mut self.error,
                undo,
                redo,
            );
            return;
        }
        if undo {
            let result = self.rack.undo(&mut self.engine);
            self.error = result.err();
        }
        if redo {
            let result = self.rack.redo(&mut self.engine);
            self.error = result.err();
        }
        if delete {
            let result = self.rack.remove_selected_note(&mut self.engine);
            self.error = result.err();
        }
    }

    fn editor_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(6., 4.);
            let available = self.rack.selected_channel().is_some();
            if ui
                .add(tab_button(
                    "Playlist",
                    86.,
                    self.editor_tab == EditorTab::Playlist,
                ))
                .clicked()
            {
                self.editor_tab = EditorTab::Playlist;
                self.timeline.pattern_focus = false;
            }
            if ui
                .add(tab_button(
                    "Channel Rack",
                    109.,
                    self.editor_tab == EditorTab::Rack,
                ))
                .clicked()
            {
                self.editor_tab = EditorTab::Rack;
            }
            if ui
                .add_enabled(
                    available,
                    tab_button("Piano Roll", 90., self.editor_tab == EditorTab::PianoRoll),
                )
                .clicked()
            {
                self.editor_tab = EditorTab::PianoRoll;
            }
            if ui
                .add(tab_button(
                    "Вокал",
                    78.,
                    self.editor_tab == EditorTab::Voice,
                ))
                .on_hover_text("Вокальный Piano Roll · F8")
                .clicked()
            {
                self.editor_tab = EditorTab::Voice;
            }
            if ui
                .add(tab_button(
                    "Микшер",
                    82.,
                    self.editor_tab == EditorTab::Mixer,
                ))
                .on_hover_text("Стереомикшер · F9")
                .clicked()
            {
                self.editor_tab = EditorTab::Mixer;
            }
            ui.separator();
            if self.editor_tab == EditorTab::Voice {
                ui.colored_label(MINT, "Vocal Piano Roll");
                return;
            }
            if self.editor_tab == EditorTab::Mixer {
                self.mix_actions(ui);
                return;
            }
            let mut id = self.rack.pattern_id();
            egui::ComboBox::from_id_salt("active-pattern")
                .width(112.)
                .selected_text(self.rack.pattern().map_or("", |p| p.name.as_str()))
                .show_ui(ui, |ui| {
                    for (&pat, data) in self.rack.patterns() {
                        ui.selectable_value(&mut id, pat, &data.name);
                    }
                });
            if id != self.rack.pattern_id() {
                self.error = self.rack.switch_pattern(id, &mut self.engine).err();
                self.timeline.use_wav = false;
            }
            if ui
                .button("+")
                .on_hover_text("Новый пустой паттерн")
                .clicked()
            {
                self.error = self.rack.new_pattern(&mut self.engine).err();
                self.timeline.use_wav = false;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if ui.available_width() >= 104. {
                    "+ В стойку"
                } else {
                    "+ WAV"
                };
                if ui
                    .add_enabled(
                        self.current_clip.is_some()
                            && !self.rack.is_active()
                            && self.loading.is_none()
                            && self.rack.len() < audio_engine::MAX_RACK_CHANNELS,
                        panel_button(label, ui.available_width().min(104.), false),
                    )
                    .on_hover_text(
                        "Добавить выбранный WAV как отдельный канал при остановленном цикле",
                    )
                    .clicked()
                {
                    self.add_current_channel();
                }
                if ui.available_width() > 111. {
                    ui.label(
                        RichText::new(format!("1/16    ·    {} из 8", self.rack.len()))
                            .size(12.)
                            .color(MUTED),
                    );
                }
            });
        });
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
        if self.rack.is_empty() && self.editor_tab == EditorTab::PianoRoll {
            self.editor_tab = EditorTab::Rack
        }
        let song_tick = loop_position
            .filter(|_| self.rack.mode() == Mode::Song)
            .map(|pos| {
                pos as f64 * self.rack.bpm() * project_model::PPQ as f64
                    / (60. * sample_rate as f64)
            });
        let current = if let Some(tick) = song_tick {
            self.timeline.active_step(&self.rack, tick as u64)
        } else {
            loop_position.map(|pos| step_at(pos, self.rack.bpm(), sample_rate))
        };
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(14))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(8., 10.);
                if !ui.ctx().text_edit_focused()
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::F9))
                {
                    self.editor_tab = EditorTab::Mixer;
                }
                if !ui.ctx().text_edit_focused()
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::F8))
                {
                    self.editor_tab = EditorTab::Voice;
                }
                let rack_tab = self.editor_tab == EditorTab::Rack;
                if !matches!(self.editor_tab, EditorTab::Mixer | EditorTab::Voice) {
                    let name = if self.loading.is_some() {
                        "Загрузка…".into()
                    } else {
                        self.clip_name()
                    };
                    let h = if rack_tab {
                        (ui.available_height() * 0.22).clamp(109., 208.)
                    } else {
                        90.
                    };
                    let wave = waveform::draw(ui, self.wave.as_ref(), position, h, &name);
                    if self.editor_tab == EditorTab::Playlist
                        && wave.drag_started()
                        && self.loading.is_none()
                        && let (Some(clip), Some(preview)) = (&self.current_clip, &self.wave)
                    {
                        wave.dnd_set_drag_payload(playlist::WavDrop(
                            name,
                            clip.clone(),
                            preview.clone(),
                        ));
                    }
                    if wave.clicked()
                        && self.loading.is_none()
                        && let Some(engine) = self.engine.as_mut().filter(|e| !e.failed())
                    {
                        self.error = engine.trigger().err().map(|e| e.to_string());
                    }
                }
                self.editor_bar(ui);
                let dual = rack_tab && !self.rack.is_empty() && ui.available_height() >= 387.;
                self.handle_shortcuts(ui, dual || self.editor_tab == EditorTab::PianoRoll);
                if self.editor_tab == EditorTab::Voice {
                    self.voice_panel(ui, song_tick);
                    return;
                }
                if self.editor_tab == EditorTab::Mixer {
                    self.show_mixer(ui);
                    return;
                }
                if self.editor_tab == EditorTab::Playlist {
                    self.show_playlist(ui, song_tick, current, sample_rate);
                    return;
                }
                if rack_tab {
                    let max_h = if dual {
                        (ui.available_height() - 219.).min(276.)
                    } else {
                        ui.available_height()
                    };
                    self.sequence_panel(ui, current, max_h);
                }
                if dual || self.editor_tab == EditorTab::PianoRoll {
                    piano_roll::show(
                        ui,
                        &mut self.rack,
                        &mut self.engine,
                        &mut self.error,
                        current,
                    );
                }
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
    Button::new(RichText::new(label).size(14.).strong().color(fg))
        .fill(bg)
        .stroke(egui::Stroke::NONE)
        .corner_radius(6)
        .min_size(vec2(width, 38.))
}

/// Compact button for the Channel Rack / Piano Roll panels. Secondary buttons
/// use the darker `BUTTON_OFF` fill so they stay visible on the `PANEL` surface.
pub(crate) fn panel_button(label: &str, width: f32, primary: bool) -> Button<'_> {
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

/// Use a softer tint for navigation than for play and generation.
fn tab_button(label: &str, width: f32, selected: bool) -> Button<'_> {
    let (fg, bg) = if selected {
        (MINT, INSERT_ON)
    } else {
        (INK, BUTTON_OFF)
    };
    Button::new(RichText::new(label).size(12.5).color(fg))
        .fill(bg)
        .stroke(egui::Stroke::NONE)
        .corner_radius(5)
        .min_size(vec2(width, 30.))
}

/// Whether Esc should trigger the R2/R3 global manual stop this frame.
///
/// Text editing keeps its existing suppression (Esc belongs to the field). While
/// a Piano Roll drag preview is active, Esc only abandons that preview
/// (`piano_roll::grid_contents` calls `ChannelRack::cancel_drag`) and this
/// helper returns `false`, so the same Esc does not also send the engine's
/// global `Stop`/`stop_without_command` and retire the playing loop. The
/// explicit manual Stop button and Space are not gated by this helper.
fn escape_stops_manual(editing: bool, dragging: bool, escape_pressed: bool) -> bool {
    !editing && !dragging && escape_pressed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_during_a_piano_roll_drag_cancels_only_the_preview_not_the_loop() {
        // Idle: Esc is the R2/R3 global manual stop.
        assert!(escape_stops_manual(false, false, true));
        // Drag preview active: Esc is left entirely to the Piano Roll cancel
        // path; the active loop/manual playback is not stopped.
        assert!(!escape_stops_manual(false, true, true));
        // Text editing keeps suppressing the global stop with or without drag.
        assert!(!escape_stops_manual(true, false, true));
        assert!(!escape_stops_manual(true, true, true));
        // No Esc press never stops.
        assert!(!escape_stops_manual(false, false, false));
    }
}
