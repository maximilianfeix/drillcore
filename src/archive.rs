//! Opens `docker save` archives, OCI archives and OCI layout directories.

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde::{Deserialize, de::DeserializeOwned};

use crate::{decode, tarball::Tarball};

/// Manifests and configs are small. The limit keeps a hostile archive from filling memory.
const MAX_JSON: u64 = 16 << 20;
const MAX_INDEX_DEPTH: usize = 4;
/// Manifests and indexes that are read. They can point to each other's data and so multiply the work.
const MAX_MANIFESTS: usize = 1000;
/// Entries in all indexes, including those for platforms that were not exported.
const MAX_DESCRIPTORS: usize = 10_000;
/// Size of all indexes, manifests and configs that are read to list the images.
const MAX_TEXT: u64 = 64 << 20;
const MAX_NAME: usize = 4096;
/// Docker allows 127.
const MAX_LAYERS: usize = 1000;
/// Rough memory for the file lists of all layers, enough for several million files.
const MAX_METADATA: u64 = 4 << 30;
/// Real archives shrink to a half or a third when compressed.
const MAX_EXPANSION: u64 = 200;
/// Up to this size any expansion is fine.
const MIN_EXPANDED: u64 = 8 << 30;

/// Which image to read when an archive holds more than one.
#[derive(Debug, Default, Clone)]
pub struct Selection {
    /// `os/arch` or `os/arch/variant`
    pub platform: Option<String>,
    /// Name as stored in the archive, for example `nginx:latest`
    pub name: Option<String>,
}

#[derive(Debug)]
pub struct Image {
    pub name: Option<String>,
    pub platform: String,
    pub layers: Vec<Layer>,
    source: Source,
}

#[derive(Debug)]
pub struct Layer {
    /// The build instruction that created the layer, or an empty string if the image does not say.
    pub command: String,
    /// Size in the archive, usually compressed.
    pub stored_size: u64,
    /// Every tar entry in order, including whiteouts, so that an index identifies its content.
    pub entries: Vec<Entry>,
    blob: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Hardlink,
    Other,
}

#[derive(Debug, Clone)]
pub struct Entry {
    /// Relative path without leading `./`. Bytes that are not UTF-8 are replaced.
    pub path: Box<str>,
    pub kind: Kind,
    pub size: u64,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub mtime: u64,
    /// Target as written for a symbolic link, path in the image for a hard link
    pub link: Option<Box<str>>,
}

impl Image {
    /// Reads the layer once and calls `read` with the index and the content of each wanted entry.
    /// Reading the content of a sparse file fails, and everything fails once `cancel` is set.
    pub fn read_entries(
        &self,
        layer: usize,
        wanted: &BTreeSet<usize>,
        cancel: &AtomicBool,
        mut read: impl FnMut(usize, &mut dyn Read) -> Result<()>,
    ) -> Result<()> {
        let Some(&last) = wanted.last() else { return Ok(()) };
        (|| {
            let blob = &self.layers.get(layer).context("there is no such layer")?.blob;
            let mut tarball =
                Tarball::new(Box::new(Cancellable { source: self.source.layer(blob)?, cancel })
                    as Box<dyn Read + Send>);
            for index in 0..=last {
                let header = tarball.next_entry()?.context("an entry is missing")?;
                if wanted.contains(&index) {
                    if header.sparse {
                        read(index, &mut Unsupported)?;
                    } else {
                        read(index, &mut tarball.content())?;
                    }
                }
            }
            anyhow::Ok(())
        })()
        .with_context(|| format!("cannot read from layer {}", layer + 1))
    }
}

/// Reads the image at `path` and the file list of every layer.
pub fn open(path: &Path, selection: &Selection) -> Result<Image> {
    let source = if path.is_dir() {
        path.canonicalize().map(Source::Dir).map_err(Into::into)
    } else {
        SharedFile::open(path).map_err(Into::into).and_then(Source::archive)
    };
    load(source.with_context(|| format!("cannot open {}", path.display()))?, selection)
}

/// Like `open` for an archive that is open already.
pub fn open_file(file: SharedFile, selection: &Selection) -> Result<Image> {
    load(Source::archive(file)?, selection)
}

