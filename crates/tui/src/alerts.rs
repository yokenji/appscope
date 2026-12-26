//! Decides when an app, the memory or a disk deserves a warning.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use appscope_common::protocol::AppTotals;
use appscope_common::{Scope, Snapshot, Traffic};
use serde::{Deserialize, Serialize};

use crate::fleet::{Health, can_fill_up};
use crate::format::bytes;
use crate::guard::Found;

/// The same problem is not told again within this time.
const AGAIN_AFTER: i64 = 3600;
/// Percent below the limit at which a problem is over.
const MARGIN: f64 = 5.0;
/// The PC slept, or the service was away: what came before says nothing.
const GAP: Duration = Duration::from_secs(60);
/// Measurements do not come at exact times.
const SLACK: Duration = Duration::from_secs(12);
const KEEP: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Rule {
    Cpu,
    Memory,
    Internet,
    PcMemory,
    Disk,
    ServerAway,
    ServerCpu,
    ServerMemory,
    ServerDisk,
}

impl Rule {
    pub const ALL: [Self; 9] = [
        Self::Cpu,
        Self::Memory,
        Self::Internet,
        Self::PcMemory,
        Self::Disk,
        Self::ServerAway,
        Self::ServerCpu,
        Self::ServerMemory,
        Self::ServerDisk,
    ];

    pub fn on_server(self) -> bool {
        matches!(
            self,
            Self::ServerAway | Self::ServerCpu | Self::ServerMemory | Self::ServerDisk
        )
    }

    /// The name in the config file.
    pub fn key(self) -> &'static str {
        [
            "cpu",
            "memory",
            "internet_gb",
            "pc_memory",
            "disk",
            "server_away_minutes",
            "server_cpu",
            "server_memory",
            "server_disk",
        ][self as usize]
    }

    pub fn label(self) -> &'static str {
        [
            "An app uses a lot of CPU",
            "An app uses a lot of memory",
            "An app uses a lot of internet",
            "The memory is almost full",
            "A disk is almost full",
            "A server cannot be reached",
            "A server is very busy",
            "A server's memory is almost full",
            "A server's disk is almost full",
        ][self as usize]
    }

    /// The limits to choose from; 0 is off.
    fn steps(self) -> &'static [u32] {
        match self {
            Self::Cpu => &[0, 25, 50, 75, 90],
            Self::Memory => &[0, 25, 50, 75],
            Self::Internet => &[0, 5, 10, 20, 50, 100],
            Self::PcMemory | Self::ServerMemory => &[0, 80, 90, 95],
            Self::ServerAway => &[0, 2, 5, 15, 60],
            Self::ServerCpu => &[0, 50, 75, 90, 95],
            Self::Disk | Self::ServerDisk => &[0, 80, 85, 90, 95],
        }
    }

    fn default(self) -> u32 {
        [50, 50, 20, 90, 90, 5, 90, 90, 90][self as usize]
    }

    /// The limit in words.
    pub fn text(self, limit: u32) -> String {
        match self {
            _ if limit == 0 => "off".into(),
            Self::Cpu => format!("{limit}% of the PC, for 5 minutes"),
            Self::Memory => format!("{limit}% of the PC"),
            Self::Internet => format!("{limit} GB in one day"),
            Self::ServerAway => format!("for {limit} minutes"),
            Self::ServerCpu => format!("{limit}% CPU, for 5 minutes"),
            Self::PcMemory | Self::Disk | Self::ServerMemory | Self::ServerDisk => format!("{limit}% used"),
        }
    }

    /// The time over which the average counts, so that a short peak is fine.
    fn window(self) -> Duration {
        Duration::from_secs(match self {
            Self::Cpu | Self::ServerCpu => 300,
            Self::Memory | Self::PcMemory | Self::ServerMemory => 60,
            Self::Internet | Self::Disk | Self::ServerAway | Self::ServerDisk => 0,
        })
    }
}

/// What the user chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    values: [u32; 9],
    /// Also watch the servers of the page.
    pub servers: bool,
    /// Apps that never give an alert.
    pub ignore: Vec<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            values: Rule::ALL.map(Rule::default),
            servers: false,
            ignore: Vec::new(),
        }
    }
}

