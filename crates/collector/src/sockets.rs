//! Traffic per process without eBPF: Linux keeps the bytes of every open TCP
//! connection. Misses UDP, and what a connection did after the last look.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};
use std::{fs, thread};

use appscope_common::{Proto, Traffic, UdpCount};
use rustix::net::{self, AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, netlink, sockopt};

use crate::kernel::{Exited, Flow, FlowKey, KernelCounters};
use crate::ports;

/// Looking for new containers means looking at every process.
const SPACES_EVERY: Duration = Duration::from_secs(10);
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const REQUEST_AND_DUMP: u16 = 0x301;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const HEADER: usize = 16;
const MESSAGE: usize = 72;
const INET_DIAG_INFO: u16 = 2;
/// Established and closing connections; not listening or already over.
const STATES: u32 = 1 << 1 | 1 << 4 | 1 << 5 | 1 << 8 | 1 << 9 | 1 << 11;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Socket {
    inode: u64,
    uid: u32,
    local: (IpAddr, u16),
    remote: (IpAddr, u16),
    ifindex: u32,
    /// Unknown before Linux 4.1.
    total: Option<Traffic>,
    rtt_us: u32,
    resent: u32,
}

#[derive(Default)]
struct State {
    /// One netlink socket for each network namespace, by its name.
    spaces: HashMap<String, OwnedFd>,
    spaces_at: Option<Instant>,
    refused: HashSet<String>,
    owners: HashMap<u64, u32>,
    /// Sockets whose process we could not find; looking again is expensive.
    unknown: HashSet<u64>,
    /// What connections had already done before we came.
    before: Option<HashMap<u64, Traffic>>,
    /// This Linux is too old to count.
    blind: bool,
}

#[derive(Default)]
pub struct Sockets(RefCell<State>);

impl KernelCounters for Sockets {
    fn flows(&self) -> Vec<(FlowKey, Flow)> {
        let state = &mut *self.0.borrow_mut();
        state.open_spaces();
        let mut all: Vec<Socket> = Vec::new();
        for fd in state.spaces.values() {
            for family in [AddressFamily::INET, AddressFamily::INET6] {
                // Without an answer there is simply nothing to show.
                all.extend(dump(fd, family.as_raw() as u8).unwrap_or_default());
            }
        }
        let first = || {
            all.iter()
                .map(|s| (s.inode, s.total.unwrap_or_default()))
                .collect()
        };
        let before = state.before.get_or_insert_with(first).clone();
        state.find_owners(&all);
        state.blind = all.iter().any(|s| s.total.is_none());
        all.into_iter()
            .filter_map(|s| {
                let key = FlowKey {
                    cgroup: 0,
                    pid: *state.owners.get(&s.inode)?,
                    local_port: s.local.1,
                    remote_port: s.remote.1,
                    remote: s.remote.0,
                    proto: Proto::Tcp,
                };
                let flow = Flow {
                    total: s
                        .total
                        .unwrap_or_default()
                        .since(before.get(&s.inode).copied().unwrap_or_default()),
                    comm: String::new(),
                    local: s.local.0,
                    ifindex: s.ifindex,
                    rtt_us: s.rtt_us,
                    resent: s.resent,
                };
                Some((key, flow))
            })
            .collect()
    }

    fn exited(&self) -> Vec<(u32, Exited)> {
        Vec::new()
    }

    fn remove_flow(&self, _: &FlowKey) -> Option<Flow> {
        None
    }

    fn remove_exited(&self, _: u32) {}

    fn counts(&self, uid: u32) -> bool {
        let me = rustix::process::geteuid().as_raw();
        !self.0.borrow().blind && (me == 0 || me == uid)
    }

    fn udp(&self) -> UdpCount {
        UdpCount::No
    }

    fn missed(&self) -> (u64, u64) {
        (0, 0)
    }
}

impl State {
    /// Our own namespace, and as root also those of the containers.
    fn open_spaces(&mut self) {
        if self.spaces_at.is_some_and(|t| t.elapsed() < SPACES_EVERY) {
            return;
        }
        self.spaces_at = Some(Instant::now());
        let mut now: HashMap<String, u32> = HashMap::new();
        let me = std::process::id();
        for pid in std::iter::once(me).chain(crate::process::pids().unwrap_or_default()) {
            if let Ok(name) = fs::read_link(format!("/proc/{pid}/ns/net")) {
                now.entry(name.to_string_lossy().into_owned()).or_insert(pid);
            }
        }
        self.spaces.retain(|name, _| now.contains_key(name));
        self.refused.retain(|name| now.contains_key(name));
        for (name, pid) in now {
            if self.spaces.contains_key(&name) || self.refused.contains(&name) {
                continue;
            }
            match open_in(pid, pid == me) {
                Some(fd) => {
                    self.spaces.insert(name, fd);
                }
                None => {
                    self.refused.insert(name);
                }
            }
        }
    }

    fn find_owners(&mut self, all: &[Socket]) {
        let open: HashSet<u64> = all.iter().map(|s| s.inode).collect();
        self.owners.retain(|inode, _| open.contains(inode));
        self.unknown.retain(|inode| open.contains(inode));
        if let Some(before) = &mut self.before {
            before.retain(|inode, _| open.contains(inode));
        }
        let me = rustix::process::geteuid().as_raw();
        let new = |s: &&Socket| {
            (me == 0 || s.uid == me)
                && !self.owners.contains_key(&s.inode)
                && !self.unknown.contains(&s.inode)
        };
        let mut wanted: HashSet<u64> = all.iter().filter(new).map(|s| s.inode).collect();
        if wanted.is_empty() {
            return;
        }
        // Usually a process that already has connections, or a new one. This
        // order matters: looking at all open files is most of our work.
        let likely: HashSet<u32> = self.owners.values().copied().collect();
        let mut pids = crate::process::pids().unwrap_or_default();
        pids.sort_unstable_by_key(|p| (!likely.contains(p), std::cmp::Reverse(*p)));
        for pid in pids {
            for inode in ports::open_files(pid)
                .into_iter()
                .flat_map(|(_, sockets)| sockets)
            {
                if wanted.remove(&inode) {
                    self.owners.insert(inode, pid);
                }
            }
            if wanted.is_empty() {
                break;
            }
        }
        self.unknown.extend(wanted);
    }
}

