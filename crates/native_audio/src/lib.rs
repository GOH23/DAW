//! Native studio tasks. No network during inference and no work in the audio callback.
pub mod audio;
mod catalog;
mod generation;
mod gguf;
pub mod singer;
pub mod writer;
pub use generation::Generation;
mod melody;
pub use melody::{composition, motif};

use anyhow::{Context, Result, bail, ensure};
pub use catalog::{CMUDICT, MODELS, Model, find};
pub use gguf::library_path;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub prompt: String,
    pub lyrics: String,
    pub seconds: u32,
    pub seed: u32,
    pub bpm: f64,
    pub cpu: bool,
    pub input: Option<PathBuf>,
    #[serde(default)]
    pub generation: Generation,
}

#[derive(Debug, Default)]
pub struct Output {
    pub analysis: Vec<audio::Report>,
    pub files: Vec<PathBuf>,
    pub abc: Option<String>,
}

pub const SATURATED_TAKE: &str = "Дубль отброшен. Не менее 10 % кадров у предела уровня. Измените seed или увеличьте длительность.";

fn check_take(model: Model, report: &audio::Report) -> Result<()> {
    // Check staged files before any of the take reaches the library.
    // Demixing preserves the user's material, including loud or silent stems.
    ensure!(
        model.separation() || report.full_scale_frames * 10 < report.frames,
        SATURATED_TAKE
    );
    Ok(())
}

impl Request {
    pub fn validate(&self) -> Result<Model> {
        let m = find(&self.id)?;
        self.validate_controls(m)?;
        ensure!(
            !m.native_rust() || self.input.is_none(),
            "Эта модель не принимает WAV"
        );
        if m.native_rust() || m.separation() {
            ensure!(
                self.lyrics.is_empty() && self.prompt.is_empty(),
                "Модель не принимает текст"
            );
        }
        if m.native_rust() {
            ensure!((20.0..=300.0).contains(&self.bpm), "Темп от 20 до 300 BPM");
        } else if m.separation() {
            ensure!(
                self.input.as_ref().is_some_and(|p| p.is_file()),
                "Выберите исходный WAV"
            );
        } else {
            ensure!(!self.prompt.trim().is_empty(), "Введите описание");
            if m.family == "ace_music" {
                let lyrics = if self.lyrics.trim().is_empty() {
                    "[Instrumental]"
                } else {
                    self.lyrics.as_str()
                };
                let len = "# Caption\n\n\n# Lyric\n\n".len()
                    + self.prompt.chars().count()
                    + lyrics.chars().count();
                ensure!(
                    len <= 4096,
                    "Описание и текст превышают лимит ACE Music в 4096 символов"
                );
            }
            ensure!(
                !self.prompt.contains('|'),
                "Для одного трека уберите символ |"
            );
            ensure!(
                self.prompt.len() + self.lyrics.len() <= 16_384,
                "Сократите запрос"
            );
            ensure!(
                m.vocals() || self.lyrics.is_empty(),
                "Эта модель не принимает слова"
            );
        }
        Ok(m)
    }
}
impl Model {
    pub fn max_seconds(self) -> u32 {
        if self.vocals() { 300 } else { 30 }
    }
}

