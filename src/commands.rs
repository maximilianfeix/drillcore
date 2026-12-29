//! The commands that work without a screen.

use std::{
    cmp::Reverse,
    collections::BTreeSet,
    io::{self, BufRead, BufReader, IsTerminal, Write},
    path::Path,
    sync::atomic::AtomicBool,
};

use anyhow::{Context, Result, bail, ensure};
use drillcore::{
    archive::{Image, Kind},
    model::{Model, ROOT, Version, Why},
};
use serde::Serialize;

use crate::{
    extract::{self, Outcome},
    text::{command, count, mode, printable, printable_json, printable_line, size},
};

#[derive(Serialize)]
struct Report<'a> {
    /// Changes when a field is removed or gets another meaning.
    schema: u32,
    image: Option<&'a str>,
    platform: &'a str,
    stored_bytes: u64,
    total_bytes: u64,
    wasted_bytes: u64,
    /// From 0 to 1
    efficiency: f64,
    layers: Vec<LayerReport<'a>>,
    wasted_files: usize,
    largest_wasted: Vec<File<'a>>,
}

#[derive(Serialize)]
struct LayerReport<'a> {
    layer: usize,
    command: &'a str,
    entries: usize,
    stored_bytes: u64,
    total_bytes: u64,
    wasted_bytes: u64,
}

#[derive(Serialize)]
struct File<'a> {
    path: String,
    layer: usize,
    kind: &'static str,
    bytes: u64,
    mode: u32,
    uid: u64,
    gid: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deleted_by: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replaced_by: Option<usize>,
}

impl<'a> File<'a> {
    fn new(model: &Model<'a>, node: usize, version: &Version) -> Self {
        let entry = model.entry(version);
        let hidden = |why| version.hidden.filter(|h| h.why == why).map(|h| h.layer + 1);
        Self {
            path: format!("/{}", model.path(node)),
            layer: version.layer + 1,
            kind: match entry.kind {
                Kind::File => "file",
                Kind::Dir => "dir",
                Kind::Symlink => "symlink",
                Kind::Hardlink => "hardlink",
                Kind::Other => "other",
            },
            bytes: entry.size,
            mode: entry.mode,
            uid: entry.uid,
            gid: entry.gid,
            link: entry.link.as_deref(),
            deleted_by: hidden(Why::Deleted),
            replaced_by: hidden(Why::Replaced),
        }
    }

    /// Such as `, deleted by layer 3`
    fn fate(&self) -> String {
        match (self.deleted_by, self.replaced_by) {
            (Some(layer), _) => format!(", deleted by layer {layer}"),
            (_, Some(layer)) => format!(", replaced by layer {layer}"),
            _ => String::new(),
        }
    }
}

pub fn report(image: &Image, model: &Model, top: usize, json: bool) -> Result<()> {
    let mut wasted = model.wasted();
    let mut layers: Vec<_> = image
        .layers
        .iter()
        .enumerate()
        .map(|(i, layer)| LayerReport {
            layer: i + 1,
            command: &layer.command,
            entries: layer.entries.len(),
            stored_bytes: layer.stored_size,
            total_bytes: layer.entries.iter().fold(0, |sum, e| sum.saturating_add(e.size)),
            wasted_bytes: 0,
        })
        .collect();
    for (_, version) in &wasted {
        let bytes = &mut layers[version.layer].wasted_bytes;
        *bytes = bytes.saturating_add(model.entry(version).size);
    }
    wasted.retain(|(_, version)| model.entry(version).size > 0);
    wasted.sort_by_key(|(_, version)| Reverse(model.entry(version).size));
    let report = Report {
        schema: 1,
        image: image.name.as_deref(),
        platform: &image.platform,
        stored_bytes: layers.iter().fold(0, |sum, l| sum.saturating_add(l.stored_bytes)),
        total_bytes: model.total_bytes(),
        wasted_bytes: model.wasted_bytes(),
        efficiency: model.efficiency(),
        layers,
        wasted_files: wasted.len(),
        largest_wasted: wasted.iter().take(top).map(|(node, v)| File::new(model, *node, v)).collect(),
    };
    let mut out = io::stdout().lock();
    if json {
        return write_json(&mut out, &report);
    }
    writeln!(
        out,
        "{} ({}): {} in {}, {} stored\n",
        printable(report.image.unwrap_or("unnamed image")),
        printable(report.platform),
        size(report.total_bytes),
        count(report.layers.len(), "layer"),
        size(report.stored_bytes)
    )?;
    writeln!(out, "layer     stored       size     wasted  command")?;
    for l in &report.layers {
        let [stored, total, wasted] = [l.stored_bytes, l.total_bytes, l.wasted_bytes].map(size);
        writeln!(out, "{:>5} {stored:>10} {total:>10} {wasted:>10}  {}", l.layer, command(l.command, 80))?;
    }
    writeln!(
        out,
        "\n{} wasted in {}, efficiency {:.1} %",
        size(report.wasted_bytes),
        count(report.wasted_files, "file"),
        report.efficiency * 100.0
    )?;
    if !report.largest_wasted.is_empty() {
        writeln!(out, "\nLargest files that ship but are not visible:")?;
    }
    for file in &report.largest_wasted {
        writeln!(
            out,
            "{:>10}  {}  (layer {}{})",
            size(file.bytes),
            printable(&file.path),
            file.layer,
            file.fate()
        )?;
    }
    Ok(out.flush()?)
}

