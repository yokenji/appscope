//! What fills a file system, folder by folder. Only reads names and sizes.

use std::collections::HashSet;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::Duration;

use appscope_common::usage::{Amount, Found, Node};

use crate::containers;

/// Anything smaller is only counted, so that millions of files stay small in memory.
const SMALL: u64 = 1 << 20;
const TELL_EVERY: Duration = Duration::from_millis(250);

struct Folder {
    id: usize,
    parent: usize,
    node: Node,
}

struct Job {
    id: usize,
    parent: usize,
    path: PathBuf,
}

#[derive(Default)]
struct Queue {
    jobs: Vec<Job>,
    /// Workers that may still add folders.
    busy: usize,
    given: usize,
}

struct Scan<'a> {
    device: u64,
    mounts: HashSet<PathBuf>,
    queue: Mutex<Queue>,
    more: Condvar,
    /// Files with several names count once.
    links: Mutex<HashSet<u64>>,
    files: AtomicU64,
    bytes: AtomicU64,
    closed: Mutex<Vec<PathBuf>>,
    cancel: &'a AtomicBool,
}

/// Everything about the file system that is mounted here. `tell` as for `scan`.
pub fn read(mount: &str, tell: impl Fn(Amount) -> bool) -> Option<Found> {
    let mut found = scan(Path::new(mount), tell)?;
    found.docker = docker(&found.closed);
    // The same number as in the list of disks.
    let in_use = |v: rustix::fs::StatVfs| v.f_blocks.saturating_sub(v.f_bfree) * v.f_frsize;
    found.used = rustix::fs::statvfs(mount).map_or(0, in_use);
    Some(found)
}

/// Docker's own folder is closed to most users, but Docker tells the sizes.
fn docker(closed: &[String]) -> Option<Node> {
    if closed.is_empty() {
        return None;
    }
    let place = containers::folder()?;
    if !closed.iter().any(|c| Path::new(&place).starts_with(c)) {
        return None;
    }
    let part = |(name, bytes): (String, u64)| Node {
        name,
        bytes,
        ..Node::default()
    };
    let use_ = containers::disk_use()?;
    let volumes = Node {
        folder: !use_.volumes.is_empty(),
        bytes: use_.volumes.iter().map(|(_, n)| n).sum(),
        children: use_.volumes.into_iter().map(part).collect(),
        name: "Volumes".into(),
        ..Node::default()
    };
    let mut children = vec![
        part(("Images".into(), use_.images)),
        part(("Containers".into(), use_.containers)),
        volumes,
        part(("Build cache".into(), use_.build_cache)),
    ];
    children.retain(|c| c.bytes > 0);
    Some(finish(Node {
        name: "Docker".into(),
        bytes: children.iter().map(|c| c.bytes).sum(),
        folder: true,
        children,
        ..Node::default()
    }))
}

