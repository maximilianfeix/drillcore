//! Gets images from a container engine through its command line.

use std::{
    fs::File,
    io::{self, IsTerminal, Read, Seek, Write},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;

use crate::{cleanup::unfinished, text::size};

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

/// Whether `target` can only mean a file, so that a typing error is not taken for an image name.
pub fn looks_like_file(target: &str) -> bool {
    let archive = [".tar", ".tar.gz", ".tgz", ".tar.zst"].iter().any(|end| target.ends_with(end));
    archive || target.contains('\\') || target.starts_with(['.', '/', '~'])
}

/// Exports `image` to a file without a name, which the system deletes when it is closed.
pub fn save(image: &str, engine: Option<Engine>) -> Result<File> {
    ensure!(!image.is_empty() && !image.starts_with('-'), "{image:?} is not an image name");
    let image = &with_tag(image);
    let candidates = engine.map_or(Engine::value_variants().to_vec(), |engine| vec![engine]);
    for engine in &candidates {
        if let Some(file) = save_with(engine.command(), image)? {
            return Ok(file);
        }
    }
    let names: Vec<_> = candidates.iter().map(|e| e.command()).collect();
    bail!("there is no file {image:?}, and {} is not installed", names.join(" or "))
}

/// Without a tag, engines would export every image of that name.
fn with_tag(image: &str) -> String {
    let name = image.rsplit('/').next().unwrap_or(image);
    let is_id = (12..=64).contains(&image.len()) && image.bytes().all(|b| b.is_ascii_hexdigit());
    if name.contains([':', '@']) || is_id { image.into() } else { format!("{image}:latest") }
}

/// Returns nothing if the engine is not installed.
fn save_with(engine: &str, image: &str) -> Result<Option<File>> {
    let archive = tempfile::tempfile()?;
    let mut messages = tempfile::tempfile()?;
    let child = Command::new(engine)
        .args(["save", image])
        .stdin(Stdio::null())
        .stdout(archive.try_clone()?)
        .stderr(messages.try_clone()?)
        .spawn();
    match child {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        child => unfinished().engine = Some(child.with_context(|| format!("cannot start {engine}"))?),
    }
    let status = loop {
        let status = match &mut unfinished().engine {
            Some(child) => child.try_wait()?,
            None => bail!("{engine} was stopped"),
        };
        if let Some(status) = status {
            break status;
        }
        show_progress(&format!("Exporting from {engine}: {}", size(archive.metadata()?.len())));
        thread::sleep(Duration::from_millis(50));
    };
    unfinished().engine = None;
    show_progress("");
    if !status.success() {
        let mut text = Vec::new();
        messages.rewind()?;
        messages.take(4096).read_to_end(&mut text)?;
        let text = String::from_utf8_lossy(&text).split_whitespace().collect::<Vec<_>>().join(" ");
        let reason = if text.is_empty() { status.to_string() } else { text };
        bail!("there is no file {image:?}, and {engine} cannot export an image of that name: {reason}");
    }
    Ok(Some(archive))
}

/// Replaces the progress line on a terminal.
pub fn show_progress(text: &str) {
    if io::stderr().is_terminal() {
        let _ = write!(io::stderr(), "\r\x1b[K{text}");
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
    fn names_without_a_tag_mean_latest() {
        for (name, full) in [
            ("nginx", "nginx:latest"),
            ("localhost:5000/a", "localhost:5000/a:latest"),
            ("nginx:1", "nginx:1"),
            ("a@sha256:12", "a@sha256:12"),
            ("4982316723c1", "4982316723c1"),
        ] {
            assert_eq!(with_tag(name), full);
        }
    }

    #[test]
    fn image_names_cannot_be_options() {
        assert!(save("--output=x", None).is_err());
        assert!(save("", None).is_err());
    }
}
