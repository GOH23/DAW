//! Pinned artifacts. Only these digests reach the native parsers.
use anyhow::{Context, Result, ensure};
use reqwest::{blocking::Client, header::RANGE};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Model {
    pub id: &'static str,
    pub name: &'static str,
    pub family: &'static str,
    pub size: u64,
    pub sha256: &'static str,
    pub source: &'static str,
}
/// Optional pronunciation data, not an audio generator.
pub const CMUDICT: Model = Model {
    id: "cmudict",
    name: "CMU Pronouncing Dictionary",
    family: "dictionary",
    size: 3618488,
    sha256: "81917843c7f44ce2b094ac63873c2c7a4cf802040792c455ba3ca406891c3d22",
    source: "cmudict.dict",
};
pub const MODELS: &[Model] = &[
    Model {
        id: "flash-q4",
        name: "ACE Music V1 Flash · Q4",
        family: "ace_music",
        size: 4889678528,
        sha256: "6c29a9a25f1f4f4d303f36437f0a7055d4ecffcedb7d6a8885d61370fb66b9b3",
        source: "ace-music-v1-flash-q4_0.gguf",
    },
    Model {
        id: "flash-q8",
        name: "ACE Music V1 Flash · Q8",
        family: "ace_music",
        size: 6772986560,
        sha256: "ba4214d5165a7868c36971936d96da79d521d120c6bbadaa79bf7952400ea485",
        source: "ace-music-v1-flash-q8_0.gguf",
    },
    Model {
        id: "step-turbo",
        name: "ACE-Step 1.5 Turbo",
        family: "ace_step",
        size: 6185468096,
        sha256: "1f0015f81c10a1182531e6207c7aeaa060b8cad3470a2f88daa3cb74ed636e63",
        source: "ACE-Step1.5-GGUF/turbo/ace-step-1.5-turbo-q8_0.gguf",
    },
    Model {
        id: "stable-music",
        name: "Stable Audio 3 · Music",
        family: "stable_audio",
        size: 1683576608,
        sha256: "a6d9176e11b857409b28cf5a69f4fefd8f3e61907b3b10d867f1f4c0a7eb9418",
        source: "Stable-Audio-3-Small-Music-GGUF/stable-audio-3-small-music-q8_0.gguf",
    },
    Model {
        id: "stable-sfx",
        name: "Stable Audio 3 · SFX",
        family: "stable_audio",
        size: 1683576512,
        sha256: "bfe435d2c5841868a7025433929ee250e51e491be369a279f341221539c71841",
        source: "Stable-Audio-3-Small-SFX-GGUF/stable-audio-3-small-sfx-q8_0.gguf",
    },
    Model {
        id: "moss-sfx",
        name: "MOSS SoundEffect v2",
        family: "moss_soundeffect",
        size: 4001175520,
        sha256: "99feab80176e5fdd178aa005fa5e4079f8f6a8c45e576b8c4b48f26981ce63a1",
        source: "MOSS-SoundEffect-v2-GGUF/moss-soundeffect-v2-q8_0.gguf",
    },
    Model {
        id: "demucs",
        name: "HTDemucs · 4 стема",
        family: "htdemucs",
        size: 61940768,
        sha256: "b0f532ac6e5f373aeb11fa0df73253251e133832d9c8b9942dc58f50bc5b4388",
        source: "HTDemucs-GGUF/htdemucs-q8_0.gguf",
    },
    Model {
        id: "melody",
        name: "Magenta · Melody RNN",
        family: "basic_rnn",
        size: 12988568,
        sha256: "ca8180320b87be25f47dd9350fc611f615d234ed3f4261e9819ebb31c18ab737",
        source: "basic_rnn.f32",
    },
];

pub fn find(id: &str) -> Result<Model> {
    MODELS
        .iter()
        .copied()
        .find(|m| m.id == id)
        .context("Неизвестная модель. Используйте daw model list")
}

