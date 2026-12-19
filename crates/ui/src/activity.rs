//! Bounded, in-memory activity feed. Client names are reported by MCP peers,
//! not authenticated identities. Never store song lyrics or session tokens.
use crate::{INK, MINT, MUTED, PANEL, design::PALETTE};
use eframe::egui::{self, RichText, Ui};
use std::{collections::VecDeque, time::Instant};
use studio_control::{Command, Kind, Playback};

#[derive(Default)]
pub struct Activity {
    entries: VecDeque<Event>,
    clients: Vec<String>,
    started: Option<Instant>,
    pub tab: usize,
    polls: bool,
}
struct Event {
    client: String,
    title: String,
    detail: String,
    error: bool,
    count: u32,
    time: u64,
}

fn compact(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(320)
        .collect()
}
pub fn describe(command: &Command) -> (&'static str, String) {
    match command {
        Command::Notes(r) => (
            "Piano Roll",
            if r.notes.is_empty() {
                "Чтение".into()
            } else {
                format!(
                    "{} · канал {} · {} нот",
                    if r.replace {
                        "Замена"
                    } else {
                        "Добавление"
                    },
                    r.channel.unwrap_or_default(),
                    r.notes.len()
                )
            },
        ),
        Command::Follow(req) => (
            "Бит за вокалом",
            format!("Вокал {} · инструменты {:?}", req.vocal, req.targets),
        ),
        Command::ApplyFollow(req) => ("Применение ритма", format!("Версия {}", req.id)),
        Command::Song(req) => (
            "Песня",
            format!(
                "{} · {}",
                req.song.style.name(),
                if req.create {
                    "Создание"
                } else {
                    "План"
                }
            ),
        ),
        Command::Genre(req) => (
            "Жанры",
            format!(
                "{} · {}",
                req.beat.genre.name(),
                if req.open {
                    "Открытие"
                } else if req.create {
                    "Создание"
                } else {
                    "План"
                }
            ),
        ),
        Command::Vocal(req) => (
            "Вокальный Piano Roll",
            format!("Дорожка {} · тик {}", req.lane, req.start_ticks),
        ),
        Command::Sync(req) => ("Вокал и бит", req.clip.clone()),
        Command::Project(req) => ("Проект", format!("{:?}", req.action)),
        Command::Status => ("Состояние студии", String::new()),
        Command::Arrangement(_) => ("Чтение Playlist", String::new()),
        Command::Clips => ("Библиотека WAV", String::new()),
        Command::Stop => ("Стоп", String::new()),
        Command::Play => ("Прослушивание WAV", String::new()),
        Command::Tempo(r) => ("Темп проекта", format!("{} BPM", r.bpm)),
        Command::Nudge(r) => (
            "Сдвиг клипа",
            format!(
                "Дорожка {} · тик {} · {}",
                r.lane,
                r.start_ticks,
                r.ms.map_or_else(
                    || format!("{:+} тик.", r.ticks.unwrap_or_default()),
                    |ms| format!("{ms:+} мс")
                )
            ),
        ),
        Command::Transport(r) => (
            "Воспроизведение",
            match r.mode {
                Playback::Song => format!(
                    "Song · такт {} · доля {} · тик {}",
                    r.bar.unwrap_or(1),
                    r.beat.unwrap_or(1),
                    r.tick.unwrap_or_default()
                ),
                Playback::Pattern => "Pattern".into(),
            },
        ),
        Command::Mixer(r) => {
            let mut fields = vec![crate::mixer::bus_name(r.insert)];
            if let Some(ch) = r.channel {
                fields.push(format!("канал {ch}"));
            }
            if let Some(db) = r.gain_db {
                fields.push(format!("{db:+.1} дБ"));
            }
            if let Some(pan) = r.pan {
                fields.push(format!("PAN {pan:+.2}"));
            }
            for (name, value) in [
                ("НЧ", r.bass_db),
                ("ВЧ", r.treble_db),
                ("Comp", r.compressor),
                ("Delay", r.delay),
                ("Room", r.room),
            ] {
                if let Some(v) = value {
                    fields.push(format!("{name} {v:.2}"));
                }
            }
            if let Some(v) = r.sidechain {
                fields.push(format!("Sidechain {v}"));
            }
            for (name, value) in [
                ("MUTE", r.mute),
                ("SOLO", r.solo),
                ("Limiter", r.limiter),
                ("Bypass", r.bypass),
            ] {
                if let Some(v) = value {
                    fields.push(format!("{name} {}", if v { "вкл" } else { "выкл" }));
                }
            }
            ("Микшер", fields.join(" · "))
        }
        Command::Place(r) => (
            "Вставка в Playlist",
            format!(
                "{} · такт {} · доля {} · тик {} · {}{}{}",
                r.name
                    .clone()
                    .unwrap_or_else(|| format!("Паттерн {}", r.pattern.unwrap_or_default())),
                r.bar,
                r.beat.unwrap_or(1),
                r.tick.unwrap_or_default(),
                r.lane
                    .map_or("новая дорожка".into(), |l| format!("трек {l}")),
                r.gain_db.map_or_else(String::new, |v| format!(" · {v} дБ")),
                r.insert
                    .map_or_else(String::new, |v| format!(" · {}", crate::mixer::bus_name(v)))
            ),
        ),
        Command::Audio(r) => (
            "Обработка WAV",
            format!("{} · {}", crate::lab::label(r.mode), r.clip),
        ),
        Command::Enqueue(r) => ("Очередь", format!("{:?}", r.kind)),
        Command::Dequeue(t) => ("Снять из очереди", format!("#{}", t.ticket)),
        Command::Create(r) => {
            let what = match r.kind {
                Kind::Music => "Музыка",
                Kind::Vocal => "Вокал",
                Kind::Sample => "Семпл",
                Kind::Melody => "Мелодия",
                Kind::Stems => "Стемы",
            };
            let mut details = Vec::new();
            if r.dry_run {
                details.push("Проверка без рендера".into());
            }
            if let Some(model) = &r.model {
                details.push(model.clone());
            }
            if let Some(code) = &r.language {
                details.push(code.clone());
            }
            if let Some(value) = r.variation {
                details.push(format!("Вариация {value:.0}%", value = value * 100.));
            }
            if let Some(bars) = r.bars {
                details.push(format!("{bars} такт."));
            }
            if let Some(seconds) = r.seconds {
                details.push(format!("{seconds} с"));
            }
            if let Some(count) = r.takes {
                details.push(format!("Дублей {count}"));
            }
            if let Some(seed) = r.seed {
                details.push(format!("Seed {seed}"));
            }
            if r.isolate {
                details.push("Выделить вокал".into());
            }
            if let Some(text) = r.prompt.as_ref().or(r.clip.as_ref()) {
                details.push(text.clone());
            }
            (what, details.join(" · "))
        }
        Command::Open { name } => ("Загрузка WAV", name.clone()),
        Command::NativeRender(r) => (
            "Рендер",
            format!(
                "{} · {}",
                r.model,
                r.prompt.as_deref().or(r.clip.as_deref()).unwrap_or("")
            ),
        ),
        Command::NativeCancel => ("Отмена рендера", String::new()),
        Command::Check => ("Проверка ACE API", String::new()),
        Command::Cancel => ("Отмена ACE", String::new()),
        Command::Generate(r) => ("ACE Music", format!("{} с · {}", r.duration, r.caption)),
    }
}
impl Activity {
    pub fn record(&mut self, client: &str, title: &str, detail: &str, error: bool) {
        let now = self
            .started
            .get_or_insert_with(Instant::now)
            .elapsed()
            .as_secs();
        if let Some(first) = self.entries.front_mut().filter(|e| {
            e.client == client && e.title == title && e.detail == detail && e.error == error
        }) {
            first.count = first.count.saturating_add(1);
            first.time = now;
            return;
        }
        self.entries.push_front(Event {
            client: compact(client),
            title: compact(title),
            detail: compact(detail),
            error,
            count: 1,
            time: now,
        });
        self.entries.truncate(100);
    }
    pub fn clients(&mut self, mut names: Vec<String>) {
        names.sort();
        if self.clients == names {
            return;
        }
        let mut previous = std::mem::take(&mut self.clients);
        for name in &names {
            if let Some(i) = previous.iter().position(|v| v == name) {
                previous.swap_remove(i);
            } else {
                self.record(name, "Подключение MCP", "", false);
            }
        }
        for name in previous {
            self.record(&name, "Клиент отключён", "", false);
        }
        self.clients = names;
    }
    pub fn latest(&self) -> Option<String> {
        self.entries
            .iter()
            .find(|e| e.title != "Состояние студии")
            .map(|e| format!("{}   /   {}   {}", e.client, e.title, e.detail))
    }
    pub fn connections(&self, ui: &mut Ui) {
        if self.clients.is_empty() {
            ui.colored_label(MUTED, "Ожидание подключения CLI");
        } else {
            ui.colored_label(
                MINT,
                format!(
                    "Онлайн  {}    ·    {}",
                    self.clients.len(),
                    self.clients.join(", ")
                ),
            );
        }
    }
    pub fn show(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Действия").size(16.).color(INK));
            ui.checkbox(&mut self.polls, "Опросы")
                .on_hover_text("Показать повторные запросы состояния студии");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Очистить").clicked() {
                    self.entries.clear();
                }
            });
        });
        let visible = |e: &&Event| self.polls || e.error || e.title != "Состояние студии";
        if self.entries.iter().find(visible).is_none() {
            ui.colored_label(
                MUTED,
                "Здесь появятся обращения клиентов и результаты задач.",
            );
        }
        ui.spacing_mut().item_spacing.y = 5.;
        for e in self.entries.iter().filter(visible) {
            egui::Frame::new()
                .fill(PANEL)
                .corner_radius(6)
                .inner_margin(9)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let color = if e.error {
                        egui::Color32::LIGHT_RED
                    } else if e.client == "Модели" {
                        PALETTE[1]
                    } else {
                        MINT
                    };
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("{:02}:{:02}", e.time / 60, e.time % 60))
                                .monospace()
                                .size(11.)
                                .color(MUTED),
                        )
                        .on_hover_text("С начала сеанса");
                        ui.add(
                            egui::Label::new(RichText::new(&e.client).size(12.).color(color))
                                .truncate(),
                        );
                        if e.count > 1 {
                            ui.colored_label(MUTED, format!("×{}", e.count));
                        }
                    });
                    ui.label(
                        RichText::new(&e.title)
                            .size(14.)
                            .strong()
                            .color(if e.error { color } else { INK }),
                    );
                    if !e.detail.is_empty() {
                        ui.add(
                            egui::Label::new(RichText::new(&e.detail).size(12.).color(MUTED))
                                .wrap(),
                        );
                    }
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_and_coalesces_polls() {
        let mut a = Activity::default();
        for i in 0..120 {
            a.record("A", "Test", &i.to_string(), false);
        }
        for _ in 0..100 {
            a.record("B", "Состояние студии", "", false);
        }
        assert_eq!(a.entries.len(), 100);
        assert_eq!(a.entries[0].count, 100);
        assert!(a.latest().unwrap().ends_with("119"));
    }
}
