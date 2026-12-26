//! Loads the eBPF program and reads its counters.

use std::mem::MaybeUninit;
use std::net::{IpAddr, Ipv6Addr};

use anyhow::{Context, Result};
use appscope_collector::kernel::{Exited, Flow, FlowKey, KernelCounters};
use appscope_common::{DiskIo, Proto, Traffic};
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

fn bytes_at<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at + N)?.try_into().ok()
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    bytes_at(b, at).map(u16::from_ne_bytes)
}

pub(crate) fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    bytes_at(b, at).map(u32::from_ne_bytes)
}

pub(crate) fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    bytes_at(b, at).map(u64::from_ne_bytes)
}

fn comm_at(b: &[u8], at: usize) -> Option<String> {
    let raw = bytes_at::<16>(b, at)?;
    let len = raw.iter().position(|c| *c == 0).unwrap_or(raw.len());
    Some(String::from_utf8_lossy(&raw[..len]).into_owned())
}

// The offsets below mirror the structs in bpf/appscope.bpf.c.

fn parse_key(b: &[u8]) -> Option<FlowKey> {
    Some(FlowKey {
        cgroup: u64_at(b, 0)?,
        pid: u32_at(b, 8)?,
        local_port: u16_at(b, 12)?,
        remote_port: u16_at(b, 14)?,
        remote: Ipv6Addr::from(bytes_at::<16>(b, 16)?).to_canonical(),
        proto: match b.get(32)? {
            6 => Proto::Tcp,
            17 => Proto::Udp,
            _ => return None,
        },
    })
}

fn key_bytes(k: &FlowKey) -> Vec<u8> {
    let remote = match k.remote {
        IpAddr::V4(a) => a.to_ipv6_mapped(),
        IpAddr::V6(a) => a,
    };
    let mut b = Vec::with_capacity(40);
    b.extend(k.cgroup.to_ne_bytes());
    b.extend(k.pid.to_ne_bytes());
    b.extend(k.local_port.to_ne_bytes());
    b.extend(k.remote_port.to_ne_bytes());
    b.extend(remote.octets());
    b.push(match k.proto {
        Proto::Tcp => 6,
        Proto::Udp => 17,
    });
    b.resize(40, 0);
    b
}

fn parse_flow(b: &[u8]) -> Option<Flow> {
    Some(Flow {
        total: Traffic {
            sent: u64_at(b, 0)?,
            received: u64_at(b, 8)?,
        },
        comm: comm_at(b, 16)?,
        local: Ipv6Addr::from(bytes_at::<16>(b, 32)?).to_canonical(),
        ifindex: u32_at(b, 48)?,
        rtt_us: u32_at(b, 52)?,
        resent: u32_at(b, 56)?,
    })
}

fn parse_exited(b: &[u8]) -> Option<Exited> {
    Some(Exited {
        total: DiskIo {
            read: u64_at(b, 0)?,
            written: u64_at(b, 8)?,
        },
        cgroup: u64_at(b, 16)?,
        comm: comm_at(b, 24)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kernel_records() {
        let mut k = Vec::new();
        k.extend(7u64.to_ne_bytes());
        k.extend(42u32.to_ne_bytes());
        k.extend(5000u16.to_ne_bytes());
        k.extend(443u16.to_ne_bytes());
        k.extend([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 1, 2, 3, 4]);
        k.extend([17, 0, 0, 0, 0, 0, 0, 0]);
        let key = parse_key(&k).unwrap();
        assert_eq!(
            (key.cgroup, key.pid, key.local_port, key.remote_port),
            (7, 42, 5000, 443)
        );
        assert_eq!(
            (key.remote.to_string().as_str(), key.proto),
            ("1.2.3.4", Proto::Udp)
        );
        assert_eq!(key_bytes(&key), k);
        assert!(parse_key(&k[..20]).is_none());

        let mut v = Vec::new();
        v.extend(10u64.to_ne_bytes());
        v.extend(20u64.to_ne_bytes());
        v.extend(*b"curl\0\0\0\0\0\0\0\0\0\0\0\0");
        v.extend([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 0, 7]);
        for n in [3u32, 12_000, 5, 0] {
            v.extend(n.to_ne_bytes());
        }
        let flow = parse_flow(&v).unwrap();
        assert_eq!(
            (flow.total.sent, flow.total.received, flow.comm.as_str()),
            (10, 20, "curl")
        );
        assert_eq!(flow.local.to_string(), "10.0.0.7");
        assert_eq!((flow.ifindex, flow.rtt_us, flow.resent), (3, 12_000, 5));
    }
}
