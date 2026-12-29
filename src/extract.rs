//! Writes files from an image to disk without trusting any name in it.
//!
//! Symbolic links are never created, and existing links below the destination are never followed, so nothing
//! can be written elsewhere. Owner and special mode bits are not restored.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use drillcore::{
    archive::{Image, Kind},
    model::{Model, Version},
};

#[derive(Default)]
pub struct Outcome {
    pub files: usize,
    /// Symbolic links, devices and other things that have no content.
    pub skipped: usize,
    /// Path in the image and what went wrong
    pub failed: Vec<(String, anyhow::Error)>,
}

/// Writes `selected` below `dest`. Paths start with the last component of `base`.
pub fn extract(
    image: &Image,
    model: &Model,
    selected: &[(usize, &Version)],
    base: usize,
    dest: &Path,
    force: bool,
) -> Result<Outcome> {
    fs::create_dir_all(dest).with_context(|| format!("cannot create {}", dest.display()))?;
    let above = model.path(model.nodes[base].parent);
    let mut target = Target { dest, force, checked: HashSet::new() };
    let mut outcome = Outcome::default();
    // Several hard links can share one content.
    let mut wanted: BTreeMap<(usize, usize), Vec<(String, u32)>> = BTreeMap::new();
    for &(node, version) in selected {
        let entry = model.entry(version);
        let path = model.path(node);
        match (entry.kind, model.content(version)) {
            (Kind::Dir, _) => {
                if let Err(error) = target.dir(relative(&path, &above)) {
                    outcome.failed.push((path, error));
                }
            }
            (_, Some(content)) => wanted.entry(content).or_default().push((path, entry.mode)),
            (Kind::Hardlink, None) => outcome.failed.push((path, anyhow!("the link leads nowhere"))),
            _ => outcome.skipped += 1,
        }
    }
    for layer in 0..image.layers.len() {
        let entries: BTreeSet<usize> =
            wanted.range((layer, 0)..=(layer, usize::MAX)).map(|((_, entry), _)| *entry).collect();
        image.read_entries(layer, &entries, |entry, content| {
            let mut first: Option<PathBuf> = None;
            for (path, mode) in &wanted[&(layer, entry)] {
                let written = match &first {
                    None => target.file(relative(path, &above), *mode, content),
                    Some(first) => target.link(relative(path, &above), first),
                };
                match written {
                    Ok(file) => {
                        outcome.files += 1;
                        first.get_or_insert(file);
                    }
                    Err(error) => outcome.failed.push((path.clone(), error)),
                }
            }
            Ok(())
        })?;
    }
    Ok(outcome)
}

fn relative<'a>(path: &'a str, above: &str) -> &'a str {
    path.strip_prefix(above).unwrap_or(path).trim_start_matches('/')
}

struct Target<'a> {
    dest: &'a Path,
    force: bool,
    /// Directories below `dest` that exist and are not links.
    checked: HashSet<PathBuf>,
}

impl Target<'_> {
    fn dir(&mut self, path: &str) -> Result<PathBuf> {
        let mut dir = self.dest.to_owned();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            check_name(name, cfg!(windows))?;
            dir.push(name);
            if self.checked.contains(&dir) {
                continue;
            }
            match fs::symlink_metadata(&dir) {
                Ok(found) => ensure!(found.is_dir(), "{} exists and is not a directory", dir.display()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&dir)?,
                Err(e) => return Err(e.into()),
            }
            self.checked.insert(dir.clone());
        }
        Ok(dir)
    }

    /// Creates the directory for a file and makes room for it if that is allowed.
    fn prepare(&mut self, path: &str) -> Result<PathBuf> {
        let (above, name) = path.rsplit_once('/').unwrap_or(("", path));
        check_name(name, cfg!(windows))?;
        let file = self.dir(above)?.join(name);
        match fs::symlink_metadata(&file) {
            Err(_) => {}
            Ok(found) if found.is_dir() => bail!("{} is a directory", file.display()),
            Ok(_) if self.force => fs::remove_file(&file)?,
            Ok(_) => bail!("{} exists, use --force to replace it", file.display()),
        }
        Ok(file)
    }

    /// Copies would let a small image with many links fill the disk.
    fn link(&mut self, path: &str, first: &Path) -> Result<PathBuf> {
        let file = self.prepare(path)?;
        fs::hard_link(first, &file).with_context(|| format!("cannot link {}", file.display()))?;
        Ok(file)
    }

    fn file(&mut self, path: &str, mode: u32, content: &mut dyn Read) -> Result<PathBuf> {
        let file = self.prepare(path)?;
        let mut options = OpenOptions::new();
        // This also refuses to write through a link.
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode & 0o777);
        #[cfg(not(unix))]
        let _ = mode;
        let mut output = options.open(&file).with_context(|| format!("cannot create {}", file.display()))?;
        if let Err(error) = io::copy(content, &mut output) {
            drop(output);
            let _ = fs::remove_file(&file);
            return Err(error).with_context(|| format!("cannot write {}", file.display()));
        }
        Ok(file)
    }
}

