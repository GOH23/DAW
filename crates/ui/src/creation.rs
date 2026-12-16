//! Shared task planner for the Models panel, MCP and the terminal.
use anyhow::{Context, Result, ensure};
use native_audio::{Model, Request};
use std::path::PathBuf;
use studio_control::{Create, Kind};

pub const KINDS: [(Kind, &str); 5] = [
    (Kind::Music, "Музыка"),
    (Kind::Vocal, "Вокал"),
    (Kind::Sample, "Семпл"),
    (Kind::Melody, "Мелодия"),
    (Kind::Stems, "Стемы"),
];

pub fn models(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Music => &["flash-q4", "flash-q8", "step-turbo", "stable-music"],
        Kind::Vocal => &["flash-q4", "flash-q8", "step-turbo"],
        Kind::Sample => &["stable-sfx", "moss-sfx"],
        Kind::Melody => &["melody"],
        Kind::Stems => &["demucs"],
    }
}

pub fn pick(kind: Kind, installed: &[&str]) -> Model {
    let ids = models(kind);
    let id = ids
        .iter()
        .find(|id| installed.contains(id))
        .unwrap_or(&ids[0]);
    native_audio::find(id).expect("catalog and task table must agree")
}

pub struct Batch {
    pub job: Request,
    pub takes: u32,
    pub isolate: bool,
}
impl Batch {
    pub fn single(job: Request) -> Self {
        Self {
            job,
            takes: 1,
            isolate: false,
        }
    }

    pub fn plan(
        req: &Create,
        installed: &[&str],
        input: Option<PathBuf>,
        bpm: f64,
        cpu: bool,
    ) -> Result<Self> {
        use Kind::*;
        let kind = req.kind;
        let model = match &req.model {
            Some(id) => native_audio::find(id)?,
            None => pick(kind, installed),
        };
        ensure!(
            models(kind).contains(&model.id),
            "Модели для этой задачи · {}",
            models(kind).join(", ")
        );
        let takes = req.takes.unwrap_or(1);
        ensure!(
            (1..=4).contains(&takes) && (kind != Stems || takes == 1),
            "От 1 до 4 дублей, для стемов один"
        );
        ensure!(
            !req.isolate || kind == Vocal,
            "Выделение голоса доступно в режиме «Вокал»"
        );
        ensure!(
            !req.isolate || installed.contains(&"demucs"),
            "Для выделения голоса скачайте HTDemucs в разделе «Стемы»"
        );
        ensure!(
            kind == Stems || (input.is_none() && req.clip.is_none()),
            "Исходный файл нужен только для стемов"
        );
        ensure!(
            kind != Stems || req.seed.is_none(),
            "Стемы не используют seed"
        );
        let text = req.prompt.as_deref().unwrap_or("").trim();
        let lyrics = req.lyrics.as_deref().unwrap_or("").trim();
        if kind == Vocal {
            ensure!(!lyrics.is_empty(), "Введите текст для вокала");
        } else {
            ensure!(lyrics.is_empty(), "Текст песни доступен в режиме «Вокал»");
        }
        ensure!(
            req.bars.is_none() || req.seconds.is_none(),
            "Укажите длительность в тактах или секундах"
        );
        ensure!(
            req.bars.is_none() || matches!(kind, Music | Vocal),
            "Такты доступны для музыки и вокала"
        );
        ensure!(
            req.seconds.is_none() || !matches!(kind, Melody | Stems),
            "Длина задаётся моделью"
        );
        let seconds = if let Some(bars) = req.bars {
            ensure!(bars > 0, "Нужен хотя бы один такт");
            (bars as f64 * 240. / bpm).round().max(1.) as u32
        } else {
            req.seconds.unwrap_or(match kind {
                Sample => 2,
                Vocal => 20,
                _ => 10,
            })
        };
        if !matches!(kind, Melody | Stems) {
            ensure!(!text.is_empty(), "Введите описание звука");
        }
        let prompt = match kind {
            Music => format!("{text}, instrumental, no vocals, {bpm} BPM"),
            Sample => {
                format!("{text}, isolated one-shot sound, clean recording, no background music")
            }
            Vocal => format!("{text}, clear lead singing, upfront vocals, {bpm} BPM"),
            Melody | Stems => text.into(),
        };
        let job = Request {
            id: model.id.to_owned(),
            input,
            prompt,
            lyrics: lyrics.into(),
            seed: req.seed.unwrap_or(7),
            seconds,
            bpm,
            cpu,
        };
        job.validate()?;
        Ok(Self {
            job,
            takes,
            isolate: req.isolate,
        })
    }

