//! Watches the servers of the page for the background program, and decides
//! whether one that does not answer is really down.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::time::Duration;
use std::{fs, io};

use appscope_collector::links::Links;
use appscope_common::LinkKind;

use crate::fleet::{Fleet, Health, State};
use crate::remote::{Rights, Server};

/// How long the router may be silent before this PC counts as offline.
const UNSURE_FOR: Duration = Duration::from_secs(60);
/// After changing networks, an old connection can look alive for a while.
const SURE_AFTER: Duration = Duration::from_secs(60);
/// Networks to remember per server.
const NETWORKS: usize = 10;

/// What is known about a server right now.
#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    Fine(Box<Health>),
    Away { minutes: f64, why: String },
    Unknown,
}

/// The network this PC is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Network {
    Offline,
    /// The router does not answer at the moment.
    Unsure,
    Known(u64),
}

impl Network {
    fn now() -> Self {
        let read = |name: &str| fs::read_to_string(format!("/proc/net/{name}")).unwrap_or_default();
        let mut vpns = Links::load().named(LinkKind::Vpn);
        vpns.sort();
        Self::of(&read("route"), &read("arp"), &read("ipv6_route"), &vpns)
    }

    /// The same router and the same VPNs are the same network.
    fn of(routes: &str, arp: &str, routes_v6: &str, vpns: &[String]) -> Self {
        let mut hash = DefaultHasher::new();
        vpns.hash(&mut hash);
        let default = routes
            .lines()
            .skip(1)
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
            .filter(|f| f.len() > 7 && f[1] == "00000000" && f[7] == "00000000")
            .min_by_key(|f| f[6].parse().unwrap_or(u32::MAX));
        if let Some(f) = default {
            let gateway = u32::from_be(u32::from_str_radix(f[2], 16).unwrap_or(0));
            if gateway == 0 {
                // A direct line, such as a VPN for everything.
                f[0].hash(&mut hash);
                return Self::Known(hash.finish());
            }
            let ip = std::net::Ipv4Addr::from(gateway).to_string();
            let known = arp.lines().skip(1).find_map(|l| {
                let a: Vec<&str> = l.split_whitespace().collect();
                let fits = a.len() > 5 && a[0] == ip && a[5] == f[0] && a[3] != "00:00:00:00:00:00";
                fits.then(|| a[3].to_owned())
            });
            let Some(mac) = known else {
                return Self::Unsure;
            };
            (ip, mac).hash(&mut hash);
            return Self::Known(hash.finish());
        }
        // Only IPv6. Here the router is known by an address of its own.
        let router = routes_v6
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
            .find(|f| f.len() > 9 && f[1] == "00" && f[0].bytes().all(|b| b == b'0') && f[9] != "lo");
        match router {
            Some(f) => {
                f[4].hash(&mut hash);
                Self::Known(hash.finish())
            }
            None => Self::Offline,
        }
    }
}

/// On which networks each server was reached before. A laptop travels: away
/// from home, a server that does not answer is nothing special.
#[derive(Debug, Default)]
struct Seen {
    path: Option<PathBuf>,
    networks: HashMap<String, Vec<u64>>,
}

impl Seen {
    fn load() -> Self {
        let dir = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let state = dir("XDG_STATE_HOME").or_else(|| Some(dir("HOME")?.join(".local/state")));
        let path = state.map(|d| d.join("appscope/servers.json"));
        let networks = path
            .as_ref()
            .and_then(|p| fs::read(p).ok())
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default();
        Self { path, networks }
    }

    fn has(&self, server: &str, network: u64) -> bool {
        self.networks.get(server).is_some_and(|n| n.contains(&network))
    }

    fn add(&mut self, server: &str, network: u64) {
        if self.has(server, network) {
            return;
        }
        let list = self.networks.entry(server.to_owned()).or_default();
        list.push(network);
        if list.len() > NETWORKS {
            list.remove(0);
        }
        // Without the file it only has to learn this again.
        let _ = self.save();
    }

    fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let new = path.with_extension("new");
        fs::write(&new, serde_json::to_vec(&self.networks)?)?;
        fs::rename(new, path)
    }
}

/// What happened to one server until now.
#[derive(Debug, Default)]
struct Track {
    /// The first time in a row that it did not answer.
    since: Option<Duration>,
    why: String,
    /// Why it is not watched now; empty when all is well.
    note: String,
}

