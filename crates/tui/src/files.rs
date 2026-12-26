//! The files an app touches, as a tree with totals and activity per folder.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

use appscope_common::AppId;
use appscope_common::protocol::{FileOps, FileUse};

use crate::sort::{Col, List, Sorting};

/// Activity is averaged over this many readings, about three seconds.
const WINDOW: usize = 4;
/// Folders with more items directly inside start closed.
const OPEN_UP_TO: usize = 12;

pub struct Files {
    pub app: AppId,
    pub error: Option<String>,
    samples: VecDeque<(Instant, HashMap<String, FileOps>)>,
    /// Folders the user opened or closed.
    toggled: HashMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub path: String,
    pub name: String,
    pub depth: usize,
    /// For folders: whether it is open.
    pub open: Option<bool>,
    pub files: usize,
    pub total: FileOps,
    /// Per second.
    pub now: FileOps,
}

#[derive(Default)]
struct Node {
    children: BTreeMap<String, Node>,
    files: usize,
    total: FileOps,
    now: FileOps,
}

impl Files {
    pub fn new(app: AppId) -> Self {
        Self {
            app,
            error: None,
            samples: VecDeque::new(),
            toggled: HashMap::new(),
        }
    }

    pub fn add(&mut self, at: Instant, list: Result<Vec<FileUse>, String>) {
        let list = match list {
            Ok(list) => list,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        self.error = None;
        let mut files: HashMap<String, FileOps> = HashMap::new();
        for f in list {
            *files.entry(f.path).or_default() += f.ops;
        }
        if self.samples.len() == WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back((at, files));
    }

    pub fn is_empty(&self) -> bool {
        self.samples.back().is_none_or(|(_, f)| f.is_empty())
    }

    /// Number of files, totals, and activity per second.
    pub fn summary(&self) -> (usize, FileOps, FileOps) {
        let root = self.tree();
        (root.files, root.total, root.now)
    }

    fn tree(&self) -> Node {
        let mut root = Node::default();
        let Some((last, files)) = self.samples.back() else {
            return root;
        };
        let (first, before) = self.samples.front().expect("not empty");
        let millis = last.duration_since(*first).as_millis() as u64;
        for (path, total) in files {
            let now = if millis == 0 {
                FileOps::default()
            } else {
                // A file missing from the first reading was used since then.
                total
                    .since(before.get(path).copied().unwrap_or_default())
                    .per_second(millis)
            };
            let mut node = &mut root;
            node.count(*total, now);
            for part in path.split('/').filter(|p| !p.is_empty()) {
                node = node.children.entry(part.to_owned()).or_default();
                node.count(*total, now);
            }
        }
        root
    }

    pub fn rows(&self, sorting: &Sorting) -> Vec<Row> {
        let mut out = Vec::new();
        self.flatten(&self.tree(), "", 0, sorting, &mut out);
        out
    }

    fn flatten(&self, node: &Node, parent: &str, depth: usize, sorting: &Sorting, out: &mut Vec<Row>) {
        let mut children: Vec<_> = node.children.iter().collect();
        children.sort_by_key(|(_, n)| std::cmp::Reverse((n.total.io.total(), n.total.opens)));
        sorting.sort(List::Files, &mut children, |col, (name, n)| match col {
            Col::Name => name.as_str().into(),
            Col::ReadNow => n.now.io.read.into(),
            Col::WrittenNow => n.now.io.written.into(),
            Col::Read => n.total.io.read.into(),
            Col::Written => n.total.io.written.into(),
            Col::Opened => n.total.opens.into(),
            Col::Ops => (n.now.reads + n.now.writes + n.now.opens).into(),
            _ => n.total.io.total().into(),
        });
        for (name, mut node) in children {
            let mut name = name.clone();
            // Folders with nothing but one folder inside share its line.
            while let Some((inner, next)) = node.children.iter().next()
                && node.children.len() == 1
                && !next.children.is_empty()
            {
                name = format!("{name}/{inner}");
                node = next;
            }
            // An incomplete path starts with "…" instead of the root.
            let path = if parent.is_empty() && name.starts_with('…') {
                name.clone()
            } else {
                format!("{parent}/{name}")
            };
            let folder = !node.children.is_empty();
            let open = folder.then(|| {
                let start = depth == 0 || node.children.len() <= OPEN_UP_TO;
                self.toggled.get(&path).copied().unwrap_or(start)
            });
            out.push(Row {
                name: if depth == 0 { path.clone() } else { name },
                path: path.clone(),
                depth,
                open,
                files: node.files,
                total: node.total,
                now: node.now,
            });
            if open == Some(true) {
                self.flatten(node, &path, depth + 1, sorting, out);
            }
        }
    }

    pub fn set_open(&mut self, path: &str, open: bool) {
        self.toggled.insert(path.to_owned(), open);
    }
}

impl Node {
    fn count(&mut self, total: FileOps, now: FileOps) {
        self.files += 1;
        self.total += total;
        self.now += now;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use appscope_common::{AppKind, DiskIo};

    use super::*;

    fn file(path: &str, pid: u32, written: u64) -> FileUse {
        let io = DiskIo { read: 0, written };
        FileUse {
            path: path.into(),
            pid,
            ops: FileOps {
                io,
                opens: 1,
                reads: 0,
                writes: written / 10,
            },
        }
    }

    #[test]
    fn builds_a_tree_with_sums_and_rates() {
        let mut f = Files::new(AppId {
            kind: AppKind::Program,
            id: "x".into(),
        });
        let start = Instant::now();
        f.add(
            start,
            Ok(vec![file("/home/u/a/one", 1, 100), file("/home/u/b/two", 1, 50)]),
        );
        assert_eq!(f.summary().2, FileOps::default());
        let later = vec![
            file("/home/u/a/one", 1, 300),
            file("/home/u/a/one", 2, 100),
            file("/home/u/b/two", 1, 50),
            file("/etc/hosts", 1, 0),
        ];
        f.add(start + Duration::from_secs(2), Ok(later));
        let shown = |f: &Files| -> Vec<String> {
            f.rows(&Sorting::default())
                .iter()
                .map(|r| format!("{}{}", " ".repeat(r.depth), r.name))
                .collect()
        };
        assert_eq!(
            shown(&f),
            ["/home/u", " a", "  one", " b", "  two", "/etc", " hosts"]
        );
        let rows = f.rows(&Sorting::default());
        assert_eq!(
            (rows[0].files, rows[0].total.io.written, rows[0].now.io.written),
            (2, 450, 150)
        );
        assert_eq!((rows[2].total.opens, rows[2].now.writes), (2, 15));
        f.set_open("/home/u/a", false);
        assert_eq!(shown(&f), ["/home/u", " a", " b", "  two", "/etc", " hosts"]);
        assert_eq!(rows[2].path, "/home/u/a/one");
    }

    #[test]
    fn big_folders_start_closed_and_cut_paths_stay_marked() {
        let mut f = Files::new(AppId {
            kind: AppKind::Program,
            id: "x".into(),
        });
        let mut list: Vec<_> = (0..40).map(|i| file(&format!("/srv/big/{i}"), 1, 1)).collect();
        list.push(file("/srv/small", 1, 1));
        list.push(file("…/deep/file", 1, 1));
        f.add(Instant::now(), Ok(list));
        let rows = f.rows(&Sorting::default());
        assert_eq!(rows.len(), 5);
        assert_eq!(
            (rows[1].name.as_str(), rows[1].open, rows[1].files),
            ("big", Some(false), 40)
        );
        assert_eq!(rows[3].name, "…/deep");
    }
}
