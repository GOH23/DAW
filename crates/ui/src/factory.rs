//! Original one-shots. Decoding the optional starter rack happens on the WAV worker.
use audio_engine::{Clip, decode_wav};
use std::io::Cursor;
pub const SOUNDS: [(&str, &[u8]); 6] = [
    ("Glass Keys", include_bytes!("../assets/kit/Glass Keys.wav")),
    ("Pulse Kick", include_bytes!("../assets/kit/Pulse Kick.wav")),
    ("Dust Snare", include_bytes!("../assets/kit/Dust Snare.wav")),
    ("Silk Hat", include_bytes!("../assets/kit/Silk Hat.wav")),
    ("Sub Bass", include_bytes!("../assets/kit/Sub Bass.wav")),
    ("Room Clap", include_bytes!("../assets/kit/Room Clap.wav")),
];

pub fn kit(rate: u32) -> anyhow::Result<Vec<Clip>> {
    SOUNDS[..4]
        .iter()
        .map(|(_, data)| decode_wav(Box::new(Cursor::new(*data)), rate))
        .collect()
}
pub fn sample(index: usize) -> anyhow::Result<std::path::PathBuf> {
    let home = studio_control::home()?.join("factory");
    std::fs::create_dir_all(&home)?;
    let (name, bytes) = SOUNDS[index];
    let path = home.join(format!("{name}.wav"));
    if !path.exists() {
        use std::io::Write;
        std::fs::File::create_new(&path)?.write_all(bytes)?;
    }
    Ok(path)
}
