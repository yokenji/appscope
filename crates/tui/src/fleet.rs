//! Several servers at once, for the page that compares them. Every server has
//! one thread that keeps its connection. Opening a server borrows that
//! connection for the whole screen and gives it back afterwards.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use appscope_common::{AppId, AppKind, Filesystem, Snapshot, Traffic};

use crate::remote::{self, Link, Server};
use crate::source::{self, Command, Update};

/// The first numbers say nothing yet about the CPU, so the next ones come soon.
const FIRST: Duration = Duration::from_secs(1);
const AT_ONCE: usize = 4;

/// How often to do things.
struct Pace {
    look: Duration,
    /// Seconds until the next attempts to connect.
    retry: &'static [u64],
    /// Try again after this time when only the user can help.
    ask_again: Option<Duration>,
    /// Do not share connections with other programs.
    alone: bool,
}

/// For someone who looks at the page.
static PAGE: Pace = Pace {
    look: Duration::from_secs(5),
    retry: &[5, 10, 30, 60],
    ask_again: None,
    alone: false,
};

/// For the background, all day long.
static QUIET: Pace = Pace {
    look: Duration::from_secs(30),
    retry: &[
        10, 30, 60, 60, 60, 60, 60, 60, 60, 60, 60, 60, 60, 60, 60, 60, 60, 60, 60, 60, 300,
    ],
    // Seldom enough not to be locked out.
    ask_again: Some(Duration::from_secs(3600)),
    alone: true,
};

/// How a machine is doing, in one line.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Health {
    /// Percent of the whole machine.
    pub cpu: f64,
    /// Shares from 0 to 1.
    pub memory: f64,
    /// The fullest disk and where it is.
    pub disk: Option<(String, f64)>,
    pub net: Traffic,
    pub busiest: Option<AppId>,
    /// All disks that can fill up.
    pub disks: Vec<Filesystem>,
    /// The apps with the most memory, and how much.
    pub largest: Vec<(String, u64)>,
}

/// Discs and packed programs are always full.
pub fn can_fill_up(f: &Filesystem) -> bool {
    !matches!(f.kind.as_str(), "iso9660" | "udf" | "squashfs" | "erofs")
}

