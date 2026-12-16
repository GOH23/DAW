//! Independent offline jobs. Inspecting a take never resets native generation.
use crate::{ACCENT, MINT, MUTED, Sampler};
use anyhow::{Result, ensure};
use eframe::egui::{self, RichText, Ui};
use native_audio::audio::{self, Edit, Report};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use studio_control::AudioMode::{self, *};
use tokio::sync::oneshot;

pub fn label(mode: AudioMode) -> &'static str {
    match mode {
        Inspect => "Анализ",
        Oneshot => "Семпл",
        Vocal => "Вокал",
        Normalize => "Уровень",
        Align => "Синхронизация",
        Loop => "Луп",
    }
}

pub struct Job {
    edit: Option<Edit>,
    peak_db: f32,
}

pub struct Output {
    pub file: Option<PathBuf>,
    pub before: Report,
    pub after: Option<Report>,
}

impl Job {
    pub fn new(
        mode: AudioMode,
        peak_db: Option<f32>,
        bars: Option<u32>,
        bpm: f64,
        anchor_ms: Option<f64>,
        target_tick: Option<u32>,
    ) -> Result<Self> {
        ensure!(
            mode == Loop || bars.is_none(),
            "Такты доступны только для лупа"
        );
        ensure!(
            !matches!(mode, Inspect | Align) || peak_db.is_none(),
            "Анализ и синхронизация не меняют уровень"
        );
        ensure!(
            mode == Align || (anchor_ms.is_none() && target_tick.is_none()),
            "Опорная точка доступна только при синхронизации"
        );
        ensure!(
            anchor_ms.is_none_or(|x| x.is_finite() && x >= 0.),
            "Неверное время опорной точки"
        );
        let peak_db = peak_db.unwrap_or(-3.);
        ensure!((-24.0..=0.).contains(&peak_db), "Пик от −24 до 0 дБ");
        let edit = match mode {
            Inspect => None,
            Align => Some(Edit::Align {
                anchor_ms,
                tick: target_tick.unwrap_or(0),
                bpm,
            }),
            Vocal => Some(Edit::Vocal),
            Oneshot => Some(Edit::OneShot),
            Normalize => Some(Edit::Normalize),
            Loop => {
                let bars = bars.unwrap_or(1);
                ensure!(
                    bars > 0 && (20.0..=300.).contains(&bpm),
                    "Проверьте темп и число тактов"
                );
                Some(Edit::Loop { bars, bpm })
            }
        };
        Ok(Self { edit, peak_db })
    }

    pub fn execute(self, home: &Path, path: &Path) -> Result<Output> {
        if let Some(edit) = self.edit {
            let (file, before, after) = audio::prepare(home, path, edit, self.peak_db)?;
            Ok(Output {
                file: Some(file),
                before,
                after: Some(after),
            })
        } else {
            Ok(Output {
                file: None,
                before: audio::inspect(path)?,
                after: None,
            })
        }
    }
}

pub struct Lab {
    mode: AudioMode,
    input: Option<PathBuf>,
    pending: Option<oneshot::Receiver<Result<Output>>>,
    output: Option<Output>,
    error: Option<String>,
    id: u64,
    status: Value,
    bars: u32,
    anchor_ms: Option<f64>,
    target_tick: u32,
    peak_db: f32,
}

impl Default for Lab {
    fn default() -> Self {
        Self {
            mode: Inspect,
            input: None,
            pending: None,
            output: None,
            error: None,
            id: 0,
            status: json!({"state":"idle","id":0}),
            bars: 1,
            target_tick: 0,
            anchor_ms: None,
            peak_db: -3.,
        }
    }
}
fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

impl Lab {
    pub fn status(&self) -> &Value {
        &self.status
    }

