//! Local control plane shared by the GUI, terminal and stdio MCP clients.
#![forbid(unsafe_code)]
mod ipc;
mod mcp;
mod profiles;

use ai_bridge::flash::Request;
use anyhow::{Context, Result};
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

#[derive(Debug, Serialize, Deserialize, clap::Subcommand)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Inspect live audio, current clip and Flash job.
    Status,
    /// Play the current clip from the beginning.
    Play,
    /// Stop playback.
    Stop,
    /// List WAV clips in the studio library.
    Clips,
    /// Load a named library clip. Does not play automatically.
    Open { name: String },
    /// Check the local ACE Music service.
    Check,
    /// Generate and import a song through Flash.
    Generate(Request),
    /// Cancel the current generation.
    Cancel,
}
