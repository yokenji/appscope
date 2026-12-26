//! Which network interface a connection uses. Reads only `/proc` and `/sys`, so
//! the service needs no right to open network sockets.

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use appscope_common::LinkKind;

use crate::kernel::Flow;

struct Route {
    net: u32,
    mask: u32,
    direct: bool,
    name: String,
}

/// The interfaces of the PC itself.
#[derive(Default)]
pub struct Links {
    by_index: HashMap<u32, String>,
    kinds: HashMap<String, LinkKind>,
    v6: HashMap<Ipv6Addr, String>,
    /// Longest mask first.
    routes: Vec<Route>,
}

impl Links {
    pub fn load() -> Self {
        let mut out = Self {
            v6: parse_v6(&fs::read_to_string("/proc/net/if_inet6").unwrap_or_default()),
            routes: parse_routes(&fs::read_to_string("/proc/net/route").unwrap_or_default()),
            ..Default::default()
        };
        for e in fs::read_dir("/sys/class/net").into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let index = fs::read_to_string(e.path().join("ifindex"));
            if let Some(i) = index.ok().and_then(|i| i.trim().parse().ok()) {
                out.by_index.insert(i, name.clone());
            }
            out.kinds.insert(name.clone(), kind(&name, &e.path()));
        }
        out
    }

    pub fn kind(&self, name: &str) -> LinkKind {
        self.kinds.get(name).copied().unwrap_or(LinkKind::Other)
    }

    /// The names of all interfaces of this kind.
    pub fn named(&self, kind: LinkKind) -> Vec<String> {
        let mine = self.kinds.iter().filter(|(_, k)| **k == kind);
        mine.map(|(name, _)| name.clone()).collect()
    }

    fn route(&self, to: Ipv4Addr, direct: bool) -> Option<&str> {
        let to = u32::from(to);
        let fits = |r: &&Route| to & r.mask == r.net && (r.direct || !direct);
        self.routes.iter().find(fits).map(|r| r.name.as_str())
    }

    /// The interface that has, or is on the same network as, one of our addresses.
    pub fn of_address(&self, ip: IpAddr) -> Option<&str> {
        match ip.to_canonical() {
            ip if ip.is_unspecified() => None,
            ip if ip.is_loopback() => Some("lo"),
            IpAddr::V4(a) => self.route(a, true),
            IpAddr::V6(a) => self.v6.get(&a).map(String::as_str),
        }
    }

    /// `own` is false for a process in another network namespace, such as a
    /// container: there, only the address says which network it is on.
    pub fn of_flow(&self, flow: &Flow, remote: IpAddr, own: bool) -> Option<(&str, LinkKind)> {
        let numbered = || self.by_index.get(&flow.ifindex).map(String::as_str);
        let routed = || match remote.to_canonical() {
            _ if !own => None,
            ip if ip.is_loopback() => Some("lo"),
            IpAddr::V4(a) if !a.is_multicast() && !a.is_broadcast() => self.route(a, false),
            _ => None,
        };
        let name = own
            .then(numbered)
            .flatten()
            .or_else(|| self.of_address(flow.local))
            .or_else(routed)?;
        Some((name, self.kind(name)))
    }
}

fn kind(name: &str, dir: &Path) -> LinkKind {
    let wireguard = || {
        let text = fs::read_to_string(dir.join("uevent")).unwrap_or_default();
        text.contains("DEVTYPE=wireguard")
    };
    if name == "lo" {
        LinkKind::ThisPc
    } else if dir.join("wireless").exists() {
        LinkKind::Wifi
    } else if dir.join("device").exists() {
        LinkKind::Ethernet
    } else if name.starts_with("br-") || name.starts_with("docker") || name.starts_with("veth") {
        LinkKind::Docker
    } else if dir.join("tun_flags").exists() || wireguard() {
        LinkKind::Vpn
    } else {
        LinkKind::Other
    }
}

fn parse_v6(text: &str) -> HashMap<Ipv6Addr, String> {
    let line = |l: &str| {
        let f: Vec<&str> = l.split_whitespace().collect();
        let ip = u128::from_str_radix(f.first()?, 16).ok()?;
        Some((Ipv6Addr::from(ip), (*f.get(5)?).to_owned()))
    };
    text.lines().filter_map(line).collect()
}

fn parse_routes(text: &str) -> Vec<Route> {
    let line = |l: &str| {
        let f: Vec<&str> = l.split_whitespace().collect();
        // Addresses are printed in the byte order of the machine.
        let ip = |i: usize| Some(u32::from_be(u32::from_str_radix(f.get(i)?, 16).ok()?));
        Some(Route {
            net: ip(1)?,
            mask: ip(7)?,
            direct: ip(2)? == 0 && ip(7)? != 0,
            name: (*f.first()?).to_owned(),
        })
    };
    let mut out: Vec<Route> = text.lines().skip(1).filter_map(line).collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.mask));
    out
}

#[cfg(test)]
mod tests {
    use appscope_common::Traffic;

    use super::*;

    fn flow(local: &str, ifindex: u32) -> Flow {
        Flow {
            total: Traffic::default(),
            comm: String::new(),
            local: local.parse().unwrap(),
            ifindex,
            rtt_us: 0,
            resent: 0,
        }
    }

    #[test]
    fn finds_the_interface() {
        let routes = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n\
            wlan0 00000000 0101A8C0 0003 0 0 600 00000000 0 0 0\n\
            wlan0 0001A8C0 00000000 0001 0 0 600 00FFFFFF 0 0 0\n\
            br-12ab 000012AC 00000000 0001 0 0 0 0000FFFF 0 0 0\n";
        let v6 = "20010db8000000000000000000000005 03 40 00 80 wlan0\n";
        let links = Links {
            by_index: HashMap::from([(1, "lo".into()), (3, "wlan0".into()), (9, "tun0".into())]),
            kinds: HashMap::from([("br-12ab".into(), LinkKind::Docker)]),
            v6: parse_v6(v6),
            routes: parse_routes(routes),
        };
        let remote: IpAddr = "1.1.1.1".parse().unwrap();
        let name = |local, index, own| links.of_flow(&flow(local, index), remote, own).map(|l| l.0);
        // What the kernel saw wins: a VPN may reuse an address range.
        assert_eq!(name("192.168.1.7", 9, true), Some("tun0"));
        assert_eq!(name("192.168.1.7", 0, true), Some("wlan0"));
        assert_eq!(name("2001:db8::5", 0, true), Some("wlan0"));
        // Not bound to an address yet: the route decides.
        assert_eq!(name("0.0.0.0", 0, true), Some("wlan0"));
        // In a container the number means one of its own interfaces.
        assert_eq!(name("172.18.0.4", 3, false), Some("br-12ab"));
        assert_eq!(links.kind("br-12ab"), LinkKind::Docker);
        assert_eq!(name("10.9.9.9", 3, false), None);
        assert_eq!(name("127.0.0.1", 0, false), Some("lo"));
    }
}