impl Limits {
    pub fn get(&self, rule: Rule) -> u32 {
        self.values[rule as usize]
    }

    pub fn set(&mut self, rule: Rule, limit: u32) {
        self.values[rule as usize] = limit;
    }

    /// The next or previous limit in the list, also from one that is not in it.
    pub fn step(&mut self, rule: Rule, up: bool) {
        let now = self.get(rule);
        let mut steps = rule.steps().iter().copied();
        let next = if up {
            steps.find(|s| *s > now)
        } else {
            steps.rfind(|s| *s < now)
        };
        if let Some(next) = next {
            self.set(rule, next);
        }
    }

    pub fn ignores(&self, app: &str) -> bool {
        self.ignore.iter().any(|i| i == app)
    }

    pub fn switch_app(&mut self, app: &str) {
        if self.ignores(app) {
            self.ignore.retain(|i| i != app);
        } else {
            self.ignore.push(app.to_owned());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub rule: Rule,
    #[serde(default)]
    pub server: Option<String>,
    /// The app, or where the disk is mounted.
    pub about: String,
    pub title: String,
    pub text: String,
    /// Unix time in seconds.
    pub at: i64,
    /// The problem is still there.
    pub active: bool,
}

/// What the background program tells the screen. It lives in memory only and
/// is gone after logging out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Told {
    /// The latest last.
    pub alerts: Vec<Alert>,
    /// Why alerts do not work now.
    pub problem: Option<String>,
    /// The servers that are watched, and why one is not right now.
    #[serde(default)]
    pub servers: Vec<(String, String)>,
}

impl Told {
    pub fn path() -> Option<PathBuf> {
        let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        dir.is_absolute().then(|| dir.join("appscope-alerts.json"))
    }

    pub fn read(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default()
    }

    /// In one step, so that nobody reads half of it.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let new = path.with_extension("new");
        fs::write(&new, serde_json::to_vec(self)?)?;
        fs::rename(new, path)
    }

    #[cfg(test)]
    pub fn active(&self) -> usize {
        self.alerts.iter().filter(|a| a.active).count()
    }
}

/// One thing that is compared with a limit.
struct Measured {
    rule: Rule,
    server: Option<String>,
    about: String,
    value: f64,
}

impl Measured {
    fn is(&self, rule: Rule, server: Option<&str>, about: &str) -> bool {
        self.rule == rule && self.server.as_deref() == server && self.about == about
    }
}

/// What a measurement is about: the rule, the server, and the app or disk.
type Key = (Rule, Option<String>, String);

/// Follows the measurements and remembers what was told.
#[derive(Default)]
pub struct Engine {
    windows: HashMap<Key, VecDeque<(Duration, f64)>>,
    pub told: Told,
}

impl Engine {
    pub fn new(told: Told) -> Self {
        Self {
            windows: HashMap::new(),
            told,
        }
    }

    /// Returns the new alerts. `now` only ever goes forward, `unix` is the time
    /// of day, and `today` is there when it was asked for.
    pub fn look(
        &mut self,
        limits: &Limits,
        now: Duration,
        unix: i64,
        s: &Snapshot,
        today: Option<&[AppTotals]>,
    ) -> Vec<Alert> {
        let measured = measure(limits, s, today);
        let looked_at = |rule: Rule, _: Option<&str>| {
            !rule.on_server() && (rule != Rule::Internet || today.is_some() || limits.get(rule) == 0)
        };
        self.judge(limits, now, unix, measured, looked_at, |m, value| {
            words(m.rule, &m.about, value, s, today)
        })
    }

    /// The same for the servers that are watched.
    pub fn look_at_servers(
        &mut self,
        limits: &Limits,
        now: Duration,
        unix: i64,
        servers: &[(String, Found)],
    ) -> Vec<Alert> {
        let measured = measure_servers(limits, servers);
        let found = |name: &str| servers.iter().find(|(n, _)| n == name).map(|(_, f)| f);
        let looked_at = |rule: Rule, server: Option<&str>| {
            rule.on_server()
                && (limits.get(rule) == 0
                    || match server.map(found) {
                        // About all of them, or about one that is not watched any more.
                        None | Some(None) | Some(Some(Found::Fine(_))) => true,
                        // Told together with the others.
                        Some(Some(Found::Away { .. })) => false,
                        // What was full or busy probably still is.
                        Some(Some(Found::Unknown)) => rule == Rule::ServerAway,
                    })
        };
        self.judge(limits, now, unix, measured, looked_at, |m, value| {
            server_words(m, value, m.server.as_deref().and_then(found))
        })
    }

