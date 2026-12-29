//! One tree for all layers. Every path keeps each version that a layer shipped and what hid it.
//!
//! Rules, from the OCI image spec and, where it is silent, from what containerd does with overlayfs:
//! - `.wh.NAME` deletes `NAME` and everything below it, but only what lower layers added.
//! - `.wh..wh..opq` deletes everything in its directory that lower layers added.
//! - An entry replaces an earlier entry with the same path. A directory keeps its content when
//!   another directory replaces it.
//! - An entry or whiteout in a directory makes that a directory, even if lower layers have a file or
//!   link there. A directory that no layer lists has no version of its own.
//! - Paths that lead through a symbolic link of the same layer end up where the link points.
//! - A hard link to a file that the same layer deleted before is a whiteout too, because it is a second
//!   name of the whiteout.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, ensure};

use crate::archive::{Entry, Kind};

pub const ROOT: usize = 0;
/// Real archives link to the first copy. The limit keeps a hostile chain of links from taking forever.
/// The content behind a longer chain counts as unknown.
const MAX_LINKS: usize = 40;
/// Symbolic links on the way to one entry. containerd has a limit too, and links in a circle never end.
const MAX_PATH_LINKS: usize = 255;
/// Path components behind symbolic links, for all entries together. A small archive can ask for very many.
const MAX_LINK_STEPS: usize = 50_000_000;
/// Directories that exist only because a link leads through them. They need about 1 GB.
const MAX_LINK_NODES: usize = 4_000_000;

pub struct Model<'a> {
    layers: Vec<&'a [Entry]>,
    /// Parents come before their children. The first node is the root directory.
    pub nodes: Vec<Node<'a>>,
    /// The targets of all hard links, by layer and entry
    targets: HashMap<(usize, usize), usize>,
    /// Size of files that claim to be the root directory. Engines ignore them.
    nameless: u64,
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
    Name(&'a str),
    Opaque,
    /// Bookkeeping of the aufs driver, such as `.wh..wh.plnk`
    Internal,
}

