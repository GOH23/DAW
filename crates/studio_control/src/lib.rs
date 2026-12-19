//! Local control plane shared by the GUI, terminal and stdio MCP clients.
#![forbid(unsafe_code)]
mod genre;
mod song;
pub use genre::{Beat, Genre, GenreProject};
pub use song::{Song, SongProject, Style, Voice};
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
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..=1024))]
    #[schemars(range(min = 1, max = 1024))]
    pub bar: Option<u32>,
    /// One-based quarter note within the bar. Defaults to 1.
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..=4))]
    #[schemars(range(min = 1, max = 4))]
    pub beat: Option<u32>,
    /// Additional ticks into the beat, 0..959. Defaults to 0.
    #[arg(long, value_parser=clap::value_parser!(u32).range(0..=959))]
    #[schemars(range(min = 0, max = 959))]
    pub tick: Option<u32>,
}

#[derive(
    Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, clap::ValueEnum, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Music,
    Sample,
    Vocal,
    Melody,
    Stems,
}

#[derive(Clone, Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Create {
    /// Music = instrumental, sample = one-shot SFX, vocal = sung lyrics, melody = one-bar WAV + ABC, stems = split a mix.
    #[arg(value_enum)]
    pub kind: Kind,
    /// Validate without starting a render. Returns timing, missing models, seeds and a vocal length estimate.
    #[arg(long)]
    #[serde(default)]
    pub dry_run: bool,
    /// Optional compatible installed model. Defaults to automatic selection.
    #[arg(long)]
    pub model: Option<String>,
    /// Optional Brazilian style preset for music, sample or vocal.
    #[arg(long, value_enum)]
    pub genre: Option<Genre>,
    /// Style and instruments, sound description or vocal character. Optional with genre.
    #[arg(long)]
    pub prompt: Option<String>,
    /// Words to sing, required for vocal only.
    #[arg(long)]
    pub lyrics: Option<String>,
    /// For vocals, also extract the vocal stem with installed HTDemucs.
    #[arg(long)]
    #[serde(default)]
    pub isolate: bool,
    /// Duration in seconds instead of bars. Sample defaults to 2s.
    #[arg(long, conflicts_with = "bars")]
    pub seconds: Option<u32>,
    /// Exact 4/4 bars at project tempo. For sample this requests a rhythmic loop.
    #[arg(long)]
    pub bars: Option<u32>,
    /// Number of sequential takes, 1..4. Each increments seed. Not for stems.
    #[arg(long)]
    #[schemars(range(min = 1, max = 4))]
    pub takes: Option<u32>,
    #[arg(long)]
    pub seed: Option<u32>,
    /// Existing library WAV. Required for stems and Stable Audio variations.
    #[arg(long)]
    pub clip: Option<String>,
    /// Lyric language for vocals, e.g. ru, ja, en. Defaults to automatic.
    #[arg(long)]
    pub language: Option<String>,
    /// Optional diffusion step count. Omit for the model default.
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..=200))]
    #[schemars(range(min = 1, max = 200))]
    pub steps: Option<u32>,
    /// Sounds to avoid. Stable Audio and ACE-Step only.
    #[arg(long)]
    pub negative_prompt: Option<String>,
    /// Stable Audio variation strength, 0 retains the most source detail, 1 starts from noise.
    #[arg(long, requires = "clip")]
    #[schemars(range(min = 0, max = 1))]
    pub variation: Option<f32>,
}

#[derive(
    Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, clap::ValueEnum, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum AudioMode {
    Inspect,
    Align,
    Oneshot,
    Vocal,
    Normalize,
    Loop,
}