    /// `looked_at` tells whether something that was not measured is over.
    fn judge(
        &mut self,
        limits: &Limits,
        now: Duration,
        unix: i64,
        measured: Vec<Measured>,
        looked_at: impl Fn(Rule, Option<&str>) -> bool,
        words: impl Fn(&Measured, f64) -> (String, String),
    ) -> Vec<Alert> {
        let there: HashSet<(Rule, Option<&str>, &str)> = measured
            .iter()
            .map(|m| (m.rule, m.server.as_deref(), m.about.as_str()))
            .collect();
        let gone = |rule: Rule, server: Option<&str>, about: &str| {
            looked_at(rule, server) && !there.contains(&(rule, server, about))
        };
        self.windows
            .retain(|(rule, server, about), _| !gone(*rule, server.as_deref(), about));
        for a in &mut self.told.alerts {
            a.active &= !gone(a.rule, a.server.as_deref(), &a.about);
        }
        let mut out = Vec::new();
        for m in measured {
            let limit = f64::from(limits.get(m.rule));
            let window = self
                .windows
                .entry((m.rule, m.server.clone(), m.about.clone()))
                .or_default();
            let Some(value) = average(window, m.rule.window(), now, m.value) else {
                continue;
            };
            let before = self
                .told
                .alerts
                .iter_mut()
                .rfind(|a| m.is(a.rule, a.server.as_deref(), &a.about));
            match before {
                Some(a) if a.active => {
                    let exact = matches!(m.rule, Rule::Internet | Rule::ServerAway);
                    let margin = if exact { 0.0 } else { MARGIN };
                    a.active = value >= limit - margin;
                }
                _ if value < limit => {}
                Some(a) if unix - a.at < AGAIN_AFTER => a.active = true,
                _ => {
                    let (title, text) = words(&m, value);
                    let alert = Alert {
                        rule: m.rule,
                        server: m.server,
                        about: m.about,
                        title,
                        text,
                        at: unix,
                        active: true,
                    };
                    self.told.alerts.push(alert.clone());
                    out.push(alert);
                }
            }
        }
        // The oldest go, but not while they are still true.
        while self.told.alerts.len() > KEEP {
            let old = self.told.alerts.iter().position(|a| !a.active).unwrap_or(0);
            self.told.alerts.remove(old);
        }
        out
    }
}

/// The average over the window, once there are measurements for all of it.
fn average(list: &mut VecDeque<(Duration, f64)>, window: Duration, now: Duration, value: f64) -> Option<f64> {
    if list.back().is_some_and(|(at, _)| now.saturating_sub(*at) > GAP) {
        list.clear();
    }
    list.push_back((now, value));
    while list
        .front()
        .is_some_and(|(at, _)| now.saturating_sub(*at) > window)
    {
        list.pop_front();
    }
    let covered = now.saturating_sub(list.front()?.0) + SLACK;
    (covered >= window).then(|| list.iter().map(|(_, v)| v).sum::<f64>() / list.len() as f64)
}

fn share(part: u64, all: u64) -> f64 {
    if all == 0 {
        0.0
    } else {
        part as f64 / all as f64 * 100.0
    }
}

/// What an app exchanged with the internet, not with the own network.
fn internet(t: &AppTotals) -> Traffic {
    let mut sum = Traffic::default();
    for p in t.ports.iter().filter(|p| p.scope == Scope::Internet) {
        sum += p.total;
    }
    sum
}

