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
    /// Optional 1–512 bars. Omit for a form sized to the lyrics.
    #[arg(long)]
    pub bars: Option<u32>,
    /// Override the style tempo. 80–190 BPM.
    #[arg(long)]
    pub bpm: Option<u16>,
    /// Motif, key and performance variation.
    #[arg(long)]
    pub seed: Option<u32>,
    /// Change the rhythm and instrumental performance without rewriting the vocal score.
    #[arg(long)]
    pub backing_seed: Option<u32>,
    /// Compose a continuous instrumental melody with the installed Melody RNN.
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
    /// Optional local model brief. Requires voice. Mutually exclusive with lyrics.
    #[arg(long, requires = "voice", conflicts_with = "lyrics")]
    pub brief: Option<String>,
    /// Original lyrics in ru, Japanese kana, el or en (CMUdict), or phonetic lines like night=n-ay-t@64,2,6.
    /// Optional section headers like [Chorus energy=95 chords=1,6,3,7 layers=drums,bass,keys,pad harmony=on].
    /// Omit bars for automatic length. A header such as [Solo bars=4] without lyrics inserts a break.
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
    /// Keep matching sung audio from the open project. Requires the same lyrics, timing and pitches.
    #[arg(long, requires = "voice", conflicts_with = "brief")]
    #[serde(default)]
    pub reuse_vocals: bool,
    /// Save a new project. Omit for a plan without inference or file writes.
    #[arg(long)]
    #[serde(default)]
    pub create: bool,
    /// Also switch to this project if requested by the user.
    #[arg(long, requires = "create")]
    #[serde(default)]
    pub open: bool,
}
