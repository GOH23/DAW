//! Style IDs shared by the pattern generator, AI planner and control clients.
use super::{Kind, schemars};
use serde::{Deserialize, Serialize};

#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    clap::ValueEnum,
    schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum Genre {
    #[default]
    Montagem,
    #[serde(alias = "baile-funk")]
    #[value(alias = "baile-funk")]
    Funk,
    #[serde(alias = "mandelão")]
    #[value(alias = "mandelão")]
    Mandelao,
    Bruxaria,
    #[serde(alias = "phonk")]
    #[value(alias = "phonk")]
    BrazilianPhonk,
}

impl Genre {
    pub const ALL: [Self; 5] = [
        Self::Montagem,
        Self::Funk,
        Self::Mandelao,
        Self::Bruxaria,
        Self::BrazilianPhonk,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Montagem => "Montagem",
            Self::Funk => "Baile Funk",
            Self::Mandelao => "Mandelão",
            Self::Bruxaria => "Bruxaria",
            Self::BrazilianPhonk => "Brazilian Phonk",
        }
    }
    pub fn bpm(self) -> u16 {
        match self {
            Self::Montagem => 140,
            Self::Funk => 130,
            Self::Mandelao => 132,
            Self::Bruxaria => 145,
            Self::BrazilianPhonk => 150,
        }
    }
    pub fn description(self) -> &'static str {
        match self {
            Self::Montagem => "Мелодичный хук, нарезка гласных и паузы перед дропом",
            Self::Funk => "Ритм tamborzão, хлопки, томы и упругий бас",
            Self::Mandelao => "Редкая перкуссия, перегруженный бас и короткие сигналы",
            Self::Bruxaria => "Рваный грув, диссонансы и резкий синтезатор",
            Self::BrazilianPhonk => "Ковбелл, быстрые хэты и насыщенный 808",
        }
    }
    pub fn prompt(self, kind: Kind, detail: &str) -> String {
        let (style, rhythm, timbre, voice) = match self {
            Self::Montagem => (
                "melodic Brazilian funk montagem",
                "syncopated tambor kicks, chopped minor-key hook, stop-time edits before the drop",
                "bright plucked synth bell",
                "staccato chant with pitched repeats",
            ),
            Self::Funk => (
                "Rio baile funk, funk carioca",
                "swinging tamborzao pattern, hand drums, punchy caixa and bouncing sub bass",
                "round resonant tambor drum",
                "playful rhythmic call and response",
            ),
            Self::Mandelao => (
                "Sao Paulo funk mandelao",
                "lurching clipped bass pulses, sparse metallic percussion and high siren stabs",
                "distorted low tom with hard attack",
                "sparse low percussive chant",
            ),
            Self::Bruxaria => (
                "Brazilian funk bruxaria",
                "broken syncopation, detuned industrial synths, tense dissonant stabs",
                "metallic detuned alarm stab",
                "gritty whispered call with sharp accents",
            ),
            Self::BrazilianPhonk => (
                "Brazilian phonk",
                "syncopated hard kicks, overdriven 808 bass, fast hi-hat rolls and minor cowbell melody",
                "pitched metallic cowbell",
                "low raspy rhythmic chant",
            ),
        };
        let direction = match kind {
            Kind::Music => rhythm,
            Kind::Vocal => voice,
            Kind::Sample if detail.trim().is_empty() => timbre,
            _ => "",
        };
        [style, direction, detail.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Beat {
    /// Style of the new editable project.
    #[arg(value_enum)]
    pub genre: Genre,
    /// 4 or 8 bars for a loop, 16 or 32 for an arrangement. Default 16.
    #[arg(long)]
    pub bars: Option<u32>,
    /// Use the style tempo if omitted, otherwise 80..=200 BPM.
    #[arg(long)]
    #[schemars(range(min = 80, max = 200))]
    pub bpm: Option<u16>,
    /// Reproducible key, motif and groove variation. Defaults to 7.
    #[arg(long)]
    pub seed: Option<u32>,
}
#[derive(Debug, Serialize, Deserialize, clap::Args, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GenreProject {
    #[command(flatten)]
    #[serde(flatten)]
    pub beat: Beat,
    /// Save a new project in the studio's projects folder. Omit for a preview.
    #[arg(long)]
    #[serde(default)]
    pub create: bool,
    /// Also switch the studio to this project, only with explicit permission.
    #[arg(long, requires = "create")]
    #[serde(default)]
    pub open: bool,
}