fn measure(limits: &Limits, s: &Snapshot, today: Option<&[AppTotals]>) -> Vec<Measured> {
    let mut out = Vec::new();
    let mut add = |rule: Rule, about: &str, value: f64| {
        if limits.get(rule) > 0 {
            out.push(Measured {
                rule,
                server: None,
                about: about.to_owned(),
                value,
            });
        }
    };
    for a in s.apps.iter().filter(|a| !limits.ignores(&a.id.id)) {
        add(Rule::Cpu, &a.id.id, f64::from(a.cpu));
        add(Rule::Memory, &a.id.id, share(a.memory, s.system.mem_total));
    }
    for t in today.unwrap_or_default() {
        if !limits.ignores(&t.app.id) {
            let gb = internet(t).total() as f64 / f64::from(1 << 30);
            add(Rule::Internet, &t.app.id, gb);
        }
    }
    add(Rule::PcMemory, "", share(s.system.mem_used, s.system.mem_total));
    for f in &s.system.filesystems {
        if can_fill_up(f) {
            add(Rule::Disk, &f.mount, share(f.used, f.total));
        }
    }
    out
}

fn measure_servers(limits: &Limits, servers: &[(String, Found)]) -> Vec<Measured> {
    let mut out = Vec::new();
    let mut add = |rule: Rule, server: Option<&str>, about: &str, value: f64| {
        if limits.get(rule) > 0 {
            out.push(Measured {
                rule,
                server: server.map(str::to_owned),
                about: about.to_owned(),
                value,
            });
        }
    };
    let away = servers.iter().filter_map(|(name, f)| match f {
        Found::Away { minutes, .. } => Some((name.as_str(), *minutes)),
        _ => None,
    });
    let away: Vec<_> = away.collect();
    if away.len() > 1 && away.len() == servers.len() {
        // More likely one problem than many.
        let least = away.iter().map(|(_, m)| *m).fold(f64::MAX, f64::min);
        add(Rule::ServerAway, None, "", least);
    } else {
        for (name, minutes) in away {
            add(Rule::ServerAway, Some(name), "", minutes);
        }
    }
    for (name, found) in servers {
        if let Found::Fine(h) = found {
            add(Rule::ServerCpu, Some(name), "", h.cpu);
            add(Rule::ServerMemory, Some(name), "", h.memory * 100.0);
            for d in &h.disks {
                add(Rule::ServerDisk, Some(name), &d.mount, share(d.used, d.total));
            }
        }
    }
    out
}

fn server_words(m: &Measured, value: f64, found: Option<&Found>) -> (String, String) {
    let name = m.server.as_deref().unwrap_or_default();
    let nothing = Health::default();
    let health = match found {
        Some(Found::Fine(h)) => h,
        _ => &nothing,
    };
    match (m.rule, found) {
        (Rule::ServerAway, Some(Found::Away { why, .. })) => (
            format!("{name} cannot be reached"),
            format!(
                "For {value:.0} minutes now. SSH says: {}",
                why.strip_prefix("ssh: ").unwrap_or(why)
            ),
        ),
        (Rule::ServerAway, _) => (
            "None of your servers can be reached".into(),
            format!("For {value:.0} minutes now. It may be your own internet connection."),
        ),
        (Rule::ServerCpu, _) => {
            let most = health.busiest.as_ref();
            let most = most.map_or_else(String::new, |a| format!(" Now the busiest is {}.", a.id));
            (
                format!("{name} is very busy"),
                format!("{value:.0}% CPU during the last 5 minutes.{most}"),
            )
        }
        (Rule::ServerMemory, _) => (
            format!("The memory of {name} is almost full"),
            memory_text(value, &health.largest),
        ),
        _ => {
            let d = health.disks.iter().find(|d| d.mount == m.about);
            let (used, total) = d.map_or((0, 0), |d| (d.used, d.total));
            (
                format!("The disk {} of {name} is almost full", m.about),
                format!("{value:.0}% used: {} of {}.", bytes(used), bytes(total)),
            )
        }
    }
}

fn memory_text(value: f64, largest: &[(String, u64)]) -> String {
    let most: Vec<String> = largest
        .iter()
        .map(|(app, memory)| format!("{app} ({})", bytes(*memory)))
        .collect();
    format!("{value:.0}% used, most of it by {}.", most.join(" and "))
}

