//! Follows the files of the app that someone looks at. Like counting UDP, this
//! needs a small program in the kernel, so only when the user asked for it.

use appscope_collector::files::{Hooks, KEY, VALUE};
use aya::maps::{HashMap, MapData};
use aya::programs::{FEntry, FExit};
use aya::{Btf, Ebpf, EbpfLoader, include_bytes_aligned};

use crate::bpf::{self, Error};

/// What it looks at in the kernel, and whether it can do without. Some are
/// internal to Linux, so they may be missing.
const HOOKS: [(&str, &str, bool); 8] = [
    ("on_open", "vfs_open", true),
    ("on_read", "vfs_read", true),
    ("on_write", "vfs_write", true),
    ("on_readv", "vfs_readv", false),
    ("on_writev", "vfs_writev", false),
    ("on_copy", "vfs_copy_file_range", false),
    ("on_send", "do_splice_direct", false),
    ("on_splice", "do_splice", false),
];

pub struct FileHooks {
    watch: HashMap<MapData, u64, u8>,
    files: HashMap<MapData, [u8; KEY], [u8; VALUE]>,
    /// Counting stops when this is dropped.
    _programs: Ebpf,
}

impl FileHooks {
    fn load() -> Result<Self, Error> {
        bpf::allow_tables();
        let types = Btf::from_sys_fs()?;
        let mut programs = EbpfLoader::new()
            .btf(Some(&types))
            .load(include_bytes_aligned!(concat!(env!("OUT_DIR"), "/files.bpf.o")))?;
        // Without this one `on_copy` counts nothing.
        let start: &mut FEntry = programs
            .program_mut("on_copy_start")
            .ok_or("on_copy_start")?
            .try_into()?;
        let _ = start
            .load("vfs_copy_file_range", &types)
            .and_then(|()| start.attach());
        for (name, function, needed) in HOOKS {
            let program: &mut FExit = programs.program_mut(name).ok_or(name)?.try_into()?;
            let done = program.load(function, &types).and_then(|()| program.attach());
            if needed {
                done?;
            }
        }
        Ok(Self {
            watch: programs.take_map("watch").ok_or("watch")?.try_into()?,
            files: programs.take_map("files").ok_or("files")?.try_into()?,
            _programs: programs,
        })
    }
}

impl Hooks for FileHooks {
    fn attach() -> Result<Self, String> {
        bpf::explain(Self::load)
    }

    fn watch(&mut self, id: u64) -> Result<(), String> {
        self.watch.insert(id, 1, 0).map_err(|e| e.to_string())
    }

    fn unwatch(&mut self, id: u64) {
        let _ = self.watch.remove(&id);
    }

    fn records(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let all = self.files.iter().filter_map(Result::ok);
        all.map(|(k, v)| (k.to_vec(), v.to_vec())).collect()
    }

