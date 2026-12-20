//! User-selected loopback chat model. Its answer is inert score text, never commands.
use anyhow::{Context, Result, ensure};
use reqwest::{blocking::Client, redirect::Policy};
use serde_json::{Value, json};
use std::{io::Read, time::Duration};

pub fn write_song(brief: &str, context: &str, feedback: Option<&str>) -> Result<String> {
    ensure!(
        !brief.trim().is_empty() && brief.len() <= 8192,
        "Введите описание до 8 КиБ"
    );
    let port = std::env::var("DAW_WRITER_PORT")
        .unwrap_or_else(|_| "11434".into())
        .parse::<u16>()?;
    let model = std::env::var("DAW_WRITER_MODEL").unwrap_or_else(|_| "qwen3:4b".into());
    let seconds = std::env::var("DAW_WRITER_TIMEOUT")
        .unwrap_or_else(|_| "300".into())
        .parse::<u64>()
        .context("DAW_WRITER_TIMEOUT задаётся в секундах")?;
    ensure!(
        (1..=86400).contains(&seconds),
        "DAW_WRITER_TIMEOUT от 1 до 86400 секунд"
    );
    let system = format!(
        "You are an original songwriter. {context}. Write an original song in the requested language, with a coherent story, imagery and a memorable recurring hook. Decide the form, contrasting energy and instrumental space yourself. Return ONLY the lyric sheet. No prose, thinking, title, quotes, markdown or commentary. Short singable lines, one per line. Start each section with a header on its own line using [section title energy=65]. Choose distinct short names. Energy is 0 to 100. When musically useful, add chords as minor scale degrees (chords=1,6,3,7), or select instruments (layers=drums,perc,bass,keys,lead,pad) inside the brackets. Choose your own progression and a subset of these exact layer names. You may set a brief instrumental break with no lyrics like [Break bars=2 energy=45]. Repeat actual words, never use repeat instructions. Write new lines for each verse. Use no repeated filler or numbering. Repeat only the short hook. Aim for 12 to 20 lines unless asked otherwise. /no_think"
    );
    let mut messages = vec![
        json!({"role":"system","content":system}),
        json!({"role":"user","content":brief}),
    ];
    if let Some(reason) = feedback {
        messages.push(json!({"role":"user","content":format!("Rewrite the complete song to fix this validation error: {reason}")}));
    }
    let body = json!({"model":model,"messages":messages,"temperature":0.81,"repeat_penalty":1.12,"max_tokens":2304,"stream":false,"chat_template_kwargs":{"enable_thinking":false}});
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(seconds))
        .build()?;
    let response = client
        .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&body)?)
        .send()
        .map_err(|error| {
            let hint = if error.is_timeout() {
                format!("Модель {model} не ответила за {seconds} с. Увеличьте DAW_WRITER_TIMEOUT или сократите задание")
            } else {
                format!("Проверьте локальную модель {model} на порту {port}")
            };
            anyhow::Error::new(error).context(hint)
        })?
        .error_for_status()?;
    let data: Value = serde_json::from_reader(response.take(512 * 1024))?;
    let choice = &data["choices"][0];
    ensure!(
        choice["finish_reason"] != "length",
        "Модель не закончила текст"
    );
    let raw = choice["message"]["content"]
        .as_str()
        .context("Нет текста в ответе локальной модели")?;
    let song = raw
        .rsplit("</think>")
        .next()
        .unwrap()
        .trim()
        .trim_matches('`')
        .trim();
    ensure!(
        !song.is_empty() && !song.contains("<think>"),
        "Пустой ответ модели"
    );
    Ok(song.to_string())
}
