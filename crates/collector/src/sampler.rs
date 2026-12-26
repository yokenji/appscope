//! Turns raw counters into per-application numbers, once per sample.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use appscope_common::{
    App, AppId, AppKind, Connection, DiskIo, Link, LinkKind, Port, Proc, Proto, Reach, Scope, Snapshot,
    Traffic, Unit,
};

use crate::containers::{self, Found, Published};
use crate::identity::{Facts, Names, unit};
use crate::kernel::{FlowKey, KernelCounters};
use crate::links::Links;
use crate::ports::{self, Listening, Open};
use crate::process::{self, Details, Stat};
use crate::system::{SystemReader, per_second};

/// Linux reports process CPU time in 1/100 s whatever the kernel's own rate is.
const TICKS_PER_SECOND: f32 = 100.0;
const PAGE: u64 = 4096;
const MAX_CONNECTIONS: usize = 200;

/// How often the slower or rarely changing facts are read again.
const DETAILS_EVERY: Duration = Duration::from_secs(15);
const SOCKETS_EVERY: Duration = Duration::from_secs(5);
/// Reading the ports of a container costs the kernel as much as reading those of
/// the whole PC, and they rarely change, so the wait doubles up to this.
const SOCKETS_AT_MOST: Duration = Duration::from_secs(60);
const OWNERS_EVERY: Duration = Duration::from_secs(10);
const LINKS_EVERY: Duration = Duration::from_secs(10);
const NAMES_EVERY: Duration = Duration::from_secs(60);
const FLOW_IDLE: Duration = Duration::from_secs(30);
/// A DNS server gets a new flow for every question, so these must go sooner.
const UDP_IDLE: Duration = Duration::from_secs(5);

/// What was used since the previous sample, for the history.
#[derive(Debug, Default)]
pub struct Usage {
    pub cpu_secs: HashMap<AppId, f64>,
    pub disk: HashMap<AppId, DiskIo>,
    pub net: HashMap<(AppId, Proto, u16, Scope), Traffic>,
}

struct Known {
    stat: Stat,
    details: Details,
    read_at: Instant,
    app: AppId,
    io: Option<DiskIo>,
    /// Shared memory, and the total it was read at.
    shared: Option<(u64, u64)>,
    /// Kept after exit so that late traffic still finds its app.
    alive: bool,
    gone_at: Instant,
    open_files: Option<u32>,
}

pub struct Sampler {
    names: Names,
    desktop_dirs: Vec<PathBuf>,
    names_at: Option<Instant>,
    /// Containers already looked up, so an unknown one is not asked for every time.
    asked: HashSet<String>,
    known: HashMap<u32, Known>,
    flows: HashMap<FlowKey, (Traffic, Instant)>,
    /// Listening sockets by network namespace.
    sockets: HashMap<String, Listening>,
    /// When to read each namespace again, and how long the last wait was.
    sockets_next: HashMap<String, (Instant, Duration)>,
    owners: HashMap<AppId, HashMap<(Proto, u16), Offer>>,
    links: Links,
    links_at: Option<Instant>,
    docker: Found,
    owners_at: Option<Instant>,
    /// cgroup path by its ID, which is the inode of its directory.
    cgroups: HashMap<u64, String>,
    system: SystemReader,
    last: Option<Instant>,
    seq: u64,
}

impl Sampler {
    pub fn new(desktop_dirs: Vec<PathBuf>) -> Self {
        Self {
            names: Names::default(),
            desktop_dirs,
            names_at: None,
            asked: HashSet::new(),
            known: HashMap::new(),
            flows: HashMap::new(),
            sockets: HashMap::new(),
            sockets_next: HashMap::new(),
            owners: HashMap::new(),
            links: Links::default(),
            links_at: None,
            docker: Found::default(),
            owners_at: None,
            cgroups: HashMap::new(),
            system: SystemReader::default(),
            last: None,
            seq: 0,
        }
    }

