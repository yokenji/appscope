//! What fills the disks of this PC: the state of that page. It only shows.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::time::Instant;

use appscope_collector::usage;
use appscope_common::Filesystem;
use appscope_common::usage::{Amount, Found, Node};
use ratatui::crossterm::event::KeyCode;

use crate::app::count;
use crate::format::{bytes, duration};
use crate::sort::{Col, List, Sorting};
use crate::source::Update;

/// A smaller difference says nothing.
const WORTH_TELLING: u64 = 100 << 20;
const LARGEST: usize = 500;

pub type Progress = appscope_common::usage::Progress<Usage>;

/// One disk that was read.
pub struct Usage {
    found: Found,
    at: Instant,
    /// Path and size, the largest first.
    largest: Vec<(String, u64)>,
}

impl Usage {
    pub fn new(found: Found) -> Self {
        let mut sizes = Vec::new();
        each_file(&found.root, "", &mut |_, _, n| sizes.push(n));
        sizes.sort_unstable_by_key(|n| Reverse(*n));
        let least = sizes.get(LARGEST).copied().unwrap_or(0);
        let mut largest = Vec::new();
        each_file(&found.root, "", &mut |folder, name, n| {
            if n >= least {
                largest.push((format!("{folder}/{name}"), n));
            }
        });
        largest.sort_by_key(|(_, n)| Reverse(*n));
        largest.truncate(LARGEST);
        Self {
            found,
            at: Instant::now(),
            largest,
        }
    }

    /// Space that nobody told about.
    fn missing(&self) -> u64 {
        let docker = self.found.docker.as_ref().map_or(0, |d| d.bytes);
        let known = self.found.root.bytes.saturating_add(docker);
        self.found.used.saturating_sub(known)
    }
}

fn each_file(node: &Node, above: &str, tell: &mut impl FnMut(&str, &str, u64)) {
    let path = join(above, &node.name);
    for child in &node.children {
        if child.folder {
            each_file(child, &path, tell);
        } else {
            tell(path.trim_end_matches('/'), &child.name, child.bytes);
        }
    }
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{}/{name}", folder.trim_end_matches('/'))
    }
}

/// Runs in its own thread and stops when the screen is gone.
pub fn read(mount: &str, updates: &Sender<Update>) {
    let tell = |progress| updates.send(Update::Usage(mount.to_owned(), progress)).is_ok();
    let found = usage::read(mount, |amount| tell(Progress::Reading(amount)));
    tell(ready(found));
}

pub fn ready(found: Option<Found>) -> Progress {
    found.map_or(Progress::Failed, |f| Progress::Ready(Box::new(Usage::new(f))))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Disk,
    Folder,
    File,
    /// Something to know, not something on the disk.
    Note,
}

/// One line of the page.
#[derive(Debug, Clone)]
pub struct Row {
    /// Stays the same while the numbers change.
    id: String,
    pub name: String,
    pub kind: Kind,
    pub depth: usize,
    pub open: Option<bool>,
    pub bytes: Option<u64>,
    /// 0 when that says nothing.
    pub files: u64,
    /// Of the disk; for the disk itself how full it is.
    pub share: Option<f64>,
    /// Shown while this line is selected.
    pub about: String,
}

#[derive(Default)]
pub struct Disks {
    /// The page is on screen.
    pub on: bool,
    /// The largest files instead of the folders.
    pub largest: bool,
    /// Another connection to this server would show more.
    pub sudo_helps: bool,
    disks: HashMap<String, Progress>,
    /// What the user opened, by the name of its line.
    open: HashMap<String, bool>,
    pub rows: Vec<Row>,
    selected: Option<String>,
}

impl Disks {
    pub fn update(&mut self, mount: String, progress: Progress) {
        if matches!(progress, Progress::Failed) {
            // Opening it again tries again.
            self.open.remove(&mount);
        }
        self.disks.insert(mount, progress);
    }

    pub fn select(&mut self, i: Option<usize>) {
        self.selected = i.and_then(|i| self.rows.get(i)).map(|r| r.id.clone());
    }

    pub fn reading(&self) -> bool {
        self.disks.values().any(|s| matches!(s, Progress::Reading(_)))
    }

