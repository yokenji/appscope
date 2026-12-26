//! Which files one app opens, reads and writes. The counting is done by
//! `crates/daemon/bpf/files.bpf.c`, only while someone is looking. The service
//! and the helper on a server each have their own way to load that.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use appscope_common::protocol::{FileOps, FileUse};
use appscope_common::{App, AppId, DiskIo, Snapshot, Unit};

use crate::records::{u32_at, u64_at};

const WATCH_CGROUP: u64 = 1 << 63;
const PART_LEN: usize = 96;
/// Sizes in bytes of the records in the table with files.
pub const KEY: usize = 16;
pub const VALUE: usize = 48 + 16 * PART_LEN;
/// Taking the hooks out of the kernel and putting them back is slow.
const UNLOAD_AFTER: Duration = Duration::from_secs(120);
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// The program in the kernel. Dropping it stops the counting.
pub trait Hooks: Sized {
    fn attach() -> Result<Self, String>;
    /// Counts for a process, or for a cgroup that is marked as one.
    fn watch(&mut self, id: u64) -> Result<(), String>;
    fn unwatch(&mut self, id: u64);
    /// Every key and value in the table with files.
    fn records(&self) -> Vec<(Vec<u8>, Vec<u8>)>;
    fn clear(&mut self);
}

pub struct Tracing<H> {
    hooks: Option<H>,
    failed: Option<(Instant, String)>,
    watched: HashSet<u64>,
    app: Option<AppId>,
    unused_since: Option<Instant>,
}

impl<H> Default for Tracing<H> {
    fn default() -> Self {
        Self {
            hooks: None,
            failed: None,
            watched: HashSet::new(),
            app: None,
            unused_since: None,
        }
    }
}

impl<H: Hooks> Tracing<H> {
    /// The files of `app` since the first time that it was asked for, at most
    /// `limit`, with the busiest first.
    pub fn read(&mut self, app: &AppId, snapshot: &Snapshot, limit: usize) -> Result<Vec<FileUse>, String> {
        self.unused_since = None;
        if let Some((at, why)) = &self.failed
            && at.elapsed() < RETRY_AFTER
        {
            return Err(why.clone());
        }
        self.failed = None;
        let result = self.follow(app, snapshot);
        if let Err(why) = &result {
            self.failed = Some((Instant::now(), why.clone()));
            self.unload();
        }
        result?;
        let records = self.hooks.as_ref().map(H::records).unwrap_or_default();
        let mut out: Vec<FileUse> = records.iter().filter_map(|(k, v)| parse(k, v)).collect();
        out.sort_by_key(|f| std::cmp::Reverse((f.ops.io.total(), f.ops.opens)));
        out.truncate(limit);
        Ok(out)
    }

    /// Follows the processes of `app` as they come and go.
    fn follow(&mut self, app: &AppId, snapshot: &Snapshot) -> Result<(), String> {
        if self.hooks.is_none() {
            self.hooks = Some(H::attach()?);
        }
        if self.app.as_ref() != Some(app) {
            self.forget();
            self.app = Some(app.clone());
        }
        let want = ids(snapshot.apps.iter().find(|a| a.id == *app));
        let hooks = self.hooks.as_mut().expect("set above");
        for id in self.watched.difference(&want) {
            hooks.unwatch(*id);
        }
        for id in want.difference(&self.watched) {
            hooks.watch(*id)?;
        }
        self.watched = want;
        Ok(())
    }

    /// Stops following and starts counting from zero, for another app. Much
    /// cheaper than attaching again, which takes the kernel up to a second.
    fn forget(&mut self) {
        let Some(hooks) = &mut self.hooks else {
            return;
        };
        // First the watched processes, so that nothing is added after clearing.
        for id in self.watched.drain() {
            hooks.unwatch(id);
        }
        hooks.clear();
        self.app = None;
    }

    fn unload(&mut self) {
        self.hooks = None;
        self.watched.clear();
        self.app = None;
        self.unused_since = None;
    }