    /// Run one model at a time. Deliver each finished file even if a later
    /// take or vocal separation is cancelled. Only explicit vocal isolation
    /// launches the second model.
    pub fn run(
        mut self,
        home: &std::path::Path,
        progress: impl Fn(u32, bool, Option<u64>) -> Result<()>,
        emit: impl Fn(u32, u32, native_audio::Output) -> Result<()>,
    ) -> Result<()> {
        for i in 1..=self.takes {
            let job = &self.job;
            progress(i, false, Some(0))?;
            let out = native_audio::run(home, job, |n| progress(i, false, n))?;
            let mix = out.files.first().cloned().context("Нет готового WAV")?;
            emit(i, job.seed, out)?;
            if self.isolate {
                progress(i, true, Some(0))?;
                let split = Request {
                    id: "demucs".into(),
                    input: Some(mix),
                    prompt: String::new(),
                    lyrics: String::new(),
                    ..job.clone()
                };
                let mut stems = native_audio::run(home, &split, |n| progress(i, true, n))?;
                stems.files.retain(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().ends_with("-vocals.wav"))
                });
                ensure!(stems.files.len() == 1, "Не найден вокальный стем");
                emit(i, job.seed, stems)?;
            }
            self.job.seed = self.job.seed.wrapping_add(1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn plan(input: serde_json::Value) -> Result<Batch> {
        Batch::plan(
            &serde_json::from_value(input)?,
            &["flash-q8", "demucs", "stable-sfx"],
            None,
            96.,
            false,
        )
    }
    #[test]
    fn auto_selection_and_tempo() {
        for (kind, _) in KINDS {
            for id in models(kind) {
                native_audio::find(id).unwrap();
            }
        }
        let b = plan(json!({"kind":"music","bars":4,"prompt":"jazz","takes":3})).unwrap();
        assert_eq!(
            (b.job.id.as_str(), b.job.seconds, b.takes),
            ("flash-q8", 10, 3)
        );
        assert!(b.job.prompt.contains("96 BPM"));
        let b = plan(json!({"kind":"sample","prompt":"snap"})).unwrap();
        assert_eq!((b.job.id.as_str(), b.job.seconds), ("stable-sfx", 2));
        let b =
            plan(json!({"kind":"vocal","prompt":"folk","lyrics":"[Verse]\nТрава","isolate":true}))
                .unwrap();
        assert!(b.isolate && b.job.lyrics.contains("Трава"));
    }
    #[test]
    fn rejects_incompatible_options() {
        for request in [
            json!({"kind":"vocal","prompt":"folk"}),
            json!({"kind":"music","lyrics":"hey","prompt":"folk"}),
            json!({"kind":"music","prompt":"folk","bars":1,"seconds":4}),
            json!({"kind":"melody","takes":5}),
            json!({"kind":"melody","takes":0}),
            json!({"kind":"stems"}),
            json!({"kind":"sample","model":"flash-q4","prompt":"snap"}),
            json!({"kind":"sample","prompt":"snap","isolate":true}),
            json!({"kind":"melody","seconds":5}),
        ] {
            assert!(plan(request.clone()).is_err(), "{request}");
        }
    }
}