/// Accepts names that stay inside their directory and mean a normal file on this system.
fn check_name(name: &str, windows: bool) -> Result<()> {
    ensure!(!matches!(name, "" | "." | "..") && !name.contains(['/', '\0']), "unsafe name {name:?}");
    if windows {
        let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
        let device = matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || ["COM", "LPT"].iter().any(|port| {
                stem.strip_prefix(port)
                    .is_some_and(|n| n.chars().count() == 1 && !n.starts_with(char::is_alphabetic))
            });
        let allowed = |c: char| !c.is_control() && !"\\:*?\"<>|".contains(c);
        ensure!(
            !device && name.chars().all(allowed) && !name.ends_with(['.', ' ']),
            "Windows does not allow the name {name:?}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_leave_the_directory_are_refused() {
        for bad in ["", ".", "..", "a/b", "a\0"] {
            assert!(check_name(bad, false).is_err(), "{bad}");
        }
        for bad in ["..\\x", "C:", "a:stream", "nul", "Com1.txt", "COM²", "CON .log", "a.", "a ", "a\n"] {
            assert!(check_name(bad, true).is_err(), "{bad}");
            assert!(check_name(bad, false).is_ok(), "{bad}");
        }
        for good in ["...", "comet", "com10", "LPTx", "nullable", ".env", "ä b"] {
            assert!(check_name(good, false).is_ok(), "{good}");
        }
        for good in ["comet", "com10", "LPTx", "nullable", ".env", "ä b"] {
            assert!(check_name(good, true).is_ok(), "{good}");
        }
    }

    #[test]
    fn files_are_replaced_only_with_force() {
        let dest = tempfile::tempdir().unwrap();
        let write = |force, text: &str| {
            let mut target = Target { dest: dest.path(), force, checked: HashSet::new() };
            target.file("d/x", 0o644, &mut text.as_bytes())
        };
        write(false, "one").unwrap();
        assert!(write(false, "two").unwrap_err().to_string().contains("--force"));
        assert_eq!(fs::read_to_string(write(true, "three").unwrap()).unwrap(), "three");
        let mut target = Target { dest: dest.path(), force: true, checked: HashSet::new() };
        assert!(target.file("d", 0o644, &mut &b""[..]).is_err());
        assert!(target.file("d/x/y", 0o644, &mut &b""[..]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn links_below_the_destination_are_not_followed() {
        let (dest, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(outside.path().join("x"), "safe").unwrap();
        std::os::unix::fs::symlink(outside.path(), dest.path().join("dir")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("x"), dest.path().join("x")).unwrap();
        let mut target = Target { dest: dest.path(), force: true, checked: HashSet::new() };
        assert!(target.file("dir/x", 0o644, &mut &b"bad"[..]).is_err());
        target.file("x", 0o4755, &mut &b"new"[..]).unwrap();
        assert_eq!(fs::read_to_string(outside.path().join("x")).unwrap(), "safe");
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &fs::metadata(dest.path().join("x")).unwrap().permissions(),
        );
        assert_eq!(mode & 0o7000, 0);
    }
}