    /// Nobody is looking: follows nothing, and later takes the hooks out of the
    /// kernel.
    pub fn rest(&mut self) {
        if self.hooks.is_none() {
            return;
        }
        if self.app.is_some() {
            self.forget();
        }
        if self.unused_since.get_or_insert_with(Instant::now).elapsed() >= UNLOAD_AFTER {
            self.unload();
        }
    }
}

fn ids(app: Option<&App>) -> HashSet<u64> {
    let mut ids = HashSet::new();
    let Some(app) = app else {
        return ids;
    };
    for p in &app.processes {
        ids.insert(u64::from(p.pid));
        // Everything in the cgroup of a container or a system service belongs to
        // it. That also catches processes too short-lived to be listed. The one
        // of a user's service can hold several apps, such as in a terminal.
        let own = |path: &str| match &app.unit {
            Some(Unit::Container(_)) => true,
            Some(Unit::System(name)) => path.split('/').any(|part| part == name),
            _ => false,
        };
        if let Some(id) = cgroup_id(p.pid, own) {
            ids.insert(id | WATCH_CGROUP);
        }
    }
    ids
}

fn cgroup_id(pid: u32, own: impl Fn(&str) -> bool) -> Option<u64> {
    // Servers with the older cgroups have something else at this place.
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        return None;
    }
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = text.lines().find_map(|l| l.strip_prefix("0::"))?;
    // The top one holds everything.
    if path == "/" || !own(path) {
        return None;
    }
    Some(fs::metadata(format!("/sys/fs/cgroup{path}")).ok()?.ino())
}

// The offsets mirror the structs in files.bpf.c.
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
    use std::cell::RefCell;

    use appscope_common::AppKind;

    use super::*;

    thread_local! {
        static DONE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static REFUSE: RefCell<bool> = const { RefCell::new(false) };
    }

    struct Fake;

    fn did(what: String) {
        DONE.with_borrow_mut(|d| d.push(what));
    }

    impl Hooks for Fake {
        fn attach() -> Result<Self, String> {
            did("attach".into());
            if REFUSE.with_borrow(|r| *r) {
                return Err("too old".into());
            }
            Ok(Self)
        }
        fn watch(&mut self, id: u64) -> Result<(), String> {
            did(format!("+{id}"));
            Ok(())
        }
        fn unwatch(&mut self, id: u64) {
            did(format!("-{id}"));
        }
        fn records(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
            Vec::new()
        }
        fn clear(&mut self) {
            did("clear".into());
        }
    }

    #[test]
    fn follows_one_app_and_does_not_keep_trying_what_is_refused() {
        let done = || DONE.with_borrow_mut(std::mem::take).join(" ");
        // Every program is an app here, so only the processes matter.
        let mut now = crate::sampler::Sampler::new(Vec::new()).sample(None).0;
        now.apps.truncate(2);
        for (app, (name, pid)) in now.apps.iter_mut().zip([("a", 1), ("b", 2)]) {
            app.id = AppId {
                kind: AppKind::Program,
                id: name.into(),
            };
            app.unit = None;
            app.processes.truncate(1);
            app.processes[0].pid = pid;
        }
        let (a, b) = (now.apps[0].id.clone(), now.apps[1].id.clone());
        let mut t = Tracing::<Fake>::default();
        t.rest();
        assert_eq!(done(), "");
        t.read(&a, &now, 9).unwrap();
        assert_eq!(done(), "attach clear +1");
        now.apps[0].processes[0].pid = 5;
        t.read(&a, &now, 9).unwrap();
        assert_eq!(done(), "-1 +5");
        t.read(&b, &now, 9).unwrap();
        assert_eq!(done(), "-5 clear +2");
        t.rest();
        t.rest();
        assert_eq!(done(), "-2 clear");
        // Looking again within two minutes needs no loading.
        t.read(&b, &now, 9).unwrap();
        assert_eq!(done(), "clear +2");
        REFUSE.with_borrow_mut(|r| *r = true);
        let mut t = Tracing::<Fake>::default();
        for _ in 0..3 {
            assert_eq!(t.read(&a, &now, 9).unwrap_err(), "too old");
        }
        assert_eq!(done(), "attach");
    }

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
