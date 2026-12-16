use anyhow::Result;
use native_audio::{MODELS, Request, find};
use serde_json::json;
use std::path::PathBuf;

#[derive(clap::Subcommand)]
pub enum Action {
    /// Show local weights and the supported catalog.
    List,
    /// Fetch the selected weights, or import a matching local file.
    Install {
        id: String,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Compare installed weights with the pinned SHA-256.
    Verify { id: String },
    /// Render to the local WAV library. No studio window or server needed.
    Run {
        id: String,
        #[arg(long, default_value = "")]
        prompt: String,
        #[arg(long, default_value = "")]
        lyrics: String,
        #[arg(long, default_value_t = 10)]
        seconds: u32,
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
            json!({"runtime":native_audio::library_path()?.is_file(),"models":models})
        }
        Action::Install { id, file } => {
            let m = find(&id)?;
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
        Action::Verify { id } => json!({"file":find(&id)?.verify(&home,&mut |_|Ok(()))?}),
        Action::Run {
            id,
            prompt,
            lyrics,
            seconds,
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
                },
                |_| Ok(()),
            )?;
            json!({"files":out.files,"abc":out.abc})
        }
    };
    println!("{result}");
    Ok(())
}