    pub fn sample(&mut self, kernel: Option<&dyn KernelCounters>) -> (Snapshot, Usage) {
        let now = Instant::now();
        let first = self.last.is_none();
        let millis = self
            .last
            .map_or(1000, |l| now.duration_since(l).as_millis() as u64);
        self.last = Some(now);
        self.seq += 1;
        self.refresh_names(now);

        if due(&mut self.links_at, now, LINKS_EVERY) {
            self.links = Links::load();
        }
        let system = self.system.read(millis, &self.links);
        let cores = system.cores.len().max(1) as f32;
        let mut usage = Usage::default();
        let mut apps: HashMap<AppId, App> = HashMap::new();
        let mut shared: HashMap<AppId, u64> = HashMap::new();

        for k in self.known.values_mut() {
            if k.alive {
                k.alive = false;
                k.gone_at = now;
            }
        }
        for pid in process::pids().unwrap_or_default() {
            let Some(stat) = process::stat(pid) else {
                continue;
            };
            let Some((cpu_ticks, disk, known_io)) = self.update(stat, now, first) else {
                continue;
            };
            let Some(k) = self.known.get_mut(&pid) else {
                continue;
            };
            let secs = cpu_ticks as f32 / TICKS_PER_SECOND;
            let cpu = (secs * 100_000.0 / millis.max(1) as f32 / cores).min(100.0);
            let shared_bytes = if k.stat.kernel_thread {
                0
            } else {
                // Reading it again is only useful when the memory changed.
                match k.shared {
                    Some((at, bytes)) if at == k.stat.rss_pages => bytes,
                    _ => {
                        let bytes = process::shared_pages(pid) * PAGE;
                        k.shared = Some((k.stat.rss_pages, bytes));
                        bytes
                    }
                }
            };
            let rss = k.stat.rss_pages * PAGE;
            *usage.cpu_secs.entry(k.app.clone()).or_default() += f64::from(secs);
            *usage.disk.entry(k.app.clone()).or_default() += disk;

            let app = entry(&mut apps, &k.app);
            app.cpu += cpu;
            app.memory += rss.saturating_sub(shared_bytes);
            app.disk_known &= known_io;
            if app.unit.is_none() {
                app.unit = unit(&k.details.cgroup, k.app.kind);
            }
            app.processes.push(Proc {
                pid,
                ppid: k.stat.ppid,
                start_ticks: k.stat.start_ticks,
                uid: k.details.uid,
                name: k.stat.comm.clone(),
                command: k.details.args.join(" "),
                exe: k.details.exe.clone(),
                state: k.stat.state,
                threads: k.stat.threads,
                cpu,
                memory: rss,
                disk: DiskIo {
                    read: per_second(disk.read, millis),
                    written: per_second(disk.written, millis),
                },
                open_files: None,
                files_limit: k.details.files_limit,
            });
            let s = shared.entry(k.app.clone()).or_default();
            *s = (*s).max(shared_bytes);
        }
        for (id, bytes) in shared {
            entry(&mut apps, &id).memory += bytes;
        }

        self.refresh_ports(now);
        for p in apps.values_mut().flat_map(|a| &mut a.processes) {
            p.open_files = self.known.get(&p.pid).and_then(|k| k.open_files);
        }
        let mut missed = (0, 0);
        if let Some(kernel) = kernel {
            self.finish_exited(kernel, &mut usage);
            self.count_flows(kernel, now, millis, &mut apps, &mut usage);
            missed = kernel.missed();
        }
        for app in apps.values_mut().filter(|a| a.id.kind != AppKind::Kernel) {
            let counted = |p: &Proc| kernel.is_some_and(|k| k.counts(p.uid));
            app.net_known = app.processes.iter().all(counted);
        }
        for (id, disk) in &usage.disk {
            if let Some(app) = apps.get_mut(id) {
                app.disk = DiskIo {
                    read: per_second(disk.read, millis),
                    written: per_second(disk.written, millis),
                };
            }
        }
        for (id, app) in &mut apps {
            for ((proto, port), offer) in self.owners.get(id).into_iter().flatten() {
                let mut found = false;
                let same = |p: &&mut Port| p.listening && p.proto == *proto && p.port == *port;
                for p in app.ports.iter_mut().filter(same) {
                    (p.reach, p.published) = (Some(offer.reach), offer.published);
                    found = true;
                }
                if !found {
                    app.ports.push(Port {
                        proto: *proto,
                        port: *port,
                        listening: true,
                        scope: None,
                        rate: Traffic::default(),
                        reach: Some(offer.reach),
                        published: offer.published,
                    });
                }
            }
            app.links
                .sort_by(|a, b| (b.rate.total().cmp(&a.rate.total())).then_with(|| a.name.cmp(&b.name)));
            app.ports
                .sort_by_key(|p| (std::cmp::Reverse(p.rate.total()), p.port, p.proto));
            app.connections.sort_by_key(|c| std::cmp::Reverse(c.rate.total()));
            app.connections.truncate(MAX_CONNECTIONS);
        }
        self.known
            .retain(|_, k| k.alive || now.duration_since(k.gone_at) < FLOW_IDLE * 2);

        let mut apps: Vec<App> = apps.into_values().collect();
        apps.sort_by(|a, b| a.id.cmp(&b.id));
        let snapshot = Snapshot {
            seq: self.seq,
            system,
            apps,
            missed_net: missed.0,
            missed_disk: missed.1,
            udp: kernel.map(|k| k.udp()).unwrap_or_default(),
        };
        (snapshot, usage)
    }