impl Track {
    /// `known` is whether it was reached before on the network of now.
    fn follow(&mut self, state: &State, known: bool, now: Duration) -> Found {
        match state {
            State::Connected(health) => {
                *self = Self::default();
                return Found::Fine(Box::new(health.clone()));
            }
            // It does answer, but does not let us in.
            State::Asks(why) => (self.since, self.note) = (None, (*why).to_owned()),
            State::Failed { why, retry: None } => (self.since, self.note) = (None, why.clone()),
            State::Failed { why, .. } => {
                self.since.get_or_insert(now);
                self.why.clone_from(why);
            }
            // What was found before still counts during the next attempt.
            State::Waiting | State::Connecting if self.since.is_none() => {
                if self.note.is_empty() {
                    self.note = "connecting".into();
                }
            }
            State::Waiting | State::Connecting => {}
        }
        let Some(since) = self.since else {
            return Found::Unknown;
        };
        if !known {
            self.since = Some(now);
            self.note = "cannot be reached from this network".into();
            return Found::Unknown;
        }
        self.note = "cannot be reached".into();
        Found::Away {
            minutes: now.saturating_sub(since).as_secs_f64() / 60.0,
            why: self.why.clone(),
        }
    }
}

pub struct Guard {
    fleet: Fleet,
    seen: Seen,
    tracks: HashMap<String, Track>,
    network: Network,
    /// Since when this PC is on that network.
    network_since: Duration,
    unsure_since: Option<Duration>,
    all_away: bool,
}

impl Guard {
    pub fn new() -> Self {
        Self {
            fleet: Fleet::quiet(),
            seen: Seen::load(),
            tracks: HashMap::new(),
            network: Network::Offline,
            network_since: Duration::ZERO,
            unsure_since: None,
            all_away: false,
        }
    }

    /// Watches these servers and no others.
    pub fn follow(&mut self, servers: &[Server]) {
        for old in self.fleet.servers() {
            if !servers.iter().any(|s| s.same(&old)) {
                self.fleet.remove(&old);
                self.tracks.remove(&old.label());
            }
        }
        for s in servers {
            // Nothing that is watched here needs more than a normal user.
            self.fleet.add(Server {
                rights: Rights::default(),
                ..s.clone()
            });
        }
        self.fleet.start();
    }

    /// Every server with what is known about it now.
    pub fn look(&mut self, now: Duration) -> Vec<(String, Found)> {
        self.fleet.update();
        let rows: Vec<_> = self.fleet.rows();
        if rows.is_empty() {
            return Vec::new();
        }
        let states = rows.into_iter().map(|(s, state)| (s.label(), state)).collect();
        let (found, hurry) = self.judge(states, Network::now(), now);
        if hurry {
            self.fleet.hurry();
        }
        found
    }

    /// Also tells whether it is a good moment to try all of them again.
    fn judge(
        &mut self,
        rows: Vec<(String, State)>,
        network: Network,
        now: Duration,
    ) -> (Vec<(String, Found)>, bool) {
        let network = match network {
            Network::Unsure => {
                let since = *self.unsure_since.get_or_insert(now);
                if now.saturating_sub(since) < UNSURE_FOR {
                    self.network
                } else {
                    Network::Offline
                }
            }
            sure => {
                self.unsure_since = None;
                sure
            }
        };
        let moved = network != self.network;
        self.network = network;
        if moved {
            self.network_since = now;
        }
        let sure = now.saturating_sub(self.network_since) >= SURE_AFTER;
        let connected = rows.iter().any(|(_, s)| matches!(s, State::Connected(_)));
        // Our own connection was the problem, so the others get a new chance.
        let back = self.all_away && connected;
        if moved || back {
            for t in self.tracks.values_mut().filter(|t| t.since.is_some()) {
                t.since = Some(now);
            }
        }
        let mut out = Vec::new();
        for (label, state) in rows {
            let known = match network {
                Network::Known(id) => {
                    if matches!(state, State::Connected(_)) && sure {
                        self.seen.add(&label, id);
                    }
                    self.seen.has(&label, id)
                }
                _ => false,
            };
            let track = self.tracks.entry(label.clone()).or_default();
            out.push((label, track.follow(&state, known, now)));
        }
        let away = |f: &(String, Found)| matches!(f.1, Found::Away { .. });
        self.all_away = !out.is_empty() && out.iter().all(away);
        (out, (moved && network != Network::Offline) || back)
    }