/// Perform expensive checks, then isolate GGML drivers and their memory lifetime
/// in another copy of this Rust binary. Cancellation cannot corrupt the library.
pub fn run(
    home: &Path,
    job: &Request,
    mut progress: impl FnMut(Option<u64>) -> Result<()>,
) -> Result<Output> {
    let model = job.validate()?;
    if !model.native_rust() {
        ensure!(
            library_path()?.is_file(),
            "Нет библиотеки audio.cpp. См. docs/native.md"
        );
    }
    let weights = model.verify(home, &mut |n| progress(Some(n)))?;
    progress(None)?;
    let audio = home.join("audio");
    fs::create_dir_all(&audio)?;
    let dir = tempfile::Builder::new()
        .prefix("native-")
        .tempdir_in(&audio)?;
    let folder = dir.path();
    let mut result = Output::default();
    if model.native_rust() {
        let (pcm, abc) = melody::generate(&weights, job.seed, job.bpm)?;
        write_audio(&folder.join("melody.wav"), &pcm, 48000, 1)?;
        result.abc = Some(abc);
    } else {
        let log = folder.join("worker.log");
        let input = serde_json::to_vec(&(job, folder))?;
        let mut cmd = Command::new(std::env::current_exe()?);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        let mut child = cmd
            .arg("model-worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(File::create(&log)?)
            .spawn()?;
        let mut wait = || -> Result<()> {
            child
                .stdin
                .take()
                .context("Нет входа обработчика")?
                .write_all(&input)?;
            loop {
                if let Some(status) = child.try_wait()? {
                    if !status.success() {
                        let log = fs::read(&log)?;
                        let tail = String::from_utf8_lossy(&log[log.len().saturating_sub(1024)..]);
                        #[cfg(unix)]
                        {
                            use std::os::unix::process::ExitStatusExt;
                            if status.signal() == Some(9) {
                                bail!(
                                    "Процесс модели остановлен системой (SIGKILL). Проверьте свободную память и сократите длительность."
                                );
                            }
                        }
                        bail!("Сбой модели ({status}) · {}", tail.trim());
                    }
                    break;
                }
                progress(None)?;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Ok(())
        };
        if let Err(err) = wait() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    }
    progress(None)?;
    let mut wavs = fs::read_dir(folder)?.collect::<std::io::Result<Vec<_>>>()?;
    wavs.retain(|f| f.path().extension().is_some_and(|s| s == "wav"));
    wavs.sort_by_key(|f| f.file_name());
    ensure!(
        wavs.len()
            == if model.separation() && !job.generation.vocals_only {
                4
            } else {
                1
            },
        "Не получен полный набор WAV"
    );
    for file in &wavs {
        progress(None)?;
        let report = audio::inspect(&file.path())?;
        check_take(model, &report)?;
        result.analysis.push(report);
    }
    let token = folder.file_name().unwrap().to_string_lossy();
    for file in wavs {
        let out = audio.join(format!(
            "{}-{}-{}",
            model.id,
            token.trim_start_matches("native-"),
            file.file_name().to_string_lossy()
        ));
        // Link within the same filesystem without overwriting existing takes.
        if let Err(e) = fs::hard_link(file.path(), &out) {
            for previous in result.files {
                let _ = fs::remove_file(previous);
            }
            return Err(e.into());
        }
        result.files.push(out);
    }
    Ok(result)
}

/// Internal one-shot entry point. The parent owns the temporary output folder.
pub fn worker(home: &Path) -> Result<()> {
    let (job, folder): (Request, PathBuf) =
        serde_json::from_reader(std::io::stdin().take(128 * 1024))?;
    let model = job.validate()?;
    let parent = home.join("audio").canonicalize()?;
    ensure!(
        folder.canonicalize()?.parent() == Some(&parent)
            && folder
                .file_name()
                .is_some_and(|s| s.to_string_lossy().starts_with("native-")),
        "Недопустимый каталог рендера"
    );
    ensure!(
        !model.native_rust() && model.installed(home),
        "Неверные веса"
    );
    gguf::run(model, &model.path(home), &job, &folder)
}

fn write_audio(path: &Path, pcm: &[f32], sample_rate: u32, channels: u16) -> Result<()> {
    ensure!(
        !pcm.is_empty() && pcm.iter().all(|x| x.is_finite()),
        "Модель вернула некорректный звук"
    );
    let writer = BufWriter::new(File::create_new(path)?);
    let mut wav = hound::WavWriter::new(
        writer,
        hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    for &x in pcm {
        wav.write_sample((x.clamp(-1., 1.) * 8388607.).round() as i32)?;
    }
    wav.finalize()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn job(id: &str) -> Request {
        Request {
            id: id.into(),
            prompt: String::new(),
            lyrics: String::new(),
            seed: 7,
            bpm: 120.,
            cpu: true,
            seconds: 10,
            input: None,
            generation: Generation::default(),
        }
    }
    #[test]
    fn requests_reject_missing_inputs_and_incompatible_settings() {
        let mut j = job("flash-q4");
        assert!(j.validate().is_err());
        j.prompt = "Jazz piano".into();
        j.lyrics = "Blue skies".into();
        assert!(j.validate().is_ok());
        j.id = "stable-sfx".into();
        assert!(j.validate().is_err());
        j.lyrics.clear();
        j.seconds = 31;
        assert!(j.validate().is_err());
        j.seconds = 3;
        assert!(j.validate().is_ok());
        j.input = Some("unknown.wav".into());
        assert!(j.validate().is_err());
        assert!(job("demucs").validate().is_err());
        let mut tune = job("melody");
        assert!(tune.validate().is_ok());
        tune.bpm = f64::NAN;
        assert!(tune.validate().is_err());
    }
    #[test]
    fn flash_counts_unicode_characters_including_lyric_template() {
        let mut req = job("flash-q4");
        let budget = 4096 - "# Caption\n\n\n# Lyric\n[Instrumental]\n".len();
        req.prompt = "я".repeat(budget);
        assert!(req.validate().is_ok());
        req.prompt.push('!');
        assert!(req.validate().is_err());
        req.lyrics = "Ночь".into();
        assert!(req.validate().is_ok());
        req.lyrics = "а".repeat(90);
        assert!(req.validate().is_err());
    }
    #[test]
    fn flash_token_boundary_is_trimmed_to_exact_bars_without_pitch_change() {
        let mut j = job("flash-q4");
        j.prompt = "anthem".into();
        j.bpm = 174.2;
        j.lyrics = "Выше крыш".into();
        j.generation = Generation {
            bars: Some(4),
            steps: Some(12),
            language: Some("ru".into()),
            ..Default::default()
        };
        let m = j.validate().unwrap();
        assert_eq!(j.inference_duration(m), 5.52);
        for rate in [44100, 48000] {
            let frames = (j.duration() * rate as f64).round() as usize;
            for n in [frames - 300, frames + 400] {
                let mut pcm = vec![0.5; n * 2];
                j.align_mix(&mut pcm, rate, 2);
                assert_eq!(pcm.len(), frames * 2);
                assert_eq!(pcm[1000], 0.5);
                assert_eq!(pcm[frames * 2 - 1], 0.);
            }
        }
        j.generation.steps = Some(0);
        assert!(j.validate().is_err());
        j.generation.steps = None;
        j.generation.language = Some("ru\nabc".into());
        assert!(j.validate().is_err());
        j.generation.language = None;
        j.generation.bars = Some(u32::MAX);
        assert!(j.validate().is_err());
    }

    #[test]
    fn short_sfx_use_context_and_keep_the_requested_length() {
        let mut j = job("stable-sfx");
        j.prompt = "dry drum loop".into();
        j.bpm = 174.2;
        j.generation.bars = Some(1);
        let m = j.validate().unwrap();
        assert_eq!(j.inference_duration(m), 2.);
        let mut samples = vec![0.4; 88200];
        j.align_mix(&mut samples, 44100, 1);
        assert_eq!(samples.len(), 60758);
        assert_eq!(samples[60757], 0.);
        j.generation.bars = None;
        j.seconds = 1;
        assert_eq!(j.inference_duration(m), 2.);
        j.align_mix(&mut samples, 44100, 1);
        assert_eq!(samples.len(), 44100);
    }

    #[test]
    fn reject_saturated_generations_but_allow_transients_and_source_stems() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("sfx.wav");
        let mut samples = vec![0.25; 1000];
        samples[..100].fill(-1.);
        write_audio(&wav, &samples, 44100, 1).unwrap();
        let mut report = audio::inspect(&wav).unwrap();
        let model = find("stable-sfx").unwrap();
        assert_eq!(
            check_take(model, &report).unwrap_err().to_string(),
            SATURATED_TAKE
        );
        check_take(find("demucs").unwrap(), &report).unwrap();
        report.full_scale_frames = 1;
        check_take(model, &report).unwrap();
    }

    #[test]
    fn native_options_are_validated_for_the_specific_model() {
        let mut j = job("stable-sfx");
        j.prompt = "clap".into();
        j.generation.negative_prompt = Some("reverb".into());
        j.generation.variation = Some(0.5);
        assert!(j.validate().is_err());
        let wav = tempfile::NamedTempFile::new().unwrap();
        j.input = Some(wav.path().into());
        assert!(j.validate().is_ok());
        j.generation.variation = Some(1.1);
        assert!(j.validate().is_err());
        j.generation.variation = None;
        assert!(j.validate().is_err());
        j.input = None;
        j.id = "flash-q4".into();
        assert!(j.validate().is_err());
        j.id = "melody".into();
        j.prompt.clear();
        assert!(j.validate().is_err());
    }

    #[test]
    fn bad_pcm_is_rejected_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mix.wav");
        assert!(write_audio(&file, &[f32::NAN], 48000, 1).is_err());
        assert!(!file.exists());
        write_audio(&file, &[0.5, -1.0, 0., 0.], 48000, 2).unwrap();
        let wav = hound::WavReader::open(file).unwrap();
        assert_eq!(wav.spec().bits_per_sample, 24);
        assert_eq!(wav.duration(), 2);
    }
}
