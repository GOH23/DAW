//! File I/O, allocation and sample-rate conversion belong on a worker thread.
use anyhow::{Context, Result, ensure};
use audioadapter_buffers::owned::InterleavedOwned;
use rubato::{Fft, FixedSync, Resampler};
use std::{fmt, fs::File, path::Path, sync::Arc};
use symphonia::core::{
    formats::{TrackType, probe::Hint},
    io::{MediaSource, MediaSourceStream},
};

// Bound both the decoded and resampled buffers for the in-memory prototype.
const MAX_FRAMES: usize = 48_000 * 605;

/// Decoded, output-rate stereo PCM shared by cheap clones.
///
/// The frames live behind an [`Arc`]: decoding produces one clip, and every
/// clone used to publish it to the control thread, a Channel Rack snapshot or
/// the audio renderer shares the same immutable buffer instead of copying it.
/// The last clone dropped frees the PCM; owners only release clips outside the
/// audio callback (the renderer moves replaced clips out through the retired
/// queues).
#[derive(Clone)]
pub struct Clip {
    pub(super) frames: Arc<[[f32; 2]]>,
    pub(super) rate: u32,
    pub(super) original: Option<(u64, u32)>,
}

impl Clip {
    pub fn rate(&self) -> u32 {
        self.rate
    }
    pub fn from_stereo(
        samples: Vec<f32>,
        rate: u32,
        output_rate: u32,
        source: (u64, u32),
    ) -> Result<Self> {
        ensure!(
            samples.len().is_multiple_of(2)
                && (8000..=384000).contains(&source.1)
                && (1..=MAX_FRAMES as u64).contains(&source.0),
            "Некорректный PCM проекта"
        );
        let expected = source.0 as f64 * rate as f64 / source.1 as f64;
        ensure!(
            (expected - (samples.len() / 2) as f64).abs() <= 2.,
            "Длина исходной записи не совпадает"
        );
        let mut clip = from_pcm(samples, rate, output_rate, 2)?;
        clip.original = Some(source);
        Ok(clip)
    }
    pub fn at_rate(&self, rate: u32) -> Result<Self> {
        if self.rate == rate {
            return Ok(self.clone());
        }
        Self::from_stereo(
            self.frames.iter().flatten().copied().collect(),
            self.rate,
            rate,
            self.source_length(),
        )
    }

    /// Frame count and rate before conversion to the output device. Musical
    /// length is measured here, so ceil in resampling cannot add a MIDI tick.
    pub fn source_length(&self) -> (u64, u32) {
        self.original
            .unwrap_or((self.frames.len() as u64, self.rate))
    }

    /// Borrow the immutable stereo frames (`[left, right]` per frame).
    pub fn frames(&self) -> &[[f32; 2]] {
        &self.frames
    }
}

impl fmt::Debug for Clip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Summarize rather than print every PCM frame: a clip may hold
        // hundreds of seconds of audio.
        f.debug_struct("Clip")
            .field("frames", &self.frames.len())
            .field("rate", &self.rate)
            .finish()
    }
}

pub fn load_wav(path: &Path, output_rate: u32) -> Result<Clip> {
    decode(Box::new(File::open(path)?), output_rate)
}

pub fn decode(input: Box<dyn MediaSource>, output_rate: u32) -> Result<Clip> {
    let source = MediaSourceStream::new(input, Default::default());
    let mut hint = Hint::new();
    hint.with_extension("wav");
    let mut format = symphonia::default::get_probe()
        .probe(&hint, source, Default::default(), Default::default())
        .context("Не удалось прочитать WAV")?;
    let track = format
        .default_track(TrackType::Audio)
        .context("Нет аудиодорожки")?;
    let id = track.id;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .context("Нет параметров аудио")?;
    let rate = params.sample_rate.context("Неизвестная частота WAV")?;
    let channels = params
        .channels
        .as_ref()
        .context("Неизвестное число каналов")?
        .count();
    ensure!((1..=2).contains(&channels), "Ожидается моно или стерео WAV");
    for hz in [rate, output_rate] {
        ensure!(
            (8_000..=384_000).contains(&hz),
            "Частота {hz} Гц вне диапазона 8–384 кГц"
        );
    }

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &Default::default())
        .context("Ожидается WAV PCM или float")?;
    let mut samples = Vec::<f32>::new();
    while let Some(packet) = format.next_packet()? {
        if packet.track_id != id {
            continue;
        }
        let block = decoder.decode(&packet)?;
        ensure!(
            block.spec().rate() == rate && block.spec().channels().count() == channels,
            "Формат WAV изменился во время чтения"
        );
        let start = samples.len();
        let end = start + block.samples_interleaved();
        ensure!(
            end <= MAX_FRAMES * channels,
            "WAV слишком длинный для загрузки в память"
        );
        samples.resize(end, 0.0);
        block.copy_to_slice_interleaved(&mut samples[start..]);
    }

    from_pcm(samples, rate, output_rate, channels)
}