fn write_json(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    writeln!(out, "{}", printable_json(&serde_json::to_string_pretty(value)?))?;
    Ok(out.flush()?)
}

/// Names the limits that the image exceeds.
pub fn violations(model: &Model, max_wasted: Option<u64>, min_efficiency: Option<f64>) -> Vec<String> {
    let mut found = Vec::new();
    let (wasted, efficiency) = (model.wasted_bytes(), model.efficiency() * 100.0);
    if let Some(max) = max_wasted.filter(|&max| wasted > max) {
        found.push(format!("{wasted} bytes wasted, allowed are {max}"));
    }
    // The tolerance is for limits that are met exactly.
    if let Some(min) = min_efficiency.filter(|&min| efficiency < min - 1e-9) {
        // Rounded down, so that it never looks as if the limit was met.
        found.push(format!(
            "efficiency is {:.2} %, required is {min} %",
            (efficiency * 100.0).floor() / 100.0
        ));
    }
    found
}

pub struct Listing {
    pub layer: Option<usize>,
    pub buried: bool,
    pub by_size: bool,
    pub json: bool,
}

/// Returns a hint if nothing matches because a later layer deleted it.
pub fn ls(image: &Image, model: &Model, path: &str, options: &Listing) -> Result<Option<String>> {
    let base = find(model, path)?;
    let last = image.layers.len().saturating_sub(1);
    let mut found = Vec::new();
    walk(model, base, |node| {
        found.extend(model.nodes[node].versions.iter().map(|v| (node, v)).filter(|(_, v)| {
            options.layer.is_none_or(|l| v.layer == l)
                && (!options.buried || v.hidden.is_some() && model.entry(v).kind != Kind::Dir)
                && (options.buried || options.layer.is_some() || v.hidden.is_none_or(|h| h.layer > last))
        }));
    });
    if options.by_size {
        found.sort_by_key(|(_, v)| Reverse(model.entry(v).size));
    }
    let hint =
        (found.is_empty() && base != ROOT && !options.buried).then(|| missing(model, base, options.layer));
    let mut out = io::BufWriter::new(io::stdout().lock());
    let files = found.into_iter().map(|(node, v)| File::new(model, node, v));
    if options.json {
        write_json(&mut out, &files.collect::<Vec<_>>())?;
        return Ok(hint);
    }
    for file in files {
        let entry_mode = mode(kind(file.kind), file.mode);
        let owner = format!("{}:{}", file.uid, file.gid);
        write!(out, "{entry_mode} {owner:>11} {:>10}  {}", size(file.bytes), printable(&file.path))?;
        if let Some(link) = file.link {
            write!(out, " -> {}", printable(link))?;
        }
        writeln!(out, "  (layer {}{})", file.layer, file.fate())?;
    }
    out.flush()?;
    Ok(hint)
}

fn kind(name: &str) -> Kind {
    match name {
        "file" => Kind::File,
        "dir" => Kind::Dir,
        "symlink" => Kind::Symlink,
        "hardlink" => Kind::Hardlink,
        _ => Kind::Other,
    }
}