fn load(source: Source, selection: &Selection) -> Result<Image> {
    let chosen = choose(source.candidates()?, selection)?;
    ensure!(chosen.layers.len() <= MAX_LAYERS, "the image has more than {MAX_LAYERS} layers");
    let commands =
        source.json::<Config>(&chosen.config, &mut { MAX_JSON })?.layer_commands(chosen.layers.len());
    let metadata = AtomicU64::new(0);
    let layers = chosen
        .layers
        .into_par_iter()
        .zip(commands)
        .enumerate()
        .map(|(i, ((blob, expected), command))| {
            let read = || {
                let stored_size = source.size(&blob)?;
                ensure!(
                    expected.is_none_or(|size| size == stored_size),
                    "it has {stored_size} bytes instead of {}",
                    expected.unwrap_or_default()
                );
                Ok((stored_size, list_entries(Tarball::new(source.layer(&blob)?), &metadata)?))
            };
            let (stored_size, entries) =
                read().with_context(|| format!("cannot read layer {} ({blob})", i + 1))?;
            Ok(Layer { command, stored_size, entries, blob })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Image { name: chosen.names.into_iter().next(), platform: chosen.platform, layers, source })
}

fn list_entries(mut layer: Tarball<Box<dyn Read + Send + '_>>, metadata: &AtomicU64) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    while let Some(header) = layer.next_entry()? {
        let path = normalize(&String::from_utf8_lossy(&header.path));
        let link = String::from_utf8_lossy(&header.link);
        // Each new directory in a path costs memory later, even if the layer does not list it.
        let previous = entries.last().map_or("", |e: &Entry| &e.path);
        let shared = path.bytes().zip(previous.bytes()).take_while(|(a, b)| a == b).count();
        let new = path.bytes().skip(shared).chain(link.bytes());
        let nodes = 2 + new.filter(|&b| b == b'/').count();
        let cost = (nodes * 256 + path.len() + link.len()) as u64;
        ensure!(
            metadata.fetch_add(cost, Ordering::Relaxed) < MAX_METADATA,
            "the file lists of the image need too much memory"
        );
        entries.push(Entry {
            path: path.into(),
            kind: header.kind,
            size: if header.kind == Kind::File { header.size } else { 0 },
            mode: header.mode,
            uid: header.uid,
            gid: header.gid,
            mtime: header.mtime,
            link: match header.kind {
                Kind::Hardlink => Some(normalize(&link).into()),
                Kind::Symlink => Some(link.into()),
                _ => None,
            },
        });
    }
    layer.finish()?;
    Ok(entries)
}

/// The path from the root of the image, without a leading slash. `./usr//lib/../bin/` becomes `usr/bin`.
/// Paths cannot lead out of the root.
pub fn normalize(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

#[derive(Debug)]
enum Source {
    Tar {
        file: SharedFile,
        blobs: HashMap<String, Blob>,
    },
    /// The path has no links in it.
    Dir(PathBuf),
}

#[derive(Debug, Clone, Copy)]
struct Blob {
    offset: u64,
    size: u64,
}

/// A file that several threads can read at the same time.
#[derive(Debug)]
pub struct SharedFile {
    file: Arc<File>,
    /// Windows lets only one thread at a time use an open file, so each one opens it again.
    #[cfg(windows)]
    path: PathBuf,
}

impl SharedFile {
    fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: Arc::new(File::open(path)?),
            #[cfg(windows)]
            path: path.to_owned(),
        })
    }

    /// An empty file that only the user can read. The system deletes it when the program ends, whatever
    /// the reason. On Windows the rights of the temporary directory decide who can read it.
    #[cfg(unix)]
    pub fn temporary() -> io::Result<Self> {
        Ok(Self { file: Arc::new(tempfile::tempfile()?) })
    }

    #[cfg(windows)]
    pub fn temporary() -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        // The file is opened again by its path, so nobody else may change or replace it.
        const FILE_SHARE_READ: u32 = 1;
        let mut options = File::options();
        options
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
        let file = tempfile::Builder::new().prefix("drillcore-").make(|path| options.open(path))?;
        let (file, path) = file.into_parts();
        Ok(Self { file: Arc::new(file), path: path.keep()? })
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    fn part(&self, offset: u64, left: u64) -> io::Result<Part> {
        #[cfg(unix)]
        let file = self.file.clone();
        #[cfg(windows)]
        let file = Arc::new(File::open(&self.path)?);
        Ok(Part { file, offset, left })
    }

    fn whole(&self) -> io::Result<Part> {
        self.part(0, self.file.metadata()?.len())
    }
}

