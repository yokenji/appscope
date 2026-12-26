//! What fills a disk: a tree of folders, and the form in which a server sends it.

use serde::{Deserialize, Serialize};

/// Linux allows no longer paths, so anything deeper is no real folder.
const DEEPEST: usize = 2100;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    /// Space really taken, like `du`.
    pub bytes: u64,
    /// The files in it; 1 for a file.
    pub files: u64,
    pub folder: bool,
    /// The largest first.
    pub children: Vec<Node>,
    /// Everything in this folder that is too small to list.
    pub small: Amount,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Amount {
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Found {
    pub root: Node,
    /// Folders this user may not look into.
    pub closed: Vec<String>,
    /// What Docker says about its own folder, when that is one of them.
    pub docker: Option<Node>,
    /// In use on this disk at that moment.
    pub used: u64,
    /// Smaller things are not listed one by one.
    pub least: u64,
}

/// A tree as a list, each node behind the one it is in. That way a server
/// cannot send something that is endlessly deep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flat {
    depth: u32,
    name: String,
    bytes: u64,
    files: u64,
    folder: bool,
    small: Amount,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Packed {
    root: Vec<Flat>,
    closed: Vec<String>,
    docker: Vec<Flat>,
    used: u64,
    least: u64,
}

/// How far the reading of a disk is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Progress<T> {
    Reading(Amount),
    Ready(Box<T>),
    Failed,
}

impl Found {
    /// Keeps about this many of the largest, to send less over the network.
    pub fn pack(mut self, most: usize) -> Packed {
        let mut sizes = Vec::new();
        sizes_of(&self.root, &mut sizes);
        if sizes.len() > most {
            sizes.sort_unstable_by_key(|n| std::cmp::Reverse(*n));
            self.least = self.least.max(sizes[most] + 1);
            fold_small(&mut self.root, self.least);
        }
        let flat = |node: Node| {
            let mut out = Vec::new();
            flatten(node, 0, &mut out);
            out
        };
        Packed {
            root: flat(self.root),
            closed: self.closed,
            docker: self.docker.map(flat).unwrap_or_default(),
            used: self.used,
            least: self.least,
        }
    }
}

impl Packed {
    /// `None` when this is no tree.
    pub fn unpack(self) -> Option<Found> {
        Some(Found {
            root: build(self.root)?,
            closed: self.closed,
            docker: if self.docker.is_empty() {
                None
            } else {
                Some(build(self.docker)?)
            },
            used: self.used,
            least: self.least,
        })
    }
}

fn sizes_of(node: &Node, out: &mut Vec<u64>) {
    for child in &node.children {
        out.push(child.bytes);
        sizes_of(child, out);
    }
}

fn fold_small(node: &mut Node, least: u64) {
    for child in std::mem::take(&mut node.children) {
        if child.bytes < least {
            node.small.files += child.files;
            node.small.bytes += child.bytes;
        } else {
            node.children.push(child);
        }
    }
    for child in &mut node.children {
        fold_small(child, least);
    }
}

fn flatten(node: Node, depth: u32, out: &mut Vec<Flat>) {
    out.push(Flat {
        depth,
        name: node.name,
        bytes: node.bytes,
        files: node.files,
        folder: node.folder,
        small: node.small,
    });
    for child in node.children {
        flatten(child, depth + 1, out);
    }
}

fn build(list: Vec<Flat>) -> Option<Node> {
    // The node that is being filled at every depth.
    let mut open: Vec<Node> = Vec::new();
    let close = |open: &mut Vec<Node>, depth: usize| {
        while open.len() > depth.max(1) {
            let done = open.pop().expect("longer than one");
            open.last_mut().expect("not empty").children.push(done);
        }
    };
    for f in list {
        let depth = f.depth as usize;
        // The first is the root, and nothing skips a level.
        if depth > open.len() || depth > DEEPEST || (depth == 0) != open.is_empty() {
            return None;
        }
        close(&mut open, depth);
        open.push(Node {
            name: f.name,
            bytes: f.bytes,
            files: f.files,
            folder: f.folder,
            children: Vec::new(),
            small: f.small,
        });
    }
    close(&mut open, 1);
    open.pop()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, bytes: u64, children: Vec<Node>) -> Node {
        Node {
            name: name.into(),
            bytes,
            files: 1,
            folder: !children.is_empty(),
            children,
            small: Amount::default(),
        }
    }

    fn found() -> Found {
        let deep = node("c", 60, vec![node("d", 50, vec![]), node("e", 5, vec![])]);
        let root = vec![
            node("a", 90, vec![deep, node("f", 20, vec![])]),
            node("b", 7, vec![]),
        ];
        Found {
            root: node("/", 100, root),
            closed: vec!["/root".into()],
            docker: Some(node("Docker", 9, vec![node("Images", 9, vec![])])),
            used: 120,
            least: 3,
        }
    }

    #[test]
    fn arrives_as_it_was_sent() {
        assert_eq!(found().pack(100).unpack(), Some(found()));
        let bare = Found::default();
        assert_eq!(bare.clone().pack(9).unpack(), Some(bare));
    }

    #[test]
    fn sends_only_the_largest_and_still_counts_the_rest() {
        let small = found().pack(4).unpack().unwrap();
        assert_eq!(small.least, 8);
        let rest = |files, bytes| Amount { files, bytes };
        assert_eq!((small.root.small, small.root.children.len()), (rest(1, 7), 1));
        let deep = &small.root.children[0].children[0];
        assert_eq!((deep.small, deep.children.len()), (rest(1, 5), 1));
        assert_eq!(small.root.bytes, 100);
    }

    #[test]
    fn refuses_what_is_no_tree() {
        let flat = |depth| Flat {
            depth,
            name: "x".into(),
            bytes: u64::MAX,
            files: 1,
            folder: true,
            small: Amount::default(),
        };
        assert!(build(vec![]).is_none());
        assert!(build(vec![flat(1)]).is_none());
        assert!(build(vec![flat(0), flat(0)]).is_none());
        assert!(build(vec![flat(0), flat(2)]).is_none());
        assert!(build((0..1_000_000).map(flat).collect()).is_none());
        assert!(build((0..2000).map(flat).collect()).is_some());
    }
}
