//! Gets images from a container engine through its command line.

use std::{
    fs,
    io::{self, IsTerminal, Read, Seek},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use tempfile::{NamedTempFile, TempPath};

use crate::text::size;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Engine {
    Docker,
    Podman,
    Nerdctl,
}

impl Engine {
    fn command(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
            Self::Nerdctl => "nerdctl",
        }
    }
}

/// The file that is being written, so that Ctrl-C can remove it.
static UNFINISHED: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Whether `target` can only mean a file, so that a typing error is not taken for an image name.
pub fn looks_like_file(target: &str) -> bool {
    let archive = [".tar", ".tar.gz", ".tgz", ".tar.zst"].iter().any(|end| target.ends_with(end));
    archive || target.contains('\\') || target.starts_with(['.', '/', '~'])
}

/// Exports `image` to a temporary file, which is deleted when the result is dropped.
pub fn save(image: &str, engine: Option<Engine>) -> Result<TempPath> {
    ensure!(!image.is_empty() && !image.starts_with('-'), "{image:?} is not an image name");
    let candidates = engine.map_or(Engine::value_variants().to_vec(), |engine| vec![engine]);
    for engine in &candidates {
        if let Some(file) = save_with(engine.command(), image)? {
            return Ok(file);
        }
    }
    let names: Vec<_> = candidates.iter().map(|e| e.command()).collect();
    bail!("there is no file {image:?}, and {} is not installed", names.join(" or "))
}

/// Returns nothing if the engine is not installed.
fn save_with(engine: &str, image: &str) -> Result<Option<TempPath>> {
    // Both files are readable only by the user.
    let archive = NamedTempFile::with_prefix("drillcore-")?;
    let mut messages = tempfile::tempfile()?;
    let _ = ctrlc::set_handler(|| {
        if let Some(path) = UNFINISHED.lock().ok().and_then(|mut path| path.take()) {
            let _ = fs::remove_file(path);
        }
        std::process::exit(130);
    });
    set_unfinished(Some(archive.path().to_owned()));
    let child = Command::new(engine)
        .args(["save", image])
        .stdin(Stdio::null())
        .stdout(archive.reopen()?)
        .stderr(messages.try_clone()?)
        .spawn();
    let mut child = match child {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        child => child.with_context(|| format!("cannot start {engine}"))?,
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        show_progress(engine, archive.path());
        thread::sleep(Duration::from_millis(50));
    };
    clear_progress();
    if !status.success() {
        let mut text = String::new();
        messages.rewind()?;
        messages.take(4096).read_to_string(&mut text).ok();
        bail!("{engine} cannot export {image:?}: {}", text.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    Ok(Some(archive.into_temp_path()))
}

/// Remembers a temporary file until the program ends, however it ends.
fn set_unfinished(path: Option<PathBuf>) {
    if let Ok(mut unfinished) = UNFINISHED.lock() {
        *unfinished = path;
    }
}

fn show_progress(engine: &str, file: &Path) {
    if io::stderr().is_terminal() {
        let written = fs::metadata(file).map_or(0, |m| m.len());
        eprint!("\r\x1b[KExporting from {engine}: {}", size(written));
    }
}

fn clear_progress() {
    if io::stderr().is_terminal() {
        eprint!("\r\x1b[K");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_and_images_are_told_apart() {
        for file in ["image.tar", "a/b.tar.gz", ".\\x", "./x", "/tmp/x", "C:\\x"] {
            assert!(looks_like_file(file), "{file}");
        }
        for image in ["nginx", "nginx:1.27", "ghcr.io/a/b@sha256:12", "localhost:5000/tar"] {
            assert!(!looks_like_file(image), "{image}");
        }
    }

    #[test]
    fn image_names_cannot_be_options() {
        assert!(save("--output=x", None).is_err());
        assert!(save("", None).is_err());
    }
}