/// Part of a file with a position of its own.
struct Part {
    file: Arc<File>,
    offset: u64,
    left: u64,
}

impl Read for Part {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let wanted = usize::try_from(self.left).unwrap_or(usize::MAX).min(buffer.len());
        let buffer = &mut buffer[..wanted];
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(&*self.file, buffer, self.offset)?;
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(&*self.file, buffer, self.offset)?;
        self.offset += read as u64;
        self.left -= read as u64;
        Ok(read)
    }
}

impl Seek for Part {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        // The tar reader only skips forward.
        let SeekFrom::Current(distance) = to else { return Err(io::ErrorKind::Unsupported.into()) };
        let offset = self.offset.checked_add_signed(distance).ok_or(io::ErrorKind::InvalidInput)?;
        self.left = self.left.saturating_add(self.offset).saturating_sub(offset);
        self.offset = offset;
        Ok(offset)
    }
}

struct Cancellable<'a> {
    source: Box<dyn Read + Send + 'a>,
    cancel: &'a AtomicBool,
}

impl Read for Cancellable<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        self.source.read(buffer)
    }
}

struct Unsupported;

impl Read for Unsupported {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "reading sparse files is not supported"))
    }
}

impl Source {
    fn archive(file: SharedFile) -> Result<Self> {
        let mut magic = Vec::new();
        file.whole()?.take(4).read_to_end(&mut magic)?;
        if !decode::is_compressed(&magic) {
            return Self::index_tar(file);
        }
        let decoded = || decode::decoder(BufReader::new(file.whole()?));
        // Most wrong files are noticed here, before anything is written.
        Tarball::new(decoded()?).next_entry().context("not a tar archive")?;
        // Blobs are read by offset and in parallel, which needs an uncompressed file.
        let plain = SharedFile::temporary()?;
        let limit = expansion_limit(file.file().metadata()?.len());
        let written = io::copy(&mut decoded()?.take(limit), &mut plain.file())?;
        ensure!(written < limit, "the archive expands to more than {MAX_EXPANSION} times its size");
        Self::index_tar(plain)
    }

    fn index_tar(file: SharedFile) -> Result<Self> {
        let length = file.file().metadata()?.len();
        let (mut blobs, mut links) = (HashMap::new(), Vec::new());
        let mut tarball = Tarball::new(BufReader::new(file.whole()?));
        let mut first = true;
        while let Some(header) = tarball
            .next_entry()
            .with_context(|| if first { "not a tar archive" } else { "the archive is damaged" })?
        {
            first = false;
            let name = normalize(&String::from_utf8_lossy(&header.path));
            let link = String::from_utf8_lossy(&header.link);
            let target = match header.kind {
                Kind::Hardlink => normalize(&link),
                // Older Docker versions store a repeated layer as a link to the first copy.
                Kind::Symlink => normalize(&format!("{name}/../{link}")),
                Kind::File if !header.sparse => {
                    let blob = Blob { offset: header.offset, size: header.stored };
                    ensure!(
                        blob.offset.checked_add(blob.size).is_some_and(|end| end <= length),
                        "the archive is cut off inside {name}"
                    );
                    blobs.insert(name, blob);
                    continue;
                }
                _ => continue,
            };
            links.push((name, target));
        }
        for (name, target) in links {
            if let Some(&blob) = blobs.get(&target) {
                blobs.insert(name, blob);
            }
        }
        Ok(Self::Tar { file, blobs })
    }

