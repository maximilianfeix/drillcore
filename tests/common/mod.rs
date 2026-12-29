//! Builds small image archives in memory.
#![allow(dead_code)]

use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use ruzstd::encoding::{CompressionLevel, compress_to_vec};
use tar::{Builder, EntryType, Header};

pub enum Item<'a> {
    File(&'a str, &'a [u8]),
    Dir(&'a str),
    Symlink(&'a str, &'a str),
    Hardlink(&'a str, &'a str),
    Sparse(&'a str),
}
pub use Item::*;

/// Writes names verbatim, so tests can use paths that `tar::Builder` would refuse.
pub fn tar(items: &[Item]) -> Vec<u8> {
    let mut builder = Builder::new(Vec::new());
    for item in items {
        let (name, kind, data, link) = match *item {
            File(name, data) => (name, EntryType::Regular, data, ""),
            Dir(name) => (name, EntryType::Directory, &b""[..], ""),
            Symlink(name, to) => (name, EntryType::Symlink, &b""[..], to),
            Hardlink(name, to) => (name, EntryType::Link, &b""[..], to),
            Sparse(name) => (name, EntryType::GNUSparse, &b""[..], ""),
        };
        let mut header = Header::new_gnu();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.as_mut_bytes()[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header.set_entry_type(kind);
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, data).unwrap();
    }
    builder.into_inner().unwrap()
}

pub fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

pub fn zstd(data: &[u8]) -> Vec<u8> {
    compress_to_vec(data, CompressionLevel::Fastest)
}

fn config(arch: &str, layers: usize) -> String {
    let history: Vec<_> = (1..=layers).map(|n| format!(r#"{{"created_by":"RUN step {n}"}}"#)).collect();
    format!(r#"{{"os":"linux","architecture":"{arch}","history":[{}]}}"#, history.join(","))
}

/// The layout older Docker versions write.
pub fn docker_archive(layers: &[Vec<u8>]) -> Vec<u8> {
    let config = config("amd64", layers.len());
    let names: Vec<_> = (0..layers.len()).map(|n| format!("{n}/layer.tar")).collect();
    let list: Vec<_> = names.iter().map(|n| format!("{n:?}")).collect();
    let manifest =
        format!(r#"[{{"Config":"config.json","RepoTags":["app:1"],"Layers":[{}]}}]"#, list.join(","));
    let mut items: Vec<_> = names.iter().zip(layers).map(|(n, l)| File(n, l)).collect();
    items.push(File("config.json", config.as_bytes()));
    items.push(File("manifest.json", manifest.as_bytes()));
    tar(&items)
}

/// An OCI layout with one image per architecture behind a nested index, plus an attestation
/// and a platform whose data was not exported, as current Docker versions write it.
pub fn oci_files(arches: &[&str], layers: &[Vec<u8>]) -> Vec<(String, Vec<u8>)> {
    fn add(files: &mut Vec<(String, Vec<u8>)>, data: Vec<u8>) -> String {
        let digest = format!("{:064x}", files.len() + 1);
        files.push((format!("blobs/sha256/{digest}"), data));
        format!("sha256:{digest}")
    }
    let mut files = Vec::new();
    let blobs: Vec<_> = layers
        .iter()
        .map(|l| format!(r#"{{"digest":"{}","size":{}}}"#, add(&mut files, l.clone()), l.len()))
        .collect();
    let mut manifests = Vec::new();
    for arch in arches {
        let config = add(&mut files, config(arch, layers.len()).into_bytes());
        let manifest = format!(r#"{{"config":{{"digest":"{config}"}},"layers":[{}]}}"#, blobs.join(","));
        manifests.push(format!(r#"{{"digest":"{}"}}"#, add(&mut files, manifest.into_bytes())));
    }
    let attestation = add(&mut files, b"{}".to_vec());
    manifests.push(format!(
        r#"{{"digest":"{attestation}","annotations":{{"vnd.docker.reference.type":"attestation-manifest"}}}}"#
    ));
    manifests.push(format!(r#"{{"digest":"sha256:{}"}}"#, "f".repeat(64)));
    let index = add(&mut files, format!(r#"{{"manifests":[{}]}}"#, manifests.join(",")).into_bytes());
    let name = r#""io.containerd.image.name":"docker.io/library/app:1""#;
    let root = format!(r#"{{"manifests":[{{"digest":"{index}","annotations":{{{name}}}}}]}}"#);
    files.push(("index.json".into(), root.into_bytes()));
    files
}

pub fn oci_archive(arches: &[&str], layers: &[Vec<u8>]) -> Vec<u8> {
    let files = oci_files(arches, layers);
    tar(&files.iter().map(|(n, d)| File(n, d)).collect::<Vec<_>>())
}

pub fn write(data: &[u8]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(data).unwrap();
    file
}