    /// Stores the new state of a process and returns what it used since last time.
    fn update(&mut self, stat: Stat, now: Instant, first: bool) -> Option<(u64, DiskIo, bool)> {
        let old = self.known.remove(&stat.pid);
        let same = old.filter(|k| k.stat.start_ticks == stat.start_ticks);
        let io = if stat.kernel_thread {
            Some(DiskIo::default())
        } else {
            process::disk_io(stat.pid)
        };
        let known_io = io.is_some();
        // At startup nothing is known about earlier use; later, a new process
        // used all of its counters since the previous sample.
        let (cpu, disk) = match &same {
            Some(k) => (
                stat.cpu_ticks.saturating_sub(k.stat.cpu_ticks),
                match (io, k.io) {
                    (Some(new), Some(old)) => new.since(old),
                    _ => DiskIo::default(),
                },
            ),
            None if first => (0, DiskIo::default()),
            None => (stat.cpu_ticks, io.unwrap_or_default()),
        };
        // Counted less often than the details are read.
        let open_files = same.as_ref().and_then(|k| k.open_files);
        let mut known = match same {
            // A new name means the process started another program.
            Some(k) if k.stat.comm == stat.comm && now.duration_since(k.read_at) < DETAILS_EVERY => k,
            _ => {
                let details = process::details(&stat)?;
                self.name_container(&details.cgroup);
                let app = self.names.identify(&Facts {
                    cgroup: &details.cgroup,
                    exe: &details.exe,
                    comm: &stat.comm,
                    args: &details.args,
                    kernel_thread: stat.kernel_thread,
                });
                self.learn_cgroup(&details.cgroup);
                Known {
                    stat: Stat::default(),
                    details,
                    read_at: now,
                    app,
                    io: None,
                    shared: None,
                    alive: true,
                    gone_at: now,
                    open_files,
                }
            }
        };
        known.alive = true;
        known.io = io.or(known.io);
        let pid = stat.pid;
        known.stat = stat;
        self.known.insert(pid, known);
        Some((cpu, disk, known_io))
    }

    /// Looks up a new container at once: it may be gone by the next sample.
    fn name_container(&mut self, cgroup: &str) {
        if let Some(Unit::Container(id)) = unit(cgroup, AppKind::Container)
            && !self.names.containers.contains_key(&id)
            && self.asked.insert(id)
            && let Some(found) = containers::look()
        {
            self.names.containers.extend(found.names.clone());
            self.docker = found;
        }
    }