/// Reads one file system. `tell` hears how far it is and can stop it by
/// returning `false`.
fn scan(root: &Path, tell: impl Fn(Amount) -> bool) -> Option<Found> {
    let meta = fs::symlink_metadata(root).ok()?;
    let cancel = AtomicBool::new(false);
    let first = Job {
        id: 0,
        parent: 0,
        path: root.to_owned(),
    };
    let scan = Scan {
        device: meta.dev(),
        mounts: mounts(&fs::read("/proc/self/mountinfo").unwrap_or_default()),
        queue: Mutex::new(Queue {
            jobs: vec![first],
            busy: 0,
            given: 1,
        }),
        more: Condvar::new(),
        links: Mutex::default(),
        files: AtomicU64::new(0),
        bytes: AtomicU64::new(meta.blocks() * 512),
        closed: Mutex::default(),
        cancel: &cancel,
    };
    if !tell(Amount::default()) {
        return None;
    }
    // Half of the processor at most: the user is working too.
    let workers = thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 4));
    let folders = thread::scope(|s| {
        let workers: Vec<_> = (0..workers).map(|_| s.spawn(|| scan.work())).collect();
        while workers.iter().any(|w| !w.is_finished()) {
            let now = Amount {
                files: scan.files.load(Ordering::Relaxed),
                bytes: scan.bytes.load(Ordering::Relaxed),
            };
            if !tell(now) {
                cancel.store(true, Ordering::Relaxed);
                scan.more.notify_all();
                break;
            }
            // Small file systems are ready long before the next message.
            for _ in 0..25 {
                if workers.iter().all(|w| w.is_finished()) {
                    break;
                }
                thread::sleep(TELL_EVERY / 25);
            }
        }
        let done = workers.into_iter().filter_map(|w| w.join().ok());
        done.flatten().collect::<Vec<Folder>>()
    });
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut root_node = tree(folders)?;
    root_node.name = root.display().to_string();
    root_node.bytes += meta.blocks() * 512;
    let mut closed = scan.closed.into_inner().ok()?;
    closed.sort_unstable();
    Some(Found {
        root: root_node,
        closed: closed.iter().map(|c| c.display().to_string()).collect(),
        least: SMALL,
        ..Found::default()
    })
}

impl Scan<'_> {
    fn work(&self) -> Vec<Folder> {
        // On Linux this is about this thread only.
        let _ = rustix::process::setpriority_process(None, 15);
        let mut out = Vec::new();
        while let Some(job) = self.next() {
            let (node, inside) = self.read(&job.path);
            let mut queue = self.queue.lock().expect("no worker panics");
            for path in inside {
                queue.given += 1;
                let id = queue.given - 1;
                queue.jobs.push(Job {
                    id,
                    parent: job.id,
                    path,
                });
            }
            queue.busy -= 1;
            drop(queue);
            self.more.notify_all();
            out.push(Folder {
                id: job.id,
                parent: job.parent,
                node,
            });
        }
        out
    }

    fn next(&self) -> Option<Job> {
        let mut queue = self.queue.lock().expect("no worker panics");
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return None;
            }
            // The last one added, so that the list of folders to do stays short.
            if let Some(job) = queue.jobs.pop() {
                queue.busy += 1;
                return Some(job);
            }
            if queue.busy == 0 {
                self.more.notify_all();
                return None;
            }
            queue = self.more.wait(queue).expect("no worker panics");
        }
    }

    /// One folder without what is in the folders inside it.
    fn read(&self, path: &Path) -> (Node, Vec<PathBuf>) {
        let mut node = Node {
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            folder: true,
            ..Node::default()
        };
        let mut inside = Vec::new();
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(e) => {
                // Folders that went away in the meantime are not worth telling.
                if e.kind() != std::io::ErrorKind::NotFound {
                    let mut closed = self.closed.lock().expect("no worker panics");
                    closed.push(path.to_owned());
                }
                return (node, inside);
            }
        };
        for entry in entries.flatten() {
            let folder = entry.file_type().is_ok_and(|t| t.is_dir());
            // Before asking anything about it: a network drive may not answer.
            if folder && self.mounts.contains(&entry.path()) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.dev() != self.device {
                continue;
            }
            let bytes = meta.blocks() * 512;
            if folder {
                node.bytes += bytes;
                inside.push(entry.path());
                continue;
            }
            if meta.nlink() > 1 && !self.links.lock().expect("no worker panics").insert(meta.ino()) {
                continue;
            }
            node.bytes += bytes;
            node.files += 1;
            if bytes >= SMALL {
                node.children.push(Node {
                    name: entry.file_name().to_string_lossy().into_owned(),
                    bytes,
                    files: 1,
                    ..Node::default()
                });
            } else {
                node.small.files += 1;
                node.small.bytes += bytes;
            }
        }
        self.files.fetch_add(node.files, Ordering::Relaxed);
        self.bytes.fetch_add(node.bytes, Ordering::Relaxed);
        (node, inside)
    }
}

