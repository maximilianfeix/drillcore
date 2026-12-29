mod common;

use std::{collections::BTreeSet, fs, path::Path, sync::atomic::AtomicBool};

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
    let wanted = BTreeSet::from([1]);
    let read = |_, content: &mut dyn std::io::Read| {
        content.read_to_string(&mut text)?;
        Ok(())
    };
    image.read_entries(0, &wanted, &AtomicBool::new(false), read).unwrap();
    assert_eq!(text, "hello");
    assert!(image.read_entries(9, &wanted, &AtomicBool::new(false), |_, _| Ok(())).is_err());
    let cancelled = image.read_entries(0, &wanted, &AtomicBool::new(true), |_, _| Ok(()));
    assert!(format!("{:#}", cancelled.unwrap_err()).contains("cancelled"));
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

fn named(name: &str) -> Selection {
    Selection { platform: None, name: Some(name.into()) }
}

#[test]
fn an_image_with_two_tags_is_one_image() {
    let mut files = oci_files(&["amd64"], &sample());
    let index = String::from_utf8(files.pop().unwrap().1).unwrap();
    let entry = index.strip_prefix(r#"{"manifests":["#).unwrap().strip_suffix("]}").unwrap();
    let second = entry.replace("library/app:1", "me/app:2");
    files.push(("index.json".into(), format!(r#"{{"manifests":[{entry},{second}]}}"#).into_bytes()));
    let file = write(&tar(&files.iter().map(|(n, d)| File(n, d)).collect::<Vec<_>>()));
    assert_eq!(open(file.path(), &Selection::default()).unwrap().name.as_deref(), Some("app:1"));
    for name in ["me/app:2", "docker.io/me/app:2"] {
        assert_eq!(open(file.path(), &named(name)).unwrap().name.as_deref(), Some("me/app:2"));
    }
    assert!(open(file.path(), &named("app:3")).is_err());
}

#[test]
fn a_second_tag_in_the_older_layout_can_be_selected() {
    let manifest = br#"[{"Config":"c","RepoTags":["a:1","b:1"],"Layers":[]}]"#;
    let file = write(&tar(&[File("c", b"{}"), File("manifest.json", manifest)]));
    assert_eq!(open(file.path(), &named("b:1")).unwrap().name.as_deref(), Some("b:1"));
}

#[test]
fn damage_at_the_end_of_a_layer_is_noticed() {
    let plain = tar(&[File("a", &[7; 5000])]);
    for mut layer in [gzip(&plain), zstd(&plain)] {
        let at = layer.len() - if layer[0] == 0x1f { 8 } else { 4 };
        layer[at] ^= 1;
        assert!(read(&docker_archive(&[layer])).is_err());
    }
}

#[test]
fn small_archives_cannot_cause_endless_work() {
    // Every index lists the next one many times.
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for level in 0..3 {
        let next = format!(r#"{{"digest":"sha256:{}"}}"#, level + 1);
        let index = format!(r#"{{"manifests":[{}]}}"#, vec![next; 200].join(","));
        files.push((
            if level == 0 { "index.json".into() } else { format!("blobs/sha256/{level}") },
            index.into(),
        ));
    }
    files.push(("blobs/sha256/3".into(), br#"{"manifests":[]}"#.to_vec()));
    let bomb = tar(&files.iter().map(|(n, d)| File(n, d)).collect::<Vec<_>>());
    assert!(format!("{:#}", read(&bomb).unwrap_err()).contains("more than 1000"));
}

#[test]
fn small_archives_cannot_fill_the_memory() {
    let error = |files: &[(&str, String)]| {
        let items: Vec<_> = files.iter().map(|(name, data)| File(name, data.as_bytes())).collect();
        format!("{:#}", read(&tar(&items)).unwrap_err())
    };
    let index = |digest: &str, name: &str, count: usize| {
        let key = "org.opencontainers.image.ref.name";
        let entry = format!(r#"{{"digest":"sha256:{digest}","annotations":{{"{key}":"{name}"}}}}"#);
        format!(r#"{{"manifests":[{}]}}"#, vec![entry; count].join(","))
    };
    let manifest = r#"{"config":{"digest":"sha256:c"},"layers":[]}"#;
    // One manifest that is listed again and again.
    let files = [
        ("index.json", index("1", "a", 100)),
        ("blobs/sha256/1", index("2", "a", 1000)),
        ("blobs/sha256/2", manifest.into()),
        ("blobs/sha256/c", "{}".into()),
    ];
    assert!(error(&files).contains("more than 10000"));
    let files = [("index.json", index("2", &"a".repeat(5000), 1)), ("blobs/sha256/2", manifest.into())];
    assert!(error(&files).contains("name is too long"));
    let padded = format!("{manifest}{}", " ".repeat(17 << 20));
    assert!(error(&[("index.json", index("2", "a", 1)), ("blobs/sha256/2", padded)]).contains("too large"));
}

#[cfg(unix)]
#[test]
fn layouts_cannot_point_to_other_files() {
    let (dir, outside) = (tempfile::tempdir().unwrap(), write(&tar(&[File("secret", b"")])));
    std::os::unix::fs::symlink(outside.path(), dir.path().join("layer")).unwrap();
    fs::write(dir.path().join("c"), "{}").unwrap();
    fs::write(dir.path().join("manifest.json"), r#"[{"Config":"c","Layers":["layer"]}]"#).unwrap();
    assert!(open(dir.path(), &Selection::default()).is_err());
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
