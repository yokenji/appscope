//! Traces which files one app reads and writes, only while someone is looking.

use std::collections::HashSet;
use std::fs;
use std::mem::MaybeUninit;
use std::os::unix::fs::MetadataExt;

use anyhow::{Context, Result};
use appscope_common::protocol::{FileOps, FileUse};
use appscope_common::{App, DiskIo, Unit};
use libbpf_rs::skel::{OpenSkel, Skel, SkelBuilder};
use libbpf_rs::{MapCore, MapFlags, OpenObject};

use appscope_collector::records::{u32_at, u64_at};

#[allow(unused_imports, clippy::all)]
mod skel {
    include!(concat!(env!("OUT_DIR"), "/files.skel.rs"));
}
use skel::{FilesSkel, FilesSkelBuilder};

const WATCH_CGROUP: u64 = 1 << 63;
const PART_LEN: usize = 96;
const MAX_FILES: usize = 2000;

/// Stops tracing when dropped.
pub struct FileTrace {
    // Declared before `object`, which it borrows, so it is dropped first.
    skel: Option<FilesSkel<'static>>,
    object: *mut MaybeUninit<OpenObject>,
    watched: HashSet<u64>,
}

impl FileTrace {
    pub fn attach() -> Result<Self> {
        let object = Box::into_raw(Box::new(MaybeUninit::uninit()));
        let mut trace = Self {
            skel: None,
            object,
            watched: HashSet::new(),
        };
        // SAFETY: `object` stays allocated until Drop, after the skeleton is gone,
        // and nothing else uses the pointer.
        let mut skel = FilesSkelBuilder::default()
            .open(unsafe { &mut *object })
            .context("cannot open the file tracing program")?
            .load()
            .context("the kernel refused the file tracing program")?;
        skel.attach().context("cannot attach the file hooks")?;
        trace.skel = Some(skel);
        Ok(trace)
    }

    fn skel(&self) -> &FilesSkel<'static> {
        self.skel.as_ref().expect("set by attach")
    }

    /// Follows the processes of `app` as they come and go.
    pub fn watch(&mut self, app: Option<&App>) -> Result<()> {
        let mut want: HashSet<u64> = HashSet::new();
        for p in app.into_iter().flat_map(|a| &a.processes) {
            want.insert(u64::from(p.pid));
            // The whole cgroup of a container belongs to it, which also catches
            // processes too short-lived to be listed.
            if matches!(app.and_then(|a| a.unit.as_ref()), Some(Unit::Container(_)))
                && let Some(id) = cgroup_id(p.pid)
            {
                want.insert(id | WATCH_CGROUP);
            }
        }
        let map = &self.skel().maps.watch;
        for id in self.watched.difference(&want) {
            let _ = map.delete(&id.to_ne_bytes());
        }
        for id in want.difference(&self.watched) {
            map.update(&id.to_ne_bytes(), &[1], MapFlags::ANY)?;
        }
        self.watched = want;
        Ok(())
    }

    /// Stops following and starts counting from zero, for another app. Much
    /// cheaper than attaching again, which takes the kernel up to a second.
    pub fn forget(&mut self) {
        let maps = &self.skel().maps;
        // First the watched processes, so that nothing is added after clearing.
        for id in &self.watched {
            let _ = maps.watch.delete(&id.to_ne_bytes());
        }
        let keys: Vec<Vec<u8>> = maps.files.keys().collect();
        for key in keys {
            let _ = maps.files.delete(&key);
        }
        self.watched.clear();
    }

    /// The busiest files first.
    pub fn read(&self) -> Vec<FileUse> {
        let map = &self.skel().maps.files;
        let mut out: Vec<FileUse> = map
            .keys()
            .filter_map(|k| parse(&k, &map.lookup(&k, MapFlags::ANY).ok()??))
            .collect();
        out.sort_by_key(|f| std::cmp::Reverse((f.ops.io.total(), f.ops.opens)));
        out.truncate(MAX_FILES);
        out
    }
}

impl Drop for FileTrace {
    fn drop(&mut self) {
        self.skel = None;
        // SAFETY: created by Box::into_raw in attach; the only borrower is gone.
        drop(unsafe { Box::from_raw(self.object) });
    }
}

fn cgroup_id(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = text.lines().find_map(|l| l.strip_prefix("0::"))?;
    Some(fs::metadata(format!("/sys/fs/cgroup{path}")).ok()?.ino())
}

// The offsets mirror the structs in bpf/files.bpf.c.
fn parse(key: &[u8], value: &[u8]) -> Option<FileUse> {
    let parts = u32_at(value, 40)? as usize;
    let mut path = if u32_at(value, 44)? == 0 {
        "…".to_owned()
    } else {
        String::new()
    };
    let names = value.get(48..)?.as_chunks::<PART_LEN>().0;
    for name in names.iter().take(parts).rev() {
        let len = name.iter().position(|b| *b == 0).unwrap_or(PART_LEN);
        path.push('/');
        path.push_str(&String::from_utf8_lossy(&name[..len]));
        if len == PART_LEN - 1 {
            path.push('…');
        }
    }
    Some(FileUse {
        path,
        pid: u32_at(key, 12)?,
        ops: FileOps {
            io: DiskIo {
                read: u64_at(value, 0)?,
                written: u64_at(value, 8)?,
            },
            opens: u64_at(value, 16)?,
            reads: u64_at(value, 24)?,
            writes: u64_at(value, 32)?,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_paths_from_the_root_down() {
        let mut key = vec![0; 12];
        key.extend(9u32.to_ne_bytes());
        let mut value = Vec::new();
        value.extend(5u64.to_ne_bytes());
        for n in 6u64..=9 {
            value.extend(n.to_ne_bytes());
        }
        value.extend(2u32.to_ne_bytes());
        value.extend(1u32.to_ne_bytes());
        for name in ["b.txt", "home", ""] {
            let mut part = name.as_bytes().to_vec();
            part.resize(PART_LEN, 0);
            value.extend(part);
        }
        let f = parse(&key, &value).unwrap();
        assert_eq!((f.path.as_str(), f.pid), ("/home/b.txt", 9));
        assert_eq!(f.ops.io, DiskIo { read: 5, written: 6 });
        assert_eq!((f.ops.opens, f.ops.reads, f.ops.writes), (7, 8, 9));
        value[44] = 0;
        assert_eq!(parse(&key, &value).unwrap().path, "…/home/b.txt");
    }
}
