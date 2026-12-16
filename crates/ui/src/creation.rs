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

/// A planning hint, not a forced duration or a transcription. Estimate one
/// sung unit per vowel / kana / CJK character and leave room for an intro.
/// Skip section tags, including tags inline with the actual words.
pub fn vocal_bars(lyrics: &str, bpm: f64) -> Option<u32> {
    let mut units = 0;
    let mut lines = 0;
    for line in lyrics.lines() {
        let mut tag = false;
        let mut count = 0;
        let mut words = 0;
        let mut prev = false;
        for c in line.chars() {
            if c == '[' {
                tag = true;
                continue;
            }
            if c == ']' {
                tag = false;
                continue;
            }
            if tag {
                continue;
            }
            if c.is_alphanumeric() && !prev {
                words += 1;
            }
            prev = c.is_alphanumeric();
            if "аоуыэяёюиеАОУЫЭЯЁЮИЕaeiouyAEIOUY".contains(c)
                || matches!(c,'ぁ'..='ゖ'|'ァ'..='ヺ'|'一'..='鿿'|'가'..='힣')
            {
                count += 1;
            }
        }
        if words > 0 {
            lines += 1;
            units += count.max(words);
        }
    }
    if lines == 0 {
        return None;
    }
    let seconds = 1.5 + units as f64 * 0.4 + lines as f64 * 0.5;
    Some(((seconds * bpm / 240.).ceil() as u32).max(1))
}