    fn learn_cgroup(&mut self, path: &str) {
        if !self.cgroups.values().any(|p| p == path)
            && let Ok(meta) = std::fs::metadata(format!("/sys/fs/cgroup{path}"))
        {
            self.cgroups.insert(meta.ino(), path.to_owned());
        }
    }

    /// The app of a process that may never have been seen alive.
    fn app_of(&self, pid: u32, cgroup: u64, comm: &str) -> AppId {
        if let Some(k) = self.known.get(&pid) {
            return k.app.clone();
        }
        self.names.identify(&Facts {
            cgroup: self.cgroups.get(&cgroup).map_or("", String::as_str),
            comm,
            ..Default::default()
        })
    }

    fn finish_exited(&self, kernel: &dyn KernelCounters, usage: &mut Usage) {
        for (pid, e) in kernel.exited() {
            let known = self.known.get(&pid);
            if known.is_some_and(|k| k.alive) {
                continue; // only some of its threads ended
            }
            let seen = known.and_then(|k| k.io).unwrap_or_default();
            let app = self.app_of(pid, e.cgroup, &e.comm);
            *usage.disk.entry(app).or_default() += e.total.since(seen);
            kernel.remove_exited(pid);
        }
    }

    fn count_flows(
        &mut self,
        kernel: &dyn KernelCounters,
        now: Instant,
        millis: u64,
        apps: &mut HashMap<AppId, App>,
        usage: &mut Usage,
    ) {
        let open: HashMap<&String, HashSet<(Proto, u16)>> = self
            .sockets
            .iter()
            .map(|(ns, l)| (ns, l.values().map(|o| (o.proto, o.port)).collect()))
            .collect();
        let own = self.own_netns();
        let mut seen = HashMap::new();
        for (key, flow) in kernel.flows() {
            let (before, active) = self.flows.get(&key).copied().unwrap_or((Traffic::default(), now));
            let mut total = flow.total;
            let active = if total == before { active } else { now };
            let limit = match key.proto {
                Proto::Tcp => FLOW_IDLE,
                Proto::Udp => UDP_IDLE,
            };
            let idle = now.duration_since(active) > limit;
            let removed = if idle { kernel.remove_flow(&key) } else { None };
            if let Some(last) = &removed {
                total = last.total; // may include bytes that arrived just now
            }
            let used = total.since(before);
            // If removing failed it must be remembered, or it would count again.
            if removed.is_none() {
                seen.insert(key, (total, active));
            }

            let id = self.app_of(key.pid, key.cgroup, &flow.comm);
            let netns = self.known.get(&key.pid).map(|k| &k.details.netns);
            let (port, listening) = ports::service_port(&key, netns.and_then(|ns| open.get(ns)));
            let scope = ports::scope(key.remote);
            if used.total() > 0 {
                *usage.net.entry((id.clone(), key.proto, port, scope)).or_default() += used;
            }
            // Traffic of a finished app goes to the history but gets no row.
            let Some(app) = apps.get_mut(&id) else {
                continue;
            };
            let rate = Traffic {
                sent: per_second(used.sent, millis),
                received: per_second(used.received, millis),
            };
            app.net += rate;
            let same = |p: &&mut Port| {
                (p.proto, p.port, p.listening, p.scope) == (key.proto, port, listening, Some(scope))
            };
            match app.ports.iter_mut().find(same) {
                Some(p) => p.rate += rate,
                None => app.ports.push(Port {
                    proto: key.proto,
                    port,
                    listening,
                    scope: Some(scope),
                    rate,
                    reach: None,
                    published: None,
                }),
            }
            let here = netns.is_some() && netns == own.as_ref();
            let via = self.links.of_flow(&flow, key.remote, here).map(|(name, kind)| {
                let network = self.docker.networks.get(name).cloned();
                (network.unwrap_or_else(|| name.to_owned()), kind)
            });
            if let Some((name, kind)) = &via {
                match app.links.iter_mut().find(|l| l.name == *name) {
                    Some(l) => l.rate += rate,
                    None => app.links.push(Link {
                        name: name.clone(),
                        kind: *kind,
                        rate,
                    }),
                }
            }
            app.connections.push(Connection {
                pid: key.pid,
                proto: key.proto,
                local_port: key.local_port,
                remote: key.remote,
                remote_port: key.remote_port,
                rate,
                via: via.map(|(name, _)| name),
                rtt_us: flow.rtt_us,
                resent: flow.resent,
            });
        }
        self.flows = seen;
    }