    fn blob(&self, name: &str) -> Result<BufReader<Part>> {
        let part = match self {
            Self::Dir(root) => {
                // Names and links in the layout must not lead to other files of the user.
                // A name such as `//server/share` must be refused before the system looks for it.
                ensure!(is_plain(name), "invalid name {name:?}");
                let path = root.join(name).canonicalize().with_context(|| format!("{name} is missing"))?;
                ensure!(path.starts_with(root) && path.is_file(), "{name} is not a file in the layout");
                SharedFile::open(&path)?.whole()?
            }
            Self::Tar { file, blobs } => {
                let blob = blobs.get(name).with_context(|| format!("{name} is missing"))?;
                file.part(blob.offset, blob.size)?
            }
        };
        Ok(BufReader::with_capacity(256 << 10, part))
    }

    fn size(&self, name: &str) -> Result<u64> {
        Ok(self.blob(name)?.get_ref().left)
    }

    fn layer(&self, name: &str) -> Result<Box<dyn Read + Send + '_>> {
        Ok(decode::decoder(self.blob(name)?)?)
    }

    /// Reads a JSON file and subtracts its size from `left`.
    fn json<T: DeserializeOwned>(&self, name: &str, left: &mut u64) -> Result<T> {
        let limit = MAX_JSON.min(*left);
        let mut text = Vec::new();
        self.blob(name)?.take(limit + 1).read_to_end(&mut text)?;
        ensure!(text.len() as u64 <= limit, "{name} is too large");
        *left -= text.len() as u64;
        serde_json::from_slice(&text).with_context(|| format!("{name} is not valid"))
    }

    fn has(&self, name: &str) -> bool {
        match self {
            Self::Dir(root) => is_plain(name) && root.join(name).is_file(),
            Self::Tar { blobs, .. } => blobs.contains_key(name),
        }
    }

    fn platform(&self, config: &str, left: &mut u64) -> Result<String> {
        let platform = self.json::<Config>(config, left)?.platform();
        ensure!(platform.len() <= MAX_NAME, "{config} has a platform that is too long");
        Ok(platform)
    }

    fn candidates(&self) -> Result<Vec<Candidate>> {
        let mut found = Vec::new();
        let mut budget = Budget { descriptors: MAX_DESCRIPTORS, manifests: MAX_MANIFESTS, text: MAX_TEXT };
        if self.has("index.json") {
            self.walk(self.json("index.json", &mut budget.text)?, None, 0, &mut budget, &mut found)?;
        }
        if found.is_empty() && self.has("manifest.json") {
            let images: Vec<DockerManifest> = self.json("manifest.json", &mut budget.text)?;
            ensure!(images.len() <= MAX_MANIFESTS, "the archive has more than {MAX_MANIFESTS} images");
            let mut platforms = HashMap::new();
            for image in images {
                let config = normalize(&image.config);
                if !platforms.contains_key(&config) {
                    platforms.insert(config.clone(), self.platform(&config, &mut budget.text)?);
                }
                found.push(Candidate {
                    names: image.repo_tags.unwrap_or_default(),
                    platform: platforms[&config].clone(),
                    layers: image.layers.iter().map(|l| (normalize(l), None)).collect(),
                    config,
                    manifest: String::new(),
                });
            }
        }
        ensure!(!found.is_empty(), "no container image found, expected a `docker save` or OCI archive");
        Ok(found)
    }

    fn walk(
        &self,
        index: Index,
        name: Option<&str>,
        depth: usize,
        budget: &mut Budget,
        found: &mut Vec<Candidate>,
    ) -> Result<()> {
        ensure!(depth < MAX_INDEX_DEPTH, "image indexes are nested too deeply");
        for descriptor in index.manifests {
            ensure!(budget.descriptors > 0, "the archive lists more than {MAX_DESCRIPTORS} images");
            budget.descriptors -= 1;
            let blob = blob_path(&descriptor.digest)?;
            let attestation = descriptor.annotations.contains_key("vnd.docker.reference.type");
            // Engines list every platform but export only those they have.
            if attestation || !self.has(&blob) {
                continue;
            }
            let own_name = ["io.containerd.image.name", "org.opencontainers.image.ref.name"]
                .iter()
                .find_map(|key| descriptor.annotations.get(*key));
            let name = own_name.map(|n| short(n)).or(name);
            ensure!(name.is_none_or(|n| n.len() <= MAX_NAME), "an image name is too long");
            // An image with several tags is listed once for each.
            if let Some(known) = found.iter_mut().find(|c| c.manifest == blob) {
                if let Some(name) = name.filter(|name| !known.names.iter().any(|n| n == name)) {
                    known.names.push(name.to_owned());
                }
                continue;
            }
            ensure!(budget.manifests > 0, "the archive has more than {MAX_MANIFESTS} images");
            budget.manifests -= 1;
            match self.json::<IndexOrManifest>(&blob, &mut budget.text)? {
                IndexOrManifest::Index(inner) => self.walk(inner, name, depth + 1, budget, found)?,
                IndexOrManifest::Manifest(manifest) => {
                    let config = blob_path(&manifest.config.digest)?;
                    let layers = manifest.layers.iter().map(|l| Ok((blob_path(&l.digest)?, l.size)));
                    found.push(Candidate {
                        names: name.map(str::to_owned).into_iter().collect(),
                        platform: self.platform(&config, &mut budget.text)?,
                        layers: layers.collect::<Result<_>>()?,
                        config,
                        manifest: blob,
                    });
                }
            }
        }
        Ok(())
    }
}

