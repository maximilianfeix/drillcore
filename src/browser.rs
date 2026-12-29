//! What the interface shows: which files, their sizes, and where the cursor is. Knows nothing of the screen.

use std::collections::{HashMap, HashSet};

use drillcore::{
    archive::{Image, Kind},
    model::{Change, Model, ROOT, Version},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// The files a container would see with the layers up to the selected one
    Image,
    /// What the selected layer did
    Changes,
    /// Everything that ships but is not visible, from all layers
    Buried,
}

pub struct Row {
    pub node: usize,
    pub depth: usize,
}

pub struct Browser<'m> {
    pub image: &'m Image,
    pub model: &'m Model<'m>,
    pub rows: Vec<Row>,
    pub cursor: usize,
    layer: usize,
    view: View,
    by_size: bool,
    filter: String,
    open: HashSet<usize>,
    wasted: HashMap<usize, Vec<&'m Version>>,
    /// For each node, whether it or something below it belongs to the view
    shown: Vec<bool>,
    /// For each node, the size of everything shown in it
    sizes: Vec<u64>,
}

impl<'m> Browser<'m> {
    pub fn new(image: &'m Image, model: &'m Model<'m>) -> Self {
        let mut wasted: HashMap<_, Vec<_>> = HashMap::new();
        for (node, version) in model.wasted() {
            wasted.entry(node).or_default().push(version);
        }
        let mut browser = Self {
            image,
            model,
            rows: Vec::new(),
            cursor: 0,
            layer: image.layers.len().saturating_sub(1),
            view: View::Image,
            by_size: true,
            filter: String::new(),
            open: HashSet::new(),
            wasted,
            shown: Vec::new(),
            sizes: Vec::new(),
        };
        browser.refresh();
        browser
    }

    pub fn layer(&self) -> usize {
        self.layer
    }

    pub fn view(&self) -> View {
        self.view
    }

    pub fn by_size(&self) -> bool {
        self.by_size
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn set_layer(&mut self, layer: usize) {
        let layer = layer.min(self.image.layers.len().saturating_sub(1));
        if layer != self.layer {
            self.layer = layer;
            if self.view != View::Buried {
                self.refresh();
            }
        }
    }

    pub fn set_view(&mut self, view: View) {
        self.view = view;
        self.refresh();
    }

    /// Shows only what matches and moves to the first match. Without a filter, the selected file stays
    /// in sight.
    pub fn set_filter(&mut self, filter: &str) {
        if filter.is_empty() {
            let mut above = self.selected().map_or(ROOT, |node| self.model.nodes[node].parent);
            while above != ROOT {
                self.open.insert(above);
                above = self.model.nodes[above].parent;
            }
        }
        self.filter = filter.to_owned();
        self.refresh();
        if !filter.is_empty() {
            let filter = filter.to_lowercase();
            self.cursor = self.rows.iter().position(|row| self.matches(row.node, &filter)).unwrap_or(0);
        }
    }

    /// Whether the name contains the filter. A filter with slashes is part of a path, and one that
    /// starts with a slash is a path from the root.
    fn matches(&self, mut node: usize, filter: &str) -> bool {
        let Some((above, name)) = filter.rsplit_once('/') else {
            return self.model.nodes[node].name.to_lowercase().contains(filter);
        };
        if !self.model.nodes[node].name.to_lowercase().starts_with(name) {
            return false;
        }
        let mut parts = above.rsplit('/').peekable();
        while let Some(part) = parts.next() {
            node = self.model.nodes[node].parent;
            let name = self.model.nodes[node].name.to_lowercase();
            let matches = match (parts.peek(), part) {
                (None, "") => node == ROOT,
                (None, _) => name.ends_with(part),
                _ => name == part,
            };
            if !matches {
                return false;
            }
        }
        true
    }

    pub fn toggle_sort(&mut self) {
        self.by_size = !self.by_size;
        self.list();
    }

    pub fn selected(&self) -> Option<usize> {
        self.rows.get(self.cursor).map(|row| row.node)
    }

    pub fn size(&self, node: usize) -> u64 {
        self.sizes[node]
    }

    /// The version of a file that the view is about. Nothing for a directory that only exists
    /// because of its content.
    pub fn version(&self, node: usize) -> Option<&'m Version> {
        match self.view {
            View::Image => self.model.visible_at(node, self.layer),
            View::Changes => match self.model.change(node, self.layer)? {
                Change::Deleted => self.model.visible_at(node, self.layer.checked_sub(1)?),
                Change::Added | Change::Modified => self.model.visible_at(node, self.layer),
            },
            View::Buried => self.wasted.get(&node)?.last().copied(),
        }
    }

