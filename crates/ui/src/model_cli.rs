use anyhow::Result;
use native_audio::{MODELS, Request, find, singer};
use serde_json::json;
use std::path::PathBuf;

#[derive(clap::Subcommand)]
pub enum Action {
    /// Show local weights and the supported catalog.
    List,
    /// Download weights or import a local file. For chiaki, --file is the extracted Chiaki folder.
    Install {
        id: String,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Compare installed weights with the pinned SHA-256.
    Verify { id: String },
    /// Inspect or prepare a WAV without opening the studio.
    Audio {
        #[arg(value_enum)]
        mode: studio_control::AudioMode,
        #[arg(long)]
        input: PathBuf,
        #[arg(long, allow_negative_numbers = true)]
        peak_db: Option<f32>,
        #[arg(long)]
        anchor_ms: Option<f64>,
        #[arg(long)]
        target_tick: Option<u32>,
        #[arg(long)]
        bars: Option<u32>,
        #[arg(long, default_value_t = 120.)]
        bpm: f64,
    },
    /// Render to the local WAV library. No studio window or server needed.
    Run {
        id: String,
        #[arg(long, default_value = "")]
        prompt: String,
        #[arg(long, default_value = "")]
        lyrics: String,
        #[arg(long, default_value_t = 10)]
        seconds: u32,
        /// Exact 4/4 bars at --bpm, instead of --seconds.
        #[arg(long, conflicts_with = "seconds")]
        bars: Option<u32>,
        #[arg(long)]
        steps: Option<u32>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        negative_prompt: Option<String>,
        /// Stable Audio variation strength, from 0 to 1.
        #[arg(long, requires = "input")]
        variation: Option<f32>,
        #[arg(long, default_value_t = 7)]
        seed: u32,
        #[arg(long, default_value_t = 120.)]
        bpm: f64,
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long)]
        cpu: bool,
    },
}
pub fn execute(action: Action) -> Result<()> {
    let home = studio_control::home()?;
    let result = match action {
        Action::List => {
            let models = MODELS.iter().map(|m| json!({
                "id": m.id, "name": m.name, "bytes": m.size, "installed": m.installed(&home),
                "engine": if m.native_rust() { "Rust" } else { "audio.cpp" },
                "file": m.path(&home), "sha256": m.sha256, "license": m.license()
            })).collect::<Vec<_>>();
            json!({"runtime":native_audio::library_path()?.is_file(),"models":models,
                "dictionary":{"id":"cmudict","installed":native_audio::CMUDICT.installed(&home),
                "bundled":std::env::current_exe()?.with_file_name("cmudict.dict").is_file()},
                "singer":{"id":"chiaki","version":"1.8.1","available":singer::available(&home),
                "runtime":singer::runtime()?.is_file(),"source":"https://chiaki.ch/en/character/chiaki"}})
        }
        Action::Install { id, file } if id == "chiaki" => {
            let source = file.ok_or_else(|| {
                anyhow::anyhow!(
                    "Укажите распакованный банк CHiAKi 1.8.1 через --file /path/to/Chiaki"
                )
            })?;
            json!({"directory":singer::install(&home,&source)?,"runtime":singer::runtime()?.is_file()})
        }
        Action::Verify { id } if id == "chiaki" => {
            json!({"directory":singer::verify(&home)?,"runtime":singer::runtime()?.is_file()})
        }
        Action::Install { id, file } => {
            let m = if id == "cmudict" {
                native_audio::CMUDICT
            } else {
                find(&id)?
            };
            let mut last = 0;
            let file = m.install(&home, file.as_deref(), &mut |n| {
                let pct = n * 100 / m.size;
                if pct > last {
                    last = pct;
                    eprintln!("{id} {pct}%");
                }
                Ok(())
            })?;
            json!({"file":file,"sha256":m.sha256})
        }
        Action::Verify { id } if id == "cmudict" => {
            json!({"file":native_audio::CMUDICT.verify(&home,&mut |_|Ok(()))?})
        }
        Action::Verify { id } => json!({"file":find(&id)?.verify(&home,&mut |_|Ok(()))?}),
        Action::Audio {
            mode,
            input,
            peak_db,
            anchor_ms,
            target_tick,
            bars,
            bpm,
        } => {
            let job = crate::lab::Job::new(mode, peak_db, bars, bpm, anchor_ms, target_tick)?;
            let out = job.execute(&home, &input)?;
            json!({"file":out.file,"before":out.before,"after":out.after})
        }
        Action::Run {
            id,
            prompt,
            lyrics,
            seconds,
            bars,
            steps,
            language,
            negative_prompt,
            variation,
            seed,
            bpm,
            input,
            cpu,
        } => {
            let out = native_audio::run(
                &home,
                &Request {
                    id,
                    prompt,
                    lyrics,
                    seconds,
                    seed,
                    bpm,
                    input,
                    cpu,
                    generation: native_audio::Generation {
                        bars,
                        steps,
                        language,
                        negative_prompt,
                        variation,
                        ..Default::default()
                    },
                },
                |_| Ok(()),
            )?;
            json!({"files":out.files,"abc":out.abc,"analysis":out.analysis})
        }
    };
    println!("{result}");
    Ok(())
}
