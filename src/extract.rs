//! Writes files from an image to disk without trusting any name in it.
//!
//! Symbolic links are never created, and existing links below the destination are never followed, so nothing
//! can be written elsewhere. Owner and special mode bits are not restored.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use drillcore::{
    archive::{Image, Kind},
    model::{Model, Version},
};
use tempfile::Builder;

use crate::cleanup::unfinished;

#[derive(Default)]
pub struct Outcome {
    pub files: usize,
    /// Symbolic links, devices and other things that have no content.
    pub skipped: usize,
    /// Files that exist and may not be replaced
    pub existing: usize,
    /// What went wrong, with the path in the image. This includes existing files.
    pub failed: Vec<anyhow::Error>,
}

/// Writes `selected` below `dest` until `cancel` is set. Paths start with the last component of `base`.
pub fn extract(
    image: &Image,
    model: &Model,
    selected: &[(usize, &Version)],
    base: usize,
    dest: &Path,
    replace: bool,
    cancel: &AtomicBool,
) -> Result<Outcome> {
    fs::create_dir_all(dest).with_context(|| format!("cannot create {}", dest.display()))?;
    let above = model.path(model.nodes[base].parent);
    let mut target = Target::new(dest, replace);
    let mut outcome = Outcome::default();
    // Several hard links can share one content.
    let mut wanted: BTreeMap<(usize, usize), Vec<(String, u32)>> = BTreeMap::new();
    for &(node, version) in selected {
        let entry = model.entry(version);
        let path = model.path(node);
        match (entry.kind, model.content(version)) {
            (Kind::Dir, _) => {
                if let Err(error) = target.dir(relative(&path, &above)) {
                    outcome.failed.push(error.context(format!("/{path}")));
                }
            }
            (_, Some(content)) => wanted.entry(content).or_default().push((path, entry.mode)),
            (Kind::Hardlink, None) => outcome.failed.push(anyhow!("/{path}: the link leads nowhere")),
            _ => outcome.skipped += 1,
        }
    }
    for layer in 0..image.layers.len() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let entries: BTreeSet<usize> =
            wanted.range((layer, 0)..=(layer, usize::MAX)).map(|((_, entry), _)| *entry).collect();
        let mut missing: usize = entries.iter().map(|&entry| wanted[&(layer, entry)].len()).sum();
        let read = image.read_entries(layer, &entries, |entry, content| {
            let content = &mut Cancellable { content, cancel };
            content.check()?;
            let paths = &wanted[&(layer, entry)];
            missing -= paths.len();
            target.files(paths, &above, content, &mut outcome);
            Ok(())
        });
        if let Err(error) = read {
            outcome.failed.push(error.context(format!("{missing} files are missing")));
        }
    }
    outcome.existing = target.existing;
    Ok(outcome)
}

fn relative<'a>(path: &'a str, above: &str) -> &'a str {
    path.strip_prefix(above).unwrap_or(path).trim_start_matches('/')
}

/// Stops in the middle of a file.
pub struct Cancellable<'a> {
    pub content: &'a mut dyn Read,
    pub cancel: &'a AtomicBool,
}

impl Cancellable<'_> {
    fn check(&self) -> io::Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(io::Error::other("cancelled")) } else { Ok(()) }
    }
}

impl Read for Cancellable<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        self.content.read(buffer)
    }
}

struct Target<'a> {
    dest: &'a Path,
    replace: bool,
    /// Directories below `dest` that exist and are not links.
    checked: HashSet<PathBuf>,
    /// Files from this run, if files may be replaced. Some systems do not tell `README` from `readme`.
    written: HashSet<Identity>,
    existing: usize,
}

impl<'a> Target<'a> {
    fn new(dest: &'a Path, replace: bool) -> Self {
        Self { dest, replace, checked: HashSet::new(), written: HashSet::new(), existing: 0 }
    }