pub fn cat(image: &Image, model: &Model, path: &str, layer: Option<usize>) -> Result<()> {
    let node = find(model, path)?;
    let version = version(image, model, node, layer).with_context(|| missing(model, node, layer))?;
    let entry = model.entry(version);
    let (layer, index) = match (model.content(version), entry.kind) {
        (Some(content), _) => content,
        (_, Kind::Dir) => bail!("/{} is a directory", model.path(node)),
        (_, Kind::Symlink) => {
            bail!(
                "/{} is a symbolic link to {}",
                model.path(node),
                entry.link.as_deref().unwrap_or("nothing")
            )
        }
        _ if model.is_whiteout(version) => {
            bail!("/{} is a hard link to a file that layer {} deleted", model.path(node), version.layer + 1)
        }
        _ => bail!("/{} has no content", model.path(node)),
    };
    let mut out = io::stdout().lock();
    let terminal = out.is_terminal();
    image.read_entries(layer, &BTreeSet::from([index]), &AtomicBool::new(false), |_, content| {
        if !terminal {
            io::copy(content, &mut out)?;
            return Ok(out.flush()?);
        }
        let mut content = BufReader::new(content);
        let mut line = Vec::new();
        // The limit keeps a file without line breaks from being held in memory.
        while io::Read::take(&mut content, 64 << 10).read_until(b'\n', &mut line)? > 0 {
            let text = String::from_utf8_lossy(&line);
            let (text, end) = text.strip_suffix('\n').map_or((&*text, ""), |t| (t, "\n"));
            write!(out, "{}{end}", printable_line(text))?;
            line.clear();
        }
        Ok(out.flush()?)
    })
}

pub fn extract(
    image: &Image,
    model: &Model,
    path: &str,
    dest: &Path,
    layer: Option<usize>,
    force: bool,
) -> Result<Outcome> {
    let base = find(model, path)?;
    let mut selected = Vec::new();
    walk(model, base, |node| selected.extend(version(image, model, node, layer).map(|v| (node, v))));
    ensure!(!selected.is_empty(), missing(model, base, layer));
    if let [(_, version)] = selected[..]
        && let (Kind::Symlink, Some(link)) = (model.entry(version).kind, &model.entry(version).link)
    {
        bail!("/{} is a symbolic link to {link}, links are not extracted", model.path(base));
    }
    extract::extract(image, model, &selected, base, dest, force, &AtomicBool::new(false))
}

fn find(model: &Model, path: &str) -> Result<usize> {
    if let Some(node) = model.find(path) {
        return Ok(node);
    }
    for (end, _) in path.match_indices('/') {
        let Some(node) = model.find(&path[..end]) else { break };
        let entry = model.nodes[node].versions.last().map(|v| model.entry(v));
        if let Some(link) = entry.filter(|e| e.kind == Kind::Symlink).and_then(|e| e.link.as_deref()) {
            bail!("no layer contains {path}, but /{} is a symbolic link to {link}", model.path(node));
        }
    }
    bail!("no layer contains {path}")
}

/// The version that `layer` shipped, or without a layer the visible one.
fn version<'m>(image: &Image, model: &'m Model, node: usize, layer: Option<usize>) -> Option<&'m Version> {
    match layer {
        Some(layer) => model.nodes[node].versions.iter().rev().find(|v| v.layer == layer),
        None => model.visible_at(node, image.layers.len().checked_sub(1)?),
    }
}

/// Explains why `version` found nothing, and where the file can be found instead.
fn missing(model: &Model, node: usize, layer: Option<usize>) -> String {
    let path = model.path(node);
    let mut message = match layer {
        Some(layer) => format!("layer {} does not contain /{path}", layer + 1),
        None => format!("/{path} is not visible in the final image"),
    };
    for file in
        model.nodes[node].versions.iter().filter(|v| !model.is_whiteout(v)).map(|v| File::new(model, node, v))
    {
        message += &format!("; layer {} has it{}, use --layer {0}", file.layer, file.fate());
    }
    if model.nodes[node].versions.is_empty() {
        // A directory that no layer lists. Name the first file in it.
        let mut below = None;
        walk(model, node, |n| below = below.or(model.nodes[n].versions.last().map(|v| (n, v))));
        if let Some((node, version)) = below {
            let file = File::new(model, node, version);
            message += &format!("; layer {} has {}{}, use --layer {0}", file.layer, file.path, file.fate());
        }
    }
    message
}

/// Visits `base` and everything below it, each directory before its content.
fn walk(model: &Model, base: usize, mut visit: impl FnMut(usize)) {
    let mut pending = vec![base];
    while let Some(node) = pending.pop() {
        if node != ROOT || !model.nodes[node].versions.is_empty() {
            visit(node);
        }
        pending.extend(model.nodes[node].children.iter().rev());
    }
}
