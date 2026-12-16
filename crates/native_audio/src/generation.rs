//! Optional native model controls and musical length. The project's clock
//! stays fractional until it is converted to the final PCM frame count.
use crate::{Model, Request};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Generation {
    pub bars: Option<u32>,
    pub language: Option<String>,
    pub steps: Option<u32>,
    pub negative_prompt: Option<String>,
    pub variation: Option<f32>,
    pub vocals_only: bool,
}

impl Request {
    pub fn duration(&self) -> f64 {
        self.generation.bars.map_or(self.seconds as f64, |bars| {
            f64::from(bars) * 240. / self.bpm
        })
    }

    pub(crate) fn validate_controls(&self, m: Model) -> Result<()> {
        let o = &self.generation;
        if m.native_rust() || m.separation() {
            ensure!(
                *o == Generation {
                    vocals_only: m.separation() && o.vocals_only,
                    bars: if m.separation() && o.vocals_only {
                        o.bars
                    } else {
                        None
                    },
                    ..Generation::default()
                },
                "Эти параметры генерации несовместимы с моделью"
            );
            if o.bars.is_some() {
                ensure!(
                    (20.0..=300.).contains(&self.bpm)
                        && self.duration() > 0.
                        && self.duration() <= 300.,
                    "Недопустимая длина вокала"
                );
            }
            return Ok(());
        }
        ensure!(!o.vocals_only, "Режим выделения голоса требует HTDemucs");
        ensure!(
            o.bars.is_none_or(|b| b > 0) && (20.0..=300.0).contains(&self.bpm),
            "Проверьте число тактов и темп от 20 до 300 BPM"
        );
        ensure!(
            self.duration() > 0. && self.duration() <= m.max_seconds() as f64,
            "Длительность должна быть больше нуля и не более {} с",
            m.max_seconds()
        );
        if let Some(language) = &o.language {
            ensure!(
                m.vocals()
                    && !self.lyrics.trim().is_empty()
                    && (language == "auto"
                        || ((2..=3).contains(&language.len())
                            && language.bytes().all(|c| c.is_ascii_lowercase()))),
                "Для вокала укажите код языка, например ru, ja или en"
            );
        }
        if let Some(negative) = &o.negative_prompt {
            ensure!(
                matches!(m.family, "stable_audio" | "ace_step")
                    && !negative.trim().is_empty()
                    && negative.len() <= 4096
                    && !negative.contains(['|', '\0']),
                "Негативный запрос доступен для Stable Audio и ACE-Step, до 4096 байт без |"
            );
        }
        ensure!(
            o.steps.is_none_or(|n| (1..=200).contains(&n)),
            "Число шагов от 1 до 200"
        );
        if let Some(strength) = o.variation {
            ensure!(
                m.family == "stable_audio"
                    && (0.0..=1.0).contains(&strength)
                    && self.input.as_ref().is_some_and(|p| p.is_file()),
                "Вариации требуют Stable Audio, исходный WAV и силу от 0 до 1"
            );
        } else {
            ensure!(
                self.input.is_none(),
                "Для вариации WAV укажите силу изменения"
            );
        }
        Ok(())
    }

    pub(crate) fn inference_duration(&self, model: Model) -> f64 {
        let seconds = self.duration();
        // Flash floors duration * 25 to semantic tokens. Request enough
        // tokens to cover the end, then trim the last partial token below.
        if self.generation.bars.is_some() && model.family == "ace_music" {
            (seconds * 25.).ceil() / 25.
        } else if model.id == "stable-sfx" {
            // Very short conditioning can saturate the SFX decoder. Generate
            // some context, then crop back to the requested length.
            seconds.max(2.)
        } else {
            seconds
        }
    }

    pub(crate) fn align_mix(&self, pcm: &mut Vec<f32>, rate: u32, channels: usize) {
        let frames = (self.duration() * rate as f64).round() as usize;
        let existing = pcm.len() / channels;
        pcm.resize(frames * channels, 0.);
        // Taper the boundary (3 ms), including a short generation followed by silence.
        let end = frames.min(existing);
        let fade = (3 * rate as usize / 1000).min(end);
        for n in 0..fade {
            let from = (end - 1 - n) * channels;
            for x in &mut pcm[from..from + channels] {
                *x *= n as f32 / fade as f32;
            }
        }
    }
}