#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Audio {
    /// Inspect only, trim a oneshot, clean a vocal without moving it, normalize, or cut/repeat a loop.
    #[arg(value_enum)]
    pub mode: AudioMode,
    /// Exact WAV name from daw_clips.
    #[arg(long)]
    pub clip: String,
    /// For align only. Point in input WAV in ms. Omit to use the first audible signal.
    #[arg(long)]
    pub anchor_ms: Option<f64>,
    /// For align only. Position relative to WAV start, in ticks. 960 ticks per beat. Default 0.
    #[arg(long)]
    pub target_tick: Option<u32>,
    /// Target peak dBFS for edits (default -3). Omit for inspect and align.
    #[arg(long, allow_negative_numbers = true)]
    #[schemars(range(min=-24,max=0))]
    pub peak_db: Option<f32>,
    /// Loop length in project bars (loop only, default 1).
    #[arg(long)]
    pub bars: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Place {
    /// Exact WAV name from daw_clips or daw_status.native.files. Choose either name or pattern.
    #[arg(long, conflicts_with = "pattern", required_unless_present = "pattern")]
    pub name: Option<String>,
    /// Existing pattern number from daw_arrangement, to add a linked repeat.
    #[arg(long)]
    pub pattern: Option<u64>,
    /// Trim this WAV placement in decibels. -48 through 0, default 0. Try -9 when layering.
    #[arg(long, allow_negative_numbers = true, requires = "name")]
    #[schemars(range(min=-48,max=0))]
    pub gain_db: Option<i8>,
    /// WAV only. Route to Master (0, default) or Insert 1..4.
    #[arg(long, requires = "name")]
    #[schemars(range(min = 0, max = 4))]
    pub insert: Option<u8>,
    /// One-based target bar.
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..=1024))]
    #[schemars(range(min = 1, max = 1024))]
    pub bar: u32,
    /// One-based quarter note within the bar. Defaults to 1.
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..=4))]
    #[schemars(range(min = 1, max = 4))]
    pub beat: Option<u32>,
    /// Additional ticks into the beat, 0..959. Defaults to 0.
    #[arg(long, value_parser=clap::value_parser!(u32).range(0..=959))]
    #[schemars(range(min = 0, max = 959))]
    pub tick: Option<u32>,
    /// One-based track number. Omit to create a new track in the same undo step.
    #[arg(long)]
    pub lane: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Tempo {
    /// Project tempo, 20..300 BPM. WAV playback speed stays unchanged.
    #[schemars(range(min = 20, max = 300))]
    pub bpm: f64,
}

#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Nudge {
    /// One-based track from daw_arrangement.
    #[arg(long)]
    #[schemars(range(min = 1))]
    pub lane: u32,
    /// Existing clip start_ticks from daw_arrangement, counted from song start.
    #[arg(long)]
    pub start_ticks: u64,
    /// Shift in milliseconds, rounded to the nearest tick. Negative moves earlier.
    #[arg(
        long,
        allow_negative_numbers = true,
        conflicts_with = "ticks",
        required_unless_present = "ticks"
    )]
    pub ms: Option<f64>,
    /// Exact signed shift in ticks instead of ms (960 ticks per beat).
    #[arg(long, allow_negative_numbers = true)]
    pub ticks: Option<i64>,
}

#[derive(Default, Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MixEdit {
    /// Bass gain at 200 Hz, -12 to +12 dB.
    #[arg(long, allow_negative_numbers = true)]
    pub bass_db: Option<f32>,
    /// Treble gain above 4 kHz, -12 to +12 dB.
    #[arg(long, allow_negative_numbers = true)]
    pub treble_db: Option<f32>,
    /// Stereo compressor amount 0..1.
    #[arg(long)]
    pub compressor: Option<f32>,
    /// 250 ms echo send 0..1.
    #[arg(long)]
    pub delay: Option<f32>,
    /// Short room send 0..1.
    #[arg(long)]
    pub room: Option<f32>,
    /// Link stereo peaks and limit near -1 dBFS.
    #[arg(long)]
    pub limiter: Option<bool>,
    /// Bypass effects for this bus.
    #[arg(long)]
    pub bypass: Option<bool>,
    /// Compressor detector from another Insert 1..4. Use 0 for self.
    #[arg(long)]
    pub sidechain: Option<u8>,

    /// 0 = Master, 1..4 = Inserts. Omitted fields keep their values.
    #[arg(value_parser=clap::value_parser!(u8).range(0..=4))]
    #[schemars(range(min = 0, max = 4))]
    pub insert: u8,
    /// Fader in dB. -60 means silence.
    #[arg(long, allow_negative_numbers = true)]
    #[schemars(range(min=-60,max=6))]
    pub gain_db: Option<f32>,
    /// Insert stereo balance: -1 left, 0 centre, 1 right.
    #[arg(long, allow_negative_numbers = true)]
    #[schemars(range(min=-1,max=1))]
    pub pan: Option<f32>,
    #[arg(long)]
    pub mute: Option<bool>,
    /// Inserts only. Several can be soloed. Mute wins.
    #[arg(long)]
    pub solo: Option<bool>,
    /// Route an existing rack channel id from daw_status.mixer.channels to this bus.
    #[arg(long)]
    pub channel: Option<u64>,
    /// Open the Mixer tab in the studio.
    #[arg(long)]
    #[serde(default)]
    pub show: bool,
}