    /// Number of buried versions of the same path, of which `version` is the last one.
    pub fn copies(&self, node: usize) -> usize {
        if self.view == View::Buried { self.wasted.get(&node).map_or(0, Vec::len) } else { 1 }
    }

    pub fn change(&self, node: usize) -> Option<Change> {
        if self.view == View::Changes { self.model.change(node, self.layer) } else { None }
    }

    /// A file or link can have children in a view, if a layer replaced the directory they were in.
    pub fn is_dir(&self, node: usize) -> bool {
        self.version(node).is_none_or(|v| self.model.entry(v).kind == Kind::Dir)
    }

    pub fn has_children(&self, node: usize) -> bool {
        self.model.nodes[node].children.iter().any(|&c| self.shown[c])
    }

    /// While a filter is active, everything it found is open.
    pub fn is_open(&self, node: usize) -> bool {
        !self.filter.is_empty() || self.open.contains(&node)
    }

    pub fn expand(&mut self) {
        if let Some(node) = self.selected().filter(|&n| self.has_children(n)) {
            self.open.insert(node);
            self.list();
        }
    }

    /// Closes the selected directory, or moves to the one that contains the selection.
    pub fn collapse(&mut self) {
        let Some(node) = self.selected() else { return };
        if self.filter.is_empty() && self.open.remove(&node) {
            self.list();
        } else if let Some(row) = self.rows.iter().position(|r| r.node == self.model.nodes[node].parent) {
            self.cursor = row;
        }
    }

    /// Every version in `base` that the view shows, each directory before its content.
    pub fn collect(&self, base: usize) -> Vec<(usize, &'m Version)> {
        let mut found = Vec::new();
        let mut pending = vec![base];
        while let Some(node) = pending.pop() {
            if self.shown[node] {
                found.extend(self.version(node).map(|v| (node, v)));
                pending.extend(self.model.nodes[node].children.iter().rev());
            }
        }
        found
    }

    fn refresh(&mut self) {
        let nodes = &self.model.nodes;
        let filter = self.filter.to_lowercase();
        // A file matches if its own name or the name of a directory above it matches.
        let mut matches = vec![filter.is_empty(); nodes.len()];
        if !filter.is_empty() {
            for (id, node) in nodes.iter().enumerate().skip(1) {
                matches[id] = matches[node.parent] || self.matches(id, &filter);
            }
        }
        self.shown = vec![false; nodes.len()];
        self.sizes = vec![0; nodes.len()];
        // Children come after their parents, so this order adds up directories.
        for id in (0..nodes.len()).rev() {
            if let Some(version) = matches[id].then(|| self.version(id)).flatten() {
                self.shown[id] = true;
                let size = match self.view {
                    View::Buried => self.wasted[&id]
                        .iter()
                        .fold(0, |sum: u64, v| sum.saturating_add(self.model.entry(v).size)),
                    _ => self.model.entry(version).size,
                };
                self.sizes[id] = self.sizes[id].saturating_add(size);
            }
            if id != ROOT && self.shown[id] {
                let parent = nodes[id].parent;
                self.shown[parent] = true;
                self.sizes[parent] = self.sizes[parent].saturating_add(self.sizes[id]);
            }
        }
        self.list();
    }

    /// Builds the rows and keeps the cursor on the same file, or on the closest directory above it.
    fn list(&mut self) {
        let mut selected = self.selected();
        let mut rows = Vec::new();
        let mut pending = vec![Row { node: ROOT, depth: 0 }];
        while let Some(row) = pending.pop() {
            if row.node == ROOT || self.is_open(row.node) {
                let children = self.model.nodes[row.node].children.iter().copied();
                let mut children: Vec<_> = children.filter(|&c| self.shown[c]).collect();
                if self.by_size {
                    children.sort_by_key(|&c| std::cmp::Reverse(self.sizes[c]));
                }
                let depth = if row.node == ROOT { 0 } else { row.depth + 1 };
                pending.extend(children.into_iter().rev().map(|node| Row { node, depth }));
            }
            if row.node != ROOT {
                rows.push(row);
            }
        }
        self.rows = rows;
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        while let Some(node) = selected.filter(|&n| n != ROOT) {
            if let Some(row) = self.rows.iter().position(|r| r.node == node) {
                self.cursor = row;
                break;
            }
            selected = Some(self.model.nodes[node].parent);
        }
    }
}