pub fn description(req: &Create) -> String {
    let detail = req.prompt.as_deref().unwrap_or("").trim();
    req.genre
        .map_or_else(|| detail.to_owned(), |g| g.prompt(req.kind, detail))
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
            None if req.variation.is_some() && kind == Music => native_audio::find("stable-music")?,
            None if req.variation.is_some() && kind == Sample => native_audio::find("stable-sfx")?,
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
            !req.isolate || req.dry_run || installed.contains(&"demucs"),
            "Для выделения голоса скачайте HTDemucs в разделе «Стемы»"
        );
        ensure!(
            kind == Stems || req.variation.is_some() || (input.is_none() && req.clip.is_none()),
            "Для вариации WAV укажите силу изменения"
        );
        ensure!(
            kind != Stems || req.seed.is_none(),
            "Стемы не используют seed"
        );
        ensure!(
            req.genre.is_none() || matches!(kind, Music | Vocal | Sample),
            "Жанр доступен для музыки, семплов и вокала"
        );
        let text = description(req);
        let lyrics = req.lyrics.as_deref().unwrap_or("").trim();
        if kind == Vocal {
            ensure!(
                vocal_bars(lyrics, bpm).is_some(),
                "Введите слова для вокала, кроме тегов секций"
            );
        } else {
            ensure!(lyrics.is_empty(), "Текст песни доступен в режиме «Вокал»");
        }
        ensure!(
            req.bars.is_none() || req.seconds.is_none(),
            "Укажите длительность в тактах или секундах"
        );
        ensure!(
            req.bars.is_none() || matches!(kind, Music | Vocal | Sample),
            "Такты доступны для музыки, вокала и семплов"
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
            Sample if req.bars.is_some() => {
                format!("{text}, tight rhythmic loop, seamless, 4/4, {bpm} BPM, no vocals")
            }
            Sample => {
                format!("{text}, isolated one-shot sound, clean recording, no background music")
            }
            Vocal => format!("{text}, clear lead singing, upfront vocals, {bpm} BPM"),
            Melody | Stems => text,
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
            generation: native_audio::Generation {
                bars: req.bars,
                language: req.language.clone(),
                steps: req.steps,
                negative_prompt: req.negative_prompt.clone(),
                variation: req.variation,
                ..Default::default()
            },
        };
        job.validate()?;
        Ok(Self {
            job,
            takes,
            isolate: req.isolate,
        })
    }

    pub fn preview(&self, installed: &[&str], runtime: bool) -> serde_json::Value {
        let j = &self.job;
        let mut needed = vec![j.id.as_str()];
        if self.isolate {
            needed.push("demucs");
        }
        let missing: Vec<_> = needed
            .into_iter()
            .filter(|id| !installed.contains(id))
            .collect();
        let duration = match j.id.as_str() {
            "melody" => Some(240. / j.bpm),
            "demucs" => None,
            _ => Some(j.duration()),
        };
        let suggested = vocal_bars(&j.lyrics, j.bpm);
        let short = suggested.is_some_and(|bars| j.duration() < bars as f64 * 240. / j.bpm);
        let seeds: Vec<_> = (0..self.takes).map(|i| j.seed.wrapping_add(i)).collect();
        serde_json::json!({"dry_run":true,"prompt":j.prompt,"model":j.id,"bpm":j.bpm,"bars":j.generation.bars,
            "seconds":duration,"suggested_vocal_bars":suggested,"lyrics_may_not_fit":short,
            "seeds":if j.id=="demucs" {vec![]} else {seeds},
            "missing_models":missing,"runtime_missing":j.id!="melody" && !runtime,
            "takes":self.takes,"isolate":self.isolate})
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
                    generation: native_audio::Generation {
                        vocals_only: true,
                        bars: job.generation.bars,
                        ..Default::default()
                    },
                    ..job.clone()
                };
                let stems = native_audio::run(home, &split, |n| progress(i, true, n))?;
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
    fn genre_preserves_user_details_lyrics_and_current_tempo() {
        let plain = plan(json!({"kind":"music","genre":"montagem","prompt":"alto sax"})).unwrap();
        assert!(plain.job.prompt.contains("montagem") && plain.job.prompt.contains("alto sax"));
        assert_eq!(plain.job.bpm, 96.);
        assert_eq!(plain.preview(&[], false)["prompt"], plain.job.prompt);
        let sample = plan(json!({"kind":"sample","genre":"phonk"})).unwrap();
        assert!(sample.job.prompt.contains("cowbell"));
        let named =
            plan(json!({"kind":"sample","genre":"brazilian-phonk","prompt":"rimshot"})).unwrap();
        assert!(named.job.prompt.contains("rimshot") && !named.job.prompt.contains("cowbell"));
        let sung =
            plan(json!({"kind":"vocal","genre":"funk","lyrics":"空へ","language":"ja"})).unwrap();
        assert_eq!(sung.job.lyrics, "空へ");
        assert!(sung.job.prompt.contains("call and response"));
        assert!(plan(json!({"kind":"melody","genre":"montagem"})).is_err());
        assert!(plan(json!({"kind":"vocal","genre":"montagem"})).is_err());
        assert!(plan(json!({"kind":"music","genre":"invalid"})).is_err());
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
    fn sample_loops_and_vocal_settings_reach_the_worker() {
        let b = plan(
            json!({"kind":"sample","bars":2,"prompt":"drums","negative_prompt":"noise","steps":6}),
        )
        .unwrap();
        assert_eq!(b.job.duration(), 5.);
        assert!(b.job.prompt.contains("rhythmic loop"));
        assert_eq!(b.job.generation.steps, Some(6));
        let v = plan(
            json!({"kind":"vocal","prompt":"alto","lyrics":"音","language":"ja","isolate":true}),
        )
        .unwrap();
        assert_eq!(v.job.generation.language.as_deref(), Some("ja"));
        assert!(v.isolate);
        assert!(plan(json!({"kind":"melody","steps":1})).is_err());
        assert!(plan(json!({"kind":"sample","prompt":"clap","variation":0.4})).is_err());
    }

    #[test]
    fn vocal_planning_skips_tags_and_reports_missing_weights_without_rendering() {
        assert_eq!(vocal_bars("[Verse]\n [Chorus]", 174.2), None);
        assert!(vocal_bars("[Chorus] 夜の光", 110.).is_some());
        assert_eq!(
            vocal_bars("Выше крыш", 120.),
            vocal_bars("[Verse] Выше крыш", 120.)
        );
        let req = serde_json::from_value(json!({"kind":"vocal","prompt":"alto",
            "lyrics":"[Chorus]\nВыше крыш, выше крыш!\nТы за руку меня держи!",
            "bars":4,"language":"ru","isolate":true,"dry_run":true}))
        .unwrap();
        let b = Batch::plan(&req, &[], None, 174.2, false).unwrap();
        let p = b.preview(&[], false);
        assert_eq!(p["missing_models"], json!(["flash-q4", "demucs"]));
        assert_eq!(p["runtime_missing"], true);
        assert_eq!(p["lyrics_may_not_fit"], true);
        assert!(p["suggested_vocal_bars"].as_u64().unwrap() > 4);
        assert!(plan(json!({"kind":"vocal","lyrics":"[Verse]","prompt":"piano"})).is_err());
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