    /// The disk of a line: the last one above it.
    fn disk_of(&self, i: usize) -> Option<String> {
        let above = self.rows.get(..=i)?;
        above.iter().rfind(|r| r.kind == Kind::Disk).map(|r| r.id.clone())
    }

    /// Reads the disk again, unless that is happening already.
    pub fn again(&mut self, i: usize) -> Option<String> {
        if self.largest {
            return None;
        }
        let mount = self.disk_of(i)?;
        if matches!(self.disks.get(&mount), Some(Progress::Reading(_))) {
            return None;
        }
        self.disks
            .insert(mount.clone(), Progress::Reading(Amount::default()));
        self.open.insert(mount.clone(), true);
        Some(mount)
    }

    /// Opens or closes a line; left on a closed one goes up. Gives the line to
    /// select, and the disk to read when this is the first time.
    pub fn fold(&mut self, i: usize, code: KeyCode) -> (usize, Option<String>) {
        let Some(row) = self.rows.get(i).cloned() else {
            return (i, None);
        };
        let open = match (code, row.open) {
            (KeyCode::Enter, Some(open)) => !open,
            (KeyCode::Right, Some(false)) => true,
            (KeyCode::Left, Some(true)) => false,
            (KeyCode::Left, _) => {
                let up = self.rows[..i].iter().rposition(|r| r.depth < row.depth);
                return (up.unwrap_or(i), None);
            }
            _ => return (i, None),
        };
        self.open.insert(row.id.clone(), open);
        let known = matches!(
            self.disks.get(&row.id),
            Some(Progress::Reading(_) | Progress::Ready(_))
        );
        let start = open && row.kind == Kind::Disk && !known;
        (i, start.then(|| self.again(i)).flatten())
    }

    fn is_open(&self, id: &str) -> bool {
        self.open.get(id).copied().unwrap_or_default()
    }

    /// Makes the lines, and tells where the selected one is now.
    pub fn prepare(&mut self, disks: &[Filesystem], sorting: &Sorting) -> Option<usize> {
        self.rows = if self.largest {
            self.largest_files(sorting)
        } else {
            self.tree(disks, sorting)
        };
        let id = self.selected.as_ref()?;
        self.rows.iter().position(|r| r.id == *id)
    }

