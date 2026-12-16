//! Local control plane shared by the GUI, terminal and stdio MCP clients.
#![forbid(unsafe_code)]
mod ipc;
mod mcp;
mod profiles;

use ai_bridge::flash::Request;
use anyhow::{Context, Result};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use ipc::{Call, Remote, call};
pub use mcp::serve;
pub use profiles::Profile;

pub fn home() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("DAW_HOME") {
        let path = PathBuf::from(dir);
        anyhow::ensure!(path.is_absolute(), "DAW_HOME должен быть абсолютным путём");
        return Ok(path);
    }
    Ok(dirs::data_local_dir()
        .context("Нет каталога данных пользователя")?
        .join("GOH23-DAW"))
}

/// Only installed models and exact library names may be requested over IPC.
/// The studio supplies its own tempo and device settings.
#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeRender {
    /// An installed id from daw_status.native.installed. Use melody for a one-bar tune.
    #[arg(long)]
    pub model: String,
    /// Describe the sound. Required except for melody and demucs.
    #[arg(long)]
    pub prompt: Option<String>,
    /// Optional song text for the ACE models.
    #[arg(long)]
    pub lyrics: Option<String>,
    /// Render duration. Defaults to 10 seconds. Maximum 300 for ACE, 30 for SFX and Stable Audio.
    #[arg(long)]
    pub seconds: Option<u32>,
    #[arg(long)]
    pub seed: Option<u32>,
    /// For demucs only. Exact filename from daw_clips.
    #[arg(long)]
    pub clip: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, clap::ValueEnum, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Playback {
    Pattern,
    Song,
}

#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Transport {
    /// Loop the selected pattern or the entire playlist.
    #[arg(value_enum)]
    pub mode: Playback,
    /// Optional one-based starting bar for song playback.
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..))]
    pub bar: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, clap::Subcommand)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Inspect live audio, current clip and Flash job.
    Status,
    /// Play the current clip from the beginning.
    Play,
    /// Start Pattern or Song playback in the open studio.
    Transport(Transport),
    /// Stop playback.
    Stop,
    /// List WAV clips in the studio library.
    Clips,
    /// Load a named library clip. Does not play automatically.
    Open { name: String },
    /// Render locally with an installed model in the studio.
    NativeRender(NativeRender),
    /// Cancel an active native render.
    NativeCancel,
    /// Check the local ACE Music service.
    Check,
    /// Generate and import a song through Flash.
    Generate(Request),
    /// Cancel the current generation.
    Cancel,
}
