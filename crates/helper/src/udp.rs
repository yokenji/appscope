//! Counts UDP traffic, only when the user asked for it. Linux keeps no totals
//! for UDP, so a small program in the kernel counts while we run. Linux removes
//! it when this program ends, however that happens.

use std::cell::RefCell;
use std::path::Path;

use appscope_collector::kernel::{Exited, Flow, FlowKey, KernelCounters};
use appscope_collector::records::{self, FLOW, KEY};
use appscope_collector::sockets::Sockets;
use appscope_common::{Proto, UdpCount};
use aya::maps::{Array, HashMap, MapData};
use aya::programs::{FEntry, FExit};
use aya::{Btf, Ebpf, EbpfLoader, include_bytes_aligned};
use rustix::process::{Resource, Rlimit, setrlimit};

const TYPES: &str = "/sys/kernel/btf/vmlinux";

type Error = Box<dyn std::error::Error>;

pub struct Udp {
    flows: RefCell<HashMap<MapData, [u8; KEY], [u8; FLOW]>>,
    missed: Array<MapData, u64>,
    /// Counting stops when this is dropped.
    _programs: Ebpf,
}

impl Udp {
    /// The error is meant for the user.
    pub fn attach() -> Result<Self, String> {
        if !rustix::process::geteuid().is_root() {
            return Err("that needs sudo".into());
        }
        if !Path::new(TYPES).exists() {
            return Err("its Linux is too old, or made without BTF".into());
        }
        Self::load().map_err(|e| {
            let system = rustix::system::uname();
            let release = system.release().to_string_lossy();
            // Some distributions add new things to an old version, so try first.
            if version(&release).is_some_and(|v| v < (5, 5)) {
                return format!("that needs Linux 5.5 or newer, and it has {release}");
            }
            let mut text = e.to_string();
            let mut cause = e.source();
            while let Some(c) = cause {
                text = format!("{text}: {c}");
                cause = c.source();
            }
            // The kernel may add pages of explanation.
            let line = text.lines().next().unwrap_or_default();
            format!(
                "Linux refused it ({})",
                line.chars().take(200).collect::<String>()
            )
        })
    }

    fn load() -> Result<Self, Error> {
        // Before Linux 5.11 the tables count as locked memory. When this fails,
        // making the tables fails too, and that is reported.
        let _ = setrlimit(
            Resource::Memlock,
            Rlimit {
                current: None,
                maximum: None,
            },
        );
        let types = Btf::from_sys_fs()?;
        let mut programs = EbpfLoader::new()
            .btf(Some(&types))
            // Only used by the parts that we do not start.
            .map_max_entries("exits", 1)
            .load(include_bytes_aligned!(concat!(
                env!("OUT_DIR"),
                "/appscope.bpf.o"
            )))?;
        for (name, function) in [("on_udp_send", "udp_sendmsg"), ("on_udp6_send", "udpv6_sendmsg")] {
            let program: &mut FExit = programs.program_mut(name).ok_or(name)?.try_into()?;
            // Without IPv6 in this Linux there is nothing to count there.
            if function == "udpv6_sendmsg" && !Path::new("/proc/net/if_inet6").exists() {
                continue;
            }
            program.load(function, &types)?;
            program.attach()?;
        }
        let name = "on_udp_recv";
        let program: &mut FEntry = programs.program_mut(name).ok_or(name)?.try_into()?;
        program.load("skb_consume_udp", &types)?;
        program.attach()?;
        Ok(Self {
            flows: RefCell::new(programs.take_map("flows").ok_or("flows")?.try_into()?),
            missed: programs.take_map("missed").ok_or("missed")?.try_into()?,
            _programs: programs,
        })
    }

    fn flows(&self) -> Vec<(FlowKey, Flow)> {
        let flows = self.flows.borrow();
        flows
            .iter()
            .filter_map(Result::ok)
            .filter_map(|(k, v)| Some((records::parse_key(&k)?, records::parse_flow(&v)?)))
            .collect()
    }

    fn remove(&self, key: &FlowKey) -> Option<Flow> {
        let key: [u8; KEY] = records::key_bytes(key).try_into().ok()?;
        let mut flows = self.flows.borrow_mut();
        let last = flows.get(&key, 0).ok()?;
        flows.remove(&key).ok()?;
        records::parse_flow(&last)
    }
}