    fn largest_files(&self, sorting: &Sorting) -> Vec<Row> {
        let mut out = Vec::new();
        for state in self.disks.values() {
            let Progress::Ready(usage) = state else {
                continue;
            };
            out.extend(usage.largest.iter().map(|(path, n)| Row {
                id: path.clone(),
                name: path.clone(),
                kind: Kind::File,
                depth: 0,
                open: None,
                bytes: Some(*n),
                files: 0,
                share: Some(share(*n, usage.found.used)),
                about: path.clone(),
            }));
        }
        out.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.id.cmp(&b.id)));
        out.truncate(LARGEST);
        sort(sorting, &mut out);
        out
    }

    fn tree(&self, disks: &[Filesystem], sorting: &Sorting) -> Vec<Row> {
        let mut roots: Vec<Row> = disks
            .iter()
            .map(|d| {
                let (files, about) = match self.disks.get(&d.mount) {
                    Some(Progress::Ready(u)) => (
                        u.found.root.files,
                        format!(
                            "{} of {} in use. Read {} ago.",
                            bytes(d.used),
                            bytes(d.total),
                            duration(u.at.elapsed().as_secs())
                        ),
                    ),
                    Some(Progress::Reading(_)) => (0, "This can take a minute on a large disk.".into()),
                    Some(Progress::Failed) => {
                        (0, "This disk could not be read. Press Enter to try again.".into())
                    }
                    None => (0, "Press Enter to see what fills this disk.".into()),
                };
                Row {
                    id: d.mount.clone(),
                    name: d.mount.clone(),
                    kind: Kind::Disk,
                    depth: 0,
                    open: Some(self.is_open(&d.mount)),
                    bytes: Some(d.used),
                    files,
                    share: Some(share(d.used, d.total)),
                    about,
                }
            })
            .collect();
        roots.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.id.cmp(&b.id)));
        sort(sorting, &mut roots);
        let mut out = Vec::new();
        for root in roots {
            let mount = root.id.clone();
            let open = root.open == Some(true);
            out.push(root);
            match self.disks.get(&mount) {
                Some(Progress::Ready(usage)) if open => self.inside_disk(usage, sorting, &mut out),
                Some(Progress::Reading(n)) if open => {
                    let name = match n.files {
                        0 => "Reading…".into(),
                        files => format!(
                            "Reading… {} and {} so far",
                            count(files as usize, "file", "files"),
                            bytes(n.bytes)
                        ),
                    };
                    let about = "This can take a minute on a large disk.";
                    out.push(note(&mount, "reading", name, about.into()));
                }
                _ => {}
            }
        }
        out
    }

    /// The folders, and the space that this user can not look into.
    fn inside_disk(&self, usage: &Usage, sorting: &Sorting, out: &mut Vec<Row>) {
        let mount = &usage.found.root.name;
        let mut extra = Vec::new();
        if let Some(docker) = &usage.found.docker {
            let mut row = self.row(docker, &format!("{mount}\0docker"), 1, usage.found.used);
            row.about = "As Docker tells it. Its own folder needs admin rights.".into();
            extra.push((row, Some(docker)));
        }
        let missing = usage.missing();
        if missing >= WORTH_TELLING {
            let closed = &usage.found.closed;
            let id = format!("{mount}\0closed");
            let (name, about) = if closed.is_empty() {
                (
                    "Not in any folder",
                    "For example deleted files that a program still has open.".into(),
                )
            } else {
                let folders = count(closed.len(), "folder", "folders");
                let how = if self.sudo_helps {
                    " Connect with sudo to see them."
                } else {
                    ""
                };
                let about = format!("{folders} here can only be opened with admin rights.{how}");
                ("Not visible to you", about)
            };
            let mut row = note(mount, "closed", name.into(), about);
            row.open = (!closed.is_empty()).then(|| self.is_open(&id));
            row.bytes = Some(missing);
            row.share = Some(share(missing, usage.found.used));
            extra.push((row, None));
        }
        let root = &usage.found.root;
        self.inside(root, mount, 1, usage, extra, sorting, out);
    }

    #[allow(clippy::too_many_arguments)]
    fn inside<'a>(
        &self,
        node: &'a Node,
        path: &str,
        depth: usize,
        usage: &'a Usage,
        extra: Vec<(Row, Option<&'a Node>)>,
        sorting: &Sorting,
        out: &mut Vec<Row>,
    ) {
        let mut rows: Vec<(Row, Option<&Node>)> = extra;
        rows.extend(node.children.iter().map(|c| {
            let row = self.row(c, &join(path, &c.name), depth, usage.found.used);
            (row, Some(c))
        }));
        rows.sort_by_key(|(r, _)| Reverse(r.bytes));
        sorting.sort(List::Usage, &mut rows, |col, (r, _)| value(col, r));
        for (row, inner) in rows {
            let (id, open) = (row.id.clone(), row.open == Some(true));
            out.push(row);
            match inner {
                Some(inner) if open => self.inside(inner, &id, depth + 1, usage, Vec::new(), sorting, out),
                None if open => out.extend(usage.found.closed.iter().map(|folder| {
                    let name = folder.clone();
                    let about = format!("{name}: its size is not known.");
                    let mut row = note(&id, &name, name.clone(), about);
                    row.depth = depth + 1;
                    row
                })),
                _ => {}
            }
        }
        if node.small.files > 0 {
            let name = if node.children.is_empty() {
                "small files"
            } else {
                "other small files"
            };
            let least = bytes(usage.found.least);
            let about = format!("Files and folders smaller than {least} are not listed one by one.");
            let mut row = note(path, "small", name.into(), about);
            row.depth = depth;
            row.bytes = Some(node.small.bytes);
            row.files = node.small.files;
            row.share = Some(share(node.small.bytes, usage.found.used));
            out.push(row);
        }
    }

    fn row(&self, node: &Node, id: &str, depth: usize, used: u64) -> Row {
        let folder = node.folder;
        Row {
            id: id.to_owned(),
            name: node.name.clone(),
            kind: if folder { Kind::Folder } else { Kind::File },
            depth,
            open: folder.then(|| self.is_open(id)),
            bytes: Some(node.bytes),
            files: if folder { node.files } else { 0 },
            share: Some(share(node.bytes, used)),
            // Docker's own names are no paths.
            about: if id.contains('\0') {
                node.name.clone()
            } else {
                id.to_owned()
            },
        }
    }
}