/// What may still be read while the images are listed.
struct Budget {
    descriptors: usize,
    manifests: usize,
    text: u64,
}

/// Whether joining `name` to a directory gives a path in that directory.
fn is_plain(name: &str) -> bool {
    !name.contains(['\\', ':']) && Path::new(name).components().all(|c| matches!(c, Component::Normal(_)))
}

fn expansion_limit(compressed: u64) -> u64 {
    compressed.saturating_mul(MAX_EXPANSION).max(MIN_EXPANDED)
}

/// The name as Docker shows it, without the default registry.
fn short(name: &str) -> &str {
    let name = name.strip_prefix("docker.io/").unwrap_or(name);
    name.strip_prefix("library/").unwrap_or(name)
}

fn blob_path(digest: &str) -> Result<String> {
    match digest.split_once(':') {
        Some((algorithm, hash))
            if !algorithm.is_empty()
                && !hash.is_empty()
                && algorithm.bytes().chain(hash.bytes()).all(|b| b.is_ascii_alphanumeric()) =>
        {
            Ok(format!("blobs/{algorithm}/{hash}"))
        }
        _ => bail!("invalid digest {digest:?}"),
    }
}

struct Candidate {
    names: Vec<String>,
    platform: String,
    /// Path and expected size
    layers: Vec<(String, Option<u64>)>,
    /// Path of the config
    config: String,
    /// Path of the manifest, or empty if the archive has the older layout
    manifest: String,
}

impl fmt::Display for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let names = if self.names.is_empty() { "unnamed" } else { &self.names.join(", ") };
        write!(f, "{names} ({})", self.platform)
    }
}

fn choose(mut candidates: Vec<Candidate>, selection: &Selection) -> Result<Candidate> {
    let mut all: Vec<String> = candidates.iter().take(20).map(ToString::to_string).collect();
    if candidates.len() > all.len() {
        all.push(format!("and {} more", candidates.len() - all.len()));
    }
    let all = all.join(", ");
    let matches =
        |c: &Candidate, wanted: &str| c.platform == wanted || c.platform.starts_with(&format!("{wanted}/"));
    if let Some(name) = &selection.name {
        candidates.retain_mut(|c| {
            c.names.retain(|n| short(n) == short(name));
            !c.names.is_empty()
        });
    }
    if let Some(platform) = &selection.platform {
        candidates.retain(|c| matches(c, platform));
    } else if candidates.len() > 1 {
        let native = format!("linux/{}", native_arch());
        if candidates.iter().filter(|c| matches(c, &native)).count() == 1 {
            candidates.retain(|c| matches(c, &native));
        }
    }
    match candidates.len() {
        1 => Ok(candidates.remove(0)),
        0 => bail!("no matching image, the archive contains: {all}"),
        _ => bail!("the archive contains several images, choose with --image or --platform: {all}"),
    }
}

fn native_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IndexOrManifest {
    Index(Index),
    Manifest(Manifest),
}

#[derive(Deserialize)]
struct Index {
    manifests: Vec<Descriptor>,
}

