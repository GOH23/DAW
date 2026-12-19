//! Song production request shared between the project worker, CLI and MCP.
use super::schemars;
use serde::{Deserialize, Serialize};
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum Style {
    CinematicPhonk,
    LiquidDnb,
    Synthwave,
    Lofi,
}
impl Style {
    pub const ALL: [Self; 4] = [
        Self::CinematicPhonk,
        Self::LiquidDnb,
        Self::Synthwave,
        Self::Lofi,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::CinematicPhonk => "Cinematic Phonk",
            Self::LiquidDnb => "Liquid DnB",
            Self::Synthwave => "Synthwave",
            Self::Lofi => "Lo-fi Jazz",
        }
    }
    pub fn tempo(self) -> u16 {
        match self {
            Self::CinematicPhonk => 90,
            Self::LiquidDnb => 172,
            Self::Synthwave => 108,
            Self::Lofi => 84,
        }
    }
}
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Voice {
    Ja,
    En,
    Ru,
    El,
}
impl Voice {
    pub const ALL: [Self; 4] = [Self::Ja, Self::En, Self::Ru, Self::El];
    pub fn name(self) -> &'static str {
        match self {
            Self::Ja => "Японский",
            Self::En => "Английский",
            Self::Ru => "Русский",
            Self::El => "Греческий · прибл.",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Song {
    /// Arrangement and instrument palette.
    #[arg(value_enum)]
    pub style: Style,
    /// Choose 32, 48 or 64 bars. Defaults to 32.
    #[arg(long)]
    pub bars: Option<u32>,
    /// Override the style tempo. 80–190 BPM.
    #[arg(long)]
    pub bpm: Option<u16>,
    /// Motif, key and performance variation.
    #[arg(long)]
    pub seed: Option<u32>,
    /// Generate the instrumental motif with the installed Melody RNN.
    #[arg(long)]
    #[serde(default)]
    pub neural: bool,
    /// Optional CHiAKi singing. El uses Spanish phonemes. Without voice the song is instrumental.
    #[arg(long, value_enum)]
    pub voice: Option<Voice>,
    /// Sing a separate lower harmony in the chorus. Requires voice.
    #[arg(long, requires = "voice")]
    #[serde(default)]
    pub harmony: bool,
    /// Eight lines of 4–10 sung syllables, each written as text=phonemes, e.g. night=n-ay-t. Optional @MIDI,start,end in sixteenths per syllable, e.g. night=n-ay-t@64,2,6. Edit preview.score and send as lyrics.
    #[arg(long)]
    pub lyrics: Option<String>,
    /// Vocal dynamics and vibrato from 0 to 100. Defaults to 68.
    #[arg(long)]
    pub expression: Option<u8>,
}
#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SongProject {
    #[command(flatten)]
    #[serde(flatten)]
    pub song: Song,
    /// Save a new project. Omit for a plan without inference or file writes.
    #[arg(long)]
    #[serde(default)]
    pub create: bool,
    /// Also switch to this project if requested by the user.
    #[arg(long, requires = "create")]
    #[serde(default)]
    pub open: bool,
}