impl Model {
    pub fn path(self, home: &Path) -> PathBuf {
        home.join("models")
            .join(self.source.rsplit('/').next().unwrap())
    }
    pub fn installed(self, home: &Path) -> bool {
        self.path(home)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == self.size)
    }
    pub fn link(self) -> &'static str {
        match self.family {
            "basic_rnn" => "https://github.com/magenta/magenta-js/tree/master/music",
            "ace_music" => "https://huggingface.co/audio-cpp/ACE-Music-V1-Flash-GGUF",
            _ => "https://huggingface.co/audio-cpp/audio.cpp-gguf",
        }
    }
    pub fn license(self) -> &'static str {
        match self.id {
            "flash-q4" | "flash-q8" => {
                "https://huggingface.co/ACE-Music/ACE-Music-V1-Flash/blob/main/LICENSE"
            }
            "step-turbo" => "https://huggingface.co/ACE-Step/Ace-Step1.5",
            "stable-music" => "https://huggingface.co/stabilityai/stable-audio-3-small-music",
            "stable-sfx" => "https://huggingface.co/stabilityai/stable-audio-3-small-sfx",
            "moss-sfx" => "https://huggingface.co/OpenMOSS-Team/MOSS-SoundEffect-v2.0",
            "demucs" => "https://github.com/facebookresearch/demucs",
            _ => self.link(),
        }
    }

    pub fn native_rust(self) -> bool {
        self.family == "basic_rnn"
    }
    pub fn separation(self) -> bool {
        self.family == "htdemucs"
    }
    pub fn vocals(self) -> bool {
        matches!(self.family, "ace_music" | "ace_step")
    }
    fn urls(self) -> Vec<String> {
        if self == CMUDICT {
            return vec![
                "https://raw.githubusercontent.com/cmusphinx/cmudict/74790861f652b15e4ac49015a90074ad62a27690/cmudict.dict".into(),
            ];
        }
        if self.native_rust() {
            let root =
                "https://storage.googleapis.com/magentadata/js/checkpoints/music_rnn/basic_rnn";
            return (1..=4)
                .map(|i| format!("{root}/group1-shard{i}of4"))
                .collect();
        }
        let revision = if self.family == "ace_music" {
            "992ec990d757354e82d0854ef2a00e7950a8c6c6"
        } else {
            "d10b30545a7488e023baf7e34833c26a431734d7"
        };
        vec![format!(
            "{}/resolve/{revision}/{}",
            self.link(),
            self.source
        )]
    }

    pub fn verify(
        self,
        home: &Path,
        progress: &mut dyn FnMut(u64) -> Result<()>,
    ) -> Result<PathBuf> {
        let path = self.path(home);
        ensure!(
            self.installed(home),
            "Нужны веса {}. Загрузите модель.",
            self.name
        );
        let mut reader = File::open(&path)?;
        let mut stream = Transfer::new(self, progress);
        stream.copy(&mut reader, &mut std::io::sink())?;
        stream.check()?;
        Ok(path)
    }

    /// Download or import on a background thread. Cancel by returning an error from progress.
    pub fn install(
        self,
        home: &Path,
        local: Option<&Path>,
        progress: &mut dyn FnMut(u64) -> Result<()>,
    ) -> Result<PathBuf> {
        let folder = home.join("models");
        fs::create_dir_all(&folder)?;
        let mut temp = tempfile::NamedTempFile::new_in(&folder)?;
        let mut stream = Transfer::new(self, progress);
        if let Some(path) = local {
            ensure!(
                path.metadata()?.is_file() && path.metadata()?.len() == self.size,
                "Размер файла не соответствует выбранной модели"
            );
            stream.copy(&mut File::open(path)?, &mut temp)?;
        } else {
            let client = Client::builder()
                .https_only(true)
                .connect_timeout(Duration::from_secs(20))
                .timeout(Duration::from_secs(240))
                .build()?;
            for url in self.urls() {
                if self.native_rust() || self == CMUDICT {
                    let mut r = client.get(url).send()?.error_for_status()?;
                    stream.copy(&mut r, &mut temp)?;
                    continue;
                }
                // Independent bounded requests avoid a single timeout for multi-GB weights.
                while stream.n < self.size {
                    let start = stream.n;
                    let end = (start + 32 * 1024 * 1024).min(self.size);
                    let mut r = client
                        .get(&url)
                        .header(RANGE, format!("bytes={start}-{}", end - 1))
                        .send()?
                        .error_for_status()?;
                    let expected = if r.status() == reqwest::StatusCode::PARTIAL_CONTENT {
                        end
                    } else {
                        ensure!(start == 0, "Хранилище не поддерживает продолжение");
                        self.size
                    };
                    stream.copy(&mut r, &mut temp)?;
                    ensure!(stream.n == expected, "Неполный ответ хранилища");
                }
            }
        }
        stream.check()?;
        temp.as_file().sync_all()?;
        let path = self.path(home);
        temp.persist(&path)?;
        Ok(path)
    }
}

struct Transfer<'a> {
    model: Model,
    n: u64,
    hash: Sha256,
    progress: &'a mut dyn FnMut(u64) -> Result<()>,
}
impl<'a> Transfer<'a> {
    fn new(model: Model, progress: &'a mut dyn FnMut(u64) -> Result<()>) -> Self {
        Self {
            model,
            n: 0,
            hash: Sha256::new(),
            progress,
        }
    }
    fn copy(&mut self, src: &mut impl Read, dst: &mut impl Write) -> Result<()> {
        let mut buf = vec![0; 256 * 1024];
        loop {
            let count = src.read(&mut buf)?;
            if count == 0 {
                break;
            }
            self.n += count as u64;
            ensure!(self.n <= self.model.size, "Файл больше ожидаемого");
            self.hash.update(&buf[..count]);
            dst.write_all(&buf[..count])?;
            (self.progress)(self.n)?;
        }
        Ok(())
    }
    fn check(self) -> Result<()> {
        ensure!(
            self.n == self.model.size && format!("{:x}", self.hash.finalize()) == self.model.sha256,
            "Проверка SHA-256 не пройдена. Установленные веса сохранены."
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_has_unique_ids_and_pinned_local_files() {
        let mut paths = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        for m in MODELS {
            assert!(ids.insert(m.id));
            let folder = Path::new("root");
            let path = m.path(folder);
            assert_eq!(path.parent(), Some(folder.join("models").as_path()));
            assert!(paths.insert(path));
            assert_eq!(m.sha256.len(), 64);
            assert!(m.sha256.bytes().all(|c| c.is_ascii_hexdigit()));
            assert!(m.urls().iter().all(|url| url.starts_with("https://")));
        }
    }

    #[test]
    fn failing_import_never_replaces_existing_file() {
        let d = tempfile::tempdir().unwrap();
        let m = Model {
            size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ..MODELS[0]
        };
        let src = d.path().join("input");
        fs::write(&src, "abc").unwrap();
        let path = m.install(d.path(), Some(&src), &mut |_| Ok(())).unwrap();
        fs::write(&src, "bad").unwrap();
        assert!(m.install(d.path(), Some(&src), &mut |_| Ok(())).is_err());
        assert!(
            m.install(d.path(), Some(&src), &mut |_| anyhow::bail!("stop"))
                .is_err()
        );
        assert_eq!(fs::read(path).unwrap(), b"abc");
        assert_eq!(fs::read_dir(d.path().join("models")).unwrap().count(), 1);
    }
}
