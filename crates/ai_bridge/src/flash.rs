//! ACE-Music/ACE-Music-V1-Flash via its native resident HTTP service.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::oneshot, time::interval};

pub const DEFAULT_PORT: u16 = 23765;
pub const MODEL: &str = "ACE-Music/ACE-Music-V1-Flash";

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema, clap::Args)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Style, instruments, mood and vocal description.
    #[arg(long)]
    pub caption: String,
    /// Optional song text with [Verse] and [Chorus]. Leave empty for instrumental.
    #[arg(long, default_value = "")]
    #[serde(default)]
    pub lyrics: String,
    /// Duration in seconds, 1 to 600.
    #[arg(long, default_value_t = 30)]
    #[serde(default = "default_duration")]
    #[schemars(range(min = 1, max = 600))]
    pub duration: u16,
    /// Optional tempo, 1 to 300 beats per minute.
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 300))]
    pub bpm: Option<u16>,
    /// Leave unset to draw a fresh seed.
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<u32>,
    /// Optional ABC notation to follow.
    #[arg(long, default_value = "")]
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub score: String,
}

fn default_duration() -> u16 {
    30
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.caption.trim().is_empty(), "Введите описание музыки");
        ensure!(
            self.caption.chars().count() + self.lyrics.chars().count() <= 4096,
            "Описание и текст вместе должны уместиться в 4096 символов"
        );
        ensure!(
            (1..=600).contains(&self.duration),
            "Длительность от 1 до 600 секунд"
        );
        ensure!(
            self.bpm.is_none_or(|b| (1..=300).contains(&b)),
            "Темп от 1 до 300 BPM"
        );
        ensure!(
            serde_json::to_vec(self)?.len() < 65_536,
            "Текст запроса превышает 64 КиБ"
        );
        Ok(())
    }
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct Progress {
    pub session: Option<String>,
    pub seed: Option<u64>,
    pub stage: String,
    pub fraction: Option<f32>,
}

pub struct Flash {
    http: Client,
    base: String,
}

impl Flash {
    pub fn new(port: u16) -> Result<Self> {
        ensure!(port != 0, "Укажите порт локального сервиса");
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            http,
            base: format!("http://127.0.0.1:{port}/api"),
        })
    }

    pub async fn check(&self) -> Result<String> {
        let identity = json_response(self.http.get(format!("{}/identity", self.base)))
            .await
            .context(
                "Не удалось подключиться к ACE Music. Запустите локальный сервис и проверьте порт",
            )?;
        ensure!(
            identity["service"] == "acemusic",
            "На выбранном порту работает другой сервис"
        );
        let info = json_response(self.http.get(format!("{}/info", self.base))).await?;
        let model = info["model"].as_str().unwrap_or("flash");
        ensure!(
            model == "flash",
            "В ACE Music загружена модель {model}. Выберите Flash"
        );
        let readiness = info["readiness"].as_str().unwrap_or("unknown");
        ensure!(
            readiness == "ready",
            "ACE Music пока не готов ({readiness})"
        );
        Ok(format!(
            "Flash {} · {}",
            identity["version"].as_str().unwrap_or(""),
            info["audio_device"].as_str().unwrap_or("готов")
        ))
    }

    /// One submission, no retry of POST. A cancellation targets only our session.
    pub async fn generate(
        &self,
        request: &Request,
        audio_dir: &Path,
        mut cancel: oneshot::Receiver<()>,
        mut report: impl FnMut(Progress),
    ) -> Result<Option<PathBuf>> {
        request.validate()?;
        self.check().await?;
        if cancel.try_recv().is_ok() {
            return Ok(None);
        }
        let sessions = format!("{}/sessions", self.base);
        let created = json_response(self.http.post(&sessions).json(request)).await?;
        let id = created["id"].as_str().context("ACE не вернул ID сессии")?;
        ensure!(
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
            "Недопустимый ID сессии"
        );
        let session = format!("{sessions}/{id}");
        let mut progress = Progress {
            session: Some(id.to_owned()),
            seed: created["options"]["seed"].as_u64(),
            stage: "queued".into(),
            fraction: None,
        };
        report(progress.clone());
        let mut since = 0;
        let mut poll = interval(Duration::from_millis(650));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let page = tokio::select! {
                biased;
                _ = &mut cancel => {
                    json_response(self.http.post(format!("{session}/stop")).json(&json!({}))).await
                        .context("Сервис не подтвердил остановку генерации")?;
                    return Ok(None);
                }
                page = async {
                    poll.tick().await;
                    json_response(self.http.get(format!("{session}/events?since={since}&progress=1"))).await
                } => page?,
            };
            let mut reason = None;
            if let Some(events) = page["events"].as_array() {
                for event in events {
                    since = since.max(event["seq"].as_u64().unwrap_or(0));
                    if event["event"] == "error" {
                        reason = event["message"].as_str();
                    }
                }
            }
            let status = page["status"].as_str().context("Ответ ACE без статуса")?;
            match status {
                "complete" => break,
                "stopped" => return Ok(None),
                "failed" => bail!("ACE Music · {}", reason.unwrap_or("ошибка генерации")),
                "created" | "queued" | "running" => {}
                _ => bail!("Генерация прервана ({status}). Проверьте сессию {id} в ACE Music"),
            }
            let live = &page["progress"];
            progress.stage = live["stage"].as_str().unwrap_or(status).to_owned();
            progress.fraction = live["total"]
                .as_f64()
                .filter(|n| *n > 0.0)
                .and_then(|total| Some((live["current"].as_f64()? / total).clamp(0., 1.) as f32));
            report(progress.clone());
        }
        progress.stage = "wav".into();
        progress.fraction = None;
        report(progress);
        tokio::select! {
            _ = &mut cancel => Ok(None),
            result = self.download(&session, id, audio_dir) => result.map(Some),
        }
    }

    async fn download(&self, session: &str, id: &str, dir: &Path) -> Result<PathBuf> {
        let mut response = checked(
            self.http
                .get(format!("{session}/wav"))
                .timeout(Duration::from_secs(180)),
        )
        .await?;
        tokio::fs::create_dir_all(dir).await?;
        let (file, temp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
        let mut output = tokio::fs::File::from_std(file);
        let mut bytes = 0;
        let mut header = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            bytes += chunk.len();
            ensure!(bytes <= 256 * 1024 * 1024, "Ответ ACE превышает 256 МиБ");
            header.extend_from_slice(&chunk[..chunk.len().min(12 - header.len())]);
            output.write_all(&chunk).await?;
        }
        ensure!(
            bytes > 44
                && header.starts_with(b"RIFF")
                && header.ends_with(b"WAVE")
                && header[4..8] == ((bytes - 8) as u32).to_le_bytes(),
            "ACE вернул некорректный WAV"
        );
        output.flush().await?;
        drop(output);
        let target = dir.join(format!("ACE-{id}.wav"));
        temp.persist_noclobber(&target)?;
        Ok(target)
    }
}

async fn checked(request: RequestBuilder) -> Result<Response> {
    let response = request.send().await?;
    if !response.status().is_success() {
        let status = response.status();
        let body = read_json(response).await.unwrap_or_default();
        bail!(
            "ACE Music HTTP {status} · {}",
            body["error"].as_str().unwrap_or("Ошибка запроса")
        );
    }
    Ok(response)
}

async fn json_response(request: RequestBuilder) -> Result<Value> {
    read_json(checked(request).await?).await
}

async fn read_json(mut response: Response) -> Result<Value> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 4 * 1024 * 1024,
            "Слишком большой ответ ACE"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}