fn note(parent: &str, what: &str, name: String, about: String) -> Row {
    Row {
        id: format!("{parent}\0{what}"),
        name,
        kind: Kind::Note,
        depth: 1,
        open: None,
        bytes: None,
        files: 0,
        share: None,
        about,
    }
}

fn share(part: u64, all: u64) -> f64 {
    part as f64 / all.max(1) as f64
}

fn value(col: Col, r: &Row) -> crate::sort::Value {
    match col {
        Col::Name => r.name.as_str().into(),
        Col::Files => r.files.into(),
        _ => r.bytes.unwrap_or_default().into(),
    }
}

fn sort(sorting: &Sorting, rows: &mut [Row]) {
    sorting.sort(List::Usage, rows, value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    fn disks() -> Vec<Filesystem> {
        let disk = |mount: &str, used| Filesystem {
            mount: mount.into(),
            kind: "ext4".into(),
            total: 100 << 30,
            used,
        };
        vec![disk("/boot", 1 << 20), disk("/", 91 << 30)]
    }

    fn ready() -> Progress {
        Progress::Ready(Box::new(demo::usage()))
    }

    #[test]
    fn opens_a_disk_and_its_folders() {
        let (mut d, sorting) = (Disks::default(), Sorting::default());
        let names = |d: &Disks| -> Vec<String> { d.rows.iter().map(|r| r.name.clone()).collect() };
        d.prepare(&disks(), &sorting);
        assert_eq!(names(&d), ["/", "/boot"]);
        assert_eq!(d.fold(0, KeyCode::Enter), (0, Some("/".into())));
        d.prepare(&disks(), &sorting);
        assert_eq!(names(&d), ["/", "Reading…", "/boot"]);
        // It is read once, also when it is closed and opened meanwhile.
        d.fold(0, KeyCode::Left);
        d.prepare(&disks(), &sorting);
        assert_eq!(names(&d).len(), 2);
        assert_eq!((d.fold(0, KeyCode::Right), d.again(0)), ((0, None), None));
        d.update("/".into(), ready());
        d.prepare(&disks(), &sorting);
        let wanted = "/, home, Docker, usr, Not visible to you, var, other small files, /boot";
        assert_eq!(names(&d).join(", "), wanted);
        // Everything together is what is in use.
        let all: u64 = d.rows[1..7].iter().filter_map(|r| r.bytes).sum();
        assert!(all.abs_diff(91 << 30) < 1 << 20, "{all}");
        d.select(Some(1));
        d.fold(1, KeyCode::Right);
        assert_eq!(d.prepare(&disks(), &sorting), Some(1));
        let alice = &d.rows[2];
        assert_eq!(
            (alice.name.as_str(), alice.about.as_str()),
            ("alice", "/home/alice")
        );
        assert_eq!(d.fold(2, KeyCode::Left), (1, None));
        assert_eq!(d.again(2), Some("/".into()));
    }

    #[test]
    fn a_disk_that_fails_can_be_tried_again() {
        let mut d = Disks::default();
        d.update("/".into(), Progress::Failed);
        d.prepare(&disks(), &Sorting::default());
        assert!(d.rows[0].about.contains("could not"));
        assert_eq!(d.fold(0, KeyCode::Enter).1, Some("/".into()));
    }

    #[test]
    fn lists_the_largest_files_with_their_path() {
        let mut d = Disks::default();
        d.update("/".into(), ready());
        d.largest = true;
        d.prepare(&disks(), &Sorting::default());
        assert_eq!(d.rows[0].name, "/home/alice/Downloads/old-backup.zip");
        assert!(d.rows.windows(2).all(|w| w[0].bytes >= w[1].bytes));
        assert_eq!(d.again(0), None);
    }
}