fn words(rule: Rule, about: &str, value: f64, s: &Snapshot, today: Option<&[AppTotals]>) -> (String, String) {
    let app = s.apps.iter().find(|a| a.id.id == about);
    match rule {
        Rule::Cpu => (
            format!("{about} uses a lot of CPU"),
            format!("{value:.0}% of the whole PC, during the last 5 minutes."),
        ),
        Rule::Memory => (
            format!("{about} uses a lot of memory"),
            format!(
                "{}, which is {value:.0}% of the memory of this PC.",
                bytes(app.map_or(0, |a| a.memory))
            ),
        ),
        Rule::Internet => {
            let total = today.unwrap_or_default().iter().find(|t| t.app.id == about);
            let t = total.map(internet).unwrap_or_default();
            (
                format!("{about} used a lot of internet"),
                format!(
                    "{} today: {} received and {} sent.",
                    bytes(t.total()),
                    bytes(t.received),
                    bytes(t.sent)
                ),
            )
        }
        Rule::PcMemory => (
            "The memory of this PC is almost full".into(),
            memory_text(value, &Health::of(s).largest),
        ),
        // The others have words of their own.
        _ => {
            let f = s.system.filesystems.iter().find(|f| f.mount == about);
            let (used, total) = f.map_or((0, 0), |f| (f.used, f.total));
            (
                format!("The disk {about} is almost full"),
                format!("{value:.0}% used: {} of {}.", bytes(used), bytes(total)),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use appscope_common::protocol::PortTotals;
    use appscope_common::{AppId, AppKind, Filesystem, Proto};

    use super::*;
    use crate::demo;

    const G: u64 = 1 << 30;

    /// Chrome with this share of the CPU, and nothing else that matters.
    fn pc(cpu: f32) -> Snapshot {
        let mut s = demo::snapshot(1);
        s.system.filesystems.clear();
        s.system.mem_total = 100 * G;
        s.system.mem_used = 10 * G;
        s.apps.retain(|a| a.id.id == "Google Chrome");
        s.apps[0].cpu = cpu;
        s.apps[0].memory = 4 * G;
        s
    }

    /// Every ten seconds, from one time to another. Returns the times of the alerts.
    fn run(e: &mut Engine, limits: &Limits, from: u64, to: u64, s: &Snapshot) -> Vec<u64> {
        let mut out = Vec::new();
        for t in (from..to).step_by(10) {
            let new = e.look(limits, Duration::from_secs(t), t as i64, s, None);
            out.extend(new.iter().map(|_| t));
        }
        out
    }

    #[test]
    fn a_busy_app_is_told_once_after_five_minutes() {
        let (mut e, limits) = (Engine::default(), Limits::default());
        assert_eq!(run(&mut e, &limits, 0, 200, &pc(40.0)), [0; 0]);
        // The average has to get above the limit, so a short peak is fine.
        assert_eq!(run(&mut e, &limits, 200, 230, &pc(100.0)), [0; 0]);
        assert_eq!(run(&mut e, &limits, 230, 1000, &pc(30.0)), [0; 0]);
        let told = run(&mut e, &limits, 1000, 3000, &pc(60.0));
        assert_eq!(told.len(), 1, "{told:?}");
        assert!((1150..=1310).contains(&told[0]), "{told:?}");
        assert_eq!(
            (e.told.active(), e.told.alerts[0].about.as_str()),
            (1, "Google Chrome")
        );
        // A little less is not the end of it, and the same within an hour stays quiet.
        run(&mut e, &limits, 3000, 3600, &pc(47.0));
        assert_eq!(e.told.active(), 1);
        run(&mut e, &limits, 3600, 4000, &pc(5.0));
        assert_eq!(e.told.active(), 0);
        assert_eq!(run(&mut e, &limits, 4000, 4500, &pc(90.0)), [0; 0]);
        assert_eq!(e.told.active(), 1);
        run(&mut e, &limits, 4500, 5500, &pc(5.0));
        assert_eq!(run(&mut e, &limits, 5500, 6500, &pc(90.0)).len(), 1);
    }

    #[test]
    fn sleep_a_stop_and_the_choices_of_the_user_count() {
        let (mut e, mut limits) = (Engine::default(), Limits::default());
        run(&mut e, &limits, 0, 200, &pc(90.0));
        // The PC slept, so it starts counting again.
        assert_eq!(run(&mut e, &limits, 5000, 5250, &pc(90.0)), [0; 0]);
        assert_eq!(run(&mut e, &limits, 5250, 5400, &pc(90.0)).len(), 1);
        let mut empty = pc(0.0);
        empty.apps.clear();
        run(&mut e, &limits, 5400, 5410, &empty);
        assert_eq!(e.told.active(), 0);

        limits.switch_app("Google Chrome");
        assert_eq!(run(&mut e, &limits, 20000, 21000, &pc(90.0)), [0; 0]);
        limits.switch_app("Google Chrome");
        limits.set(Rule::Cpu, 0);
        assert_eq!(run(&mut e, &limits, 21000, 22000, &pc(90.0)), [0; 0]);
        limits.set(Rule::Cpu, 95);
        assert_eq!(run(&mut e, &limits, 22000, 23000, &pc(90.0)), [0; 0]);
    }

    #[test]
    fn full_disks_and_memory_are_told_but_not_discs() {
        let mut s = pc(0.0);
        s.system.mem_used = 93 * G;
        s.apps[0].memory = 60 * G;
        let disk = |mount: &str, kind: &str, used| Filesystem {
            mount: mount.into(),
            kind: kind.into(),
            total: 100 * G,
            used: used * G,
        };
        s.system.filesystems = vec![
            disk("/", "ext4", 50),
            disk("/home", "ext4", 91),
            disk("/media/dvd", "iso9660", 100),
        ];
        let (mut e, limits) = (Engine::default(), Limits::default());
        let first = e.look(&limits, Duration::ZERO, 0, &s, None);
        let titles: Vec<&str> = first.iter().map(|a| a.title.as_str()).collect();
        assert_eq!(titles, ["The disk /home is almost full"]);
        assert_eq!(first[0].text, "91% used: 91.0G of 100G.");
        let told = run(&mut e, &limits, 10, 100, &s);
        assert_eq!(told, [50, 50]);
        let texts: Vec<&str> = e.told.alerts[1..].iter().map(|a| a.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "60.0G, which is 60% of the memory of this PC.",
                "93% used, most of it by Google Chrome (60.0G)."
            ]
        );
        // A new start of the background program does not repeat it.
        let mut e = Engine::new(e.told);
        assert_eq!(run(&mut e, &limits, 0, 500, &s), [0; 0]);
        assert_eq!(e.told.active(), 3);
    }

    #[test]
    fn only_the_internet_counts_and_a_new_day_starts_at_zero() {
        let port = |scope, gb| PortTotals {
            proto: Proto::Tcp,
            port: 443,
            scope,
            total: Traffic {
                sent: G,
                received: gb * G,
            },
        };
        let app = |ports| AppTotals {
            app: AppId {
                kind: AppKind::Program,
                id: "backup".into(),
            },
            cpu_secs: 0.0,
            disk: Default::default(),
            net: Default::default(),
            ports,
        };
        let (mut e, limits, s) = (Engine::default(), Limits::default(), pc(0.0));
        let mut look = |hour: i64, today: Option<&[AppTotals]>| {
            let new = e.look(
                &limits,
                Duration::from_secs(hour as u64 * 3600),
                hour * 3600,
                &s,
                today,
            );
            (
                new.into_iter().map(|a| a.text).collect::<Vec<_>>(),
                e.told.active(),
            )
        };
        let lan = [app(vec![port(Scope::Lan, 90), port(Scope::Internet, 10)])];
        assert_eq!(look(1, Some(&lan)), (vec![], 0));
        let much = [app(vec![port(Scope::Internet, 20)])];
        let text = "21.0G today: 20.0G received and 1.0G sent.".to_owned();
        assert_eq!(look(2, Some(&much)), (vec![text.clone()], 1));
        assert_eq!(look(3, None), (vec![], 1));
        assert_eq!(look(9, Some(&much)), (vec![], 1));
        assert_eq!(look(25, Some(&[])), (vec![], 0));
        assert_eq!(look(40, Some(&much)), (vec![text], 1));
    }

    fn server(cpu: f64, memory: f64, disk: u64) -> Found {
        Found::Fine(Box::new(Health {
            cpu,
            memory,
            disks: vec![Filesystem {
                mount: "/data".into(),
                kind: "ext4".into(),
                total: 100 * G,
                used: disk * G,
            }],
            largest: vec![("postgres".into(), 3 * G)],
            ..Health::default()
        }))
    }

    fn away(minutes: f64) -> Found {
        Found::Away {
            minutes,
            why: "ssh: Connection timed out".into(),
        }
    }

    /// Looks every ten seconds, and gives the titles of the alerts.
    fn servers(e: &mut Engine, from: u64, to: u64, list: &[(&str, Found)]) -> Vec<String> {
        let list: Vec<_> = list.iter().map(|(n, f)| ((*n).to_owned(), f.clone())).collect();
        let mut out = Vec::new();
        for t in (from..to).step_by(10) {
            let new = e.look_at_servers(&Limits::default(), Duration::from_secs(t), t as i64, &list);
            out.extend(new.into_iter().map(|a| a.title));
        }
        out
    }

    #[test]
    fn servers_are_told_apart_and_next_to_this_pc() {
        let mut e = Engine::default();
        let list = [("web", server(97.0, 0.95, 40)), ("nas", server(5.0, 0.2, 93))];
        let told = servers(&mut e, 0, 1000, &list);
        assert_eq!(
            told,
            [
                "The disk /data of nas is almost full",
                "The memory of web is almost full",
                "web is very busy"
            ]
        );
        let text = |e: &Engine, i: usize| e.told.alerts[i].text.clone();
        assert_eq!(text(&e, 1), "95% used, most of it by postgres (3.0G).");
        // What happens on this PC has no influence, and the other way around.
        run(&mut e, &Limits::default(), 1000, 1100, &pc(5.0));
        assert_eq!(e.told.active(), 3);
        // Without a connection nothing is known, so it stays as it was.
        servers(
            &mut e,
            1100,
            1200,
            &[("web", Found::Unknown), ("nas", server(5.0, 0.2, 10))],
        );
        assert_eq!(e.told.active(), 2);
        // Taken off the page.
        servers(&mut e, 1200, 1210, &[("nas", server(5.0, 0.2, 10))]);
        assert_eq!(e.told.active(), 0);
    }

    #[test]
    fn a_server_that_is_away_is_told_after_the_limit() {
        let mut e = Engine::default();
        let fine = || server(1.0, 0.1, 10);
        assert!(servers(&mut e, 0, 10, &[("web", away(4.9)), ("nas", fine())]).is_empty());
        let told = servers(&mut e, 10, 60, &[("web", away(5.0)), ("nas", fine())]);
        assert_eq!(told, ["web cannot be reached"]);
        assert_eq!(
            e.told.alerts[0].text,
            "For 5 minutes now. SSH says: Connection timed out"
        );
        assert!(servers(&mut e, 60, 100, &[("web", fine()), ("nas", fine())]).is_empty());
        assert_eq!(e.told.active(), 0);
        // All at once is one problem, and the only server is told by its name.
        let told = servers(&mut e, 100, 200, &[("a", away(6.0)), ("b", away(5.5))]);
        assert_eq!(told, ["None of your servers can be reached"]);
        servers(&mut e, 200, 210, &[("a", fine()), ("b", away(0.0))]);
        assert_eq!(e.told.active(), 0);
        assert_eq!(
            servers(&mut e, 210, 250, &[("c", away(9.0))]),
            ["c cannot be reached"]
        );
        servers(&mut e, 250, 260, &[]);
        assert_eq!(e.told.active(), 0);
    }

    #[test]
    fn limits_go_through_the_list() {
        let mut l = Limits::default();
        l.step(Rule::Disk, true);
        l.step(Rule::Disk, true);
        assert_eq!(l.get(Rule::Disk), 95);
        l.set(Rule::Disk, 83);
        l.step(Rule::Disk, false);
        assert_eq!(l.get(Rule::Disk), 80);
        l.step(Rule::Disk, false);
        l.step(Rule::Disk, false);
        assert_eq!(Rule::Disk.text(l.get(Rule::Disk)), "off");
        for rule in Rule::ALL {
            assert!(rule.steps().contains(&rule.default()));
        }
    }

    #[test]
    fn what_was_told_can_be_read_back() {
        let path = std::env::temp_dir().join(format!("appscope-told-{}.json", std::process::id()));
        assert_eq!(Told::read(&path), Told::default());
        let mut e = Engine::default();
        run(&mut e, &Limits::default(), 0, 400, &pc(99.0));
        e.told.write(&path).unwrap();
        assert_eq!(Told::read(&path), e.told);
        assert_eq!(e.told.alerts.len(), 1);
        fs::remove_file(path).unwrap();
    }
}
