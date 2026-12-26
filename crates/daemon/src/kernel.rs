//! Loads the eBPF program and reads its counters.

use std::mem::MaybeUninit;

use anyhow::{Context, Result};
use appscope_collector::kernel::{Exited, Flow, FlowKey, KernelCounters};
use appscope_collector::records::{key_bytes, parse_exited, parse_flow, parse_key, u32_at, u64_at};
use libbpf_rs::skel::{OpenSkel, Skel, SkelBuilder};
use libbpf_rs::{MapCore, MapFlags};

#[allow(unused_imports, clippy::all)]
mod skel {
    include!(concat!(env!("OUT_DIR"), "/appscope.skel.rs"));
}
use skel::{AppscopeSkel, AppscopeSkelBuilder};

pub struct Kernel {
    skel: AppscopeSkel<'static>,
}

impl Kernel {
    /// Counting stops when the returned value is dropped.
    pub fn attach() -> Result<Self> {
        // The skeleton borrows this for as long as it lives; loaded once per run.
        let object = Box::leak(Box::new(MaybeUninit::uninit()));
        let mut skel = AppscopeSkelBuilder::default()
            .open(object)
            .context("cannot open the eBPF program")?
            .load()
            .context("the kernel refused the eBPF program (are you root?)")?;
        skel.attach().context("cannot attach the kernel hooks")?;
        Ok(Self { skel })
    }
}

// A failed read loses nothing: the totals are still there for the next sample.
impl KernelCounters for Kernel {
    fn flows(&self) -> Vec<(FlowKey, Flow)> {
        entries(&self.skel.maps.flows, parse_key, parse_flow)
    }

    fn exited(&self) -> Vec<(u32, Exited)> {
        entries(&self.skel.maps.exits, |b| u32_at(b, 0), parse_exited)
    }

    fn remove_flow(&self, key: &FlowKey) -> Option<Flow> {
        let raw = self.skel.maps.flows.lookup_and_delete(&key_bytes(key)).ok()??;
        parse_flow(&raw)
    }

    fn remove_exited(&self, pid: u32) {
        // Already gone is fine.
        let _ = self.skel.maps.exits.delete(&pid.to_ne_bytes());
    }

    fn missed(&self) -> (u64, u64) {
        let read = |i: u32| {
            let value = self.skel.maps.missed.lookup(&i.to_ne_bytes(), MapFlags::ANY);
            value.ok().flatten().and_then(|v| u64_at(&v, 0)).unwrap_or(0)
        };
        (read(0), read(1))
    }
}

fn entries<K, V>(
    map: &impl MapCore,
    key: impl Fn(&[u8]) -> Option<K>,
    value: impl Fn(&[u8]) -> Option<V>,
) -> Vec<(K, V)> {
    // An entry may disappear between listing and reading it.
    map.keys()
        .filter_map(|raw| {
            let v = map.lookup(&raw, MapFlags::ANY).ok()??;
            Some((key(&raw)?, value(&v)?))
        })
        .collect()
}