#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Page {
    /// Skip this many placements. Default 0, page size 100.
    #[arg(long)]
    pub offset: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, clap::Subcommand)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Read or edit notes in the active pattern with an optimistic revision.
    Notes(Notes),
    /// Queue a job without replacing an active generation.
    Enqueue(Create),
    /// Cancel one waiting or running queue entry.
    Dequeue(Ticket),
    /// Preview or create an editable genre project without model weights.
    Genre(GenreProject),
    /// Plan or create a multitrack song with optional neural melody and vocals.
    Song(SongProject),
    /// Read or edit one vocal note, or detect a new part on a Playlist WAV.
    Vocal(Vocal),
    /// Preview a shared instrument timing edit using the Playlist vocal as the clock.
    Follow(Follow),
    /// Apply a ready follow preview as one undoable Playlist edit.
    ApplyFollow(ApplyFollow),
    /// Match vocal landmarks to beats or a second WAV.
    Sync(SyncVocal),
    /// Save a new snapshot or export to a fresh local output.
    Project(ProjectAction),
    /// Inspect live audio, current clip and Flash job.
    Status,
    /// Read lanes, patterns and placements in the current Playlist.
    Arrangement(Page),
    /// Add a library WAV or linked pattern to the Playlist.
    Place(Place),
    /// Change the tempo of the open project without time stretching.
    Tempo(Tempo),
    /// Move a clip earlier or later by milliseconds or ticks.
    Nudge(Nudge),
    /// Adjust the live stereo mix or route a rack channel.
    Mixer(MixEdit),
    /// Create music, vocals, samples, melodies or stems with installed models.
    Create(Create),
    /// Analyze or prepare a library WAV. Poll daw_status.audio_lab.
    Audio(Audio),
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

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum OutputKind {
    Save,
    Wav,
    Flac,
    Mp3,
    Stems,
    Master,
}
impl OutputKind {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Save => "daw",
            Self::Wav | Self::Master => "wav",
            Self::Flac => "flac",
            Self::Mp3 => "mp3",
            Self::Stems => "stems",
        }
    }
}
#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectAction {
    /// Save a portable session, export Song, or render unmuted lanes as separate WAVs. Master uses FFmpeg loudness normalization.
    #[arg(value_enum)]
    pub action: OutputKind,
    /// Render the active pattern instead of Song.
    #[arg(long)]
    #[serde(default)]
    pub pattern: bool,
}

