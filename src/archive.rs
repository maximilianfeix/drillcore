//! Opens `docker save` archives, OCI archives and OCI layout directories.

use std::{
    collections::HashMap,
    fmt,
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde::{Deserialize, de::DeserializeOwned};

use crate::decode;

/// Manifests and configs are small. The limit keeps a hostile archive from filling memory.
const MAX_JSON: u64 = 16 << 20;
const MAX_INDEX_DEPTH: usize = 4;
/// Above this the archive is treated as hostile. The largest images have a few million files.
const MAX_ENTRIES: usize = 20_000_000;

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
    pub link: Option<Box<str>>,
}

impl Image {
    /// Calls `read` with the content of one entry of a layer.
    pub fn read_entry<T>(
        &self,
        layer: usize,
        entry: usize,
        read: impl FnOnce(&mut dyn Read) -> io::Result<T>,
    ) -> Result<T> {
        let found: Result<T> = (|| {
            let mut tar = tar::Archive::new(self.source.layer(&self.layers[layer].blob)?);
            let mut entry = tar.entries()?.nth(entry).context("the entry is missing")??;
            Ok(read(&mut entry)?)
        })();
        found.with_context(|| format!("cannot read from layer {}", layer + 1))
    }
}

/// Reads the image at `path` and the file list of every layer.
pub fn open(path: &Path, selection: &Selection) -> Result<Image> {
    let source = Source::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let chosen = choose(source.candidates()?, selection)?;
    let commands = chosen.config.layer_commands(chosen.layers.len());
    let layers = chosen
        .layers
        .into_par_iter()
        .zip(commands)
        .enumerate()
        .map(|(i, (blob, command))| {
            let entries = source
                .layer(&blob)
                .and_then(read_entries)
                .with_context(|| format!("cannot read layer {} ({blob})", i + 1))?;
            Ok(Layer { command, stored_size: source.size(&blob)?, entries, blob })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Image { name: chosen.name, platform: chosen.platform, layers, source })
}

fn read_entries(layer: Box<dyn Read + Send + '_>) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in tar::Archive::new(layer).entries()? {
        let entry = entry?;
        let header = entry.header();
        let kind = match header.entry_type() {
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse => Kind::File,
            tar::EntryType::Directory => Kind::Dir,
            tar::EntryType::Symlink => Kind::Symlink,
            tar::EntryType::Link => Kind::Hardlink,
            _ => Kind::Other,
        };
        ensure!(entries.len() < MAX_ENTRIES, "more than {MAX_ENTRIES} entries");
        entries.push(Entry {
            path: normalize(&String::from_utf8_lossy(&entry.path_bytes())).into(),
            kind,
            size: if kind == Kind::File { entry.size() } else { 0 },
            mode: header.mode().unwrap_or(0) & 0o7777,
            uid: header.uid().unwrap_or(0),
            gid: header.gid().unwrap_or(0),
            mtime: header.mtime().unwrap_or(0),
            link: entry.link_name_bytes().map(|l| String::from_utf8_lossy(&l).into()),
        });
    }
    Ok(entries)
}

/// `./usr//bin/` and `/usr/bin` both become `usr/bin`.
pub fn normalize(path: &str) -> String {
    let parts: Vec<_> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    parts.join("/")
}

#[derive(Debug)]
enum Source {
    Tar { file: PathBuf, blobs: HashMap<String, Blob>, _unpacked: Option<tempfile::TempPath> },
    Dir(PathBuf),
}

#[derive(Debug, Clone, Copy)]
struct Blob {
    offset: u64,
    size: u64,
}

impl Source {
    fn open(path: &Path) -> Result<Self> {
        if path.is_dir() {
            return Ok(Self::Dir(path.to_owned()));
        }
        let mut magic = Vec::new();
        File::open(path)?.take(4).read_to_end(&mut magic)?;
        if !decode::is_compressed(&magic) {
            return Self::index_tar(path.to_owned(), None);
        }
        // Blobs are read by offset and in parallel, which needs an uncompressed file.
        let mut plain = tempfile::NamedTempFile::with_prefix("drillcore-")?;
        io::copy(&mut decode::decoder(BufReader::new(File::open(path)?))?, &mut plain)?;
        let unpacked = plain.into_temp_path();
        Self::index_tar(unpacked.to_path_buf(), Some(unpacked))
    }

    fn index_tar(path: PathBuf, unpacked: Option<tempfile::TempPath>) -> Result<Self> {
        let file = File::open(&path)?;
        let length = file.metadata()?.len();
        let (mut blobs, mut links) = (HashMap::new(), Vec::new());
        for entry in tar::Archive::new(file).entries_with_seek().context("not a tar archive")? {
            let entry = entry.context("not a complete tar archive")?;
            let name = normalize(&String::from_utf8_lossy(&entry.path_bytes()));
            if let Some(target) = entry.link_name_bytes() {
                let target = String::from_utf8_lossy(&target).into_owned();
                links.push((name, target, entry.header().entry_type()));
                continue;
            }
            let blob = Blob { offset: entry.raw_file_position(), size: entry.size() };
            ensure!(
                blob.offset.checked_add(blob.size).is_some_and(|end| end <= length),
                "the archive is cut off inside {name}"
            );
            blobs.insert(name, blob);
        }
        // Older Docker versions store a repeated layer as a link to the first copy.
        for (name, target, kind) in links {
            let target = if kind.is_symlink() { resolve(&name, &target) } else { normalize(&target) };
            if let Some(&blob) = blobs.get(&target) {
                blobs.insert(name, blob);
            }
        }
        Ok(Self::Tar { file: path, blobs, _unpacked: unpacked })
    }

