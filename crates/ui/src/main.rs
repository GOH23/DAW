#![forbid(unsafe_code)]

mod agents;
mod flash;
mod studio;
mod waveform;

use clap::Parser;
use studio_control::Profile;

use audio_engine::{AudioEngine, Clip, decode_wav, load_wav};
use eframe::egui::{self, Align, Button, Color32, Key, Layout, RichText, Ui, pos2, vec2};
use std::{
    io::Cursor,
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};
use waveform::Waveform;

const BG: Color32 = Color32::from_rgb(22, 25, 32);
const INK: Color32 = Color32::from_rgb(235, 239, 248);
const MUTED: Color32 = Color32::from_rgb(158, 170, 192);
const MINT: Color32 = Color32::from_rgb(91, 226, 189);
const PANEL: Color32 = Color32::from_rgb(48, 55, 69);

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
    source: Option<PathBuf>,
    wave: Option<Waveform>,
    loading: Option<Receiver<Result<Prepared, String>>>,
    error: Option<String>,
}

impl Sampler {
    fn connect(&mut self) {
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
            return;
        }
        let Some(rx) = &self.loading else { return };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => self.error = Some("Загрузка прервана".into()),
            Ok(Err(err)) => self.error = Some(err),
            Ok(Ok(prepared)) => match engine.install(prepared.clip) {
                Ok(()) => {
                    self.source = prepared.source;
                    self.wave = Some(prepared.wave);
                }
                Err(err) => self.error = Some(err.to_string()),
            },
        }
        self.loading = None;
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
                let result = if halt.clicked() || stop {
                    engine.stop()
                } else {
                    engine.trigger()
                };
                self.error = result.err().map(|err| err.to_string());
            }
        });
    }
}

impl Sampler {
    fn show(&mut self, ui: &mut Ui) {
        if self.loading.is_none()
            && let Some(path) =
                ui.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_owned()))
        {
            self.load(Some(path));
        }
        let position = self.engine.as_ref().map_or(0, AudioEngine::position);
        let wait = if position > 0 || self.loading.is_some() {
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
                waveform::draw(ui, self.wave.as_ref(), position);
                ui.add_space(6.);
                self.controls(ui, position > 0);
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

fn button(label: &str, width: f32, primary: bool) -> Button<'_> {
    let (fg, bg) = if primary { (BG, MINT) } else { (INK, PANEL) };
    Button::new(RichText::new(label).size(16.).color(fg))
        .fill(bg)
        .stroke(egui::Stroke::NONE)
        .corner_radius(6)
        .min_size(vec2(width, 38.))
}