    fn refresh_names(&mut self, now: Instant) {
        if !due(&mut self.names_at, now, NAMES_EVERY) {
            // A container we cannot name yet has probably just started.
            let unnamed = self.known.values().any(|k| {
                k.app.kind == AppKind::Container
                    && matches!(unit(&k.details.cgroup, k.app.kind),
                        Some(Unit::Container(id)) if !self.names.containers.contains_key(&id))
            });
            if !unnamed || !self.seq.is_multiple_of(5) {
                return;
            }
        } else {
            let containers = std::mem::take(&mut self.names.containers);
            self.names = Names::load(&self.desktop_dirs);
            self.asked.clear();
            self.names.containers = containers;
        }
        let Some(found) = containers::look() else {
            return;
        };
        let changed = found.names != self.names.containers;
        self.docker = found;
        if changed {
            self.names.containers = self.docker.names.clone();
            for k in self.known.values_mut() {
                k.app = self.names.identify(&Facts {
                    cgroup: &k.details.cgroup,
                    exe: &k.details.exe,
                    comm: &k.stat.comm,
                    args: &k.details.args,
                    kernel_thread: k.stat.kernel_thread,
                });
            }
        }
    }

    fn refresh_ports(&mut self, now: Instant) {
        let mut spaces: HashMap<&str, u32> = HashMap::new();
        for (pid, k) in self
            .known
            .iter()
            .filter(|(_, k)| k.alive && !k.details.netns.is_empty())
        {
            // The lowest pid, so that the choice does not change every time.
            let lowest = spaces.entry(&k.details.netns).or_insert(*pid);
            *lowest = (*lowest).min(*pid);
        }
        self.sockets.retain(|ns, _| spaces.contains_key(ns.as_str()));
        self.sockets_next.retain(|ns, _| spaces.contains_key(ns.as_str()));
        let own = self.own_netns();
        let own = own.as_deref();
        for (ns, pid) in spaces {
            if let Some(wait) = next_wait(self.sockets_next.get(ns).copied(), now, own == Some(ns)) {
                self.sockets.insert(ns.to_owned(), ports::listening(pid));
                self.sockets_next.insert(ns.to_owned(), (now + wait, wait));
            }
        }
        if due(&mut self.owners_at, now, OWNERS_EVERY) {
            self.owners.clear();
            for (pid, k) in self.known.iter_mut().filter(|(_, k)| k.alive) {
                let files = ports::open_files(*pid);
                k.open_files = files.as_ref().map(|(count, _)| *count);
                let Some(open) = self.sockets.get(&k.details.netns).filter(|o| !o.is_empty()) else {
                    continue;
                };
                let inodes = files.into_iter().flat_map(|(_, sockets)| sockets);
                for port in inodes.filter_map(|i| open.get(&i)) {
                    let offer = if own == Some(&k.details.netns) {
                        offer(port, &self.links)
                    } else {
                        let id = match unit(&k.details.cgroup, k.app.kind) {
                            Some(Unit::Container(id)) => id,
                            _ => String::new(),
                        };
                        published(port, self.docker.published.get(&id).map_or(&[], Vec::as_slice))
                    };
                    let known = self.owners.entry(k.app.clone()).or_default();
                    let widest = known.entry((port.proto, port.port)).or_insert(offer);
                    if offer.reach > widest.reach {
                        *widest = offer;
                    }
                }
            }
        }
    }