    fn blob(&self, name: &str) -> Result<BufReader<io::Take<File>>> {
        let (file, size) = match self {
            Self::Dir(root) => {
                let relative = Path::new(name);
                ensure!(
                    relative.components().all(|c| matches!(c, Component::Normal(_))),
                    "invalid blob name {name:?}"
                );
                let file = File::open(root.join(relative)).with_context(|| format!("{name} is missing"))?;
                let size = file.metadata()?.len();
                (file, size)
            }
            Self::Tar { file, blobs, .. } => {
                let blob = blobs.get(name).with_context(|| format!("{name} is missing"))?;
                let mut file = File::open(file)?;
                file.seek(SeekFrom::Start(blob.offset))?;
                (file, blob.size)
            }
        };
        Ok(BufReader::with_capacity(256 << 10, file.take(size)))
    }

    fn size(&self, name: &str) -> Result<u64> {
        Ok(self.blob(name)?.get_ref().limit())
    }

    fn layer(&self, name: &str) -> Result<Box<dyn Read + Send + '_>> {
        Ok(decode::decoder(self.blob(name)?)?)
    }

    fn json<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let mut text = Vec::new();
        self.blob(name)?.take(MAX_JSON).read_to_end(&mut text)?;
        serde_json::from_slice(&text).with_context(|| format!("{name} is not valid"))
    }

    fn has(&self, name: &str) -> bool {
        match self {
            Self::Dir(root) => root.join(name).is_file(),
            Self::Tar { blobs, .. } => blobs.contains_key(name),
        }
    }

    fn candidates(&self) -> Result<Vec<Candidate>> {
        let mut found = Vec::new();
        if self.has("index.json") {
            let index: Index = self.json("index.json")?;
            self.walk(index, None, 0, &mut found)?;
        }
        if found.is_empty() && self.has("manifest.json") {
            for image in self.json::<Vec<DockerManifest>>("manifest.json")? {
                let config: Config = self.json(&normalize(&image.config))?;
                found.push(Candidate {
                    name: image.repo_tags.unwrap_or_default().into_iter().next(),
                    platform: config.platform(),
                    layers: image.layers.iter().map(|l| normalize(l)).collect(),
                    config,
                });
            }
        }
        ensure!(!found.is_empty(), "no container image found, expected a `docker save` or OCI archive");
        Ok(found)
    }

    fn walk(&self, index: Index, name: Option<&str>, depth: usize, found: &mut Vec<Candidate>) -> Result<()> {
        ensure!(depth < MAX_INDEX_DEPTH, "image indexes are nested too deeply");
        for descriptor in index.manifests {
            let blob = blob_path(&descriptor.digest)?;
            let attestation = descriptor.annotations.contains_key("vnd.docker.reference.type");
            // Engines list every platform but export only those they have.
            if attestation || !self.has(&blob) {
                continue;
            }
            let own_name = ["io.containerd.image.name", "org.opencontainers.image.ref.name"]
                .iter()
                .find_map(|key| descriptor.annotations.get(*key));
            let name = own_name.map(String::as_str).or(name);
            match self.json::<IndexOrManifest>(&blob)? {
                IndexOrManifest::Index(inner) => self.walk(inner, name, depth + 1, found)?,
                IndexOrManifest::Manifest(manifest) => {
                    let config: Config = self.json(&blob_path(&manifest.config.digest)?)?;
                    found.push(Candidate {
                        name: name.map(|n| n.strip_prefix("docker.io/library/").unwrap_or(n).to_owned()),
                        platform: config.platform(),
                        layers: manifest
                            .layers
                            .iter()
                            .map(|l| blob_path(&l.digest))
                            .collect::<Result<_>>()?,
                        config,
                    });
                }
            }
        }
        Ok(())
    }
}

/// Resolves a symlink target relative to the directory of `name`.
fn resolve(name: &str, target: &str) -> String {
    let mut parts: Vec<&str> = name.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            _ => parts.push(part),
        }
    }
    parts.join("/")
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
    name: Option<String>,
    platform: String,
    layers: Vec<String>,
    config: Config,
}

impl fmt::Display for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} ({})", self.name.as_deref().unwrap_or("unnamed"), self.platform)
    }
}

fn choose(mut candidates: Vec<Candidate>, selection: &Selection) -> Result<Candidate> {
    let all: Vec<String> = candidates.iter().map(ToString::to_string).collect();
    let all = all.join(", ");
    let matches =
        |c: &Candidate, wanted: &str| c.platform == wanted || c.platform.starts_with(&format!("{wanted}/"));
    if let Some(name) = &selection.name {
        candidates.retain(|c| c.name.as_ref() == Some(name));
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
    fn links_resolve_inside_the_archive() {
        assert_eq!(resolve("abc/layer.tar", "../def/layer.tar"), "def/layer.tar");
        assert_eq!(resolve("layer.tar", "../../x"), "x");
    }
}