    pub fn start(&mut self, path: PathBuf, req: studio_control::Audio, bpm: f64) -> Result<Value> {
        let studio_control::Audio {
            mode,
            peak_db,
            bars,
            target_tick,
            anchor_ms,
            ..
        } = req;
        ensure!(self.pending.is_none(), "Дождитесь обработки WAV");
        let job = Job::new(mode, peak_db, bars, bpm, anchor_ms, target_tick)?;
        self.target_tick = target_tick.unwrap_or(0);
        self.anchor_ms = anchor_ms;
        let home = studio_control::home()?;
        let (send, recv) = oneshot::channel();
        self.mode = mode;
        self.peak_db = job.peak_db;
        self.bars = bars.unwrap_or(1);
        self.id += 1;
        self.input = Some(path.clone());
        self.status = json!({"id":self.id,"state":"running","clip":name(&path),"mode":mode,"bpm":bpm,"anchor_ms":anchor_ms,"target_tick":target_tick});
        self.pending = Some(recv);
        self.output = None;
        self.error = None;
        tokio::task::spawn_blocking(move || {
            let _ = send.send(job.execute(&home, &path));
        });
        Ok(json!({"accepted":true,"id":self.id}))
    }

    pub fn poll(&mut self) -> Option<Result<String, String>> {
        let outcome = match self.pending.as_mut()?.try_recv() {
            Ok(out) => out,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("Обработчик WAV завершился")),
        };
        self.pending = None;
        Some(match outcome {
            Ok(out) => {
                self.status["state"] = json!("complete");
                self.status["before"] = json!(out.before);
                self.status["after"] = json!(out.after);
                let file = out.file.as_deref().map(name);
                self.status["file"] = json!(file);
                self.output = Some(out);
                Ok(file.unwrap_or_else(|| "Анализ WAV завершён".into()))
            }
            Err(err) => {
                self.status["state"] = json!("error");
                self.status["error"] =
                    json!("Не удалось обработать WAV. Проверьте формат, длину и наличие сигнала.");
                self.error = Some(err.to_string());
                Err(err.to_string())
            }
        })
    }

    pub fn select(&mut self, path: Option<PathBuf>) {
        if self.pending.is_none() {
            self.input = path;
            self.error = None;
            self.output = None;
        }
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    fn controls(&mut self, ui: &mut Ui, s: &Sampler) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    s.source.is_some() && s.loading.is_none(),
                    egui::Button::new("Из семплера"),
                )
                .clicked()
            {
                self.select(s.source.clone())
            }
            if ui.button("Файл…").clicked()
                && let Some(file) = rfd::FileDialog::new()
                    .add_filter("WAV", &["wav"])
                    .pick_file()
            {
                self.select(Some(file));
            }
        });
        let path = self.input.as_ref().or(s.source.as_ref()).cloned();
        ui.add(
            egui::Label::new(
                RichText::new(
                    path.as_deref()
                        .map(name)
                        .unwrap_or_else(|| "Выберите WAV в библиотеке".into()),
                )
                .color(MINT),
            )
            .truncate(),
        );
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4., 4.);
            ui.spacing_mut().button_padding.x = 5.;
            for mode in [Inspect, Oneshot, Vocal, Normalize, Loop, Align] {
                ui.selectable_value(&mut self.mode, mode, label(mode));
            }
        });
        let help = match self.mode {
            Inspect => "Уровни, паузы, пики и смещение нуля.",
            Align => {
                "Переместить вход на нужный тик. Сдвиг влево обрежет начало копии, вправо добавит паузу."
            }
            Oneshot => "Убрать тихие края, сохранить атаку и короткий хвост.",
            Vocal => "Фильтр 65 Гц и мягкая компрессия. Начало и длина сохраняются.",
            Normalize => "Изменить пиковую громкость обеих сторон вместе.",
            Loop => {
                "Обрезать или повторить до нужного такта и сгладить края. Скорость останется прежней."
            }
        };
        ui.label(RichText::new(help).small().color(MUTED));
        if self.mode == Loop {
            ui.horizontal(|ui| {
                ui.label("Такты");
                ui.add(egui::DragValue::new(&mut self.bars).range(1..=128));
                ui.label(format!("{:.3} с", self.bars as f64 * 240. / s.rack.bpm()));
            });
        }
        if self.mode == Align {
            let mut auto = self.anchor_ms.is_none();
            if ui.checkbox(&mut auto, "Найти начало звука").changed() {
                self.anchor_ms = (!auto).then_some(0.);
            }
            if let Some(ms) = &mut self.anchor_ms {
                ui.horizontal(|ui| {
                    ui.label("Точка в WAV");
                    ui.add(egui::DragValue::new(ms).range(0.0..=3600000.).suffix(" мс"));
                });
            }
            ui.horizontal(|ui| {
                ui.label("Тик от начала");
                ui.add(egui::DragValue::new(&mut self.target_tick).range(0..=3932159));
                ui.small(format!(
                    "{:.1} мс",
                    self.target_tick as f64 * 60000. / (960. * s.rack.bpm())
                ));
            });
        }
        if !matches!(self.mode, Inspect | Align) {
            ui.add(
                egui::Slider::new(&mut self.peak_db, -24.0..=0.)
                    .suffix(" дБ")
                    .text("Пик"),
            );
        }
        let title = if self.mode == Inspect {
            "Проверить WAV"
        } else {
            "Создать копию"
        };
        if ui
            .add_enabled(
                path.is_some(),
                crate::button(title, ui.available_width(), true),
            )
            .clicked()
            && let Some(path) = path
            && let Err(e) = self.start(
                path,
                studio_control::Audio {
                    clip: String::new(),
                    mode: self.mode,
                    peak_db: (!matches!(self.mode, Inspect | Align)).then_some(self.peak_db),
                    bars: (self.mode == Loop).then_some(self.bars),
                    anchor_ms: if self.mode == Align {
                        self.anchor_ms
                    } else {
                        None
                    },
                    target_tick: (self.mode == Align).then_some(self.target_tick),
                },
                s.rack.bpm(),
            )
        {
            self.error = Some(e.to_string())
        }
    }

    pub fn show(&mut self, ui: &mut Ui, s: &mut Sampler) -> Option<String> {
        let mut place = None;
        ui.label(RichText::new("Проверка и обработка").strong());
        ui.label(
            RichText::new("Исходный файл сохраняется. Обработка создаёт копию в библиотеке.")
                .size(12.)
                .color(MUTED),
        );
        let busy = self.busy();
        ui.add_enabled_ui(!busy, |ui| self.controls(ui, s));
        if busy {
            ui.spinner();
        }
        if let Some(e) = &self.error {
            ui.colored_label(ACCENT, e);
        }
        if let Some(out) = &self.output {
            ui.separator();
            ui.label("A   ·   Исходник");
            present(ui, &out.before);
            if let Some(after) = &out.after {
                ui.label("B   ·   Обработанный");
                present(ui, after);
            }
            ui.horizontal_wrapped(|ui| {
                for (title, p) in [("Открыть A", &self.input), ("Открыть B", &out.file)]
                {
                    if let Some(path) = p
                        && ui
                            .add_enabled(s.loading.is_none(), egui::Button::new(title))
                            .clicked()
                    {
                        s.load(Some(path.clone()));
                    }
                }
            });
            ui.small("Пробел — прослушать открытый WAV");
            if let Some(path) = &out.file
                && ui.button("+ Копию в Playlist").clicked()
            {
                place = Some(name(path));
            }
        }
        place
    }
}
pub fn present(ui: &mut Ui, report: &Report) {
    ui.label(
        RichText::new(format!(
            "{:.3} с  ·  {} Гц  ·  {} кан.\nПик {:.1}  ·  RMS {:.1} дБFS",
            report.duration_seconds,
            report.rate,
            report.channels,
            report.peak_dbfs,
            report.rms_dbfs
        ))
        .small(),
    );
    if let (Some(a), Some(b)) = (report.onset_ms, report.tail_ms) {
        ui.label(
            RichText::new(format!("Вход {a:.1} мс  ·  хвост {b:.1} мс"))
                .small()
                .color(MUTED),
        );
    }
    for warning in &report.warnings {
        ui.colored_label(
            ACCENT,
            match *warning {
                "near_silence" => "Почти тишина",
                "dc_offset" => "Смещение нуля",
                _ => "Пики у предела. Проверьте искажения.",
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_invalid_edit_controls() {
        for (mode, peak, bars) in [
            (Inspect, Some(-3.), None),
            (Oneshot, None, Some(3)),
            (Vocal, Some(5.), None),
            (Loop, None, Some(0)),
            (Normalize, Some(f32::NAN), None),
        ] {
            assert!(Job::new(mode, peak, bars, 120., None, None).is_err());
        }
    }
}
