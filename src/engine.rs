//! Gets images from a container engine through its command line.

use std::{
    io::{self, IsTerminal, Read, Seek, Write},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use drillcore::archive::SharedFile;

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

/// Exports `image` to a temporary file.
pub fn save(image: &str, engine: Option<Engine>) -> Result<SharedFile> {
    ensure!(!image.is_empty() && !image.starts_with('-'), "{image:?} is not an image name");
    let names = names(image);
    let candidates = engine.map_or(Engine::value_variants().to_vec(), |engine| vec![engine]);
    for engine in &candidates {
        let mut failed = None;
        for name in &names {
            match save_with(engine.command(), name) {
                Ok(Some(file)) => return Ok(file),
                Ok(None) => break,
                Err(e) => failed = failed.or(Some(e)),
            }
        }
        if let Some(error) = failed {
            return Err(error.context(format!("there is no file {image:?}, and no image that can be used")));
        }
    }
    let names: Vec<_> = candidates.iter().map(|e| e.command()).collect();
    bail!("there is no file {image:?}, and {} is not installed", names.join(" or "))
}

/// What `image` can mean, the most likely first. Without a tag, engines would export every image of that
/// name. An ID must not get a tag, but short ones look like a name.
fn names(image: &str) -> Vec<String> {
    let name = image.rsplit('/').next().unwrap_or(image);
    let tagged = format!("{image}:latest");
    let is_hex = image.bytes().all(|b| b.is_ascii_hexdigit());
    match image.len() {
        _ if name.contains([':', '@']) => vec![image.into()],
        12..=64 if is_hex => vec![image.into(), tagged],
        ..12 if is_hex => vec![tagged, image.into()],
        _ => vec![tagged],
    }
}

/// Returns nothing if the engine is not installed.
fn save_with(engine: &str, image: &str) -> Result<Option<SharedFile>> {
    let archive = SharedFile::temporary()?;
    let mut messages = tempfile::tempfile()?;
    let child = Command::new(engine)
        .args(["save", image])
        .stdin(Stdio::null())
        .stdout(archive.file().try_clone()?)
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
        show_progress(&format!("Exporting from {engine}: {}", size(archive.file().metadata()?.len())));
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
        bail!("{engine} cannot export {image}: {reason}");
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
        for (image, all) in [
            ("nginx", &["nginx:latest"][..]),
            ("localhost:5000/a", &["localhost:5000/a:latest"]),
            ("nginx:1", &["nginx:1"]),
            ("a@sha256:12", &["a@sha256:12"]),
            ("4982316723c1", &["4982316723c1", "4982316723c1:latest"]),
            ("b67460d", &["b67460d:latest", "b67460d"]),
        ] {
            assert_eq!(names(image), all);
        }
    }

    #[test]
    fn image_names_cannot_be_options() {
        assert!(save("--output=x", None).is_err());
        assert!(save("", None).is_err());
    }
}