/// Finds the nodes for the paths of one layer.
struct Paths<'a> {
    ids: HashMap<(usize, &'a str), usize>,
    /// Nodes that the current layer made something else than a directory: the index of the entry, and
    /// the target if it is a symbolic link.
    own: HashMap<usize, (usize, Option<&'a str>)>,
    /// Directory and name of what the current layer deleted so far, and did not add again.
    gone: HashSet<(usize, &'a str)>,
    link_steps: usize,
    link_nodes: usize,
}

impl<'a> Model<'a> {
    /// Fails if links in the image are too complex to follow. A guess could hide files.
    pub fn new(layers: impl IntoIterator<Item = &'a [Entry]>) -> Result<Self> {
        let layers: Vec<_> = layers.into_iter().collect();
        let mut model = Self { layers, nodes: vec![Node::default()], targets: HashMap::new(), nameless: 0 };
        let mut paths = Paths {
            ids: HashMap::new(),
            own: HashMap::new(),
            gone: HashSet::new(),
            link_steps: 0,
            link_nodes: 0,
        };
        for layer in 0..model.layers.len() {
            let entries = model.layers[layer];
            paths.own.clear();
            paths.gone.clear();
            // Whiteouts never affect their own layer, wherever they are in the archive. So they are
            // applied first, and the entries follow.
            let mut puts = Vec::with_capacity(entries.len());
            for (index, entry) in entries.iter().enumerate() {
                if let Some(whiteout) = whiteout(&entry.path) {
                    model.white_out(whiteout, layer, index, &mut paths)?;
                } else if entry.path.is_empty() && entry.kind != Kind::Dir {
                    model.nameless = model.nameless.saturating_add(entry.size);
                } else {
                    let node = model.node(&entry.path, &mut paths)?;
                    let mut gone = false;
                    let mut link = entry.link.as_deref().filter(|_| entry.kind == Kind::Symlink);
                    if let (Kind::Hardlink, Some(target)) = (entry.kind, &entry.link) {
                        let target = model.node(target, &mut paths)?;
                        model.targets.insert((layer, index), target);
                        // A second name of a symbolic link is one too.
                        link = paths.own.get(&target).and_then(|own| own.1);
                        gone = paths.gone.contains(&model.name(target));
                    }
                    if gone {
                        paths.gone.insert(model.name(node));
                    } else {
                        paths.gone.remove(&model.name(node));
                    }
                    if entry.kind != Kind::Dir {
                        paths.own.insert(node, (index, link));
                    } else if let Some(own) = paths.own.get_mut(&node) {
                        own.1 = None;
                    }
                    puts.push((node, index, gone));
                }
            }
            for (node, index, gone) in puts {
                if gone {
                    model.put_whiteout(node, layer, index);
                } else {
                    model.put(node, layer, index);
                }
            }
        }
        for node in 0..model.nodes.len() {
            let mut children = std::mem::take(&mut model.nodes[node].children);
            children.sort_unstable_by_key(|&c| model.nodes[c].name);
            model.nodes[node].children = children;
        }
        Ok(model)
    }

    /// Applies a whiteout to what lower layers added.
    fn white_out(
        &mut self,
        whiteout: Whiteout<'a>,
        layer: usize,
        index: usize,
        paths: &mut Paths<'a>,
    ) -> Result<()> {
        let entry = &self.layers[layer][index];
        if entry.size > 0 {
            // Nothing should be in here. If there is, it ships and no container shows it.
            let node = self.node(&entry.path, paths)?;
            let hidden = Some(Hidden { layer, why: Why::Deleted });
            self.nodes[node].versions.push(Version { layer, entry: index, hidden });
        }
        if matches!(whiteout, Whiteout::Internal) {
            return Ok(());
        }
        let dir = self.walk(parent_path(&entry.path), paths, true)?;
        self.make_dirs(dir, layer);
        match whiteout {
            Whiteout::Opaque => self.hide_below(dir, layer, Why::Deleted),
            Whiteout::Name(name) => {
                paths.gone.insert((dir, name));
                if let Some(&node) = paths.ids.get(&(dir, name)) {
                    self.hide(node, layer, Why::Deleted);
                    self.hide_below(node, layer, Why::Deleted);
                }
            }
            Whiteout::Internal => {}
        }
        Ok(())
    }

    /// Finds or creates the node for the path of an entry.
    fn node(&mut self, path: &'a str, paths: &mut Paths<'a>) -> Result<usize> {
        self.walk(path, paths, false)
    }

    /// Follows `path` through the links of the current layer and adds missing nodes. A link at the end
    /// is only followed if the path is that of a directory.
    fn walk(&mut self, path: &'a str, paths: &mut Paths<'a>, is_dir: bool) -> Result<usize> {
        let mut pending: Vec<&str> = path.rsplit('/').collect();
        let mut at = ROOT;
        // For each directory on the way, the last entry that replaced it or a directory above it.
        // Links from before that are gone.
        let mut replaced = vec![0];
        let mut links = 0;
        while let Some(name) = pending.pop() {
            match name {
                "" | "." => continue,
                ".." => {
                    at = self.nodes[at].parent;
                    if replaced.len() > 1 {
                        replaced.pop();
                    }
                    continue;
                }
                _ => {}
            }
            let child = match paths.ids.get(&(at, name)) {
                Some(&child) => child,
                None => {
                    if links > 0 {
                        paths.link_nodes += 1;
                        ensure!(
                            paths.link_nodes <= MAX_LINK_NODES,
                            "links lead through too many directories"
                        );
                    }
                    let child = self.nodes.len();
                    self.nodes.push(Node { name, parent: at, ..Node::default() });
                    self.nodes[at].children.push(child);
                    paths.ids.insert((at, name), child);
                    child
                }
            };
            let since = replaced[replaced.len() - 1];
            let own = paths.own.get_mut(&child).filter(|own| own.0 >= since);
            let index = own.as_ref().map_or(since, |own| own.0);
            if let Some((_, link)) = own.filter(|_| is_dir || !pending.is_empty())
                && let Some(target) = *link
            {
                links += 1;
                paths.link_steps += target.split('/').count() + pending.len();
                ensure!(links <= MAX_PATH_LINKS, "too many symbolic links on the way to {path}");
                ensure!(paths.link_steps <= MAX_LINK_STEPS, "the symbolic links are too complex");
                if target.starts_with('/') {
                    at = ROOT;
                    replaced = vec![0];
                }
                pending.extend(target.rsplit('/'));
                continue;
            }
            replaced.push(index);
            at = child;
        }
        Ok(at)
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
            self.make_dir(parent, layer);
            self.nodes[parent].live.push(child);
            child = parent;
        }
    }

    /// Adds a hard link that is a whiteout. No container shows it, or what was there before.
    fn put_whiteout(&mut self, node: usize, layer: usize, entry: usize) {
        self.make_dirs(self.nodes[node].parent, layer);
        self.hide(node, layer, Why::Deleted);
        self.hide_below(node, layer, Why::Deleted);
        let hidden = Some(Hidden { layer, why: Why::Deleted });
        self.nodes[node].versions.push(Version { layer, entry, hidden });
    }

    /// Makes `node` and everything above it directories.
    fn make_dirs(&mut self, mut node: usize, layer: usize) {
        while node != ROOT {
            self.make_dir(node, layer);
            node = self.nodes[node].parent;
        }
    }

    /// Hides a file or link because something is in a directory of that name.
    fn make_dir(&mut self, node: usize, layer: usize) {
        if self.nodes[node].versions.last().is_some_and(|v| self.entry(v).kind != Kind::Dir) {
            self.hide(node, layer, Why::Replaced);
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

    fn name(&self, node: usize) -> (usize, &'a str) {
        (self.nodes[node].parent, self.nodes[node].name)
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

    /// The buried files and links, without hard links and files whose content is still visible.
    pub fn wasted(&self) -> Vec<(usize, &Version)> {
        let linked: HashSet<_> = self
            .nodes
            .iter()
            .filter_map(|n| n.versions.last())
            .filter(|v| v.hidden.is_none())
            .filter_map(|v| self.content(v))
            .collect();
        self.buried().filter(|(_, v)| self.content(v).is_none_or(|c| !linked.contains(&c))).collect()
    }

    pub fn wasted_bytes(&self) -> u64 {
        self.wasted().iter().fold(self.nameless, |sum, (_, v)| sum.saturating_add(self.entry(v).size))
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

    /// Whether this is a hard link to a file that the same layer deleted. It ships nothing.
    pub fn is_whiteout(&self, version: &Version) -> bool {
        self.entry(version).kind == Kind::Hardlink
            && version.hidden == Some(Hidden { layer: version.layer, why: Why::Deleted })
            && self.content(version).is_none()
    }

    /// Layer and entry that hold the content of a file. For a hard link that is an earlier entry, unless
    /// that was hidden before the link was made.
    pub fn content(&self, version: &Version) -> Option<(usize, usize)> {
        let mut at = (version.layer, version.entry);
        for _ in 0..MAX_LINKS {
            let entry = &self.layers[at.0][at.1];
            match (entry.kind, &entry.link) {
                (Kind::File, _) => return Some(at),
                (Kind::Hardlink, _) => {
                    let versions = &self.nodes[*self.targets.get(&at)?].versions;
                    let earlier = versions.partition_point(|v| (v.layer, v.entry) < at);
                    let version = &versions[earlier.checked_sub(1)?];
                    let deleted = |h: Hidden| h.layer < at.0 || h.layer == at.0 && h.why == Why::Deleted;
                    if version.layer < at.0 && version.hidden.is_some_and(deleted) {
                        return None;
                    }
                    at = (version.layer, version.entry);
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
    Some(match name {
        ".wh..opq" => Whiteout::Opaque,
        "" => Whiteout::Internal,
        _ if name.starts_with(".wh.") => Whiteout::Internal,
        _ => Whiteout::Name(name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::{BTreeMap, BTreeSet};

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

    fn symlink(path: &str, target: &str) -> Entry {
        Entry { link: Some(target.into()), ..entry(path, Kind::Symlink, 0) }
    }

    fn model(layers: &[Vec<Entry>]) -> Model<'_> {
        Model::new(layers.iter().map(Vec::as_slice)).unwrap()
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
        let layers = [vec![file("wh.plnk", 1), file(".plnk", 1)], vec![file(".wh..wh.plnk", 0)]];
        assert_eq!(paths(&layers), [".plnk", "wh.plnk"]);
    }

    #[test]
    fn content_in_a_whiteout_is_buried() {
        let layers = [vec![file("x", 1)], vec![file("a/.wh.nope", 999)]];
        let model = model(&layers);
        let (node, _) = model.buried().next().unwrap();
        assert_eq!((model.path(node).as_str(), model.wasted_bytes()), ("a/.wh.nope", 999));
        assert_eq!(paths(&layers), ["x"]);
    }

    #[test]
    fn only_a_directory_can_be_the_root() {
        for top in [file("", 6), symlink("", "x")] {
            let size = top.size;
            let layers = [vec![dir(""), file("keep", 1)], vec![top, file("n", 1)]];
            assert_eq!(paths(&layers), ["", "keep", "n"]);
            assert_eq!(model(&layers).wasted_bytes(), size);
        }
    }

    #[test]
    fn paths_lead_through_links_of_the_same_layer() {
        let base = vec![dir("u"), dir("u/l"), file("u/l/secret", 9)];
        for (link, target) in
            [("l", "u/l"), ("l", "/u/l"), ("u/m", "l"), ("u/m", "../../u/./l"), ("l", "no/pe/../../u/l")]
        {
            let below = |name: &str, size| file(&format!("{link}/{name}"), size);
            let layers = [base.clone(), vec![symlink(link, target), below("secret", 3), below("new", 1)]];
            assert_eq!(model(&layers).wasted_bytes(), 9);
            let mut expected = vec!["u", "u/l", "u/l/new", "u/l/secret", link];
            expected.sort_unstable();
            let seen: Vec<_> = paths(&layers).into_iter().filter(|p| !p.starts_with("no")).collect();
            assert_eq!(seen, expected);
            let layers = [base.clone(), vec![symlink(link, target), below(".wh.secret", 0)]];
            assert_eq!(model(&layers).wasted_bytes(), 9);
            // A link from a lower layer is replaced by a directory.
            let layers = [base.clone(), vec![symlink(link, target)], vec![below("secret", 3)]];
            assert_eq!(model(&layers).wasted_bytes(), 0);
            assert!(!paths(&layers).contains(&link.to_owned()));
        }
        // The second name of a link is a link. It is gone when its directory was replaced.
        let start = [symlink("d/l", "/u/l"), hardlink("d/m", "d/l")];
        let layers = [base.clone(), [&start[..], &[file("d/m/secret", 3)]].concat()];
        assert_eq!(model(&layers).wasted_bytes(), 9);
        let layers = [base.clone(), [&start[..], &[file("d", 1), dir("d"), file("d/m/secret", 3)]].concat()];
        assert_eq!(model(&layers).wasted_bytes(), 1);
        // The first link is older than the directory of the second, but not in it.
        for back in ["../k", "/k"] {
            let start = [symlink("k", "/u/l"), file("d", 1), dir("d"), symlink("d/j", back)];
            let layers = [base.clone(), [&start[..], &[file("d/j/secret", 3)]].concat()];
            assert_eq!(model(&layers).wasted_bytes(), 1 + 9, "{back}");
        }
    }

    #[test]
    fn hidden_files_know_the_reason() {
        let base = vec![dir("a"), file("a/x", 1), file("b", 1)];
        for (top, path, why) in [
            (file("a/.wh.x", 0), "a/x", Why::Deleted),
            (file(".wh.a", 0), "a/x", Why::Deleted),
            (file("a/.wh..wh..opq", 0), "a/x", Why::Deleted),
            (file("a/x", 1), "a/x", Why::Replaced),
            (file("a", 1), "a/x", Why::Replaced),
            (file("b/new", 1), "b", Why::Replaced),
            (file("b/.wh.x", 0), "b", Why::Replaced),
            (file("b/c/.wh..wh..opq", 0), "b", Why::Replaced),
        ] {
            let layers = [base.clone(), vec![top]];
            let model = model(&layers);
            let version = model.nodes[model.find(path).unwrap()].versions[0];
            assert_eq!(version.hidden, Some(Hidden { layer: 1, why }), "{path}");
        }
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
        for changed in
            [Entry { uid: 1, ..dir("d") }, Entry { gid: 1, ..dir("d") }, Entry { mode: 0, ..dir("d") }]
        {
            assert_eq!(change(&with(vec![changed]), "d"), Some(Change::Modified));
        }
        assert_eq!(change(&with(vec![]), "d/x"), None);
    }

    #[test]
    fn content_that_a_hard_link_still_shows_is_not_wasted() {
        let base = vec![file("x", 9), hardlink("y", "./x"), hardlink("z", "y")];
        let delete = |names: &[&str]| names.iter().map(|n| file(&format!(".wh.{n}"), 0)).collect();
        assert_eq!(model(&[base.clone(), delete(&["x", "y"])]).wasted_bytes(), 0);
        assert_eq!(model(&[base.clone(), delete(&["x", "y", "z"])]).wasted_bytes(), 9);
        assert!(model(&[base, delete(&["y"])]).wasted().is_empty());
        let replaced = [vec![file("x", 9)], vec![hardlink("x", "x")]];
        assert_eq!(model(&replaced).wasted_bytes(), 0);
    }

    /// Tried with Docker 29.4. It refuses images with a link to a file that is not in the same layer.
    #[test]
    fn a_hard_link_to_a_deleted_file_deletes_too() {
        let base = vec![file("a", 9), file("b", 5), dir("d"), file("d/x", 3)];
        let gone = file(".wh.a", 0);
        let cases = [
            (vec![gone.clone(), hardlink("n", "a")], vec!["b", "d", "d/x"], 9),
            (vec![gone.clone(), hardlink("b", "a")], vec!["d", "d/x"], 14),
            (vec![gone.clone(), hardlink("n", "a"), hardlink("b", "n")], vec!["d", "d/x"], 14),
            (vec![gone.clone(), hardlink("d", "a")], vec!["b"], 12),
            (vec![gone.clone(), hardlink("b/n", "a")], vec!["d", "d/x"], 14),
            (vec![gone.clone(), file("b", 1), hardlink("b", "a")], vec!["d", "d/x"], 15),
            (vec![gone.clone(), hardlink("b", "a"), file("b", 1)], vec!["b", "d", "d/x"], 14),
            (vec![gone.clone(), file("a", 1), hardlink("b", "a")], vec!["a", "b", "d", "d/x"], 14),
            (vec![gone.clone(), hardlink("b", "a"), file("a", 1)], vec!["a", "d", "d/x"], 14),
            (vec![file(".wh.zz", 0), hardlink("b", "zz")], vec!["a", "d", "d/x"], 5),
            (vec![file("q/.wh.zz", 0), hardlink("b", "q/zz")], vec!["a", "d", "d/x"], 5),
        ];
        for (top, expected, wasted) in cases {
            let layers = [base.clone(), top];
            assert_eq!(paths(&layers), expected, "{:?}", layers[1]);
            assert_eq!(model(&layers).wasted_bytes(), wasted, "{:?}", layers[1]);
        }
    }

    /// Engines refuse such images, but the waste must not look smaller.
    #[test]
    fn a_hard_link_does_not_bring_back_what_was_deleted_before() {
        let base = vec![dir("d"), file("d/a", 9)];
        for gone in ["d/.wh.a", ".wh.d", "d/.wh..wh..opq"] {
            let (gone, link) = (vec![file(gone, 0)], vec![hardlink("b", "d/a")]);
            assert_eq!(model(&[base.clone(), [&gone[..], &link[..]].concat()]).wasted_bytes(), 9);
            let later = [base.clone(), gone, link];
            assert_eq!(model(&later).wasted_bytes(), 9);
            assert!(paths(&later).contains(&"b".to_owned()));
        }
    }

    #[test]
    fn long_chains_of_links_are_followed_up_to_a_limit() {
        let mut chain = vec![file("000", 9)];
        chain.extend((1..MAX_LINKS).map(|n| hardlink(&format!("{n:03}"), &format!("{:03}", n - 1))));
        assert_eq!(model(&[chain, vec![file(".wh.000", 0)]]).wasted_bytes(), 0);
    }

    #[test]
    fn huge_sizes_do_not_overflow() {
        let files = vec![file("x", u64::MAX), file("y", u64::MAX)];
        let layers = [files, vec![file(".wh.x", 0), file(".wh.y", 0)]];
        let model = model(&layers);
        assert_eq!((model.wasted_bytes(), model.total_bytes()), (u64::MAX, u64::MAX));
    }

    /// These take minutes if the work grows with the square of the input.
    #[test]
    fn hostile_links_and_paths_are_cheap() {
        let mut links = vec![file("x", 1)];
        links.extend((0..100_000).map(|n| hardlink(&format!("l{n}"), "x")));
        assert_eq!(model(&[links, vec![file("x", 1); 100_000]]).wasted_bytes(), 99_999);
        let mut links = vec![symlink("a", &"b/../".repeat(800)), symlink("c", "a")];
        links.extend((0..20_000).map(|n| file(&format!("c/{n}"), 1)));
        assert_eq!(model(&[links]).total_bytes(), 20_000);
    }

    /// A model that ignores a link would show files that no container has.
    #[test]
    fn links_that_cannot_be_followed_are_errors() {
        let error = |layer: Vec<Entry>| Model::new([layer.as_slice()]).err().unwrap().to_string();
        let circle = [symlink("a", "b"), symlink("b", "a")];
        for path in ["a/x", "a/.wh.x"] {
            assert!(error([&circle[..], &[file(path, 0)]].concat()).contains("on the way to a"));
        }
        // Each hard link is a relative link in another directory, with the same long path below it.
        let mut many = vec![symlink("l", &"d/".repeat(2000))];
        many.extend((0..2100).flat_map(|n| [hardlink(&format!("{n}/m"), "l"), file(&format!("{n}/m/f"), 1)]));
        assert!(error(many).contains("too many directories"));
        let mut steps = vec![symlink("l0", &"x/../".repeat(800))];
        steps.extend(
            (1..250).map(|n| symlink(&format!("l{n}"), &format!("{}l{}", "x/../".repeat(800), n - 1))),
        );
        steps.extend((0..200).map(|n| file(&format!("l249/{n}"), 1)));
        assert!(error(steps).contains("too complex"));
    }

    #[test]
    fn long_chains_of_symbolic_links_are_followed() {
        let mut chain = vec![symlink("c000", "u/l")];
        chain.extend((1..200).map(|n| symlink(&format!("c{n:03}"), &format!("c{:03}", n - 1))));
        chain.push(file("c199/secret", 3));
        assert_eq!(model(&[vec![file("u/l/secret", 9)], chain]).wasted_bytes(), 9);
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

    /// Where `path` leads in a directory that has only the entries of one layer.
    fn resolve(path: &str, own: &BTreeMap<String, usize>, layer: &[Entry]) -> Option<String> {
        let mut pending: Vec<String> = path.rsplit('/').map(str::to_owned).collect();
        let mut at = Vec::<String>::new();
        let mut links = 0;
        while let Some(name) = pending.pop() {
            if name == ".." {
                at.pop();
                continue;
            }
            at.push(name);
            let link = own.get(&at.join("/")).map(|&e| &layer[e]).filter(|e| e.kind == Kind::Symlink);
            if let Some(link) = link.filter(|_| !pending.is_empty()) {
                links += 1;
                if links > MAX_PATH_LINKS {
                    return None;
                }
                let target = link.link.as_deref().unwrap();
                at.pop();
                if target.starts_with('/') {
                    at.clear();
                }
                pending.extend(target.rsplit('/').filter(|n| !n.is_empty()).map(str::to_owned));
            }
        }
        Some(at.join("/"))
    }

    #[derive(Debug, PartialEq)]
    enum Refused {
        Circle,
        /// Layer and entry of a hard link to something that is not in the same layer. Engines refuse it,
        /// drillcore does not.
        Dangling(usize, usize),
    }

    /// Layer, entry, and the entry of the same layer with the content.
    type Found = (usize, usize, usize);

    /// Straight from the rules, slow, and sharing no code with the model.
    fn reference(layers: &[Vec<Entry>]) -> Result<BTreeMap<String, Found>, Refused> {
        let mut tree = BTreeMap::<String, Found>::new();
        let below = |path: &str, dir: &str| dir.is_empty() || path.starts_with(&format!("{dir}/"));
        for (l, layer) in layers.iter().enumerate() {
            let mut own = BTreeMap::<String, usize>::new();
            let mut gone = BTreeSet::<String>::new();
            let mut puts = Vec::new();
            for (e, entry) in layer.iter().enumerate() {
                let path = resolve(&entry.path, &own, layer).ok_or(Refused::Circle)?;
                let (dir, name) = path.rsplit_once('/').unwrap_or(("", &path));
                // What the entry is on disk: a hard link is the same as its target.
                let mut same = Some(e);
                if entry.kind == Kind::Hardlink {
                    let target =
                        resolve(entry.link.as_deref().unwrap(), &own, layer).ok_or(Refused::Circle)?;
                    let file = own.get(&target).copied().filter(|&e| layer[e].kind != Kind::Dir);
                    if file.is_some() == gone.contains(&target) || path == target {
                        return Err(Refused::Dangling(l, e));
                    }
                    same = file;
                }
                own.retain(|other, &mut e| layer[e].kind == Kind::Dir || !below(&path, other));
                gone.retain(|other| !below(&path, other));
                if let Some(name) = name.strip_prefix(".wh.") {
                    tree.retain(|other, &mut (l, e, _)| {
                        layers[l][e].kind == Kind::Dir || !(below(dir, other) || dir == other)
                    });
                    let lost = if dir.is_empty() { name.to_owned() } else { format!("{dir}/{name}") };
                    let opaque = name == ".wh..opq";
                    tree.retain(|path, _| {
                        if opaque { !below(path, dir) } else { *path != lost && !below(path, &lost) }
                    });
                    if !opaque {
                        gone.insert(lost);
                    }
                } else {
                    own.retain(|other, _| entry.kind == Kind::Dir || !below(other, &path));
                    gone.retain(|other| entry.kind == Kind::Dir || !below(other, &path));
                    if let Some(same) = same {
                        own.insert(path.clone(), same);
                        gone.remove(&path);
                    } else {
                        own.remove(&path);
                        gone.insert(path.clone());
                    }
                    puts.push((path, e, same));
                }
            }
            for (new, e, same) in puts {
                tree.retain(|path, &mut (l2, e2, _)| {
                    let blocks_parent = below(&new, path) && layers[l2][e2].kind != Kind::Dir;
                    let lost_parent = below(path, &new) && layer[e].kind != Kind::Dir;
                    !blocks_parent && !lost_parent
                });
                tree.remove(&new);
                if let Some(same) = same {
                    tree.insert(new, (l, e, same));
                }
            }
        }
        Ok(tree)
    }

    fn any_entry() -> impl Strategy<Value = Entry> {
        let names = prop::collection::vec(prop::sample::select(vec!["a", "b"]), 1..4);
        (names, 0..9, 1..10u64).prop_map(|(names, action, size)| {
            let path = names.join("/");
            match action {
                0 | 1 => file(&path, size),
                2 => dir(&path),
                3 => {
                    let (last, above) = names.split_last().unwrap();
                    let whiteout = format!(".wh.{last}");
                    file(&[above, &[whiteout.as_str()]].concat().join("/"), size - 1)
                }
                4 => file(&format!("{path}/.wh..wh..opq"), size - 1),
                5 | 6 => {
                    let targets = ["a", "b", "a/a", "a/b", "b/a", "b/b", "a", "b", "a/b/a"];
                    hardlink(&path, targets[size as usize - 1])
                }
                _ => {
                    let targets = ["a", "b", "/b", "a/b", "../b", "/a/a", "../a/b", "/", "c/../b"];
                    symlink(&path, targets[size as usize - 1])
                }
            }
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(5000))]

        #[test]
        fn agrees_with_the_reference_after_every_layer(
            layers in prop::collection::vec(prop::collection::vec(any_entry(), 0..8), 1..5)
        ) {
            let mut layers = layers;
            let expected = loop {
                match reference(&layers) {
                    Err(Refused::Dangling(layer, entry)) => layers[layer].remove(entry),
                    expected => break expected,
                };
            };
            let model = Model::new(layers.iter().map(Vec::as_slice));
            prop_assert_eq!(model.is_ok(), expected.is_ok());
            let (Ok(model), Ok(expected)) = (model, expected) else { return Ok(()) };
            for layer in 0..layers.len() {
                let expected = reference(&layers[..=layer]).unwrap();
                let expected = expected.into_iter().map(|(path, (l, e, _))| (path, (l, e))).collect();
                prop_assert_eq!(visible(&model, layer), expected);
            }
            let mut shown = BTreeSet::new();
            for (path, (layer, entry, same)) in expected {
                let content = (layers[layer][same].kind == Kind::File).then_some((layer, same));
                prop_assert_eq!(model.content(&Version { layer, entry, hidden: None }), content, "{}", path);
                shown.extend(content);
            }
            let shown: u64 = shown.iter().map(|&(l, e)| layers[l][e].size).sum();
            prop_assert_eq!(shown + model.wasted_bytes(), model.total_bytes());
        }
    }
}