    /// AppScope runs in the network namespace of the PC itself.
    fn own_netns(&self) -> Option<String> {
        self.known
            .get(&std::process::id())
            .map(|k| k.details.netns.clone())
    }
}

/// Who can use an open port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Offer {
    reach: Reach,
    published: Option<u16>,
}

fn offer(port: &Open, links: &Links) -> Offer {
    let docker = || {
        links
            .of_address(port.address)
            .is_some_and(|name| links.kind(name) == LinkKind::Docker)
    };
    let reach = if port.address.is_loopback() {
        Reach::ThisPc
    } else if docker() {
        Reach::Docker
    } else {
        Reach::Network
    };
    Offer {
        reach,
        published: None,
    }
}

/// A port inside a container: what counts is where Docker offers it.
fn published(port: &Open, published: &[Published]) -> Offer {
    let mut out = Offer {
        reach: Reach::Docker,
        published: None,
    };
    for p in published
        .iter()
        .filter(|p| (p.proto, p.inside) == (port.proto, port.port))
    {
        let reach = if p.address.is_loopback() {
            Reach::ThisPc
        } else {
            Reach::Network
        };
        if out.published.is_none() || reach > out.reach {
            out = Offer {
                reach,
                published: Some(p.outside),
            };
        }
    }
    out
}

/// How long to wait after reading a namespace now, or `None` if it is not time yet.
fn next_wait(last: Option<(Instant, Duration)>, now: Instant, always: bool) -> Option<Duration> {
    match last {
        Some((at, _)) if now < at => None,
        Some((_, wait)) if !always => Some((wait * 2).min(SOCKETS_AT_MOST)),
        _ => Some(SOCKETS_EVERY),
    }
}

/// True, and restarts the clock, when `every` has passed.
fn due(last: &mut Option<Instant>, now: Instant, every: Duration) -> bool {
    let due = last.is_none_or(|l| now.duration_since(l) >= every);
    if due {
        *last = Some(now);
    }
    due
}

