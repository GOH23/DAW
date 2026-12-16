//! Offline rendering uses the live mixer and scheduling, one complete pass.
use crate::rack::session::{Session, publish, temporary};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufWriter, Read, Seek},
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use studio_control::OutputKind;

#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);
impl Cancel {
    pub fn request(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    fn check(&self) -> Result<()> {
        ensure!(!self.cancelled(), "Экспорт отменён");
        Ok(())
    }
}

fn wav(
    session: &Session,
    song: bool,
    lane: Option<usize>,
    file: &mut std::fs::File,
    stop: &Cancel,
) -> Result<Value> {
    let (rack, plan) = session.plan(song, lane)?;
    let frames = plan.frames();
    ensure!(frames <= 700_000_000, "Экспорт не помещается в WAV");
    let mut writer = hound::WavWriter::new(
        BufWriter::new(file),
        hound::WavSpec {
            sample_rate: session.rate(),
            channels: 2,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    let mut peak = 0f32;
    let mut limited = 0u64;
    let mut power = 0f64;
    audio_engine::bounce(rack, plan, |pcm| {
        stop.check()?;
        for &v in pcm {
            peak = peak.max(v.abs());
            limited += u64::from(v.abs() >= 0.9999);
            power += f64::from(v).powi(2);
            writer.write_sample((v * 8388607.).round() as i32)?;
        }
        Ok(())
    })?;
    writer.finalize()?;
    Ok(
        json!({"frames":frames,"rate":session.rate(),"peak_dbfs":20.*peak.max(1e-6).log10(),
        "rms_dbfs":10.*(power/(2.*frames as f64)).max(1e-12).log10(),"near_limit_samples":limited}),
    )
}
fn encode(kind: OutputKind, input: &Path, out: &Path, rate: u32, stop: &Cancel) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(input);
    match kind {
        OutputKind::Mp3 => {
            cmd.args(["-c:a", "libmp3lame", "-b:a", "320k", "-f", "mp3"]);
        }
        OutputKind::Flac => {
            cmd.args(["-c:a", "flac", "-f", "flac"]);
        }
        OutputKind::Master => {
            cmd.args([
                "-af",
                "loudnorm=I=-14:TP=-1.5:LRA=11",
                "-ar",
                &rate.to_string(),
                "-c:a",
                "pcm_s24le",
                "-f",
                "wav",
            ]);
        }
        _ => anyhow::bail!("Неизвестный формат"),
    }
    stop.check()?;
    let mut log = tempfile::tempfile()?;
    let mut child = cmd
        .arg(out)
        .stdin(Stdio::null())
        .stderr(log.try_clone()?)
        .spawn()
        .context("Установите FFmpeg для этого формата")?;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                log.rewind()?;
                let mut err = vec![];
                log.take(2048).read_to_end(&mut err)?;
                anyhow::bail!("Ошибка FFmpeg · {}", String::from_utf8_lossy(&err));
            }
            return Ok(());
        }
        if stop.cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("Экспорт отменён");
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}
pub fn run(
    session: &Session,
    path: &Path,
    format: OutputKind,
    song: bool,
    replace: bool,
) -> Result<Value> {
    render(session, path, format, song, replace, &Cancel::default())
}
pub fn render(
    session: &Session,
    path: &Path,
    format: OutputKind,
    song: bool,
    replace: bool,
    stop: &Cancel,
) -> Result<Value> {
    use OutputKind::*;
    ensure!(replace || !path.exists(), "Файл уже существует");
    match format {
        Save => {
            session.save(path, replace)?;
            Ok(json!({"saved":true}))
        }
        Stems => {
            ensure!(!path.exists(), "Выберите новую папку");
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let temp = tempfile::tempdir_in(parent)?;
            let mut files = vec![];
            for i in session.lanes() {
                let name = format!("Track-{:02}.wav", i + 1);
                let mut file = std::fs::File::create_new(temp.path().join(&name))?;
                let report = wav(session, true, Some(i), &mut file, stop)?;
                file.sync_all()?;
                files.push(json!({"name":name,"mix":report}));
            }
            ensure!(!files.is_empty(), "В Playlist нет активных дорожек");
            stop.check()?;
            std::fs::rename(temp.path(), path)?;
            Ok(json!({"stems":files}))
        }
        _ => {
            let mut tmp = temporary(path)?;
            let mix = wav(session, song, None, tmp.as_file_mut(), stop)?;
            if format != Wav {
                let target = temporary(path)?;
                encode(format, tmp.path(), target.path(), session.rate(), stop)?;
                tmp = target;
            }
            stop.check()?;
            publish(tmp, path, replace)?;
            Ok(json!({"mix":mix,"format":format}))
        }
    }
}

#[derive(clap::Args)]
pub struct Bounce {
    /// Portable .daw file.
    pub project: std::path::PathBuf,
    /// New file, or a new directory for stems.
    #[arg(long)]
    pub output: std::path::PathBuf,
    #[arg(long, value_enum)]
    pub format: Option<OutputKind>,
    /// Render active pattern instead of Song.
    #[arg(long)]
    pub pattern: bool,
    #[arg(long,value_parser=clap::value_parser!(u32).range(8000..=192000))]
    pub rate: Option<u32>,
}

impl Bounce {
    pub fn execute(self) -> Result<()> {
        let kind = self
            .format
            .or_else(|| {
                match self
                    .output
                    .extension()?
                    .to_str()?
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "wav" => Some(OutputKind::Wav),
                    "mp3" => Some(OutputKind::Mp3),
                    "flac" => Some(OutputKind::Flac),
                    _ => None,
                }
            })
            .context("Укажите расширение wav, flac или mp3 либо --format")?;
        ensure!(
            kind != OutputKind::Save && !(self.pattern && kind == OutputKind::Stems),
            "Проверьте параметры экспорта"
        );
        let s = Session::load(&self.project, self.rate)?;
        let result = run(&s, &self.output, kind, !self.pattern, false)?;
        println!("{}", json!({"output":self.output,"result":result}));
        Ok(())
    }
}
