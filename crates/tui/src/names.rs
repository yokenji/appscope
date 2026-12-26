//! Names instead of addresses in the lists with connections, when the user
//! chose that. Kept in memory only.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::source::Update;
use crate::ui::widgets::{cut, cut_start};

const LOOKUPS_AT_ONCE: usize = 4;
/// Enough for days, and then it starts again.
const MAX_KNOWN: usize = 5000;

#[derive(Default)]
pub struct Names {
    pub on: bool,
    /// What the apps asked for, with the shortest name first.
    asked: HashMap<IpAddr, Vec<String>>,
    /// What the network says about an address.
    looked_up: HashMap<IpAddr, String>,
}

impl Names {
    pub fn asked(&mut self, found: Vec<(IpAddr, Vec<String>)>) {
        if self.asked.len() > MAX_KNOWN {
            self.asked.clear();
        }
        for (address, names) in found {
            let known = self.asked.entry(address).or_default();
            for name in names {
                if !known.contains(&name) {
                    known.push(name);
                }
            }
            known.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
        }
    }

    pub fn looked_up(&mut self, address: IpAddr, name: String) {
        if self.looked_up.len() > MAX_KNOWN {
            self.looked_up.clear();
        }
        self.looked_up.insert(address, name);
    }

    /// The whole text, for sorting. `None` when only the address is known.
    pub fn name(&self, address: IpAddr) -> Option<&str> {
        if !self.on {
            return None;
        }
        if address.is_loopback() {
            return Some("localhost");
        }
        let asked = self.asked.get(&address).and_then(|n| n.first());
        asked.or_else(|| self.looked_up.get(&address)).map(String::as_str)
    }

    pub fn text(&self, address: IpAddr, width: usize) -> String {
        let Some(name) = self.name(address) else {
            return cut(&address.to_string(), width);
        };
        // Which of them it is, nobody can tell.
        let more = match self.asked.get(&address).map_or(0, Vec::len) {
            0 | 1 => String::new(),
            n => format!(" +{}", n - 1),
        };
        // The end of a name says most.
        cut_start(name, width.saturating_sub(more.len())) + &more
    }
}

/// Asks the network for names, without making anything wait for it.
pub struct Lookup {
    ask: Sender<IpAddr>,
    done: HashSet<IpAddr>,
    /// The addresses are those of a server. What is private there can be
    /// something else here.
    server: bool,
}

impl Lookup {
    pub fn new(updates: Sender<Update>, server: bool) -> Self {
        let (ask, asked) = mpsc::channel::<IpAddr>();
        let asked = Arc::new(Mutex::new(asked));
        for _ in 0..LOOKUPS_AT_ONCE {
            let (asked, updates) = (asked.clone(), updates.clone());
            thread::spawn(move || work(&asked, &updates));
        }
        Self {
            ask,
            done: HashSet::new(),
            server,
        }
    }

    /// Every address only once.
    pub fn want(&mut self, addresses: impl Iterator<Item = IpAddr>) {
        if self.done.len() > MAX_KNOWN {
            self.done.clear();
        }
        for address in addresses {
            if address.is_loopback() || (self.server && !is_public(address)) {
                continue;
            }
            if self.done.insert(address) {
                // Fails only when the program is ending.
                let _ = self.ask.send(address);
            }
        }
    }
}

fn work(asked: &Mutex<Receiver<IpAddr>>, updates: &Sender<Update>) {
    loop {
        let next = asked.lock().expect("a thread panicked").recv();
        let Ok(address) = next else {
            return;
        };
        if let Some(name) = look_up(address)
            && updates.send(Update::Name(address, name)).is_err()
        {
            return;
        }
    }
}

/// `getent` uses all sources of this PC, such as `/etc/hosts` and DNS.
fn look_up(address: IpAddr) -> Option<String> {
    let out = Command::new("getent")
        .args(["hosts", &address.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let name = text.split_whitespace().nth(1)?.trim_end_matches('.');
    let fine = !name.is_empty() && !name.contains(char::is_control) && name.parse::<IpAddr>().is_err();
    fine.then(|| name.to_owned())
}

fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(a) => {
            let [one, two, ..] = a.octets();
            // The last one is shared by the customers of a provider, and by VPNs.
            !(a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_multicast()
                || a.is_broadcast()
                || one == 0
                || (one == 100 && (64..128).contains(&two)))
        }
        IpAddr::V6(a) => a.segments()[0] & 0xe000 == 0x2000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn shows_what_was_asked_before_what_was_looked_up() {
        let mut n = Names::default();
        let site = ip("140.82.121.4");
        n.looked_up(site, "lb-140-82-121-4-fra.github.com".into());
        assert_eq!(n.text(site, 40), "140.82.121.4");
        n.on = true;
        assert_eq!(n.text(site, 40), "lb-140-82-121-4-fra.github.com");
        assert_eq!(n.text(site, 14), "…ra.github.com");
        n.asked(vec![(site, vec!["api.github.com".into()])]);
        assert_eq!(n.text(site, 40), "api.github.com");
        // Seen later, and not twice.
        n.asked(vec![(site, vec!["api.github.com".into(), "github.com".into()])]);
        assert_eq!(n.text(site, 40), "github.com +1");
        assert_eq!(n.text(site, 10), "…ub.com +1");
        assert_eq!(n.text(ip("127.0.0.1"), 40), "localhost");
        assert_eq!(n.text(ip("192.0.2.1"), 40), "192.0.2.1");
    }

    #[test]
    fn private_addresses_of_a_server_are_not_looked_up_here() {
        for a in [
            "10.0.0.5",
            "172.18.0.2",
            "100.64.0.1",
            "169.254.1.1",
            "fd00::1",
            "fe80::1",
            "::1",
        ] {
            assert!(!is_public(ip(a)), "{a}");
        }
        assert!(is_public(ip("140.82.121.4")) && is_public(ip("2606:4700::1111")));
    }
}