fn entry<'a>(apps: &'a mut HashMap<AppId, App>, id: &AppId) -> &'a mut App {
    apps.entry(id.clone()).or_insert_with(|| App {
        id: id.clone(),
        cpu: 0.0,
        memory: 0,
        disk: DiskIo::default(),
        disk_known: true,
        net_known: true,
        net: Traffic::default(),
        processes: Vec::new(),
        ports: Vec::new(),
        connections: Vec::new(),
        links: Vec::new(),
        unit: None,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::kernel::{Exited, Flow};

    #[derive(Default)]
    struct Fake {
        flows: RefCell<Vec<(FlowKey, Flow)>>,
        exited: RefCell<Vec<(u32, Exited)>>,
    }

    impl KernelCounters for Fake {
        fn flows(&self) -> Vec<(FlowKey, Flow)> {
            self.flows.borrow().clone()
        }
        fn exited(&self) -> Vec<(u32, Exited)> {
            self.exited.borrow().clone()
        }
        fn remove_flow(&self, _: &FlowKey) -> Option<Flow> {
            None
        }
        fn remove_exited(&self, pid: u32) {
            self.exited.borrow_mut().retain(|(p, _)| *p != pid);
        }
        fn missed(&self) -> (u64, u64) {
            (3, 0)
        }
    }

    #[test]
    fn traffic_and_exited_processes_reach_the_right_app() {
        let fake = Fake::default();
        let mut s = Sampler::new(Vec::new());
        s.sample(Some(&fake));

        let me = std::process::id();
        let key = FlowKey {
            cgroup: 0,
            pid: me,
            local_port: 50001,
            remote_port: 443,
            remote: "1.1.1.1".parse().unwrap(),
            proto: Proto::Tcp,
        };
        let total = Traffic {
            sent: 100,
            received: 900,
        };
        let flow = Flow {
            total,
            comm: "x".into(),
            local: "127.0.0.1".parse().unwrap(),
            ifindex: 1,
            rtt_us: 20_000,
            resent: 2,
        };
        fake.flows.borrow_mut().push((key, flow));
        let disk = DiskIo {
            read: 0,
            written: 4096,
        };
        let gone = Exited {
            total: disk,
            cgroup: 0,
            comm: "brief".into(),
        };
        fake.exited.borrow_mut().push((u32::MAX, gone));
        let (snap, usage) = s.sample(Some(&fake));

        let mine = snap
            .apps
            .iter()
            .find(|a| a.processes.iter().any(|p| p.pid == me))
            .unwrap();
        assert_eq!(
            usage.net[&(mine.id.clone(), Proto::Tcp, 443, Scope::Internet)],
            total
        );
        assert!(mine.net.received > 0 && mine.ports.iter().any(|p| p.port == 443 && !p.listening));
        assert_eq!(
            (mine.links[0].name.as_str(), mine.links[0].kind),
            ("lo", LinkKind::ThisPc)
        );
        assert_eq!(
            (mine.connections[0].via.as_deref(), mine.connections[0].resent),
            (Some("lo"), 2)
        );
        let brief = AppId {
            kind: AppKind::Program,
            id: "brief".into(),
        };
        assert_eq!(usage.disk[&brief], disk);
        assert!(fake.exited.borrow().is_empty());
        assert!(snap.missed_net == 3 && snap.apps.iter().all(|a| a.net_known));

        // The same totals again mean nothing new was used.
        assert!(s.sample(Some(&fake)).1.net.is_empty());
    }

    /// Reading the details again must not lose what is counted less often.
    #[test]
    fn open_files_stay_known() {
        let me = std::process::id();
        let mut sampler = Sampler::new(Vec::new());
        let known = |s: &mut Sampler| {
            let apps = s.sample(None).0.apps;
            let p = apps.iter().flat_map(|a| &a.processes).find(|p| p.pid == me);
            p.and_then(|p| p.open_files).is_some()
        };
        assert!(known(&mut sampler));
        let k = sampler.known.get_mut(&me).unwrap();
        k.read_at = k.read_at.checked_sub(DETAILS_EVERY).unwrap();
        assert!(known(&mut sampler));
    }

    #[test]
    fn open_ports_say_who_can_reach_them() {
        let open = |ip: &str| Open {
            proto: Proto::Tcp,
            port: 80,
            address: ip.parse().unwrap(),
        };
        let links = Links::default();
        assert_eq!(offer(&open("127.0.0.1"), &links).reach, Reach::ThisPc);
        assert_eq!(offer(&open("0.0.0.0"), &links).reach, Reach::Network);
        // Everything in a container listens on 0.0.0.0; that alone says little.
        assert_eq!(published(&open("0.0.0.0"), &[]).reach, Reach::Docker);
        let on = |ip: &str, outside| Published {
            proto: Proto::Tcp,
            inside: 80,
            outside,
            address: ip.parse().unwrap(),
        };
        let local = [on("127.0.0.1", 8080)];
        let both = [on("127.0.0.1", 8080), on("0.0.0.0", 9090)];
        let of = |list| published(&open("0.0.0.0"), list);
        assert_eq!(
            (of(&local).reach, of(&local).published),
            (Reach::ThisPc, Some(8080))
        );
        assert_eq!(
            (of(&both).reach, of(&both).published),
            (Reach::Network, Some(9090))
        );
    }

    #[test]
    fn container_ports_are_read_less_and_less_often() {
        let start = Instant::now();
        let (mut last, mut waits) = (None, Vec::new());
        let mut now = start;
        for _ in 0..6 {
            let wait = next_wait(last, now, false).unwrap();
            assert_eq!(next_wait(Some((now + wait, wait)), now, false), None);
            waits.push(wait.as_secs());
            last = Some((now + wait, wait));
            now += wait;
        }
        assert_eq!(waits, [5, 10, 20, 40, 60, 60]);
        assert_eq!(next_wait(last, now, true), Some(SOCKETS_EVERY));
    }
}