/// A socket belongs for good to the namespace it was made in, so a short-lived
/// thread can visit another one and bring a socket back.
fn open_in(pid: u32, own: bool) -> Option<OwnedFd> {
    if own {
        return open();
    }
    let space = File::open(format!("/proc/{pid}/ns/net")).ok()?;
    let visit = move || {
        let kind = Some(rustix::thread::LinkNameSpaceType::Network);
        rustix::thread::move_into_link_name_space(space.as_fd(), kind).ok()?;
        open()
    };
    thread::spawn(visit).join().ok()?
}

fn open() -> Option<OwnedFd> {
    let kind = SocketType::DGRAM;
    let fd = net::socket_with(
        AddressFamily::NETLINK,
        kind,
        SocketFlags::CLOEXEC,
        Some(netlink::SOCK_DIAG),
    )
    .ok()?;
    let patience = Some(Duration::from_secs(2));
    sockopt::set_socket_timeout(&fd, sockopt::Timeout::Recv, patience).ok()?;
    Some(fd)
}

fn dump(fd: &OwnedFd, family: u8) -> Option<Vec<Socket>> {
    let mut ask = Vec::with_capacity(72);
    ask.extend(72u32.to_ne_bytes());
    ask.extend(SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    ask.extend(REQUEST_AND_DUMP.to_ne_bytes());
    ask.extend([0; 8]);
    ask.extend([family, 6, 1 << (INET_DIAG_INFO - 1), 0]);
    ask.extend(STATES.to_ne_bytes());
    ask.resize(72, 0);
    net::send(fd, &ask, SendFlags::empty()).ok()?;
    let mut out = Vec::new();
    let mut buffer = vec![0; 64 << 10];
    loop {
        let (n, _) = net::recv(fd, &mut buffer[..], RecvFlags::empty()).ok()?;
        if n == 0 || !parse(&buffer[..n], &mut out)? {
            return Some(out);
        }
    }
}

/// True when more parts follow, `None` when the kernel refused.
fn parse(mut data: &[u8], out: &mut Vec<Socket>) -> Option<bool> {
    while data.len() >= HEADER {
        let len = u32_at(data, 0)? as usize;
        let body = data.get(HEADER..len)?;
        match u16_at(data, 4)? {
            NLMSG_DONE => return Some(false),
            NLMSG_ERROR => return None,
            _ => out.extend(parse_socket(body)),
        }
        data = data.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    Some(true)
}

fn parse_socket(b: &[u8]) -> Option<Socket> {
    let address = |at: usize| -> Option<IpAddr> {
        if i32::from(*b.first()?) == i32::from(AddressFamily::INET.as_raw()) {
            let raw: [u8; 4] = b.get(at..at + 4)?.try_into().ok()?;
            return Some(Ipv4Addr::from(raw).into());
        }
        let raw: [u8; 16] = b.get(at..at + 16)?.try_into().ok()?;
        Some(IpAddr::from(Ipv6Addr::from(raw)).to_canonical())
    };
    let port = |at: usize| Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?));
    let mut socket = Socket {
        local: (address(8)?, port(4)?),
        remote: (address(24)?, port(6)?),
        ifindex: u32_at(b, 40)?,
        uid: u32_at(b, 64)?,
        inode: u64::from(u32_at(b, 68)?),
        total: None,
        rtt_us: 0,
        resent: 0,
    };
    let mut rest = b.get(MESSAGE..)?;
    while rest.len() >= 4 {
        let len = usize::from(u16_at(rest, 0)?).max(4);
        if u16_at(rest, 2)? == INET_DIAG_INFO {
            let info = rest.get(4..len)?;
            socket.rtt_us = u32_at(info, 68)?;
            socket.resent = u32_at(info, 100)?;
            socket.total = u64_at(info, 120)
                .zip(u64_at(info, 128))
                .map(|(sent, received)| Traffic { sent, received });
        }
        rest = rest.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    (socket.inode != 0).then_some(socket)
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    use super::*;

    /// Asks the real kernel about a connection of this test.
    #[test]
    fn counts_the_bytes_of_our_own_connection() {
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let listener = TcpListener::bind(address).unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let mut server = listener.accept().unwrap().0;
            let mut send = |n: usize| {
                client.write_all(&vec![1; n]).unwrap();
                server.read_exact(&mut vec![0; n]).unwrap();
            };
            // Done before we came, so it does not count.
            send(5000);
            let sockets = Sockets::default();
            let received = || {
                let mine = |(k, _): &(FlowKey, Flow)| k.pid == std::process::id() && k.local_port == port;
                let flow = sockets.flows().into_iter().find(mine).expect("our connection").1;
                assert!(flow.local.is_loopback());
                flow.total.received
            };
            assert_eq!(received(), 0);
            send(70_000);
            assert_eq!(received(), 70_000);
        }
    }

    #[test]
    fn broken_answers_are_refused() {
        let mut out = Vec::new();
        assert_eq!(parse(&[9; 40], &mut out), None);
        assert_eq!(parse(&[], &mut out), Some(true));
        assert_eq!(parse_socket(&[2; 30]), None);
    }
}
