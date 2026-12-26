//! Listening ports, and choosing the port that says what a connection is for.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::IpAddr;

use appscope_common::{Proto, Scope};

use crate::kernel::FlowKey;

/// Start of the range Linux picks client ports from.
const FIRST_EPHEMERAL: u16 = 32768;

/// Listening sockets of one network namespace, by socket inode.
pub type Listening = HashMap<u64, Open>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Open {
    pub proto: Proto,
    pub port: u16,
    /// The address it accepts connections on.
    pub address: IpAddr,
}

/// Reads the namespace that `pid` lives in.
pub fn listening(pid: u32) -> Listening {
    let mut out = Listening::new();
    for (file, proto) in [
        ("tcp", Proto::Tcp),
        ("tcp6", Proto::Tcp),
        ("udp", Proto::Udp),
        ("udp6", Proto::Udp),
    ] {
        if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/net/{file}")) {
            out.extend(text.lines().skip(1).filter_map(|l| parse(l, proto)));
        }
    }
    out
}

fn parse(line: &str, proto: Proto) -> Option<(u64, Open)> {
    let f: Vec<&str> = line.split_whitespace().collect();
    let (address, port) = f.get(1)?.rsplit_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let address = parse_address(address)?;
    let open = match proto {
        Proto::Tcp => *f.get(3)? == "0A",
        // UDP has no listen state; an unconnected socket on a fixed port is close.
        Proto::Udp => *f.get(3)? == "07" && port < FIRST_EPHEMERAL,
    };
    open.then_some((f.get(9)?.parse().ok()?, Open { proto, port, address }))
}

/// Addresses are printed as 32-bit words in the byte order of the machine.
fn parse_address(hex: &str) -> Option<IpAddr> {
    let word = |i: usize| Some(u32::from_str_radix(hex.get(i..i + 8)?, 16).ok()?.to_ne_bytes());
    if hex.len() == 8 {
        return Some(IpAddr::from(word(0)?));
    }
    let mut bytes = [0; 16];
    for (i, part) in bytes.chunks_mut(4).enumerate() {
        part.copy_from_slice(&word(i * 8)?);
    }
    Some(IpAddr::from(bytes).to_canonical())
}

/// How many files a process has open, and the inodes of those that are sockets.
/// `None` when we may not look.
pub fn open_files(pid: u32) -> Option<(u32, Vec<u64>)> {
    let mut count = 0;
    let sockets = fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()?
        .flatten()
        .inspect(|_| count += 1)
        .filter_map(|e| fs::read_link(e.path()).ok())
        .filter_map(|l| {
            let inode = l.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?;
            inode.parse().ok()
        })
        .collect();
    Some((count, sockets))
}

/// The port to show for a flow, and whether the app is the one offering it.
pub fn service_port(flow: &FlowKey, open: Option<&HashSet<(Proto, u16)>>) -> (u16, bool) {
    if flow.remote_port == 0 || open.is_some_and(|o| o.contains(&(flow.proto, flow.local_port))) {
        (flow.local_port, true)
    } else {
        (flow.remote_port, false)
    }
}

pub fn scope(ip: IpAddr) -> Scope {
    match ip.to_canonical() {
        ip if ip.is_loopback() || ip.is_unspecified() => Scope::Local,
        IpAddr::V4(a) => {
            let shared = a.octets()[0] == 100 && a.octets()[1] & 0xc0 == 64;
            if a.is_private() || a.is_link_local() || a.is_multicast() || a.is_broadcast() || shared {
                Scope::Lan
            } else {
                Scope::Internet
            }
        }
        IpAddr::V6(a) => {
            if a.is_unique_local() || a.is_unicast_link_local() || a.is_multicast() {
                Scope::Lan
            } else {
                Scope::Internet
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listening_sockets_are_kept() {
        let tail = "00000000:00000000 00:00000000 00000000  1000        0 777 1 0";
        let open = |proto, port| Open {
            proto,
            port,
            address: "0.0.0.0".parse().unwrap(),
        };
        assert_eq!(parse_address("0100007F").unwrap().to_string(), "127.0.0.1");
        let v6 = "00000000000000000000000001000000";
        assert_eq!(parse_address(v6).unwrap().to_string(), "::1");
        let line = |port: &str, st: &str| format!("0: 00000000:{port} 00000000:0000 {st} {tail}");
        assert_eq!(
            parse(&line("1F90", "0A"), Proto::Tcp),
            Some((777, open(Proto::Tcp, 8080)))
        );
        assert_eq!(parse(&line("1F90", "01"), Proto::Tcp), None);
        assert_eq!(
            parse(&line("14E9", "07"), Proto::Udp),
            Some((777, open(Proto::Udp, 5353)))
        );
        assert_eq!(parse(&line("D431", "07"), Proto::Udp), None);
    }

    #[test]
    fn servers_show_their_own_port_and_clients_the_remote_one() {
        let flow = FlowKey {
            cgroup: 0,
            pid: 1,
            local_port: 5432,
            remote_port: 50000,
            remote: "10.0.0.2".parse().unwrap(),
            proto: Proto::Tcp,
        };
        let open = HashSet::from([(Proto::Tcp, 5432)]);
        assert_eq!(service_port(&flow, Some(&open)), (5432, true));
        assert_eq!(service_port(&flow, None), (50000, false));
    }

    #[test]
    fn scopes() {
        for (ip, want) in [
            ("127.0.0.1", Scope::Local),
            ("::1", Scope::Local),
            ("::ffff:127.0.0.1", Scope::Local),
            ("192.168.1.1", Scope::Lan),
            ("100.64.0.1", Scope::Lan),
            ("224.0.0.251", Scope::Lan),
            ("fe80::1", Scope::Lan),
            ("1.1.1.1", Scope::Internet),
            ("2606:4700::1", Scope::Internet),
        ] {
            assert_eq!(scope(ip.parse().unwrap()), want, "{ip}");
        }
    }
}
