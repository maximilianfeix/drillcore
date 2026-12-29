mod common;

use std::{fs, path::Path};

use common::*;
use drillcore::archive::{Image, Kind, Selection, open};
use proptest::prelude::*;

fn read(data: &[u8]) -> anyhow::Result<Image> {
    open(write(data).path(), &Selection::default())
}

fn platform(name: &str) -> Selection {
    Selection { platform: Some(name.into()), name: None }
}

fn sample() -> Vec<Vec<u8>> {
    let base = tar(&[Dir("./etc/"), File("./etc/motd", b"hello"), Symlink("etc/link", "motd")]);
    let top = tar(&[File("etc/.wh.motd", b""), File("app", b"binary")]);
    vec![gzip(&base), zstd(&top), tar(&[File("plain", b"x")])]
}

/// `source` must stay alive because content is read from it on demand.
fn check(source: &Path) {
    let image = open(source, &platform("linux/amd64")).unwrap();
    let paths: Vec<Vec<_>> =
        image.layers.iter().map(|l| l.entries.iter().map(|e| &*e.path).collect()).collect();
    assert_eq!(paths, [vec!["etc", "etc/motd", "etc/link"], vec!["etc/.wh.motd", "app"], vec!["plain"]]);
    assert_eq!(image.name.as_deref(), Some("app:1"));
    assert_eq!(image.platform, "linux/amd64");
    assert_eq!(image.layers[1].command, "RUN step 2");
    let link = &image.layers[0].entries[2];
    assert_eq!((link.kind, link.link.as_deref()), (Kind::Symlink, Some("motd")));
    let mut text = String::new();
    image.read_entry(0, 1, |r| r.read_to_string(&mut text)).unwrap();
    assert_eq!(text, "hello");
}

#[test]
fn reads_docker_and_oci_archives_with_any_compression() {
    let (docker, oci) = (docker_archive(&sample()), oci_archive(&["amd64"], &sample()));
    for archive in [&docker, &oci, &gzip(&docker), &zstd(&oci)] {
        check(write(archive).path());
    }
}

#[test]
fn reads_an_oci_layout_directory() {
    let dir = tempfile::tempdir().unwrap();
    for (name, data) in oci_files(&["amd64"], &sample()) {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    check(dir.path());
}

#[test]
fn selects_the_platform() {
    let file = write(&oci_archive(&["amd64", "arm64", "s390x"], &sample()));
    assert_eq!(open(file.path(), &platform("linux/s390x")).unwrap().platform, "linux/s390x");
    let error = open(file.path(), &platform("linux/arm")).unwrap_err().to_string();
    assert!(error.contains("app:1 (linux/arm64)"), "{error}");
}

#[test]
fn asks_for_a_choice_when_several_images_match() {
    let error = read(&oci_archive(&["riscv64", "s390x"], &sample())).unwrap_err().to_string();
    assert!(error.contains("--platform"), "{error}");
}

#[test]
fn repeated_layers_can_be_links() {
    let layer = tar(&[File("a", b"1")]);
    let manifest = br#"[{"Config":"c.json","RepoTags":null,"Layers":["x/layer.tar","y/layer.tar"]}]"#;
    let archive = tar(&[
        File("x/layer.tar", &layer),
        Symlink("y/layer.tar", "../x/layer.tar"),
        File("c.json", b"{}"),
        File("manifest.json", manifest),
    ]);
    let image = read(&archive).unwrap();
    assert_eq!(&*image.layers[1].entries[0].path, "a");
    assert_eq!(image.platform, "unknown");
}

#[test]
fn errors_say_what_is_wrong() {
    let layer = gzip(&tar(&[File("a", &[7; 5000])]));
    let broken = docker_archive(&[tar(&[]), layer[..layer.len() / 2].to_vec()]);
    for (data, expected) in [
        (&b"just some text ".repeat(50), "tar archive"),
        (&tar(&[File("hello", b"")]), "no container image found"),
        (&broken, "layer 2"),
    ] {
        let error = format!("{:#}", read(data).unwrap_err());
        assert!(error.contains(expected), "{error}");
    }
    let error = open(Path::new("does-not-exist.tar"), &Selection::default()).unwrap_err();
    assert!(format!("{error:#}").contains("does-not-exist.tar"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    /// Damage may go unnoticed, for example inside a file, but it must never cause a panic.
    #[test]
    fn damaged_archives_never_panic(
        at in any::<prop::sample::Index>(),
        byte: u8,
        cut in any::<prop::sample::Index>(),
    ) {
        let mut data = oci_archive(&["amd64"], &sample());
        let position = at.index(data.len());
        data[position] = byte;
        let _ = read(&data);
        let _ = read(&data[..cut.index(data.len())]);
    }
}
