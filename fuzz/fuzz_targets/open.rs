//! Opens arbitrary bytes as an archive, or as the only layer of a valid archive, and uses the result.
//! Needs Linux: `cargo +nightly fuzz run open -- -max_len=16384 -rss_limit_mb=4096`
#![no_main]

use drillcore::{
    archive::{Selection, open},
    model::Model,
};
use libfuzzer_sys::fuzz_target;
use std::{collections::BTreeSet, fs, io, path::PathBuf, sync::atomic::AtomicBool};

fuzz_target!(|data: &[u8]| {
    let Some((&mode, data)) = data.split_first() else { return };
    let path = PathBuf::from(format!("/dev/shm/drillcore-fuzz-{}", std::process::id()));
    let archive = if mode % 4 == 0 { data.to_vec() } else { with_layer(data) };
    fs::write(&path, archive).unwrap();
    let Ok(image) = open(&path, &Selection::default()) else { return };
    let Ok(model) = Model::new(image.layers.iter().map(|l| l.entries.as_slice())) else { return };
    assert!(model.wasted_bytes() <= model.total_bytes());
    for (node, _) in model.buried() {
        // Two spellings of a path must lead to the same file.
        assert_eq!(model.find(&model.path(node)), Some(node));
    }
    for (number, layer) in image.layers.iter().enumerate() {
        let all: BTreeSet<usize> = (0..layer.entries.len()).collect();
        let _ = image.read_entries(number, &all, &AtomicBool::new(false), |_, content| {
            io::copy(content, &mut io::sink())?;
            Ok(())
        });
    }
});

fn with_layer(layer: &[u8]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    let manifest = br#"[{"Config":"c","Layers":["l"]}]"#;
    for (name, data) in [("l", layer), ("c", b"{}"), ("manifest.json", manifest)] {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        archive.append_data(&mut header, name, data).unwrap();
    }
    archive.into_inner().unwrap()
}