impl Health {
    pub fn of(s: &Snapshot) -> Self {
        let share = |used: u64, total: u64| used as f64 / total.max(1) as f64;
        let system = &s.system;
        let disks = system.filesystems.iter();
        // On a quiet server our own helper would be the busiest.
        let other = |id: &AppId| id.kind != AppKind::Kernel && id.id != "appscope-helper";
        let apps = s.apps.iter().filter(|a| a.cpu > 0.0 && other(&a.id));
        let mut largest: Vec<_> = s.apps.iter().map(|a| (a.id.id.clone(), a.memory)).collect();
        largest.sort_by_key(|(_, memory)| std::cmp::Reverse(*memory));
        largest.truncate(2);
        Self {
            cpu: system.cpu.into(),
            memory: share(system.mem_used, system.mem_total),
            disk: disks
                .map(|d| (d.mount.clone(), share(d.used, d.total)))
                .max_by(|a, b| a.1.total_cmp(&b.1)),
            net: system.net,
            busiest: apps.max_by(|a, b| a.cpu.total_cmp(&b.cpu)).map(|a| a.id.clone()),
            disks: system
                .filesystems
                .iter()
                .filter(|f| can_fill_up(f))
                .cloned()
                .collect(),
            largest,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Others go first.
    Waiting,
    Connecting,
    Connected(Health),
    /// Only the user can go on, and why.
    Asks(&'static str),
    /// Tries again by itself, unless that is of no use.
    Failed {
        why: String,
        retry: Option<Instant>,
    },
}

/// What to do after a connection failed for the so many-th time.
fn failed(why: &str, times: usize, retry: &[u64]) -> State {
    if why.contains(remote::NEEDS_PASSWORD) {
        return State::Asks("needs your sudo password");
    }
    if why.contains(remote::NOT_THE_SAME) {
        return State::Asks("has another key than before");
    }
    if why.contains("verification failed") {
        return State::Asks("is new for SSH");
    }
    // After a refusal, trying again could lock the user out.
    if remote::refused(why) {
        return State::Asks("needs you to log in");
    }
    let wait = retry[times.min(retry.len() - 1)];
    State::Failed {
        why: why.to_owned(),
        retry: (!remote::hopeless(why)).then(|| Instant::now() + Duration::from_secs(wait)),
    }
}

enum Order {
    /// The user made this connection.
    Use(Box<Server>, Link),
    /// The end of an attempt with this number.
    Tried(u32, Result<Link>),
    /// Show everything of this server until the other side hangs up.
    Open(Receiver<Command>, Sender<Update>),
    /// Do not wait for the next attempt.
    Hurry,
    Stop,
}

struct Member {
    id: u32,
    server: Server,
    state: State,
    /// `None` until it is needed.
    orders: Option<Sender<Order>>,
}

impl Drop for Member {
    fn drop(&mut self) {
        if let Some(orders) = &self.orders {
            let _ = orders.send(Order::Stop);
        }
    }
}

/// Lets a few in at the same time.
#[derive(Default)]
struct Gate {
    inside: Mutex<usize>,
    left: Condvar,
}

impl Gate {
    fn pass<T>(&self, work: impl FnOnce() -> T) -> T {
        let inside = self.inside.lock().expect("a thread panicked");
        let full = |n: &mut usize| *n >= AT_ONCE;
        *self.left.wait_while(inside, full).expect("a thread panicked") += 1;
        let out = work();
        *self.inside.lock().expect("a thread panicked") -= 1;
        self.left.notify_one();
        out
    }
}

type News = (u32, State);

/// The servers on the page.
pub struct Fleet {
    members: Vec<Member>,
    news: Receiver<News>,
    tell: Sender<News>,
    gate: Arc<Gate>,
    last_id: u32,
    started: bool,
    pace: &'static Pace,
}

impl Fleet {
    pub fn new(servers: Vec<Server>) -> Self {
        let (tell, news) = channel();
        let mut fleet = Self {
            members: Vec::new(),
            news,
            tell,
            gate: Arc::default(),
            last_id: 0,
            started: false,
            pace: &PAGE,
        };
        for server in servers {
            fleet.add(server);
        }
        fleet
    }

    /// For the background program.
    pub fn quiet() -> Self {
        Self {
            pace: &QUIET,
            ..Self::new(Vec::new())
        }
    }

    /// Something changed, so the servers without a connection may answer now.
    pub fn hurry(&self) {
        for orders in self.members.iter().filter_map(|m| m.orders.as_ref()) {
            let _ = orders.send(Order::Hurry);
        }
    }

    /// Connects to all of them. Does nothing the next times.
    pub fn start(&mut self) {
        self.started = true;
        for m in &mut self.members {
            if m.orders.is_none() {
                m.orders = Some(work(m, &self.tell, &self.gate, true, self.pace));
            }
        }
    }

    /// False when it was there already.
    pub fn add(&mut self, server: Server) -> bool {
        if self.members.iter().any(|m| m.server.same(&server)) {
            return false;
        }
        self.last_id += 1;
        self.members.push(Member {
            id: self.last_id,
            server,
            state: State::Waiting,
            orders: None,
        });
        if self.started {
            self.start();
        }
        true
    }

    pub fn remove(&mut self, server: &Server) {
        self.members.retain(|m| !m.server.same(server));
    }

    /// Takes over what the threads found out. True when something changed.
    pub fn update(&mut self) -> bool {
        let mut changed = false;
        for (id, state) in self.news.try_iter() {
            // It may have been removed meanwhile.
            if let Some(m) = self.members.iter_mut().find(|m| m.id == id) {
                m.state = state;
                changed = true;
            }
        }
        changed
    }

    pub fn servers(&self) -> Vec<Server> {
        self.members.iter().map(|m| m.server.clone()).collect()
    }

    pub fn rows(&self) -> Vec<(Server, State)> {
        let row = |m: &Member| (m.server.clone(), m.state.clone());
        self.members.iter().map(row).collect()
    }

    /// Whether it can be opened right now, with the rights that are asked for.
    pub fn connected(&self, server: &Server) -> bool {
        let ready = |m: &Member| m.server == *server && matches!(m.state, State::Connected(_));
        self.members.iter().any(ready)
    }

    /// Gives a connection that the user made to the server on the page.
    /// Gives it back when the server is not on the page.
    pub fn adopt(&mut self, server: &Server, link: Link) -> Option<Link> {
        let Some(m) = self.members.iter_mut().find(|m| m.server.same(server)) else {
            return Some(link);
        };
        m.server = server.clone();
        let orders = match m.orders.take() {
            Some(orders) => orders,
            None => work(m, &self.tell, &self.gate, false, self.pace),
        };
        // Its thread only ends after `Stop`.
        let _ = orders.send(Order::Use(Box::new(server.clone()), link));
        m.orders = Some(orders);
        None
    }

    /// Shows everything of a server on the page, until `commands` is dropped.
    pub fn open(&self, server: &Server, commands: Receiver<Command>, updates: Sender<Update>) {
        let member = self.members.iter().find(|m| m.server.same(server));
        if let Some(orders) = member.and_then(|m| m.orders.as_ref()) {
            let _ = orders.send(Order::Open(commands, updates));
        }
    }
}

/// Starts the thread of one server.
fn work(
    m: &Member,
    tell: &Sender<News>,
    gate: &Arc<Gate>,
    connect: bool,
    pace: &'static Pace,
) -> Sender<Order> {
    let (orders, todo) = channel();
    let worker = Worker {
        id: m.id,
        server: m.server.clone(),
        me: orders.clone(),
        tell: tell.clone(),
        gate: gate.clone(),
        link: None,
        fresh: true,
        attempt: 0,
        failures: 0,
        asks: false,
        due: connect.then(Instant::now),
        pace,
    };
    thread::spawn(move || worker.run(&todo));
    orders
}

struct Worker {
    id: u32,
    server: Server,
    me: Sender<Order>,
    tell: Sender<News>,
    gate: Arc<Gate>,
    link: Option<Link>,
    /// Nothing was asked yet over this connection.
    fresh: bool,
    attempt: u32,
    failures: usize,
    /// Only the user can go on.
    asks: bool,
    /// When to do something again; `None` waits for an order.
    due: Option<Instant>,
    pace: &'static Pace,
}

impl Worker {
    fn run(mut self, todo: &Receiver<Order>) {
        loop {
            let order = match self.due {
                Some(due) => todo.recv_timeout(due.saturating_duration_since(Instant::now())),
                None => todo.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match order {
                Ok(Order::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Order::Use(server, link)) => {
                    self.server = *server;
                    // An attempt that still runs is no longer needed.
                    self.attempt += 1;
                    self.connected(link);
                }
                Ok(Order::Tried(attempt, _)) if attempt != self.attempt => {}
                Ok(Order::Tried(_, Ok(link))) => self.connected(link),
                Ok(Order::Tried(_, Err(e))) => self.lost(&format!("{e:#}")),
                Ok(Order::Open(commands, updates)) => {
                    let ended = source::run_remote(&self.server, &mut self.link, &commands, &updates);
                    match ended {
                        Some(why) => self.lost(&why),
                        None => {
                            self.fresh = true;
                            self.due = Some(Instant::now());
                        }
                    }
                }
                Ok(Order::Hurry) => {
                    // Not when an attempt is running, or when only the user can help.
                    if self.link.is_none() && self.due.is_some() && !self.asks {
                        self.failures = 0;
                        self.due = Some(Instant::now());
                    }
                }
                Err(RecvTimeoutError::Timeout) if self.link.is_some() => self.look(),
                Err(RecvTimeoutError::Timeout) => self.connect(),
            }
        }
    }

    fn say(&self, state: State) {
        // Fails only when the program is ending.
        let _ = self.tell.send((self.id, state));
    }

    fn connected(&mut self, link: Link) {
        self.link = Some(link);
        self.fresh = true;
        // Until there are numbers, instead of why there was no connection.
        self.say(State::Connecting);
        self.due = Some(Instant::now());
    }

    fn lost(&mut self, why: &str) {
        self.link = None;
        let state = failed(why, self.failures, self.pace.retry);
        self.failures += 1;
        let soon = match &state {
            State::Failed { retry, .. } => *retry,
            _ => None,
        };
        self.asks = soon.is_none();
        self.due = soon.or_else(|| Some(Instant::now() + self.pace.ask_again?));
        self.say(state);
    }

    /// Without questions, and elsewhere, so that this thread keeps listening.
    fn connect(&mut self) {
        self.due = None;
        self.attempt += 1;
        self.say(State::Waiting);
        let (id, attempt) = (self.id, self.attempt);
        let (server, gate) = (self.server.clone(), self.gate.clone());
        let (me, tell) = (self.me.clone(), self.tell.clone());
        let alone = self.pace.alone;
        thread::spawn(move || {
            let result = gate.pass(|| {
                let _ = tell.send((id, State::Connecting));
                if alone {
                    remote::reconnect_alone(&server)
                } else {
                    remote::reconnect(&server)
                }
            });
            let _ = me.send(Order::Tried(attempt, result));
        });
    }

    /// Asks for new numbers.
    fn look(&mut self) {
        let link = self.link.as_mut().expect("checked by the caller");
        match source::look(link, self.fresh) {
            Ok(_) if self.fresh => {
                self.fresh = false;
                self.due = Some(Instant::now() + FIRST);
            }
            Ok(snapshot) => {
                self.failures = 0;
                self.due = Some(Instant::now() + self.pace.look);
                self.say(State::Connected(Health::of(&snapshot)));
            }
            Err(e) => {
                let why = e.to_string();
                let known = why == source::OTHER_VERSION;
                self.lost(if known { &why } else { "the connection was lost" });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::demo;

    #[test]
    fn only_useful_attempts_are_repeated() {
        let wait = |why, times| match failed(why, times, PAGE.retry) {
            State::Failed { retry: Some(at), .. } => Some((at - Instant::now()).as_secs_f64().round() as u64),
            _ => None,
        };
        let no = "ssh: connect to host web port 22: Connection refused";
        assert_eq!(
            [0, 1, 2, 3, 9].map(|n| wait(no, n)),
            [5, 10, 30, 60, 60].map(Some)
        );
        assert_eq!(wait("Not possible: this server does not run Linux", 0), None);
        for (why, asks) in [
            (remote::NEEDS_PASSWORD, "needs your sudo password"),
            ("me@web: Permission denied (publickey).", "needs you to log in"),
            ("Host key verification failed.", "is new for SSH"),
            (remote::changed_key(), "has another key than before"),
        ] {
            assert_eq!(failed(why, 0, PAGE.retry), State::Asks(asks));
        }
    }

    #[test]
    fn health_has_the_fullest_disk_and_the_busiest_app() {
        let s = demo::snapshot(3);
        let h = Health::of(&s);
        assert_eq!(h.busiest.unwrap().id, "llama-server");
        let shares = s
            .system
            .filesystems
            .iter()
            .map(|d| d.used as f64 / d.total as f64);
        assert_eq!(h.disk.unwrap().1, shares.fold(0.0, f64::max));
        assert!(h.memory > 0.0 && h.memory < 1.0);
        assert_eq!(Health::of(&Snapshot::default()).disk, None);
    }

    #[test]
    fn a_few_connect_at_the_same_time() {
        let gate = Gate::default();
        let (inside, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        thread::scope(|s| {
            for _ in 0..12 {
                s.spawn(|| {
                    gate.pass(|| {
                        most.fetch_max(inside.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(20));
                        inside.fetch_sub(1, Ordering::SeqCst);
                    });
                });
            }
        });
        assert_eq!(most.into_inner(), AT_ONCE);
    }

    #[test]
    fn a_server_is_on_the_page_once() {
        let web = Server::new("web", "", "").unwrap();
        let mut root = web.clone();
        root.rights.sudo = true;
        let mut fleet = Fleet::new(vec![web.clone(), root.clone()]);
        assert!(!fleet.add(root) && fleet.add(Server::new("web", "2222", "").unwrap()));
        assert_eq!(fleet.rows().len(), 2);
        assert!(!fleet.connected(&web));
        fleet.remove(&web);
        assert_eq!(fleet.servers()[0].label(), "web:2222");
    }
}