#[derive(Deserialize)]
struct Manifest {
    config: Descriptor,
    layers: Vec<Descriptor>,
}

#[derive(Deserialize)]
struct Descriptor {
    digest: String,
    size: Option<u64>,
    #[serde(default)]
    annotations: HashMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerManifest {
    config: String,
    repo_tags: Option<Vec<String>>,
    layers: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Config {
    os: String,
    architecture: String,
    variant: String,
    history: Vec<History>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct History {
    created_by: String,
    comment: String,
    empty_layer: bool,
}

impl Config {
    fn platform(&self) -> String {
        let parts = [&self.os, &self.architecture, &self.variant];
        let known: Vec<_> = parts.into_iter().filter(|p| !p.is_empty()).map(String::as_str).collect();
        if known.is_empty() { "unknown".into() } else { known.join("/") }
    }

    /// One command per layer. History is optional and can be shorter or longer than the layer list.
    fn layer_commands(&self, layers: usize) -> Vec<String> {
        let mut commands: Vec<_> = self
            .history
            .iter()
            .filter(|h| !h.empty_layer)
            .map(|h| tidy(if h.created_by.is_empty() { &h.comment } else { &h.created_by }))
            .collect();
        commands.resize(layers, String::new());
        commands
    }
}

/// Removes the wrapping that builders add around the Dockerfile instruction.
fn tidy(command: &str) -> String {
    let command = command.trim().trim_end_matches("# buildkit").trim_end();
    if let Some((_, instruction)) = command.split_once("#(nop)") {
        return instruction.trim().to_owned();
    }
    let run = command.strip_prefix("RUN ").unwrap_or(command);
    // Build arguments are recorded as `|2 A=1 B=2 /bin/sh -c ...`.
    match run.split_once("/bin/sh -c ") {
        Some((before, script)) if before.is_empty() || before.starts_with('|') => {
            format!("RUN {}", script.trim())
        }
        _ => command.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_lose_builder_noise() {
        for (raw, clean) in [
            ("/bin/sh -c #(nop) ADD file:1f in / ", "ADD file:1f in /"),
            ("RUN /bin/sh -c apt-get update # buildkit", "RUN apt-get update"),
            ("|1 V=2 /bin/sh -c make", "RUN make"),
            ("COPY . /app # buildkit", "COPY . /app"),
            ("bazel build ...", "bazel build ..."),
        ] {
            assert_eq!(tidy(raw), clean);
        }
    }

    #[test]
    fn digests_cannot_leave_the_blob_directory() {
        assert_eq!(blob_path("sha256:ab12").unwrap(), "blobs/sha256/ab12");
        for bad in ["sha256:../../x", "../x:1", "sha256", "sha256:", ":ab", "sha256:a\\b"] {
            assert!(blob_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_in_a_layout_cannot_leave_it() {
        assert!(is_plain("blobs/sha256/ab"));
        for bad in ["../x", "/x", "//server/share/x", "\\\\server\\share", "C:x", "a/../../x"] {
            assert!(!is_plain(bad), "{bad}");
        }
    }

    #[test]
    fn small_archives_may_expand_a_lot() {
        assert_eq!(expansion_limit(65_000), 8 << 30);
        assert_eq!(expansion_limit(1 << 30), 200 << 30);
    }

    #[test]
    fn paths_stay_inside_the_image() {
        for (raw, clean) in [("./usr//bin/", "usr/bin"), ("/a/../b", "b"), ("../../x", "x"), ("./", "")] {
            assert_eq!(normalize(raw), clean);
        }
    }

    #[cfg(windows)]
    #[test]
    fn nobody_can_change_or_replace_a_temporary_file() {
        let shared = SharedFile::temporary().unwrap();
        let path = shared.path.clone();
        io::Write::write_all(&mut shared.file(), b"data").unwrap();
        assert!(File::options().write(true).open(&path).is_err());
        assert!(std::fs::rename(&path, path.with_extension("old")).is_err());
        assert!(std::fs::remove_file(&path).is_err());
        let mut read = String::new();
        shared.whole().unwrap().read_to_string(&mut read).unwrap();
        assert_eq!(read, "data");
        drop(shared);
        assert!(!path.exists());
    }
}
