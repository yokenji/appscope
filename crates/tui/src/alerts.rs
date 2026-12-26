//! Decides when an app, the memory or a disk deserves a warning.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use appscope_common::protocol::AppTotals;
use appscope_common::{Scope, Snapshot, Traffic};
use serde::{Deserialize, Serialize};

use crate::format::bytes;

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
}

impl Rule {
    pub const ALL: [Self; 5] = [
        Self::Cpu,
        Self::Memory,
        Self::Internet,
        Self::PcMemory,
        Self::Disk,
    ];

    /// The name in the config file.
    pub fn key(self) -> &'static str {
        ["cpu", "memory", "internet_gb", "pc_memory", "disk"][self as usize]
    }

    pub fn label(self) -> &'static str {
        [
            "An app uses a lot of CPU",
            "An app uses a lot of memory",
            "An app uses a lot of internet",
            "The memory is almost full",
            "A disk is almost full",
        ][self as usize]
    }

    /// The limits to choose from; 0 is off.
    fn steps(self) -> &'static [u32] {
        match self {
            Self::Cpu => &[0, 25, 50, 75, 90],
            Self::Memory => &[0, 25, 50, 75],
            Self::Internet => &[0, 5, 10, 20, 50, 100],
            Self::PcMemory => &[0, 80, 90, 95],
            Self::Disk => &[0, 80, 85, 90, 95],
        }
    }

    fn default(self) -> u32 {
        [50, 50, 20, 90, 90][self as usize]
    }

    /// The limit in words.
    pub fn text(self, limit: u32) -> String {
        match self {
            _ if limit == 0 => "off".into(),
            Self::Cpu => format!("{limit}% of the PC, for 5 minutes"),
            Self::Memory => format!("{limit}% of the PC"),
            Self::Internet => format!("{limit} GB in one day"),
            Self::PcMemory | Self::Disk => format!("{limit}% used"),
        }
    }

    /// The time over which the average counts, so that a short peak is fine.
    fn window(self) -> Duration {
        Duration::from_secs(match self {
            Self::Cpu => 300,
            Self::Memory | Self::PcMemory => 60,
            Self::Internet | Self::Disk => 0,
        })
    }
}

/// What the user chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    values: [u32; 5],
    /// Apps that never give an alert.
    pub ignore: Vec<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            values: Rule::ALL.map(Rule::default),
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

    pub fn active(&self) -> usize {
        self.alerts.iter().filter(|a| a.active).count()
    }
}

/// One thing that is compared with a limit.
struct Measured {
    rule: Rule,
    about: String,
    value: f64,
}

/// Follows the measurements and remembers what was told.
#[derive(Default)]
pub struct Engine {
    windows: HashMap<(Rule, String), VecDeque<(Duration, f64)>>,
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
        let looked_at = |rule: Rule| rule != Rule::Internet || today.is_some() || limits.get(rule) == 0;
        let there: HashSet<(Rule, &str)> = measured.iter().map(|m| (m.rule, m.about.as_str())).collect();
        let gone = |rule: Rule, about: &str| looked_at(rule) && !there.contains(&(rule, about));
        self.windows.retain(|(rule, about), _| !gone(*rule, about));
        for a in &mut self.told.alerts {
            a.active &= !gone(a.rule, &a.about);
        }
        let mut out = Vec::new();
        for m in measured {
            let limit = f64::from(limits.get(m.rule));
            let window = self.windows.entry((m.rule, m.about.clone())).or_default();
            let Some(value) = average(window, m.rule.window(), now, m.value) else {
                continue;
            };
            let before = self
                .told
                .alerts
                .iter_mut()
                .rfind(|a| a.rule == m.rule && a.about == m.about);
            match before {
                Some(a) if a.active => {
                    let margin = if m.rule == Rule::Internet { 0.0 } else { MARGIN };
                    a.active = value >= limit - margin;
                }
                _ if value < limit => {}
                Some(a) if unix - a.at < AGAIN_AFTER => a.active = true,
                _ => {
                    let (title, text) = words(m.rule, &m.about, value, s, today);
                    let alert = Alert {
                        rule: m.rule,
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
        // Discs and packed programs are always full.
        if !matches!(f.kind.as_str(), "iso9660" | "udf" | "squashfs" | "erofs") {
            add(Rule::Disk, &f.mount, share(f.used, f.total));
        }
    }
    out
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
        Rule::PcMemory => {
            let mut apps: Vec<_> = s.apps.iter().collect();
            apps.sort_by_key(|a| std::cmp::Reverse(a.memory));
            let most: Vec<String> = apps
                .iter()
                .take(2)
                .map(|a| format!("{} ({})", a.id.id, bytes(a.memory)))
                .collect();
            (
                "The memory of this PC is almost full".into(),
                format!("{value:.0}% used, most of it by {}.", most.join(" and ")),
            )
        }
        Rule::Disk => {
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
