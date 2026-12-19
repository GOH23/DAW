//! Import the supported release from the user's extracted voicebank.
//! Paths are from a compiled manifest, never from a client or a project.
use super::{root, runtime};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

fn files() -> impl Iterator<Item = (&'static str, &'static str)> {
    include_str!("chiaki.sha256")
        .lines()
        .map(|l| l.split_once("  ").expect("bank manifest"))
}
pub fn available(home: &Path) -> bool {
    let dir = root(home);
    runtime().is_ok_and(|p| p.is_file()) && files().all(|(_, name)| dir.join(name).is_file())
}
fn check(dir: &Path) -> Result<()> {
    for (expected, name) in files() {
        let path = dir.join(name);
        let info = path
            .symlink_metadata()
            .with_context(|| format!("Нет файла {}", path.display()))?;
        ensure!(
            info.is_file() && info.len() <= 256 << 20,
            "Проверьте файл {name}"
        );
        let mut sha = Sha256::new();
        io::copy(&mut fs::File::open(&path)?, &mut sha)?;
        ensure!(
            format!("{:x}", sha.finalize()) == expected,
            "Нужен оригинальный {name} из CHiAKi 1.8.1"
        );
    }
    Ok(())
}
pub fn verify(home: &Path) -> Result<PathBuf> {
    let dir = root(home);
    check(&dir)?;
    Ok(dir)
}
pub fn install(home: &Path, source: &Path) -> Result<PathBuf> {
    let dir = root(home);
    ensure!(
        !dir.try_exists()?,
        "Каталог {} уже существует. Проверьте через daw model verify chiaki",
        dir.display()
    );
    check(source)?;
    let parent = home.join("models");
    fs::create_dir_all(&parent)?;
    let tmp = tempfile::Builder::new()
        .prefix("chiaki-")
        .tempdir_in(parent)?;
    for (_, name) in files() {
        let out = tmp.path().join(name);
        fs::create_dir_all(out.parent().unwrap())?;
        fs::copy(source.join(name), out)?;
    }
    check(tmp.path())?;
    fs::rename(tmp.path(), &dir)?;
    Ok(dir)
}
#[cfg(test)]
mod tests {
    #[test]
    fn incomplete_bank_never_replaces_any_directory() {
        let home = tempfile::tempdir().unwrap();
        let bad = tempfile::tempdir().unwrap();
        assert!(super::install(home.path(), bad.path()).is_err());
        assert!(!super::root(home.path()).exists());
        std::fs::create_dir_all(super::root(home.path())).unwrap();
        assert!(super::install(home.path(), bad.path()).is_err());
        assert!(super::root(home.path()).exists());
    }
}