/// Puts every folder in the one above it and adds up the sizes.
fn tree(mut folders: Vec<Folder>) -> Option<Node> {
    folders.sort_unstable_by_key(|f| f.id);
    // A folder always has a higher number than the one it is in.
    while folders.len() > 1 {
        let Folder { parent, node, .. } = folders.pop()?;
        let above = &mut folders[parent].node;
        above.bytes += node.bytes;
        above.files += node.files;
        if node.bytes >= SMALL {
            above.children.push(finish(node));
        } else {
            above.small.files += node.files;
            above.small.bytes += node.bytes;
        }
    }
    folders.pop().map(|f| finish(f.node))
}

fn finish(mut node: Node) -> Node {
    node.children
        .sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    node.children.shrink_to_fit();
    node
}

/// Where other file systems start, or the same one is shown again.
fn mounts(info: &[u8]) -> HashSet<PathBuf> {
    let places = info.split(|b| *b == b'\n').filter_map(|l| {
        let place = l.split(|b| *b == b' ').nth(4)?;
        Some(PathBuf::from(std::ffi::OsString::from_vec(unescape(place))))
    });
    places.collect()
}

/// Spaces and such are written as `\040`.
fn unescape(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let [first, tail @ ..] = rest {
        let code = tail
            .get(..3)
            .filter(|_| *first == b'\\')
            .and_then(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 8).ok());
        out.push(code.unwrap_or(*first));
        rest = if code.is_some() { &tail[3..] } else { tail };
    }
    out
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use super::*;

    #[test]
    fn agrees_with_du_and_lists_only_what_is_large() {
        let dir = std::env::temp_dir().join(format!("appscope-usage-{}", std::process::id()));
        for inside in ["big/deep", "small", "closed"] {
            fs::create_dir_all(dir.join(inside)).unwrap();
        }
        let write = |name: &str, size: usize| fs::write(dir.join(name), vec![1; size]).unwrap();
        write("big/deep/film", 5 << 20);
        write("big/notes", 3000);
        write("photo", 2 << 20);
        for i in 0..100 {
            write(&format!("small/{i}"), 100);
        }
        fs::hard_link(dir.join("photo"), dir.join("same photo")).unwrap();
        std::os::unix::fs::symlink("/usr", dir.join("elsewhere")).unwrap();
        fs::set_permissions(dir.join("closed"), fs::Permissions::from_mode(0o000)).unwrap();
        let found = scan(&dir, |_| true);
        let stopped = scan(&dir, |_| false);
        let du = Command::new("du")
            .args(["-sx", "-B1"])
            .arg(&dir)
            .output()
            .unwrap();
        // Root may look everywhere.
        let closed = u64::from(fs::read_dir(dir.join("closed")).is_err());
        fs::set_permissions(dir.join("closed"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        let Found {
            root, closed: seen, ..
        } = found.unwrap();
        assert!(stopped.is_none());
        assert_eq!(seen.len() as u64, closed);
        let du = String::from_utf8(du.stdout).unwrap();
        assert_eq!(du.split_whitespace().next().unwrap(), root.bytes.to_string());
        // The film, the notes, the photo once, the link and the small ones.
        assert_eq!(root.files, 104);
        assert_eq!(
            (root.children[0].name.as_str(), root.children[0].files),
            ("big", 2)
        );
        assert_eq!(root.children[0].children[0].children[0].name, "film");
        assert!(root.children[1].name.contains("photo") && !root.children[1].folder);
        assert_eq!((root.children.len(), root.small.files), (2, 101));
    }

    #[test]
    fn reads_places_with_spaces() {
        let info = b"29 1 259:2 / / rw - ext4 /dev/a rw\n30 29 0:5 / /media/My\\040disk rw - nfs b rw\n";
        let found = mounts(info);
        assert!(found.contains(Path::new("/")) && found.contains(Path::new("/media/My disk")));
        assert_eq!(unescape(br"a\b\1"), br"a\b\1");
    }
}