    /// Writes one content to all `paths`, as hard links from the second on. Copies would let a small
    /// image with many links fill the disk.
    fn files(&mut self, paths: &[(String, u32)], above: &str, content: &mut dyn Read, outcome: &mut Outcome) {
        let mut first: Option<PathBuf> = None;
        // The content can be read only once.
        let mut content = Some(content);
        for (path, mode) in paths {
            let mut write = || {
                let path = relative(path, above);
                let (file, exists) = self.prepare(path)?;
                if let Some(first) = &first {
                    link(first, &file, exists)
                        .with_context(|| format!("cannot link {} to {}", file.display(), first.display()))?;
                } else {
                    let content = content.take().context("the content cannot be read again")?;
                    copy(content, &file, *mode, exists)
                        .with_context(|| format!("cannot write {}", file.display()))?;
                }
                if self.replace {
                    self.written.insert(identity(&file)?);
                }
                Ok(file)
            };
            match write() {
                Ok(file) => {
                    outcome.files += 1;
                    first.get_or_insert(file);
                }
                Err(error) => outcome.failed.push(anyhow::Error::context(error, format!("/{path}"))),
            }
        }
    }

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

    /// Creates the directory for a file and checks that the file may be written. Also returns whether
    /// it exists.
    fn prepare(&mut self, path: &str) -> Result<(PathBuf, bool)> {
        let (above, name) = path.rsplit_once('/').unwrap_or(("", path));
        check_name(name, cfg!(windows))?;
        let file = self.dir(above)?.join(name);
        let Ok(found) = fs::symlink_metadata(&file) else { return Ok((file, false)) };
        ensure!(!found.is_dir(), "{} is a directory", file.display());
        if !self.replace {
            self.existing += 1;
            bail!("{} exists", file.display());
        }
        let known = identity(&file).is_ok_and(|id| self.written.contains(&id));
        ensure!(!known, "this system uses the same name for two files of the image");
        Ok((file, true))
    }
}

#[cfg(unix)]
type Identity = (u64, u64);

#[cfg(unix)]
fn identity(file: &Path) -> io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(file).map(|found| (found.dev(), found.ino()))
}

/// The full name, because `LONGNA~1.TXT` can be another name for a file.
#[cfg(not(unix))]
type Identity = String;

#[cfg(not(unix))]
fn identity(file: &Path) -> io::Result<Identity> {
    fs::canonicalize(file).map(|path| path.to_string_lossy().to_lowercase())
}

/// Never writes through a link or into an existing file.
fn create(path: &Path, mode: u32) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode & 0o777);
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path)
}

fn copy(content: &mut dyn Read, file: &Path, mode: u32, exists: bool) -> io::Result<()> {
    // The lock keeps Ctrl-C from missing a file that was just created.
    let mut unfinished = unfinished();
    // The old file stays until the new one is complete.
    let (mut output, temporary) = if exists {
        let (output, path) = temporary(file, |path| create(path, mode))?.into_parts();
        (output, Some(path))
    } else {
        (create(file, mode)?, None)
    };
    let path = temporary.as_deref().unwrap_or(file);
    unfinished.file = Some(path.to_owned());
    drop(unfinished);
    let copied = io::copy(content, &mut output);
    drop(output);
    let mut unfinished = crate::cleanup::unfinished();
    unfinished.file = None;
    let done = copied.and_then(|_| if exists { rename(path, file) } else { Ok(()) });
    if done.is_err() {
        let _ = fs::remove_file(path);
    }
    done
}

fn link(first: &Path, file: &Path, exists: bool) -> io::Result<()> {
    if !exists {
        return fs::hard_link(first, file);
    }
    let link = temporary(file, |path| fs::hard_link(first, path))?;
    rename(link.path(), file)
}

/// Makes something next to `file`. It is deleted when the result is dropped, unless it was renamed.
fn temporary<R>(
    file: &Path,
    make: impl FnMut(&Path) -> io::Result<R>,
) -> io::Result<tempfile::NamedTempFile<R>> {
    Builder::new().prefix(".drillcore-").make_in(file.parent().unwrap_or(file), make)
}

