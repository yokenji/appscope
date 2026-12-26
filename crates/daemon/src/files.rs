//! Loads the program that follows the files of one app.

use std::mem::MaybeUninit;

use anyhow::{Context, Result};
use appscope_collector::files::Hooks;
use libbpf_rs::btf::Btf;
use libbpf_rs::btf::types::Func;
use libbpf_rs::skel::{OpenSkel, Skel, SkelBuilder};
use libbpf_rs::{MapCore, MapFlags, OpenObject};

#[allow(unused_imports, clippy::all)]
mod skel {
    include!(concat!(env!("OUT_DIR"), "/files.skel.rs"));
}
use skel::{FilesSkel, FilesSkelBuilder};

/// Stops tracing when dropped.
pub struct FileTrace {
    // Declared before `object`, which it borrows, so it is dropped first.
    skel: Option<FilesSkel<'static>>,
    object: *mut MaybeUninit<OpenObject>,
}

impl FileTrace {
    fn load() -> Result<Self> {
        let object = Box::into_raw(Box::new(MaybeUninit::uninit()));
        let mut trace = Self { skel: None, object };
        // SAFETY: `object` stays allocated until Drop, after the skeleton is gone,
        // and nothing else uses the pointer.
        let mut skel = FilesSkelBuilder::default()
            .open(unsafe { &mut *object })
            .context("cannot open the file tracing program")?;
        // These are internal to Linux, so another version may not have them.
        let types = Btf::from_vmlinux().context("cannot read the types of the kernel")?;
        let missing = |name: &str| types.type_by_name::<Func>(name).is_none();
        let progs = &mut skel.progs;
        for (program, function) in [
            (&mut progs.on_readv, "vfs_readv"),
            (&mut progs.on_writev, "vfs_writev"),
            (&mut progs.on_copy_start, "vfs_copy_file_range"),
            (&mut progs.on_copy, "vfs_copy_file_range"),
            (&mut progs.on_send, "do_splice_direct"),
            (&mut progs.on_splice, "do_splice"),
        ] {
            if missing(function) {
                program.set_autoload(false);
            }
        }
        let mut skel = skel
            .load()
            .context("the kernel refused the file tracing program")?;
        skel.attach().context("cannot attach the file hooks")?;
        trace.skel = Some(skel);
        Ok(trace)
    }

    fn skel(&self) -> &FilesSkel<'static> {
        self.skel.as_ref().expect("set by attach")
    }
}

impl Hooks for FileTrace {
    fn attach() -> Result<Self, String> {
        Self::load().map_err(|e| format!("{e:#}"))
    }

    fn watch(&mut self, id: u64) -> Result<(), String> {
        let map = &self.skel().maps.watch;
        map.update(&id.to_ne_bytes(), &[1], MapFlags::ANY)
            .map_err(|e| e.to_string())
    }

    fn unwatch(&mut self, id: u64) {
        let _ = self.skel().maps.watch.delete(&id.to_ne_bytes());
    }

    fn records(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let map = &self.skel().maps.files;
        map.keys()
            .filter_map(|k| Some((map.lookup(&k, MapFlags::ANY).ok()??, k)))
            .map(|(v, k)| (k, v))
            .collect()
    }

    fn clear(&mut self) {
        let map = &self.skel().maps.files;
        let keys: Vec<Vec<u8>> = map.keys().collect();
        for key in keys {
            let _ = map.delete(&key);
        }
    }
}

impl Drop for FileTrace {
    fn drop(&mut self) {
        self.skel = None;
        // SAFETY: created by Box::into_raw in attach; the only borrower is gone.
        drop(unsafe { Box::from_raw(self.object) });
    }
}