#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Vocal {
    /// One-based Playlist WAV lane.
    #[arg(long)]
    pub lane: u32,
    /// Exact placement start in project ticks from daw_arrangement.
    #[arg(long)]
    pub start_ticks: u64,
    /// Select a one-based note. The response includes up to 32 notes from here.
    #[arg(long)]
    pub note: Option<u32>,
    /// Required for edits. Use the revision of the last read.
    #[arg(long)]
    pub revision: Option<String>,
    /// Analyze an unmarked WAV and attach its monophonic melody.
    #[arg(long)]
    #[serde(default)]
    pub detect: bool,
    /// Reveal the selected note in Vocal Piano Roll.
    #[arg(long)]
    #[serde(default)]
    pub show: bool,
    /// Use a different recorded syllable by one-based unit number.
    #[arg(long)]
    pub unit: Option<u32>,
    /// Lyric label. Does not synthesize unheard words.
    #[arg(long)]
    pub text: Option<String>,
    /// Phoneme annotation.
    #[arg(long)]
    pub phones: Option<String>,
    /// Duration of the consonant before the note, 0 to 250 ms.
    #[arg(long)]
    pub pickup_ms: Option<u16>,
    /// New onset in ticks relative to the original untrimmed WAV.
    #[arg(long)]
    pub start: Option<u64>,
    /// New duration in ticks.
    #[arg(long)]
    pub length: Option<u64>,
    /// MIDI key within an octave of the recorded note.
    #[arg(long)]
    pub key: Option<u8>,
    #[arg(long, allow_hyphen_values = true)]
    pub cents: Option<i16>,
    /// Added vibrato depth in cents, 0 to 150.
    #[arg(long)]
    pub vibrato: Option<u16>,
    /// Vibrato rate in Hz, 2 to 10.
    #[arg(long)]
    pub speed: Option<f64>,
    /// Aspiration amount, 0 to 100.
    #[arg(long)]
    pub breath: Option<u8>,
    #[arg(long, allow_hyphen_values = true)]
    pub gain_db: Option<i8>,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Follow {
    /// One-based Playlist lane of the isolated lead vocal. Never edited.
    #[arg(long)]
    pub vocal: u32,
    /// Instrument lanes. Put the beat guide first, e.g. --targets 3,4,7.
    #[arg(long, required = true, value_delimiter = ',')]
    pub targets: Vec<u32>,
    /// Correction amount, 0 to 1 (default 0.8).
    #[arg(long)]
    pub strength: Option<f64>,
    /// Maximum distance from a guide hit, 1..250 ms (default 110).
    #[arg(long)]
    pub window_ms: Option<f64>,
    /// Match only prominent syllable candidates.
    #[arg(long)]
    #[serde(default)]
    pub accents_only: bool,
}

#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyFollow {
    /// Matching preview id from daw_status.follow when state is ready.
    #[arg(long)]
    pub id: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncVocal {
    /// Vocal WAV. Use an exact name from daw_clips.
    #[arg(long, alias = "input")]
    pub clip: String,
    /// Optional drum WAV starting at the same musical position (from daw_clips).
    #[arg(long, conflicts_with = "markers")]
    pub reference: Option<String>,
    /// Grid in ticks. 120, 240, 480 (default), 960, 1920 or 3840.
    #[arg(long)]
    pub grid: Option<u32>,
    /// Correction amount from 0 to 1, default 0.8.
    #[arg(long)]
    pub strength: Option<f64>,
    /// Maximum distance in ms when matching automatically, 1..250, default 85.
    #[arg(long)]
    pub window_ms: Option<f64>,
    /// Explicit source milliseconds to destination ticks, e.g. 470=960,1040=1920.
    #[arg(long)]
    pub markers: Option<String>,
    /// Analyze without writing a file.
    #[arg(long)]
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    /// Ticket returned by daw_enqueue.
    pub ticket: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PianoNote {
    /// Tick in the bar, 0..3839.
    pub start: u64,
    /// Duration in ticks, must end by tick 3840.
    pub length: u64,
    /// MIDI key 0..127.
    pub key: u8,
    /// MIDI velocity 1..127.
    pub velocity: u8,
}

impl std::str::FromStr for PianoNote {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let fields = s.split(',').map(str::trim).collect::<Vec<_>>();
        let msg = || "Нужны четыре числа · начало,длина,нота,velocity".to_string();
        let [start, length, key, velocity] = fields.as_slice() else {
            return Err(msg());
        };
        Ok(Self {
            start: start.parse().map_err(|_| msg())?,
            length: length.parse().map_err(|_| msg())?,
            key: key.parse().map_err(|_| msg())?,
            velocity: velocity.parse().map_err(|_| msg())?,
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Notes {
    /// Channel id in the active one-bar pattern. Defaults to selected for reading.
    #[arg(long)]
    pub channel: Option<u64>,
    /// Required for edits. Use the exact revision returned by the latest read.
    #[arg(long)]
    pub revision: Option<String>,
    /// Append one or more notes. CLI format --note start,length,key,velocity.
    #[arg(long = "note")]
    #[serde(default)]
    pub notes: Vec<PianoNote>,
    /// Replace all notes of this channel instead of appending. Requires explicit permission.
    #[arg(long)]
    #[serde(default)]
    pub replace: bool,
}