/// `5.15.0-208-generic` is version 5.15.
fn version(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// TCP from the totals that Linux keeps, and UDP from our own counting.
pub struct Counters {
    pub tcp: Sockets,
    /// `None` when the user did not ask for it.
    pub udp: Option<Result<Udp, String>>,
}

impl Counters {
    fn counting(&self) -> Option<&Udp> {
        self.udp.as_ref()?.as_ref().ok()
    }
}

impl KernelCounters for Counters {
    fn flows(&self) -> Vec<(FlowKey, Flow)> {
        let mut all = self.tcp.flows();
        all.extend(self.counting().map(Udp::flows).unwrap_or_default());
        all
    }

    fn exited(&self) -> Vec<(u32, Exited)> {
        Vec::new()
    }

    fn remove_flow(&self, key: &FlowKey) -> Option<Flow> {
        match key.proto {
            Proto::Tcp => self.tcp.remove_flow(key),
            Proto::Udp => self.counting()?.remove(key),
        }
    }

    fn remove_exited(&self, _: u32) {}

    fn counts(&self, uid: u32) -> bool {
        self.tcp.counts(uid)
    }

    fn udp(&self) -> UdpCount {
        match &self.udp {
            None => UdpCount::No,
            Some(Ok(_)) => UdpCount::Yes,
            Some(Err(why)) => UdpCount::Failed(why.clone()),
        }
    }

    fn missed(&self) -> (u64, u64) {
        let missed = self.counting().and_then(|u| u.missed.get(&0, 0).ok());
        (missed.unwrap_or_default(), 0)
    }
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;

    use super::*;

    #[test]
    fn reads_the_version_of_linux() {
        assert_eq!(version("5.15.0-208-generic"), Some((5, 15)));
        assert_eq!(version("6.1-rc3"), Some((6, 1)));
        assert_eq!(version("unknown"), None);
    }

    /// Run it as root: `cargo test -p appscope-helper --no-run`, and then the
    /// program that this names with `--ignored`.
    #[test]
    #[ignore = "needs root"]
    fn counts_every_kind_of_udp_exactly() {
        let udp = Udp::attach().unwrap();
        const SIZE: usize = 1000;
        const TIMES: usize = 500;
        for (at, to, connected) in [
            ("127.0.0.1:0", "127.0.0.1", false),
            ("127.0.0.1:0", "127.0.0.1", true),
            ("[::1]:0", "::1", false),
            ("[::1]:0", "::1", true),
            ("[::]:0", "::ffff:127.0.0.1", false),
            ("[::]:0", "::ffff:127.0.0.1", true),
        ] {
            let server = UdpSocket::bind(at).unwrap();
            let port = server.local_addr().unwrap().port();
            let client = UdpSocket::bind(at).unwrap();
            let own = client.local_addr().unwrap().port();
            let to: std::net::IpAddr = to.parse().unwrap();
            if connected {
                client.connect((to, port)).unwrap();
            }
            for _ in 0..TIMES {
                let sent = if connected {
                    client.send(&[1; SIZE])
                } else {
                    client.send_to(&[1; SIZE], (to, port))
                };
                assert_eq!(sent.unwrap(), SIZE);
                assert_eq!(server.recv(&mut [0; 2 * SIZE]).unwrap(), SIZE);
            }
            let all = udp.flows();
            let one = |local, remote| {
                let mine = |(k, _): &&(FlowKey, Flow)| (k.local_port, k.remote_port) == (local, remote);
                let (k, f) = all
                    .iter()
                    .find(mine)
                    .unwrap_or_else(|| panic!("nothing for {at}"));
                assert_eq!((k.pid, k.proto), (std::process::id(), Proto::Udp));
                (*k, f.total)
            };
            let all_bytes = (SIZE * TIMES) as u64;
            let (key, sent) = one(own, port);
            assert_eq!((sent.sent, sent.received), (all_bytes, 0), "{at} to {to}");
            let received = one(port, own).1;
            assert_eq!((received.sent, received.received), (0, all_bytes), "{at} to {to}");
            assert_eq!(udp.remove(&key).unwrap().total, sent);
            assert!(udp.remove(&key).is_none());
        }
        assert_eq!(udp.missed.get(&0, 0).unwrap(), 0);
    }
}