/// Replaces `file`. `tempfile` could do this too, but not with long paths on Windows.
fn rename(new: &Path, file: &Path) -> io::Result<()> {
    #[cfg(windows)]
    if let Ok(found) = fs::symlink_metadata(file) {
        let mut permissions = found.permissions();
        if permissions.readonly() && !found.is_symlink() {
            // On Windows this is one attribute of the file, which would keep it from being replaced.
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(file, permissions)?;
        }
    }
    fs::rename(new, file)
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
        let read = || fs::read_to_string(dest.path().join("d/x")).unwrap();
        write(&mut Target::new(dest.path(), false), &["d/x"], &b"one"[..]).unwrap();
        let mut target = Target::new(dest.path(), false);
        assert!(write(&mut target, &["d/x"], &b"two"[..]).unwrap_err().contains("exists"));
        assert_eq!((read().as_str(), target.existing), ("one", 1));
        let mut target = Target::new(dest.path(), true);
        write(&mut target, &["d/x"], &b"three"[..]).unwrap();
        assert_eq!(read(), "three");
        assert!(write(&mut target, &["d"], &b""[..]).is_err());
        assert!(write(&mut target, &["d/x/y"], &b""[..]).is_err());
        assert!(write(&mut target, &["d/x"], &b""[..]).unwrap_err().contains("same name for two files"));
    }

    fn write(target: &mut Target, paths: &[&str], mut content: impl Read) -> Result<usize, String> {
        let paths: Vec<_> = paths.iter().map(|p| (p.to_string(), 0o4755)).collect();
        let mut outcome = Outcome::default();
        target.files(&paths, "", &mut content, &mut outcome);
        let failed: Vec<_> = outcome.failed.iter().map(|e| format!("{e:#}\n")).collect();
        if failed.is_empty() { Ok(outcome.files) } else { Err(failed.concat()) }
    }

    #[test]
    fn a_file_is_complete_or_not_there() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("broken"))
            }
        }
        let dest = tempfile::tempdir().unwrap();
        write(&mut Target::new(dest.path(), true), &["a"], &b"old"[..]).unwrap();
        let half = (&b"half"[..]).chain(Broken);
        let error = write(&mut Target::new(dest.path(), true), &["a", "b"], half).unwrap_err();
        assert!(error.contains("/a: cannot write") && error.contains("/b: the content"), "{error}");
        let files: Vec<_> = fs::read_dir(dest.path()).unwrap().map(|f| f.unwrap().file_name()).collect();
        assert_eq!(files, ["a"]);
        assert_eq!(fs::read(dest.path().join("a")).unwrap(), b"old");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn names_that_differ_only_in_case_can_be_replaced() {
        let dest = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let mut target = Target::new(dest.path(), true);
            assert_eq!(write(&mut target, &["a"], &b"1"[..]), Ok(1));
            assert_eq!(write(&mut target, &["A"], &b"2"[..]), Ok(1));
        }
        assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 2);
    }

    #[test]
    fn long_paths_and_read_only_files_are_no_problem() {
        let dest = tempfile::tempdir().unwrap();
        let long = format!("{}x", "node_modules_with_a_long_name/".repeat(12));
        for text in ["1", "2"] {
            let mut target = Target::new(dest.path(), true);
            assert_eq!(write(&mut target, &[&long, "y"], text.as_bytes()), Ok(2));
            for path in [&*long, "y"] {
                let file = dest.path().join(path);
                assert_eq!(fs::read_to_string(&file).unwrap(), text);
                let mut permissions = fs::metadata(&file).unwrap().permissions();
                permissions.set_readonly(true);
                fs::set_permissions(&file, permissions).unwrap();
            }
        }
        // Otherwise Windows could not delete the directory.
        write(&mut Target::new(dest.path(), true), &[&long, "y"], &b""[..]).unwrap();
    }

    #[test]
    fn hard_links_share_the_content() {
        let dest = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            assert_eq!(write(&mut Target::new(dest.path(), true), &["a", "d/b"], &b"1"[..]), Ok(2));
        }
        fs::write(dest.path().join("a"), "2").unwrap();
        assert_eq!(fs::read_to_string(dest.path().join("d/b")).unwrap(), "2");
        assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn links_below_the_destination_are_not_followed() {
        let (dest, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(outside.path().join("x"), "safe").unwrap();
        std::os::unix::fs::symlink(outside.path(), dest.path().join("dir")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("x"), dest.path().join("x")).unwrap();
        let mut target = Target::new(dest.path(), true);
        assert!(write(&mut target, &["dir/x"], &b"bad"[..]).is_err());
        write(&mut target, &["x"], &b"new"[..]).unwrap();
        assert_eq!(fs::read_to_string(outside.path().join("x")).unwrap(), "safe");
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &fs::metadata(dest.path().join("x")).unwrap().permissions(),
        );
        assert_eq!(mode & 0o7000, 0);
    }
}