fn from_pcm(mut samples: Vec<f32>, rate: u32, output_rate: u32, channels: usize) -> Result<Clip> {
    let n = samples.len() / channels;
    ensure!(
        n <= MAX_FRAMES
            && (8000..=384000).contains(&rate)
            && (8000..=384000).contains(&output_rate),
        "Недопустимый размер PCM"
    );
    ensure!(n > 0, "Пустой WAV");
    ensure!(
        samples.iter().all(|v| v.is_finite()),
        "Некорректные значения PCM"
    );
    if rate != output_rate {
        let expected = (n as u64 * u64::from(output_rate)).div_ceil(u64::from(rate));
        ensure!(
            expected <= MAX_FRAMES as u64,
            "Результат ресемплинга слишком большой"
        );
        let input = InterleavedOwned::new_from(samples, channels, n)?;
        let mut resampler = Fft::<f32>::new(
            rate as usize,
            output_rate as usize,
            1024,
            channels,
            FixedSync::Both,
        )?;
        samples = resampler.process_all(&input, n, None)?.take_data();
        // Floating-point ceil in the resampler may add a spurious final frame.
        samples.truncate(expected as usize * channels);
    }

    ensure!(
        samples.iter().all(|v| v.is_finite()),
        "Некорректный результат ресемплинга"
    );
    let frames = samples
        .chunks_exact(channels)
        .map(|pair| [pair[0], pair[channels - 1]].map(|v| v.clamp(-1.0, 1.0)))
        .collect::<Arc<[[f32; 2]]>>();
    Ok(Clip {
        frames,
        rate: output_rate,
        original: (rate != output_rate).then_some((n as u64, rate)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn pcm(channels: u16, samples: &[i16]) -> Box<dyn MediaSource> {
        let bytes = (samples.len() * 2) as u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0");
        wav.extend(channels.to_le_bytes());
        wav.extend(44100u32.to_le_bytes());
        wav.extend((88200 * u32::from(channels)).to_le_bytes());
        wav.extend((channels * 2).to_le_bytes());
        wav.extend(b"\x10\0data");
        wav.extend(bytes.to_le_bytes());
        wav.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        Box::new(Cursor::new(wav))
    }

    #[test]
    fn stereo_pcm_preserves_channel_order() {
        let clip = decode(pcm(2, &[16384, -8192, 0, 0]), 44100).unwrap();
        assert_eq!(clip.frames(), &[[0.5, -0.25], [0.0, 0.0]]);
    }

    #[test]
    fn resampling_preserves_duration_and_duplicates_mono() {
        let clip = decode(pcm(1, &[16384; 4410]), 48000).unwrap();
        assert_eq!(clip.frames.len(), 4800);
        assert!(clip.frames.iter().all(|[l, r]| l == r));
        assert!((clip.frames[2400][0] - 0.5).abs() < 0.001);
    }

    #[test]
    fn fractional_bar_preserves_its_source_frame_count() {
        let clip = decode(pcm(1, &vec![0; 60758]), 48000).unwrap();
        assert_eq!(clip.frames().len(), 66132);
        assert_eq!(clip.source_length(), (60758, 44100));
    }

    #[test]
    fn two_seconds_at_44100_are_exactly_96000_frames_at_48000() {
        let clip = decode(pcm(1, &vec![0; 88_200]), 48_000).unwrap();
        assert_eq!(clip.frames.len(), 96_000);
    }

    #[test]
    fn invalid_or_empty_input_is_rejected() {
        assert!(decode(pcm(1, &[]), 48000).is_err());
        assert!(decode(pcm(3, &[0; 30]), 48000).is_err());
        assert!(decode(Box::new(Cursor::new(vec![1; 16])), 48000).is_err());
    }

    #[test]
    fn clone_shares_frames_without_copying_pcm() {
        let clip = decode(pcm(2, &[16384, -8192, 8192, 16384, -16384, 0]), 44100).unwrap();
        let original_ptr = clip.frames().as_ptr();
        assert_eq!(Arc::strong_count(&clip.frames), 1);

        let clone = clip.clone();
        assert_eq!(Arc::strong_count(&clip.frames), 2);
        assert!(std::ptr::eq(clone.frames().as_ptr(), original_ptr));
        assert_eq!(clone.frames(), clip.frames());
        assert_eq!(clone.rate, clip.rate);
        assert_eq!(
            clone.frames(),
            [[0.5, -0.25], [0.25, 0.5], [-0.5, 0.0]].as_slice()
        );

        // Dropping one handle keeps the shared PCM alive for the other.
        drop(clone);
        assert_eq!(Arc::strong_count(&clip.frames), 1);
        assert!(std::ptr::eq(clip.frames().as_ptr(), original_ptr));
        assert_eq!(
            clip.frames(),
            [[0.5, -0.25], [0.25, 0.5], [-0.5, 0.0]].as_slice()
        );
    }

    #[test]
    fn debug_summarizes_clip_without_listing_frames() {
        let clip = decode(pcm(1, &[8192, 8192, 8192]), 44100).unwrap();
        let text = format!("{clip:?}");
        assert!(text.contains("frames: 3"), "{text}");
        assert!(text.contains("rate: 44100"), "{text}");
        assert!(!text.contains("0.25"), "{text}");
    }
}