    /// The servers and what is wrong with watching them, for the screen.
    pub fn notes(&self) -> Vec<(String, String)> {
        let note = |s: Server| {
            let track = self.tracks.get(&s.label());
            (s.label(), track.map(|t| t.note.clone()).unwrap_or_default())
        };
        self.fleet.servers().into_iter().map(note).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    const ROUTES: &str = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n\
        eth0 00000000 0101A8C0 0003 0 0 100 00000000 0 0 0\n\
        eth0 0001A8C0 00000000 0001 0 0 100 00FFFFFF 0 0 0\n";

    fn arp(mac: &str) -> String {
        format!("IP HW Flags HWaddr Mask Device\n192.168.1.1 0x1 0x2 {mac} * eth0\n")
    }

    #[test]
    fn the_router_and_the_vpn_make_the_network() {
        let of = |routes: &str, mac: &str, vpns: &[String]| Network::of(routes, &arp(mac), "", vpns);
        let home = of(ROUTES, "aa:bb:cc:dd:ee:01", &[]);
        assert!(matches!(home, Network::Known(_)));
        assert_eq!(home, of(ROUTES, "aa:bb:cc:dd:ee:01", &[]));
        // Many routers have the same address.
        assert_ne!(home, of(ROUTES, "aa:bb:cc:dd:ee:02", &[]));
        assert_ne!(home, of(ROUTES, "aa:bb:cc:dd:ee:01", &["wg0".into()]));
        assert_eq!(of(ROUTES, "00:00:00:00:00:00", &[]), Network::Unsure);
        assert_eq!(of("Iface\n", "aa:bb:cc:dd:ee:01", &[]), Network::Offline);
    }

    fn guard() -> Guard {
        Guard {
            seen: Seen::default(),
            ..Guard::new()
        }
    }

    fn up() -> State {
        State::Connected(Health::default())
    }

    fn down() -> State {
        State::Failed {
            why: "Connection timed out".into(),
            retry: Some(Instant::now()),
        }
    }

    /// The minutes that the servers are away; `None` for anything else.
    fn at(g: &mut Guard, minute: u64, net: Network, states: &[State]) -> Vec<Option<u64>> {
        let rows = states
            .iter()
            .enumerate()
            .map(|(i, s)| (format!("s{i}"), s.clone()));
        let (found, _) = g.judge(rows.collect(), net, Duration::from_secs(minute * 60));
        found
            .into_iter()
            .map(|(_, f)| match f {
                Found::Away { minutes, .. } => Some(minutes.round() as u64),
                _ => None,
            })
            .collect()
    }

    const HOME: Network = Network::Known(1);
    const TRAIN: Network = Network::Known(2);

    #[test]
    fn only_down_where_it_was_reached_before() {
        let mut g = guard();
        // Never reached here: maybe it needs a VPN.
        assert_eq!(at(&mut g, 0, HOME, &[down()]), [None]);
        assert_eq!(at(&mut g, 9, HOME, &[down()]), [None]);
        assert_eq!(at(&mut g, 10, HOME, &[up()]), [None]);
        assert_eq!(at(&mut g, 11, HOME, &[down()]), [Some(0)]);
        assert_eq!(at(&mut g, 14, HOME, &[State::Connecting]), [Some(3)]);
        assert_eq!(at(&mut g, 15, HOME, &[down()]), [Some(4)]);
        // On the way, and home again: it starts counting from there.
        assert_eq!(at(&mut g, 16, TRAIN, &[down()]), [None]);
        assert_eq!(at(&mut g, 60, Network::Offline, &[down()]), [None]);
        assert_eq!(at(&mut g, 90, HOME, &[down()]), [Some(0)]);
        assert_eq!(at(&mut g, 93, HOME, &[down()]), [Some(3)]);
        // A router that is silent for long means that we are offline.
        assert_eq!(at(&mut g, 94, Network::Unsure, &[down()]), [Some(4)]);
        assert_eq!(at(&mut g, 96, Network::Unsure, &[down()]), [None]);
        assert_eq!(at(&mut g, 97, HOME, &[down()]), [Some(0)]);
    }

    #[test]
    fn a_connection_that_is_dying_says_nothing_about_a_new_network() {
        let mut g = guard();
        at(&mut g, 0, HOME, &[up()]);
        at(&mut g, 1, HOME, &[up()]);
        // The VPN stops, and for a moment the server still looks fine.
        at(&mut g, 2, TRAIN, &[up()]);
        let soon = vec![("s0".to_owned(), up())];
        g.judge(soon, TRAIN, Duration::from_secs(130));
        assert_eq!(at(&mut g, 3, TRAIN, &[down()]), [None]);
        assert_eq!(at(&mut g, 20, TRAIN, &[down()]), [None]);
    }

    #[test]
    fn after_our_own_connection_failed_all_get_a_new_chance() {
        let mut g = guard();
        at(&mut g, 0, HOME, &[up(), up()]);
        at(&mut g, 1, HOME, &[up(), up()]);
        at(&mut g, 2, HOME, &[down(), down()]);
        assert_eq!(at(&mut g, 9, HOME, &[down(), down()]), [Some(7), Some(7)]);
        assert_eq!(at(&mut g, 10, HOME, &[up(), down()]), [None, Some(0)]);
    }

    #[test]
    fn a_server_that_refuses_is_not_down() {
        let mut g = guard();
        at(&mut g, 0, HOME, &[up()]);
        at(&mut g, 1, HOME, &[up()]);
        assert_eq!(at(&mut g, 2, HOME, &[State::Asks("needs you to log in")]), [None]);
        assert_eq!(g.tracks["s0"].note, "needs you to log in");
        // It stays visible during the next attempt.
        at(&mut g, 70, HOME, &[State::Connecting]);
        assert_eq!(g.tracks["s0"].note, "needs you to log in");
        at(&mut g, 71, HOME, &[up()]);
        assert_eq!(g.tracks["s0"].note, "");
    }
}
