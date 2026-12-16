use super::{INK, MINT, MUTED, Profile, button};
use eframe::egui::{self, RichText, Ui};
use tokio::{sync::oneshot, task::JoinHandle};

pub struct Agents {
    client: Profile,
    prompt: String,
    result: String,
    copied: bool,
    job: Option<(JoinHandle<()>, oneshot::Receiver<String>)>,
}

impl Default for Agents {
    fn default() -> Self {
        Self {
            client: Profile::Codex,
            prompt: String::new(),
            result: String::new(),
            copied: false,
            job: None,
        }
    }
}

impl Agents {
    pub fn poll(&mut self) {
        if let Some((_, rx)) = &mut self.job {
            match rx.try_recv() {
                Ok(reply) => self.result = reply,
                Err(oneshot::error::TryRecvError::Empty) => return,
                Err(_) => self.result = "CLI завершился без ответа".into(),
            }
            self.job = None;
        }
    }

    pub fn show(&mut self, ui: &mut Ui, enabled: bool, config: bool) {
        ui.add_enabled_ui(self.job.is_none(), |ui| {
            ui.horizontal_wrapped(|ui| {
                for client in Profile::ALL {
                    if ui
                        .selectable_value(&mut self.client, client, client.label())
                        .changed()
                    {
                        self.copied = false;
                    }
                }
            });
            if config {
                return;
            }
            ui.add(
                egui::TextEdit::multiline(&mut self.prompt)
                    .desired_width(f32::INFINITY)
                    .desired_rows(4)
                    .hint_text(
                        "Создай два дубля мелодии и добавь первый в Playlist с третьего такта.",
                    ),
            );
        });
        if config {
            self.connection(ui);
            return;
        }
        ui.label(RichText::new("Запрос и ответы MCP могут уйти провайдеру выбранного CLI. Нужна авторизация в нём.").color(MUTED));
        if let Some((handle, _)) = &self.job {
            ui.spinner();
            if ui.button("Прервать запрос CLI").clicked() {
                handle.abort();
                self.job = None;
                self.result =
                    "Запрос прерван. Остановить генерацию можно на вкладке «Модели» или «ACE API»."
                        .into();
            }
        } else if ui
            .add_enabled(
                enabled && !self.prompt.trim().is_empty(),
                button("Отправить в CLI", ui.available_width(), true),
            )
            .clicked()
        {
            let client = self.client;
            let prompt = self.prompt.clone();
            let (tx, rx) = oneshot::channel();
            let task = tokio::spawn(async move {
                let answer = client
                    .ask(prompt)
                    .await
                    .unwrap_or_else(|e| format!("{e:#}"));
                let _ = tx.send(answer.chars().take(16384).collect());
            });
            self.result.clear();
            self.job = Some((task, rx));
        }
        if !self.result.is_empty() {
            ui.label(&self.result);
        }
    }
    fn connection(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new("Подключить внешний клиент")
                .color(INK)
                .size(16.),
        );
        ui.label("1. Включите сервер MCP в студии.");
        ui.label("2. Добавьте конфигурацию в файл клиента.");
        ui.monospace(self.client.destination());
        if ui.button("Скопировать конфигурацию").clicked() {
            match self.client.config() {
                Ok(config) => {
                    ui.ctx().copy_text(config);
                    self.copied = true;
                }
                Err(err) => self.result = err.to_string(),
            }
        }
        ui.label("3. Перезапустите CLI или переподключите MCP. Откройте «Журнал» для наблюдения.");
        ui.colored_label(
            MINT,
            if self.copied {
                "Конфигурация скопирована"
            } else {
                "MCP · stdio"
            },
        );
        ui.label(
            RichText::new("Для других клиентов укажите исполняемый файл DAW и аргумент mcp.")
                .color(MUTED),
        );
    }
}
