//! One tree for all layers. Every path keeps each version that a layer shipped and what hid it.
//!
//! Rules, following the OCI image spec:
//! - `.wh.NAME` deletes `NAME` and everything below it, but only what lower layers added.
//! - `.wh..wh..opq` deletes everything in its directory that lower layers added.
//! - An entry replaces an earlier entry with the same path. A directory keeps its content when
//!   another directory replaces it.
//! - A directory without an own entry exists as long as something in it does. It replaces a file
//!   or link of the same name, which is what overlay file systems do.

use std::collections::{HashMap, HashSet};

use crate::archive::{Entry, Kind};

pub const ROOT: usize = 0;
/// Real archives link to the first copy. The limit keeps a hostile chain of links from taking forever.
const MAX_LINKS: usize = 40;

pub struct Model<'a> {
    layers: Vec<&'a [Entry]>,
    /// Parents come before their children. The first node is the root directory.
    pub nodes: Vec<Node<'a>>,
}

#[derive(Default)]
pub struct Node<'a> {
    pub name: &'a str,
    pub parent: usize,
    /// Sorted by name.
    pub children: Vec<usize>,
    /// Oldest first. Empty for a directory that no layer lists.
    pub versions: Vec<Version>,
    /// The children that may be visible or have visible descendants. While there are any, this node
    /// is a directory. Hiding visits only these, so its cost is paid for by the entries added before.
    live: Vec<usize>,
    /// Whether the parent has this node in `live`.
    listed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Version {
    pub layer: usize,
    /// Index into the entries of the layer.
    pub entry: usize,
    pub hidden: Option<Hidden>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hidden {
    pub layer: usize,
    pub why: Why,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Why {
    Deleted,
    Replaced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Added,
    Modified,
    Deleted,
}

enum Whiteout<'a> {
    /// The path of the deleted file
    Name(String),
    /// The directory
    Opaque(&'a str),
    /// Bookkeeping of the aufs driver, such as `.wh..wh.plnk`
    Internal,
}

impl<'a> Model<'a> {
    pub fn new(layers: impl IntoIterator<Item = &'a [Entry]>) -> Self {
        let mut model = Self { layers: layers.into_iter().collect(), nodes: vec![Node::default()] };
        let mut ids = HashMap::from([("", ROOT)]);
        for layer in 0..model.layers.len() {
            let entries = model.layers[layer];
            let mut puts = Vec::with_capacity(entries.len());
            // Whiteouts never affect their own layer, wherever they are in the archive.
            for (index, entry) in entries.iter().enumerate() {
                match whiteout(&entry.path) {
                    None => puts.push(index),
                    Some(Whiteout::Name(path)) => {
                        if let Some(&node) = ids.get(&*path) {
                            model.hide(node, layer, Why::Deleted);
                            model.hide_below(node, layer, Why::Deleted);
                        }
                    }
                    Some(Whiteout::Opaque(dir)) => {
                        if let Some(&node) = ids.get(dir) {
                            model.hide_below(node, layer, Why::Deleted);
                        }
                    }
                    Some(Whiteout::Internal) => {}
                }
            }
            for index in puts {
                let node = model.node(&entries[index].path, &mut ids);
                model.put(node, layer, index);
            }
        }
        for node in 0..model.nodes.len() {
            let mut children = std::mem::take(&mut model.nodes[node].children);
            children.sort_unstable_by_key(|&c| model.nodes[c].name);
            model.nodes[node].children = children;
        }
        model
    }

    /// Finds or creates the node for `path`.
    fn node(&mut self, path: &'a str, ids: &mut HashMap<&'a str, usize>) -> usize {
        let mut missing = Vec::new();
        let mut known = path;
        let mut parent = loop {
            if let Some(&id) = ids.get(known) {
                break id;
            }
            missing.push(known);
            known = parent_path(known);
        };
        for path in missing.into_iter().rev() {
            let id = self.nodes.len();
            let name = path.rsplit('/').next().unwrap_or(path);
            self.nodes.push(Node { name, parent, ..Node::default() });
            self.nodes[parent].children.push(id);
            ids.insert(path, id);
            parent = id;
        }
        parent
    }

    fn put(&mut self, node: usize, layer: usize, entry: usize) {
        self.hide(node, layer, Why::Replaced);
        if self.layers[layer][entry].kind != Kind::Dir {
            self.hide_below(node, layer, Why::Replaced);
        }
        self.nodes[node].versions.push(Version { layer, entry, hidden: None });
        let mut child = node;
        while child != ROOT && !std::mem::replace(&mut self.nodes[child].listed, true) {
            let parent = self.nodes[child].parent;
            let is_dir = |v: &Version| self.layers[v.layer][v.entry].kind == Kind::Dir;
            if !self.nodes[parent].versions.last().is_none_or(is_dir) {
                self.hide(parent, layer, Why::Replaced);
            }
            self.nodes[parent].live.push(child);
            child = parent;
        }
    }

    fn hide(&mut self, node: usize, layer: usize, why: Why) {
        if let Some(version) = self.nodes[node].versions.last_mut() {
            version.hidden.get_or_insert(Hidden { layer, why });
        }
    }

    fn hide_below(&mut self, node: usize, layer: usize, why: Why) {
        let mut pending = vec![node];
        while let Some(node) = pending.pop() {
            for child in std::mem::take(&mut self.nodes[node].live) {
                self.nodes[child].listed = false;
                self.hide(child, layer, why);
                pending.push(child);
            }
        }
    }

    pub fn entry(&self, version: &Version) -> &'a Entry {
        &self.layers[version.layer][version.entry]
    }

    pub fn path(&self, mut node: usize) -> String {
        let mut names = Vec::new();
        while node != ROOT {
            names.push(self.nodes[node].name);
            node = self.nodes[node].parent;
        }
        names.reverse();
        names.join("/")
    }

    /// The version a container would see with only the layers up to and including `layer`.
    pub fn visible_at(&self, node: usize, layer: usize) -> Option<&Version> {
        let live = |v: &&Version| v.layer <= layer && v.hidden.is_none_or(|h| h.layer > layer);
        self.nodes[node].versions.iter().rev().find(live)
    }

    /// What `layer` did to `node`. A directory only counts as modified if its owner or mode changed,
    /// because layers also list every directory that something was added to.
    pub fn change(&self, node: usize, layer: usize) -> Option<Change> {
        let before = layer.checked_sub(1).and_then(|l| self.visible_at(node, l));
        let after = self.visible_at(node, layer);
        match (before, after) {
            (None, None) => None,
            (None, Some(_)) => Some(Change::Added),
            (Some(_), None) => Some(Change::Deleted),
            (Some(old), Some(new)) if old.layer == new.layer => None,
            (Some(old), Some(new)) => {
                let (old, new) = (self.entry(old), self.entry(new));
                let same_dir = old.kind == Kind::Dir
                    && new.kind == Kind::Dir
                    && (old.mode, old.uid, old.gid) == (new.mode, new.uid, new.gid);
                (!same_dir).then_some(Change::Modified)
            }
        }
    }

    /// Files and links that ship with the image although no container can see them.
    pub fn buried(&self) -> impl Iterator<Item = (usize, &Version)> {
        self.nodes
            .iter()
            .enumerate()
            .flat_map(|(id, node)| node.versions.iter().map(move |v| (id, v)))
            .filter(|(_, v)| v.hidden.is_some() && self.entry(v).kind != Kind::Dir)
    }

    /// Uncompressed size of the files in all layers.
    pub fn total_bytes(&self) -> u64 {
        self.layers.iter().flat_map(|l| l.iter()).fold(0, |sum, e| sum.saturating_add(e.size))
    }

    /// The buried files whose content is not visible through a hard link either.
    pub fn wasted(&self) -> Vec<(usize, &Version)> {
        let linked: HashSet<_> = self
            .nodes
            .iter()
            .filter_map(|n| n.versions.last())
            .filter(|v| v.hidden.is_none())
            .filter_map(|v| self.content(v))
            .collect();
        self.buried().filter(|(_, v)| !linked.contains(&(v.layer, v.entry))).collect()
    }

    pub fn wasted_bytes(&self) -> u64 {
        self.wasted().iter().fold(0, |sum, (_, v)| sum.saturating_add(self.entry(v).size))
    }

    /// Share of the shipped bytes that a container can see, from 0 to 1.
    pub fn efficiency(&self) -> f64 {
        match self.total_bytes() {
            0 => 1.0,
            total => 1.0 - self.wasted_bytes() as f64 / total as f64,
        }
    }

    pub fn find(&self, path: &str) -> Option<usize> {
        path.split('/').filter(|name| !name.is_empty() && *name != ".").try_fold(ROOT, |node, name| {
            let children = &self.nodes[node].children;
            children.binary_search_by_key(&name, |&c| self.nodes[c].name).ok().map(|i| children[i])
        })
    }

    /// Layer and entry that hold the content of a file. For a hard link that is an earlier entry.
    pub fn content(&self, version: &Version) -> Option<(usize, usize)> {
        let mut at = (version.layer, version.entry);
        for _ in 0..MAX_LINKS {
            let entry = &self.layers[at.0][at.1];
            match (entry.kind, &entry.link) {
                (Kind::File, _) => return Some(at),
                (Kind::Hardlink, Some(target)) => {
                    let versions = &self.nodes[self.find(target)?].versions;
                    at = versions.iter().rev().map(|v| (v.layer, v.entry)).find(|v| *v < at)?;
                }
                _ => return None,
            }
        }
        None
    }
}

fn parent_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn whiteout(path: &str) -> Option<Whiteout<'_>> {
    let name = path.rsplit('/').next()?.strip_prefix(".wh.")?;
    let dir = parent_path(path);
    Some(match name {
        ".wh..opq" => Whiteout::Opaque(dir),
        "" => Whiteout::Internal,
        _ if name.starts_with(".wh.") => Whiteout::Internal,
        _ if dir.is_empty() => Whiteout::Name(name.to_owned()),
        _ => Whiteout::Name(format!("{dir}/{name}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    fn entry(path: &str, kind: Kind, size: u64) -> Entry {
        Entry { path: path.into(), kind, size, mode: 0o755, uid: 0, gid: 0, mtime: 0, link: None }
    }

    fn file(path: &str, size: u64) -> Entry {
        entry(path, Kind::File, size)
    }

    fn dir(path: &str) -> Entry {
        entry(path, Kind::Dir, 0)
    }

    fn hardlink(path: &str, target: &str) -> Entry {
        Entry { link: Some(target.into()), ..entry(path, Kind::Hardlink, 0) }
    }

    fn model(layers: &[Vec<Entry>]) -> Model<'_> {
        Model::new(layers.iter().map(Vec::as_slice))
    }

    fn visible(model: &Model, layer: usize) -> BTreeMap<String, (usize, usize)> {
        let ids = 0..model.nodes.len();
        ids.filter_map(|n| model.visible_at(n, layer).map(|v| (model.path(n), (v.layer, v.entry)))).collect()
    }

    fn paths(layers: &[Vec<Entry>]) -> Vec<String> {
        visible(&model(layers), layers.len() - 1).into_keys().collect()
    }

    fn change(layers: &[Vec<Entry>], path: &str) -> Option<Change> {
        let model = model(layers);
        let node = (0..model.nodes.len()).find(|&n| model.path(n) == path).unwrap();
        model.change(node, layers.len() - 1)
    }

    #[test]
    fn a_whiteout_deletes_the_file_and_everything_below() {
        let layers = [vec![dir("a"), file("a/x", 5), file("ab", 1)], vec![file(".wh.a", 0)]];
        assert_eq!(paths(&layers), ["ab"]);
        let model = model(&layers);
        let hidden = Hidden { layer: 1, why: Why::Deleted };
        let (node, version) = model.buried().next().unwrap();
        assert_eq!((model.path(node).as_str(), version.hidden), ("a/x", Some(hidden)));
        assert_eq!((model.wasted_bytes(), model.total_bytes()), (5, 6));
    }

    #[test]
    fn whiteouts_spare_their_own_layer_in_any_order() {
        let base = vec![dir("a"), file("a/old", 1)];
        for top in [
            vec![dir("a"), file("a/new", 1), file("a/.wh..wh..opq", 0)],
            vec![file("a/.wh..wh..opq", 0), dir("a"), file("a/new", 1)],
            vec![dir("a"), file("a/new", 1), file(".wh.a", 0)],
        ] {
            assert_eq!(paths(&[base.clone(), top]), ["a", "a/new"]);
        }
    }

    #[test]
    fn an_opaque_marker_keeps_the_directory_itself() {
        assert_eq!(paths(&[vec![dir("a"), file("a/x", 1)], vec![file("a/.wh..wh..opq", 0)]]), ["a"]);
        assert!(paths(&[vec![file("x", 1)], vec![file(".wh..wh..opq", 0)]]).is_empty());
    }

    #[test]
    fn unusual_whiteouts_change_nothing() {
        let top = vec![file(".wh.", 0), file(".wh.missing", 0), file(".wh..wh.plnk", 0)];
        assert_eq!(paths(&[vec![file("x", 1)], top]), ["x"]);
    }

    #[test]
    fn files_and_directories_replace_each_other() {
        let tree = vec![dir("a"), file("a/x", 3)];
        assert_eq!(paths(&[tree.clone(), vec![file("a", 1)]]), ["a"]);
        assert_eq!(paths(&[vec![file("a", 1)], tree.clone()]), ["a", "a/x"]);
        assert_eq!(paths(&[tree.clone(), vec![dir("a")]]), ["a", "a/x"]);
        // The directory has no entry of its own, so only the file below it is listed.
        assert_eq!(paths(&[vec![file("a", 1)], vec![file("a/x", 1)]]), ["a/x"]);
    }

    #[test]
    fn a_path_listed_twice_in_a_layer_wastes_the_first_copy() {
        let layers = [vec![file("x", 7), file("x", 2)]];
        assert_eq!(visible(&model(&layers), 0)["x"], (0, 1));
        assert_eq!(model(&layers).wasted_bytes(), 7);
    }

    #[test]
    fn changes_are_named() {
        let base = vec![dir("d"), file("d/x", 1)];
        let with = |top| [base.clone(), top];
        assert_eq!(change(&with(vec![file("n", 1)]), "n"), Some(Change::Added));
        assert_eq!(change(&with(vec![file("d/x", 1)]), "d/x"), Some(Change::Modified));
        assert_eq!(change(&with(vec![file("d/.wh.x", 0)]), "d/x"), Some(Change::Deleted));
        assert_eq!(change(&with(vec![dir("d")]), "d"), None);
        assert_eq!(change(&with(vec![Entry { uid: 1, ..dir("d") }]), "d"), Some(Change::Modified));
        assert_eq!(change(&with(vec![]), "d/x"), None);
    }

    #[test]
    fn content_that_a_hard_link_still_shows_is_not_wasted() {
        let base = vec![file("x", 9), hardlink("y", "./x"), hardlink("z", "y")];
        let delete = |names: &[&str]| names.iter().map(|n| file(&format!(".wh.{n}"), 0)).collect();
        assert_eq!(model(&[base.clone(), delete(&["x", "y"])]).wasted_bytes(), 0);
        assert_eq!(model(&[base, delete(&["x", "y", "z"])]).wasted_bytes(), 9);
    }

    #[test]
    fn hard_links_lead_to_the_content_they_were_made_from() {
        let layers = [vec![file("x", 1)], vec![file("x", 2), hardlink("d/y", "x"), file("x", 3)]];
        let good = model(&layers);
        let content = |path| good.content(good.nodes[good.find(path).unwrap()].versions.last().unwrap());
        assert_eq!((content("/d/y"), content("x")), (Some((1, 0)), Some((1, 2))));
        assert_eq!((good.find("d/z"), good.find("/")), (None, Some(ROOT)));
        let layers = [vec![hardlink("a", "a"), hardlink("b", "missing")]];
        let broken = model(&layers);
        assert!(broken.nodes.iter().flat_map(|n| &n.versions).all(|v| broken.content(v).is_none()));
    }

    /// Takes minutes if hiding visits children that are hidden already.
    #[test]
    fn hiding_the_same_directory_again_is_cheap() {
        let layer: Vec<_> = (0..200_000).flat_map(|n| [file(&format!("a/{n}"), 1), file("a", 1)]).collect();
        assert_eq!(model(&[layer]).wasted_bytes(), 399_999);
    }

    #[test]
    fn an_empty_image_is_efficient() {
        assert_eq!(model(&[]).efficiency(), 1.0);
        assert_eq!(model(&[vec![file("x", 3)], vec![file("x", 1)]]).efficiency(), 0.25);
    }

    /// Straight from the rules, slow, and sharing no code with the model.
    fn reference(layers: &[Vec<Entry>]) -> BTreeMap<String, (usize, usize)> {
        let mut tree = BTreeMap::<String, (usize, usize)>::new();
        let below = |path: &str, dir: &str| dir.is_empty() || path.starts_with(&format!("{dir}/"));
        for (l, layer) in layers.iter().enumerate() {
            for entry in layer {
                let (dir, name) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
                if name == ".wh..wh..opq" {
                    tree.retain(|path, _| !below(path, dir));
                } else if let Some(name) = name.strip_prefix(".wh.") {
                    let gone = if dir.is_empty() { name.to_owned() } else { format!("{dir}/{name}") };
                    tree.retain(|path, _| *path != gone && !below(path, &gone));
                }
            }
            for (e, entry) in layer.iter().enumerate().filter(|(_, e)| !e.path.contains(".wh.")) {
                tree.retain(|path, &mut (l, e)| {
                    let blocks_parent = below(&entry.path, path) && layers[l][e].kind != Kind::Dir;
                    let lost_parent = below(path, &entry.path) && entry.kind != Kind::Dir;
                    !blocks_parent && !lost_parent
                });
                tree.insert(entry.path.to_string(), (l, e));
            }
        }
        tree
    }

    fn any_entry() -> impl Strategy<Value = Entry> {
        let names = prop::collection::vec(prop::sample::select(vec!["a", "b"]), 1..4);
        (names, 0..5, 1..9u64).prop_map(|(names, action, size)| {
            let path = names.join("/");
            match action {
                0 | 1 => file(&path, size),
                2 => dir(&path),
                3 => {
                    let (last, above) = names.split_last().unwrap();
                    let whiteout = format!(".wh.{last}");
                    file(&[above, &[whiteout.as_str()]].concat().join("/"), 0)
                }
                _ => file(&format!("{path}/.wh..wh..opq"), 0),
            }
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        #[test]
        fn agrees_with_the_reference_after_every_layer(
            layers in prop::collection::vec(prop::collection::vec(any_entry(), 0..8), 1..5)
        ) {
            let model = model(&layers);
            for layer in 0..layers.len() {
                prop_assert_eq!(visible(&model, layer), reference(&layers[..=layer]));
            }
            let seen: u64 = visible(&model, layers.len() - 1).values().map(|&(l, e)| layers[l][e].size).sum();
            prop_assert_eq!(seen + model.wasted_bytes(), model.total_bytes());
        }
    }
}