    fn clear(&mut self) {
        let keys: Vec<_> = self.files.keys().filter_map(Result::ok).collect();
        for key in keys {
            let _ = self.files.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::{IoSlice, IoSliceMut, Read, Seek, Write};
    use std::path::{Path, PathBuf};

    use appscope_collector::files::Tracing;
    use appscope_collector::sampler::Sampler;
    use appscope_common::protocol::{FileOps, FileUse};
    use appscope_common::{App, DiskIo};
    use rustix::pipe::{SpliceFlags, splice};

    use super::*;

    /// Where the tests write, to try them on other file systems too.
    fn folder(name: &str) -> PathBuf {
        let base = std::env::var_os("APPSCOPE_TEST_DIR").unwrap_or("/var/tmp".into());
        let dir = Path::new(&base).join(format!("appscope-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        dir
    }

    /// Everything that Linux copies by itself, without counting it twice.
    #[test]
    #[ignore = "needs root"]
    fn counts_what_linux_copies_by_itself() {
        const SIZE: usize = 50_000;
        let me = std::process::id();
        let now = Sampler::new(Vec::new()).sample(None).0;
        let mine = |a: &&App| a.processes.iter().any(|p| p.pid == me);
        let app = &now.apps.iter().find(mine).unwrap().id;
        let mut trace = Tracing::<FileHooks>::default();
        let dir = folder("copy");
        trace.read(app, &now, usize::MAX).unwrap();
        for way in ["copy_file_range", "sendfile", "splice", "socket"] {
            let (from, to) = (dir.join(format!("{way}.from")), dir.join(format!("{way}.to")));
            fs::write(&from, vec![7; SIZE]).unwrap();
            let (input, output) = (File::open(&from).unwrap(), File::create(&to).unwrap());
            let mut left = SIZE;
            let mut calls = 0;
            let (pipe_out, pipe_in) = rustix::pipe::pipe().unwrap();
            let (near, mut far) = std::os::unix::net::UnixStream::pair().unwrap();
            while left > 0 {
                let n = match way {
                    "copy_file_range" => {
                        rustix::fs::copy_file_range(&input, None, &output, None, left).unwrap()
                    }
                    "sendfile" => rustix::fs::sendfile(&output, &input, None, left).unwrap(),
                    "socket" => {
                        let n = rustix::fs::sendfile(&near, &input, None, left.min(4096)).unwrap();
                        far.read_exact(&mut vec![0; n]).unwrap();
                        n
                    }
                    _ => {
                        let flags = SpliceFlags::empty();
                        let n = splice(&input, None, &pipe_in, None, left, flags).unwrap();
                        assert_eq!(splice(&pipe_out, None, &output, None, n, flags).unwrap(), n);
                        n
                    }
                };
                left -= n;
                calls += 1;
            }
            let files = trace.read(app, &now, usize::MAX).unwrap();
            let used = |path: &Path| {
                let same = |f: &&FileUse| Path::new(&f.path) == path;
                let all: Vec<_> = files.iter().filter(same).collect();
                assert_eq!(all.len(), 1, "{way}: {files:#?}");
                all[0].ops
            };
            let (from, to) = (used(&from), used(&to));
            assert_eq!((from.io.read, from.reads), (SIZE as u64, calls), "{way}");
            let written = if way == "socket" {
                (0, 0)
            } else {
                (SIZE as u64, calls)
            };
            assert_eq!((to.io.written, to.writes), written, "{way}");
            assert_eq!((to.io.read, from.io.written), (0, SIZE as u64), "{way}");
            // Nothing may be counted under another name either.
            let all: u64 = files.iter().map(|f| f.ops.io.written).sum();
            let ours = |f: &&FileUse| Path::new(&f.path).starts_with(&dir);
            let known: u64 = files.iter().filter(ours).map(|f| f.ops.io.written).sum();
            assert_eq!(all, known, "{way}: {files:#?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Run it as root, like the test in `udp.rs`.
    #[test]
    #[ignore = "needs root"]
    fn counts_every_file_exactly() {
        let me = std::process::id();
        let now = Sampler::new(Vec::new()).sample(None).0;
        let mine = |a: &&App| a.processes.iter().any(|p| p.pid == me);
        let app = &now.apps.iter().find(mine).unwrap().id;
        let other = &now.apps.iter().find(|a| !mine(a)).unwrap().id;
        let mut trace = Tracing::<FileHooks>::default();
        let dir = folder("test");
        let path = dir.join("a file.bin");
        let used = |trace: &mut Tracing<FileHooks>, app| {
            let files = trace.read(app, &now, usize::MAX).unwrap();
            let one = files.into_iter().find(|f| f.path == path.to_str().unwrap());
            one.map(|f| f.ops)
        };
        // The second round is what happens when the user picks another app.
        for round in 0..2 {
            assert_eq!(used(&mut trace, app), None, "round {round}");
            let mut file = File::options()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            for _ in 0..3 {
                file.write_all(&[1; 5000]).unwrap();
            }
            let parts = [IoSlice::new(&[2; 700]), IoSlice::new(&[3; 300])];
            assert_eq!(file.write_vectored(&parts).unwrap(), 1000);
            file.rewind().unwrap();
            file.read_exact(&mut [0; 4000]).unwrap();
            let (mut a, mut b) = ([0; 60], [0; 40]);
            let mut parts = [IoSliceMut::new(&mut a), IoSliceMut::new(&mut b)];
            assert_eq!(file.read_vectored(&mut parts).unwrap(), 100);
            let ops = FileOps {
                io: DiskIo {
                    read: 4100,
                    written: 16000,
                },
                opens: 1,
                reads: 2,
                writes: 4,
            };
            assert_eq!(used(&mut trace, app), Some(ops), "round {round}");
            assert_eq!(used(&mut trace, other), None);
            fs::write(&path, "not counted").unwrap();
            assert_eq!(used(&mut trace, other), None);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
