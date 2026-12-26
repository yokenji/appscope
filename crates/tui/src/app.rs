//! The state of the screen and what every key does. Knows nothing of drawing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use appscope_common::logs::LogTarget;
use appscope_common::protocol::{AppTotals, HistoryPoint};
use appscope_common::*;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use crate::alerts::{Limits, Rule, Told};
use crate::ask::{Answer, Question};
use crate::files::{Files, Row};
use crate::fleet::{Health, State};
use crate::gpu::{Gpu, GpuUse};
use crate::kill::{self, Action, Choice, Target};
use crate::logs::Logs;
use crate::names::Names;
use crate::remote::{Rights, Server};
use crate::search;
use crate::sort::{Col, List, Sorting, Value};
use crate::source::{Command, Update, Wanted};
use crate::space::Item;
use crate::theme::{Theme, ThemeName};
use crate::tree::{self, ProcKey, ProcRow, Tree};
use crate::ui::scope_name;
use crate::usage::Disks;

const KEEP_SAMPLES: usize = 600;
const TOAST: Duration = Duration::from_secs(5);
const SETTLE: Duration = Duration::from_millis(600);
/// Measuring folders is work for the disk, so it waits a little longer.
const SETTLE_SPACE: Duration = Duration::from_millis(1500);
const SPACE_FRESH: Duration = Duration::from_secs(300);
const FORCE_AFTER: Duration = Duration::from_secs(3);
const MAX_LOG_PIDS: usize = 200;
/// More connections than anyone looks through.
const MAX_NAMES: usize = 300;
const READ_ALERTS_EVERY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Apps,
    Network,
    Disk,
    System,
    /// This PC and the servers together.
    Servers,
}

impl View {
    pub const ALL: [Self; 5] = [Self::Apps, Self::Network, Self::Disk, Self::System, Self::Servers];
    pub fn label(self) -> &'static str {
        ["Apps", "Network", "Disk", "System", "Servers"][self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    Live,
    Today,
    Week,
    Month,
}

impl Range {
    pub const ALL: [Self; 4] = [Self::Live, Self::Today, Self::Week, Self::Month];
    pub fn label(self) -> &'static str {
        ["Live", "Today", "7 days", "30 days"][self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Processes,
    Network,
    Files,
    Space,
    Logs,
}

impl Tab {
    pub const ALL: [Self; 6] = [
        Self::Overview,
        Self::Processes,
        Self::Network,
        Self::Files,
        Self::Space,
        Self::Logs,
    ];
    pub fn label(self) -> &'static str {
        ["Overview", "Processes", "Network", "Files", "Space", "Logs"][self as usize]
    }
}

pub enum Popup {
    Help,
    Themes {
        before: ThemeName,
    },
    Sort {
        choices: Vec<(List, Col)>,
        selected: usize,
    },
    Connect {
        search: String,
        selected: usize,
        /// As changed by the user; otherwise as it was the last time.
        rights: Option<Rights>,
        /// To put it on the page with servers, and not to open it.
        add: bool,
    },
    /// A server that is in no list: name, port and key file.
    OtherServer {
        fields: [String; 3],
        /// After the fields comes the choice for sudo and UDP.
        field: usize,
        rights: Rights,
        error: Option<String>,
        add: bool,
    },
    /// Take this server off the page?
    Remove {
        server: Server,
        yes: bool,
    },
    /// A connection is being made, and what ssh said last.
    Connecting {
        name: String,
        said: String,
    },
    Question {
        name: String,
        said: String,
        question: Question,
        answer: Answer,
        yes: bool,
    },
    Alerts {
        /// Whether notifications are on.
        on: bool,
        selected: usize,
    },
    Message {
        title: String,
        text: String,
    },
    Kill {
        title: String,
        warning: Option<&'static str>,
        choices: Vec<Choice>,
        selected: usize,
    },
}

/// A line in the window for alerts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertLine {
    Switch,
    Limit(Rule),
    /// Whether the servers of the page are watched too.
    Servers,
    /// Whether this app may give alerts.
    App(String),
    Test,
}

/// A line in the list of servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    ThisPc,
    /// A server, and whether it was used before.
    Known(Server, bool),
    /// What the user typed, when no server is called that.
    Typed(Server),
    /// Asks for a port and key too.
    Other,
}

/// Something on screen that can be clicked.
#[derive(Debug, Clone, Copy)]
pub enum Hit {
    View(View),
    Range(Range),
    Tab(Tab),
    Sort(List, Col),
    Row(usize),
    Alerts,
}

/// The scrollbar of a table that does not fit, set while drawing.
#[derive(Debug, Clone, Copy)]
pub struct Bar {
    pub list: List,
    pub table: Rect,
    pub track: Rect,
    pub rows: usize,
    /// The number of its first line in the selection of the page.
    pub first: usize,
    /// It has no selected line, so it scrolls by itself.
    pub fixed: bool,
}

pub enum Effect {
    None,
    Quit,
    /// Needs the terminal for a password first.
    Sudo(Action),
    /// Watch this server, or this PC.
    Connect(Option<Server>),
    /// Leave the server on screen, for the page with all servers.
    Servers,
    AddServer(Server),
    RemoveServer(Server),
    /// For the question of ssh.
    Answer(Answer),
    CancelConnecting,
    /// Look whether alerts are on, and show their window.
    ShowAlerts,
    SwitchAlerts(bool),
    TestAlert,
}

/// One line in a list: an app, or one of its processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub app: AppId,
    pub pid: Option<u32>,
    pub port: Option<(Proto, u16, Option<Scope>, bool)>,
}

/// An app in the list: running now, or known from the history.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: AppId,
    pub live: Option<usize>,
    /// Percent now, or seconds over the chosen range.
    pub cpu: f64,
    pub memory: u64,
    pub net: Traffic,
    pub disk: DiskIo,
    pub top_port: Option<u16>,
}

/// One line on the page with servers; without a server it is this PC.
#[derive(Debug, Clone)]
pub struct FleetRow {
    pub server: Option<Server>,
    pub state: State,
}

impl FleetRow {
    pub fn name(&self) -> String {
        self.server
            .as_ref()
            .map_or_else(|| "This PC".into(), Server::label)
    }
}

#[derive(Debug, Clone)]
pub struct PortRow {
    pub app: AppId,
    pub proto: Proto,
    pub port: u16,
    pub scope: Option<Scope>,
    pub listening: bool,
    pub traffic: Traffic,
    pub reach: Option<Reach>,
    pub published: Option<u16>,
}

#[derive(Default)]
pub struct Series {
    pub cpu: VecDeque<f64>,
    pub memory: VecDeque<f64>,
    pub down: VecDeque<f64>,
    pub up: VecDeque<f64>,
    pub read: VecDeque<f64>,
    pub written: VecDeque<f64>,
}

impl Series {
    fn push(&mut self, cpu: f64, memory: f64, net: Traffic, disk: DiskIo) {
        for (list, value) in [
            (&mut self.cpu, cpu),
            (&mut self.memory, memory),
            (&mut self.down, net.received as f64),
            (&mut self.up, net.sent as f64),
            (&mut self.read, disk.read as f64),
            (&mut self.written, disk.written as f64),
        ] {
            if list.len() == KEEP_SAMPLES {
                list.pop_front();
            }
            list.push_back(value);
        }
    }
}

pub struct App {
    pub snapshot: Snapshot,
    pub system: Series,
    pub series: HashMap<AppId, Series>,
    pub gpus: Vec<Gpu>,
    pub today: HashMap<AppId, AppTotals>,
    pub totals: Vec<AppTotals>,
    totals_since: Option<i64>,
    pub history: Option<(AppId, i64, Vec<HistoryPoint>)>,
    pub files: Option<Files>,
    /// Lines of the file tree as last drawn, for keys and clicks.
    pub file_rows: Vec<Row>,
    file_selected: Option<String>,
    pub logs: Option<Logs>,
    /// Lines of the process tree as last drawn.
    pub proc_rows: Vec<ProcRow>,
    proc_selected: Option<ProcKey>,
    /// Processes whose children the user showed or hid.
    proc_toggled: HashMap<ProcKey, bool>,
    /// The tree is visible next to the list; set while drawing.
    pub side_files: bool,
    side_app: Option<(AppId, Instant)>,
    pub space: HashMap<AppId, (Instant, Vec<Item>)>,
    measuring: Option<AppId>,
    /// The page about what fills the disks.
    pub usage: Disks,
    pub no_service: Option<String>,
    /// The server on screen; `None` is this PC.
    pub server: Option<Server>,
    /// The helper on that server runs as root.
    server_root: bool,
    /// Servers to choose from, and whether they were used before.
    pub servers: Vec<(Server, bool)>,
    /// The server that was watched before, to go back to it easily.
    pub previous: Option<Server>,
    /// The servers on the page, and how they are doing.
    pub fleet: Vec<(Server, State)>,
    pub fleet_selected: usize,
    /// The server on the highlighted line; `None` is this PC.
    fleet_at: Option<Server>,
    pub fleet_offset: usize,
    pub fleet_search: String,
    /// The server on screen was opened from that page.
    pub from_page: bool,
    /// Set when the connection to the server is over.
    pub ended: Option<String>,

    pub theme_name: ThemeName,
    pub theme: Theme,
    pub view: View,
    pub range: Range,
    pub sorting: Sorting,
    /// The tables on screen and their columns, set while drawing.
    pub tables: Vec<(List, Vec<Col>)>,
    pub search: String,
    pub searching: bool,
    pub paused: bool,
    pub expanded: HashSet<AppId>,
    pub selected: usize,
    /// The app everything on screen is about; `None` is the whole PC.
    pub selected_key: Option<Key>,
    /// The highlighted line; none when the app has no line in this view.
    pub row: Option<usize>,
    /// The Network view shows open ports instead of traffic.
    pub open_ports: bool,
    pub offset: usize,
    pub detail: Option<(AppId, Tab)>,
    pub detail_selected: usize,
    pub detail_offset: usize,
    pub port_offset: usize,
    /// How far the tables without a selected line are scrolled.
    pub scroll: HashMap<List, usize>,
    scroll_of: Option<AppId>,
    pub bars: Vec<Bar>,
    /// The box that the arrow keys scroll, instead of moving the selection.
    pub focus: Option<List>,
    pulling: Option<Bar>,
    pub popup: Option<Popup>,
    pub toast: Option<(String, bool, Instant)>,
    stopping: Option<(String, Vec<Target>, Instant)>,
    pub hits: Vec<(Rect, Hit)>,
    pub users: HashMap<u32, String>,
    pub commands: Vec<Command>,
    wanted: Wanted,
    sent: bool,
    /// Set when the choice should be written to the config file.
    pub save_theme: bool,

    pub limits: Limits,
    pub save_limits: bool,
    /// The alerts of the background program, and where it leaves them.
    pub told: Told,
    pub told_path: Option<PathBuf>,
    told_read: Option<Instant>,
    pub names: Names,
    pub save_names: bool,
    pub zone: jiff::tz::TimeZone,
}

/// The lines of the connect window: everything, or what matches the search.
pub fn places(servers: &[(Server, bool)], search: &str) -> Vec<Place> {
    let typed = search.trim();
    let search = typed.to_lowercase();
    let matches = |name: &str| {
        let name = name.to_lowercase();
        search.split_whitespace().all(|word| name.contains(word))
    };
    let mut out = Vec::new();
    if matches("This PC") {
        out.push(Place::ThisPc);
    }
    let found = servers.iter().filter(|(s, _)| matches(&s.label()));
    out.extend(found.map(|(s, used)| Place::Known(s.clone(), *used)));
    if let Ok(typed) = Server::typed(typed)
        && !servers.iter().any(|(s, _)| s.label() == typed.label())
    {
        out.push(Place::Typed(typed));
    }
    out.push(Place::Other);
    out
}

impl Place {
    /// Logs in as root, so sudo changes nothing.
    pub fn root(&self) -> bool {
        matches!(self, Self::Known(s, _) | Self::Typed(s) if s.root_login())
    }

    /// As they were the last time.
    pub fn rights(&self) -> Rights {
        match self {
            Self::Known(s, _) => s.rights,
            _ => Rights::default(),
        }
    }
}

impl App {
    pub fn new(theme: ThemeName) -> Self {
        Self {
            snapshot: Snapshot::default(),
            system: Series::default(),
            series: HashMap::new(),
            gpus: Vec::new(),
            today: HashMap::new(),
            totals: Vec::new(),
            totals_since: None,
            history: None,
            files: None,
            file_rows: Vec::new(),
            file_selected: None,
            logs: None,
            proc_rows: Vec::new(),
            proc_selected: None,
            proc_toggled: HashMap::new(),
            side_files: false,
            side_app: None,
            space: HashMap::new(),
            measuring: None,
            usage: Disks::default(),
            no_service: None,
            server: None,
            server_root: false,
            servers: Vec::new(),
            previous: None,
            fleet: Vec::new(),
            fleet_selected: 0,
            fleet_at: None,
            fleet_offset: 0,
            fleet_search: String::new(),
            from_page: false,
            ended: None,
            theme_name: theme,
            theme: Theme::new(theme),
            view: View::Apps,
            range: Range::Live,
            sorting: Sorting::default(),
            tables: Vec::new(),
            search: String::new(),
            searching: false,
            paused: false,
            expanded: HashSet::new(),
            selected: 0,
            selected_key: None,
            row: None,
            open_ports: false,
            offset: 0,
            detail: None,
            detail_selected: 0,
            detail_offset: 0,
            port_offset: 0,
            scroll: HashMap::new(),
            scroll_of: None,
            bars: Vec::new(),
            focus: None,
            pulling: None,
            popup: None,
            toast: None,
            stopping: None,
            hits: Vec::new(),
            users: appscope_collector::users().into_iter().collect(),
            commands: Vec::new(),
            wanted: Wanted::default(),
            sent: false,
            save_theme: false,
            limits: Limits::default(),
            save_limits: false,
            told: Told::default(),
            told_path: None,
            told_read: None,
            names: Names::default(),
            save_names: false,
            zone: jiff::tz::TimeZone::system(),
        }
    }

    /// Nothing of this PC may be shown for a server.
    pub fn watch_server(&mut self, server: Server) {
        self.users.clear();
        self.server = Some(server);
    }

    // ---- data ----

    pub fn update(&mut self, update: Update) {
        match update {
            Update::Snapshot(s) => {
                if self.paused || s.seq == self.snapshot.seq {
                    return;
                }
                let sys = &s.system;
                let mem = sys.mem_used as f64 / sys.mem_total.max(1) as f64;
                self.system.push(f64::from(sys.cpu), mem, sys.net, sys.disk);
                self.series.retain(|id, _| s.apps.iter().any(|a| a.id == *id));
                for a in &s.apps {
                    let series = self.series.entry(a.id.clone()).or_default();
                    series.push(f64::from(a.cpu), a.memory as f64, a.net, a.disk);
                }
                self.snapshot = *s;
            }
            Update::Service(reason) => {
                if reason.is_some() && self.no_service.is_none() {
                    self.range = Range::Live;
                }
                self.no_service = reason;
            }
            Update::Gpus(g) => self.gpus = g,
            Update::Today(t) => self.today = t.into_iter().map(|t| (t.app.clone(), t)).collect(),
            Update::Range(since, t) => {
                self.totals = t;
                self.totals_since = Some(since);
            }
            Update::History(app, step, points) => self.history = Some((app, step, points)),
            Update::Files(app, list) => {
                if self.files.as_ref().is_none_or(|f| f.app != app) {
                    self.files = Some(Files::new(app));
                }
                if let Some(files) = self.files.as_mut().filter(|_| !self.paused) {
                    files.add(Instant::now(), list);
                }
            }
            Update::Logs(target, found) => {
                if let Some(logs) = self.logs.as_mut().filter(|l| l.app == target.app) {
                    logs.found(found, target.pids);
                }
            }
            Update::Log(app, new) => {
                if let Some(logs) = self.logs.as_mut().filter(|l| l.app == app) {
                    logs.add(&new.0, new.1);
                }
            }
            Update::Space(app, items) => {
                if self.measuring.as_ref() == Some(&app) {
                    self.measuring = None;
                }
                self.space.insert(app, (Instant::now(), items));
            }
            Update::Killed(action, result) => self.killed(action, result),
            Update::Ended(why) => self.ended = Some(why),
            Update::Usage(mount, progress) => self.usage.update(mount, progress),
            Update::Names(found) => self.names.asked(found),
            Update::Name(address, name) => self.names.looked_up(address, name),
            Update::Users(list, me) => {
                self.users = list.into_iter().collect();
                self.server_root = me == 0;
            }
        }
    }

    fn killed(&mut self, action: Action, result: Result<(), String>) {
        match (result, action) {
            (Err(e), action) if action.is_restart() => self.say(format!("Could not restart it: {e}"), true),
            (Err(e), _) => self.say(format!("Could not stop it: {e}"), true),
            (Ok(()), action) if action.is_restart() => self.say("Restarted".into(), false),
            (
                Ok(()),
                Action::Signal {
                    targets,
                    force: false,
                },
            ) => {
                self.say("Asked it to stop…".into(), false);
                self.stopping = Some(("It is still running".into(), targets, Instant::now()));
            }
            (Ok(()), _) => self.say("Stopped".into(), false),
        }
    }

    fn say(&mut self, text: String, bad: bool) {
        self.toast = Some((text, bad, Instant::now()));
    }

    /// Things that happen by themselves. True when the screen changed.
    pub fn tick(&mut self) -> bool {
        let mut changed = self.toast.take_if(|(_, _, at)| at.elapsed() > TOAST).is_some();
        if let Some(path) = &self.told_path
            && self.told_read.is_none_or(|t| t.elapsed() >= READ_ALERTS_EVERY)
        {
            self.told_read = Some(Instant::now());
            let told = Told::read(path);
            changed |= told != self.told;
            self.told = told;
        }
        if let Some((_, targets, at)) = &mut self.stopping {
            targets.retain(|t| t.pid != std::process::id() && t.alive());
            if targets.is_empty() {
                self.stopping = None;
                self.say("Stopped".into(), false);
                changed = true;
            } else if at.elapsed() > FORCE_AFTER && self.popup.is_none() {
                let (title, targets, _) = self.stopping.take().expect("checked above");
                let label = format!(
                    "Force it to stop now ({})",
                    count(targets.len(), "process", "processes")
                );
                self.popup = Some(Popup::Kill {
                    title,
                    warning: Some("Forcing gives it no chance to save its work."),
                    choices: vec![Choice {
                        label,
                        action: Action::Signal { targets, force: true },
                    }],
                    selected: 0,
                });
                changed = true;
            }
        }
        changed
    }

    pub fn live_app(&self, id: &AppId) -> Option<&appscope_common::App> {
        self.snapshot.apps.iter().find(|a| a.id == *id)
    }

    pub fn user(&self, uid: u32) -> String {
        self.users.get(&uid).cloned().unwrap_or_else(|| uid.to_string())
    }

    pub fn gpu_of(&self, app: &appscope_common::App) -> GpuUse {
        let mut sum = GpuUse::default();
        for g in &self.gpus {
            for u in app.processes.iter().filter_map(|p| g.processes.get(&p.pid)) {
                sum.busy = (sum.busy + u.busy).min(100.0);
                sum.memory += u.memory;
            }
        }
        sum
    }

    /// True until the numbers of a newly chosen range have arrived.
    pub fn loading_range(&self) -> bool {
        self.range != Range::Live && self.totals_since != self.since()
    }

    pub fn measuring(&self, app: &AppId) -> bool {
        self.measuring.as_ref() == Some(app)
    }

    /// The app that was picked in the list.
    pub fn picked(&self) -> Option<AppId> {
        self.selected_key.as_ref().map(|k| k.app.clone())
    }

    fn matches(&self, id: &AppId) -> Option<u32> {
        search::score(&self.search, id, self.live_app(id), |uid| self.user(uid))
    }

    pub fn entries(&self) -> Vec<Entry> {
        let live = self.snapshot.apps.iter().enumerate();
        let mut out: Vec<Entry> = live
            .map(|(i, a)| Entry {
                id: a.id.clone(),
                live: Some(i),
                cpu: f64::from(a.cpu),
                memory: a.memory,
                net: a.net,
                disk: a.disk,
                top_port: a.ports.first().map(|p| p.port),
            })
            .collect();
        if self.range != Range::Live {
            let mut totals: HashMap<&AppId, &AppTotals> = HashMap::new();
            if !self.loading_range() {
                totals = self.totals.iter().map(|t| (&t.app, t)).collect();
            }
            for e in &mut out {
                let t = totals.remove(&e.id);
                e.cpu = t.map_or(0.0, |t| t.cpu_secs);
                e.net = t.map_or_else(Traffic::default, |t| t.net);
                e.disk = t.map_or_else(DiskIo::default, |t| t.disk);
                e.top_port = t.and_then(|t| t.ports.first()).map(|p| p.port);
            }
            out.extend(totals.into_values().map(|t| Entry {
                id: t.app.clone(),
                live: None,
                cpu: t.cpu_secs,
                memory: 0,
                net: t.net,
                disk: t.disk,
                top_port: t.ports.first().map(|p| p.port),
            }));
        }
        let mut scored: Vec<(u32, Entry)> = out
            .into_iter()
            .filter_map(|e| Some((self.matches(&e.id)?, e)))
            .collect();
        let list = self.main_list();
        scored.sort_by(|a, b| a.1.id.cmp(&b.1.id));
        self.sorting.sort(list, &mut scored, |col, (_, e)| {
            let running = e.live.map(|i| &self.snapshot.apps[i]);
            let disk = |n: u64| {
                let unknown = self.range == Range::Live && running.is_some_and(|a| !a.disk_known);
                if unknown && e.disk.total() == 0 {
                    Value::Unknown
                } else {
                    n.into()
                }
            };
            match col {
                Col::Cpu => Value::Number(e.cpu),
                Col::Memory => running.map_or(Value::Unknown, |_| e.memory.into()),
                Col::Down => e.net.received.into(),
                Col::Up => e.net.sent.into(),
                Col::Read => disk(e.disk.read),
                Col::Written => disk(e.disk.written),
                Col::Port => e.top_port.map_or(Value::Unknown, |p| u64::from(p).into()),
                Col::Gpu => running.map_or(Value::Unknown, |a| self.gpu_of(a).busy.into()),
                _ => e.id.id.as_str().into(),
            }
        });
        // Better matches first, so Enter opens what was typed.
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        scored.into_iter().map(|(_, e)| e).collect()
    }

    /// One line per open port, also without traffic.
    fn open_port_rows(&self) -> Vec<PortRow> {
        let mut out: Vec<PortRow> = Vec::new();
        for a in &self.snapshot.apps {
            for p in a.ports.iter().filter(|p| p.listening && p.reach.is_some()) {
                let same = |r: &&mut PortRow| r.app == a.id && (r.proto, r.port) == (p.proto, p.port);
                if let Some(r) = out.iter_mut().find(same) {
                    r.traffic += p.rate;
                    continue;
                }
                out.push(PortRow {
                    app: a.id.clone(),
                    proto: p.proto,
                    port: p.port,
                    scope: None,
                    listening: true,
                    traffic: p.rate,
                    reach: p.reach,
                    published: p.published,
                });
            }
        }
        out
    }

    pub fn port_rows(&self) -> Vec<PortRow> {
        let mut out: Vec<PortRow> = if self.open_ports {
            self.open_port_rows()
        } else if self.range == Range::Live {
            let apps = self.snapshot.apps.iter();
            apps.flat_map(|a| {
                a.ports.iter().filter(|p| p.scope.is_some()).map(|p| PortRow {
                    app: a.id.clone(),
                    proto: p.proto,
                    port: p.port,
                    scope: p.scope,
                    listening: p.listening,
                    traffic: p.rate,
                    reach: p.reach,
                    published: p.published,
                })
            })
            .collect()
        } else if self.loading_range() {
            Vec::new()
        } else {
            let apps = self.totals.iter();
            apps.flat_map(|t| {
                t.ports.iter().map(|p| PortRow {
                    app: t.app.clone(),
                    proto: p.proto,
                    port: p.port,
                    scope: Some(p.scope),
                    listening: false,
                    traffic: p.total,
                    reach: None,
                    published: None,
                })
            })
            .collect()
        };
        // Here `:443` means these rows, not every port of a matching app.
        let (ports, words): (Vec<&str>, Vec<&str>) =
            self.search.split_whitespace().partition(|w| w.starts_with(':'));
        let words = words.join(" ").to_lowercase();
        let mut known = HashMap::new();
        out.retain(|r| {
            ports.iter().all(|p| r.port.to_string().starts_with(&p[1..]))
                && *known.entry(r.app.clone()).or_insert_with(|| {
                    search::score(&words, &r.app, self.live_app(&r.app), |u| self.user(u)).is_some()
                })
        });
        out.sort_by(|a, b| (&a.app, a.port, a.proto).cmp(&(&b.app, b.port, b.proto)));
        self.sorting.sort(List::AppPorts, &mut out, |col, r| match col {
            Col::Name => r.app.id.as_str().into(),
            Col::Port => u64::from(r.port).into(),
            Col::Where if self.open_ports => r.reach.map_or(Value::Unknown, |r| (r as u64).into()),
            Col::Where => scope_name(r.scope, self.server.is_some()).into(),
            Col::Down => r.traffic.received.into(),
            Col::Up => r.traffic.sent.into(),
            _ => r.traffic.total().into(),
        });
        out
    }

    fn main_list(&self) -> List {
        if self.view == View::Disk {
            List::DiskUse
        } else {
            List::Apps
        }
    }

    /// The processes below an app in the list, in the order of that list.
    pub fn expanded_processes<'a>(&self, app: &'a appscope_common::App) -> Vec<&'a Proc> {
        let mut out = sorted(app);
        self.sorting.sort(List::Apps, &mut out, |col, p| match col {
            Col::Memory => p.memory.into(),
            Col::Read => p.disk.read.into(),
            Col::Written => p.disk.written.into(),
            Col::Name => p.name.as_str().into(),
            _ => p.cpu.into(),
        });
        out
    }

    /// The table that `s` and `S` are about.
    fn active_list(&self) -> Option<List> {
        if self.focus.is_some() {
            return self.focus;
        }
        let below = matches!(self.detail, Some((_, Tab::Network)))
            && self.detail_selected >= self.live_app(&self.detail.as_ref()?.0)?.ports.len();
        let first = self.tables.first().map(|(l, _)| *l);
        if below { Some(List::Connections) } else { first }
    }

    fn ask_sort(&mut self) {
        let Some(active) = self.active_list() else {
            return;
        };
        let mut tables = self.tables.clone();
        tables.sort_by_key(|(l, _)| *l != active);
        let mut choices: Vec<(List, Col)> = Vec::new();
        for (list, cols) in tables {
            for col in cols.into_iter().chain([list.default()]) {
                if !choices.contains(&(list, col)) {
                    choices.push((list, col));
                }
            }
        }
        let now = (active, self.sorting.of(active).0);
        let selected = choices.iter().position(|c| *c == now).unwrap_or(0);
        self.popup = Some(Popup::Sort { choices, selected });
    }

    /// The selectable lines of the current view.
    pub fn keys(&self) -> Vec<Key> {
        let app = |app: AppId| Key {
            app,
            pid: None,
            port: None,
        };
        match self.view {
            View::System | View::Servers => Vec::new(),
            View::Disk => self.entries().into_iter().map(|e| app(e.id)).collect(),
            View::Network => self
                .port_rows()
                .into_iter()
                .map(|r| Key {
                    app: r.app,
                    pid: None,
                    port: Some((r.proto, r.port, r.scope, r.listening)),
                })
                .collect(),
            View::Apps => {
                let mut out = Vec::new();
                for e in self.entries() {
                    let open = self.expanded.contains(&e.id);
                    out.push(app(e.id.clone()));
                    if open && let Some(a) = e.live.map(|i| &self.snapshot.apps[i]) {
                        out.extend(self.expanded_processes(a).iter().map(|p| Key {
                            app: e.id.clone(),
                            pid: Some(p.pid),
                            port: None,
                        }));
                    }
                }
                out
            }
        }
    }

    /// Keeps the same app selected while the list reorders, and in every view.
    /// It never moves on to another app by itself.
    pub fn follow_selection(&mut self) {
        let keys = self.keys();
        self.selected = self.selected.min(keys.len().saturating_sub(1));
        let Some(key) = &self.selected_key else {
            self.row = (!keys.is_empty()).then_some(self.selected);
            return;
        };
        let same = keys.iter().position(|k| k == key);
        self.row = same.or_else(|| keys.iter().position(|k| k.app == key.app));
        if let Some(i) = self.row {
            self.selected = i;
            self.selected_key = Some(keys[i].clone());
        }
    }

    pub fn current(&self) -> Option<Key> {
        self.selected_key
            .clone()
            .or_else(|| self.keys().into_iter().nth(self.selected))
    }

    // ---- scrolling ----

    /// Another app has other lists, so those start at the top.
    pub fn scroll_from_top(&mut self) {
        let about = self.detail.as_ref().map(|(app, _)| app.clone());
        let about = about.or_else(|| self.picked());
        if about != self.scroll_of {
            self.scroll_of = about;
            self.scroll.clear();
        }
    }

    /// A box that went away or fits again no longer takes the arrow keys.
    pub fn check_focus(&mut self) {
        let scrolls = |l: &List| self.bars.iter().any(|b| b.fixed && b.list == *l);
        self.focus = self.focus.filter(scrolls);
    }

    fn focus_next(&mut self) {
        let boxes: Vec<List> = self.bars.iter().filter(|b| b.fixed).map(|b| b.list).collect();
        let now = boxes.iter().position(|l| Some(*l) == self.focus);
        self.focus = boxes.get(now.map_or(0, |i| i + 1)).copied();
        if boxes.is_empty() {
            self.say("Everything in the boxes is already visible".into(), false);
        }
    }

    fn scroll_by(&mut self, list: List, step: isize) {
        // Drawing limits it to the length of the list.
        let offset = self.scroll.entry(list).or_default();
        *offset = offset.saturating_add_signed(step);
    }

    /// Moves a list so that the bar is where the mouse is.
    fn pull(&mut self, bar: Bar, y: u16) {
        let last = bar.track.height.saturating_sub(1).max(1);
        let at = y.saturating_sub(bar.track.y).min(last) as usize;
        let to = |n: usize| (at * n + last as usize / 2) / last as usize;
        if bar.fixed {
            let hidden = bar.rows.saturating_sub(bar.track.height as usize);
            self.scroll.insert(bar.list, to(hidden));
        } else if bar.list == List::Logs {
            self.pick_row(to(bar.rows.saturating_sub(bar.track.height as usize)));
        } else {
            self.pick_row(bar.first + to(bar.rows.saturating_sub(1)));
        }
    }

    fn pick_row(&mut self, i: usize) {
        if let Some(logs) = self.logs_tab() {
            logs.scroll(isize::MIN);
            logs.scroll(i as isize);
        } else if self.on_files_tab() {
            self.select_file(i);
        } else if self.on_processes_tab() {
            self.select_process(i);
        } else if self.on_usage() {
            self.select_usage(i);
        } else if self.on_servers() {
            self.select_server(i);
        } else if self.detail.is_some() || self.view == View::System || self.on_usage() {
            self.detail_selected = i;
        } else {
            self.selected = i;
            self.selected_key = self.keys().into_iter().nth(i);
        }
    }

    // ---- input ----

    pub fn key(&mut self, key: KeyEvent) -> Effect {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('c') if self.asking() => {
                    self.popup = None;
                    Effect::CancelConnecting
                }
                KeyCode::Char('c') => Effect::Quit,
                KeyCode::Char('u') if self.searching => {
                    self.search_for(String::new());
                    Effect::None
                }
                _ => Effect::None,
            };
        }
        if self.popup.is_some() {
            return self.popup_key(key.code);
        }
        if self.searching {
            match key.code {
                KeyCode::Esc => {
                    self.searching = false;
                    self.search_for(String::new());
                }
                KeyCode::Enter => {
                    self.searching = false;
                    if !self.search.is_empty() && !self.on_logs_tab() && !self.on_servers() {
                        self.selected_key = self.current();
                    }
                }
                KeyCode::Backspace => {
                    let mut s = self.searched().to_owned();
                    s.pop();
                    self.search_for(s);
                }
                KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => self.navigate(key.code),
                KeyCode::Char(c) => {
                    let s = format!("{}{c}", self.searched());
                    self.search_for(s);
                }
                _ => {}
            }
            return Effect::None;
        }
        if self.on_servers()
            && let Some(effect) = self.servers_key(key.code)
        {
            return effect;
        }
        if self.on_usage() && self.usage_key(key.code) {
            return Effect::None;
        }
        match key.code {
            // On a server this only leaves the server.
            KeyCode::Char('q' | 'd') if self.server.is_some() => return Effect::Connect(None),
            KeyCode::Char('q') => return Effect::Quit,
            KeyCode::Char('?') | KeyCode::F(1) => self.popup = Some(Popup::Help),
            KeyCode::Char('T') => {
                self.popup = Some(Popup::Themes {
                    before: self.theme_name,
                })
            }
            KeyCode::Char('c') => self.ask_server(),
            KeyCode::Char('a') => return Effect::ShowAlerts,
            KeyCode::Char('n') => {
                self.names.on = !self.names.on;
                self.save_names = true;
                let what = if self.names.on { "names" } else { "IP addresses" };
                self.say(format!("Connections now show {what}"), false);
            }
            KeyCode::Char('b') => self.focus_next(),
            KeyCode::Char('u') => self.show_usage(),
            KeyCode::Esc if self.focus.is_some() => self.focus = None,
            KeyCode::Char('/') if self.on_logs_tab() => self.searching = true,
            KeyCode::Char('/') => {
                self.focus = None;
                self.detail = None;
                if self.view == View::System {
                    self.set_view(View::Apps);
                }
                self.searching = true;
            }
            // Inside an app the numbers choose its tabs; Esc goes back to the views.
            KeyCode::Char(c @ '1'..='6') if self.detail.is_some() => {
                self.set_tab(Tab::ALL[c as usize - '1' as usize]);
            }
            KeyCode::Char(c @ '1'..='5') => {
                return self.choose_view(View::ALL[c as usize - '1' as usize]);
            }
            KeyCode::Char('t') => {
                let next = (self.range as usize + 1) % Range::ALL.len();
                self.set_range(Range::ALL[next]);
            }
            KeyCode::Char(' ') => {
                self.paused = !self.paused;
                let paused = self.paused;
                if let Some(logs) = self.logs_tab() {
                    if paused { logs.hold() } else { logs.follow() }
                }
            }
            KeyCode::Char('k') | KeyCode::Delete => self.ask_kill(),
            KeyCode::Char('s') => self.ask_sort(),
            KeyCode::Char('S') => {
                if let Some(list) = self.active_list() {
                    self.sorting.choose(list, self.sorting.of(list).0);
                }
            }
            KeyCode::Esc | KeyCode::Backspace if self.logs_tab().is_some_and(|l| !l.search.is_empty()) => {
                self.search_for(String::new());
            }
            KeyCode::Esc | KeyCode::Backspace => {
                // One step back at a time: the page, the app, the search.
                if self.detail.take().is_none() && self.selected_key.take().is_none() {
                    self.set_search(String::new());
                }
            }
            KeyCode::Enter if self.detail.is_none() => self.open_detail(),
            KeyCode::Char('o') if self.detail.is_none() => {
                self.open_ports = self.view != View::Network || !self.open_ports;
                self.set_view(View::Network);
            }
            KeyCode::Char('f') => {
                if self.detail.is_none() {
                    self.open_detail();
                }
                self.set_tab(Tab::Files);
            }
            KeyCode::Char('l') => {
                if self.detail.is_none() {
                    self.open_detail();
                }
                self.set_tab(Tab::Logs);
            }
            KeyCode::Right | KeyCode::Left if self.on_logs_tab() => {
                let step = if key.code == KeyCode::Right { 1 } else { -1 };
                if !self.logs_tab().is_some_and(|l| l.choose(step)) {
                    self.say("This app has no other log".into(), false);
                }
            }
            KeyCode::Right | KeyCode::Left | KeyCode::Enter if self.on_files_tab() => self.fold(key.code),
            KeyCode::Right | KeyCode::Left | KeyCode::Enter if self.on_processes_tab() => {
                self.fold_process(key.code);
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::BackTab | KeyCode::Left if self.detail.is_some() => {
                let forward = matches!(key.code, KeyCode::Tab | KeyCode::Right);
                let (_, tab) = self.detail.as_ref().expect("checked above");
                let n = Tab::ALL.len();
                let next = (*tab as usize + if forward { 1 } else { n - 1 }) % n;
                self.set_tab(Tab::ALL[next]);
            }
            KeyCode::Tab => {
                // Not by accident away from a server.
                let n = View::ALL.len() - usize::from(self.server.is_some());
                self.set_view(View::ALL[(self.view as usize + 1) % n]);
            }
            KeyCode::Right | KeyCode::Left if self.view == View::Apps => {
                if let Some(k) = self.current() {
                    if key.code == KeyCode::Right {
                        self.expanded.insert(k.app);
                    } else {
                        self.expanded.remove(&k.app);
                        if self.selected_key.is_some() {
                            self.selected_key = Some(Key { pid: None, ..k });
                        }
                    }
                }
            }
            code => self.navigate(code),
        }
        Effect::None
    }

    pub fn on_logs_tab(&self) -> bool {
        matches!(self.detail, Some((_, Tab::Logs)))
    }

    fn logs_tab(&mut self) -> Option<&mut Logs> {
        if self.on_logs_tab() {
            self.logs.as_mut()
        } else {
            None
        }
    }

    /// The text of the search: in the log on screen, or for an app.
    pub fn searched(&self) -> &str {
        match &self.logs {
            Some(logs) if self.on_logs_tab() => &logs.search,
            _ if self.on_servers() => &self.fleet_search,
            _ => &self.search,
        }
    }

    fn search_for(&mut self, text: String) {
        if let Some(logs) = self.logs_tab() {
            logs.search = text;
            logs.follow();
        } else if self.on_servers() {
            self.fleet_search = text;
            // The first one that matches.
            (self.fleet_at, self.fleet_selected) = (None, 0);
        } else {
            self.set_search(text);
        }
    }

    // ---- the page about what fills the disks ----

    pub fn on_usage(&self) -> bool {
        self.usage.on && self.view == View::Disk && self.detail.is_none() && self.server.is_none()
    }

    fn show_usage(&mut self) {
        if self.server.is_some() {
            self.say("This only works for the disks of this PC".into(), false);
            return;
        }
        self.detail = None;
        self.set_view(View::Disk);
        self.usage.on = true;
        self.usage_from_top();
        // With one disk there is nothing to choose.
        if self.usage.rows.len() == 1 && !self.usage.largest {
            self.usage_key(KeyCode::Right);
        }
    }

    fn usage_from_top(&mut self) {
        (self.detail_selected, self.detail_offset) = (0, 0);
        self.usage.select(None);
        self.follow_usage();
    }

    /// Prepares the lines to draw and keeps the same one selected.
    pub fn follow_usage(&mut self) {
        let disks = &self.snapshot.system.filesystems;
        if let Some(i) = self.usage.prepare(disks, &self.sorting) {
            self.detail_selected = i;
        }
    }

    fn select_usage(&mut self, i: usize) {
        self.detail_selected = i.min(self.usage.rows.len().saturating_sub(1));
        self.usage.select(Some(self.detail_selected));
    }

    /// Whether the key was for this page. Nothing here stops or deletes.
    fn usage_key(&mut self, code: KeyCode) -> bool {
        let start = match code {
            KeyCode::Enter | KeyCode::Right | KeyCode::Left => {
                let (at, start) = self.usage.fold(self.detail_selected, code);
                self.select_usage(at);
                start
            }
            KeyCode::Char('r') => self.usage.again(self.detail_selected),
            KeyCode::Char('f') => {
                self.usage.largest = !self.usage.largest;
                self.usage_from_top();
                None
            }
            KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('u') => {
                self.usage.on = false;
                self.usage_from_top();
                None
            }
            // This searches for an app, in the list behind this page.
            KeyCode::Char('/') => {
                self.usage.on = false;
                return false;
            }
            // About apps, and there are none on this page.
            KeyCode::Char('k' | 'l' | 'n' | 'o' | 't' | 'b' | ' ') | KeyCode::Delete => None,
            _ => return false,
        };
        self.commands.extend(start.map(Command::Usage));
        true
    }

    // ---- the page with servers ----

    pub fn on_servers(&self) -> bool {
        self.view == View::Servers && self.detail.is_none() && self.server.is_none()
    }

    /// Where to go back to after a server that is opened now.
    pub fn on_page(&self) -> bool {
        self.on_servers() || (self.server.is_some() && self.from_page)
    }

    /// This PC first and then the servers, as sorted and searched.
    pub fn fleet_rows(&self) -> Vec<FleetRow> {
        let mut rows: Vec<FleetRow> = self
            .fleet
            .iter()
            .map(|(server, state)| FleetRow {
                server: Some(server.clone()),
                state: state.clone(),
            })
            .collect();
        rows.sort_by_key(FleetRow::name);
        self.sorting.sort(List::Servers, &mut rows, |col, r| {
            let State::Connected(h) = &r.state else {
                return match col {
                    Col::Name => r.name().as_str().into(),
                    _ => Value::Unknown,
                };
            };
            match col {
                Col::Cpu => Value::Number(h.cpu),
                Col::Memory => Value::Number(h.memory),
                Col::Used => h.disk.as_ref().map_or(Value::Unknown, |d| Value::Number(d.1)),
                Col::Down => h.net.received.into(),
                Col::Up => h.net.sent.into(),
                Col::Busiest => h
                    .busiest
                    .as_ref()
                    .map_or(Value::Unknown, |a| a.id.as_str().into()),
                _ => r.name().as_str().into(),
            }
        });
        let here = FleetRow {
            server: None,
            state: if self.snapshot.seq == 0 {
                State::Connecting
            } else {
                State::Connected(Health::of(&self.snapshot))
            },
        };
        rows.insert(0, here);
        let search = self.fleet_search.to_lowercase();
        let found = |r: &FleetRow| {
            let name = r.name().to_lowercase();
            search.split_whitespace().all(|word| name.contains(word))
        };
        rows.retain(found);
        rows
    }

    /// The lines to draw, with the same server highlighted as before.
    pub fn follow_server(&mut self) -> Vec<FleetRow> {
        let rows = self.fleet_rows();
        let same = |r: &FleetRow| match (&r.server, &self.fleet_at) {
            (Some(a), Some(b)) => a.same(b),
            (a, b) => a.is_none() && b.is_none(),
        };
        self.fleet_selected = rows
            .iter()
            .position(same)
            .unwrap_or_else(|| self.fleet_selected.min(rows.len().saturating_sub(1)));
        rows
    }

    fn select_server(&mut self, i: usize) {
        let rows = self.fleet_rows();
        let i = i.min(rows.len().saturating_sub(1));
        self.fleet_selected = i;
        self.fleet_at = rows.into_iter().nth(i).and_then(|r| r.server);
    }

    /// Highlights the server that was on screen.
    pub fn back_to_page(&mut self, server: Option<Server>) {
        self.set_view(View::Servers);
        self.fleet_at = server;
    }

    fn servers_key(&mut self, code: KeyCode) -> Option<Effect> {
        match code {
            KeyCode::Enter => return Some(self.open_server()),
            KeyCode::Char('/') => self.searching = true,
            KeyCode::Char('+') => self.ask_which(true),
            KeyCode::Char('-') | KeyCode::Delete => {
                match self.follow_server().into_iter().nth(self.fleet_selected) {
                    Some(FleetRow { server: Some(s), .. }) => {
                        self.popup = Some(Popup::Remove {
                            server: s,
                            yes: false,
                        });
                    }
                    Some(_) => self.say("This PC always stays on the page".into(), false),
                    None => {}
                }
            }
            KeyCode::Esc | KeyCode::Backspace => self.search_for(String::new()),
            // About apps, and there are none on this page.
            KeyCode::Char('k' | 'f' | 'l' | 'n' | 'o' | 't' | 'b' | 'u' | ' ')
            | KeyCode::Left
            | KeyCode::Right => {}
            _ => return None,
        }
        Some(Effect::None)
    }

    fn open_server(&mut self) -> Effect {
        let Some(row) = self.follow_server().into_iter().nth(self.fleet_selected) else {
            return Effect::None;
        };
        match (row.server, row.state) {
            (None, _) => {
                self.set_view(View::Apps);
                Effect::None
            }
            (Some(server), State::Waiting | State::Connecting) => {
                self.say(
                    format!("Still connecting to {}, one moment", server.label()),
                    false,
                );
                Effect::None
            }
            (Some(server), _) => Effect::Connect(Some(server)),
        }
    }

    fn choose_view(&mut self, view: View) -> Effect {
        self.detail = None;
        if view == View::Servers && self.server.is_some() {
            return Effect::Servers;
        }
        self.set_view(view);
        Effect::None
    }

    /// The lines of the connect window.
    pub fn places(&self, search: &str, add: bool) -> Vec<Place> {
        if !add {
            return places(&self.servers, search);
        }
        let there = |s: &Server| self.fleet.iter().any(|(o, _)| o.same(s));
        let mut out = places(&self.servers, search);
        out.retain(|p| match p {
            Place::ThisPc => false,
            Place::Known(s, _) | Place::Typed(s) => !there(s),
            Place::Other => true,
        });
        out
    }

    fn on_files_tab(&self) -> bool {
        matches!(self.detail, Some((_, Tab::Files)))
    }

    fn on_processes_tab(&self) -> bool {
        matches!(self.detail, Some((_, Tab::Processes)))
    }

    fn select_process(&mut self, i: usize) {
        self.detail_selected = i.min(self.proc_rows.len().saturating_sub(1));
        self.proc_selected = self
            .proc_rows
            .get(self.detail_selected)
            .map(|r| tree::key(&r.proc));
    }

    /// Prepares the lines to draw and keeps the same process selected.
    pub fn follow_process(&mut self, id: &AppId) {
        let rows = match self.live_app(id) {
            Some(app) => {
                Tree::new(&self.snapshot.apps).rows(app, &self.proc_toggled, &self.sorting, &|u| self.user(u))
            }
            None => Vec::new(),
        };
        self.proc_rows = rows;
        let same = |k: ProcKey| self.proc_rows.iter().position(|r| tree::key(&r.proc) == k);
        match self.proc_selected.and_then(same) {
            Some(i) => self.detail_selected = i,
            // Ended, or not chosen yet: take the line that is now in its place.
            None => self.select_process(self.detail_selected),
        }
    }

    fn fold_process(&mut self, code: KeyCode) {
        let i = self.detail_selected;
        let Some(row) = self.proc_rows.get(i) else {
            return;
        };
        let (key, depth) = (tree::key(&row.proc), row.depth);
        let open = match (code, row.open) {
            (KeyCode::Enter, Some(open)) => !open,
            (KeyCode::Right, Some(false)) => true,
            (KeyCode::Left, Some(true)) => false,
            (KeyCode::Left, _) => {
                if let Some(up) = self.proc_rows[..i].iter().rposition(|r| r.depth < depth) {
                    self.select_process(up);
                }
                return;
            }
            _ => return,
        };
        self.proc_toggled.insert(key, open);
    }

    fn select_file(&mut self, i: usize) {
        self.detail_selected = i.min(self.file_rows.len().saturating_sub(1));
        self.file_selected = self.file_rows.get(self.detail_selected).map(|r| r.path.clone());
    }

    /// Takes the lines to draw and keeps the same file selected.
    pub fn follow_file(&mut self, rows: Vec<Row>) {
        self.file_rows = rows;
        let same = |path: &String| self.file_rows.iter().position(|r| r.path == *path);
        if let Some(i) = self.file_selected.as_ref().and_then(same) {
            self.detail_selected = i;
        }
    }

    /// Opens or closes a folder; left on anything else goes up to its folder.
    fn fold(&mut self, code: KeyCode) {
        let i = self.detail_selected;
        let (Some(row), Some(files)) = (self.file_rows.get(i).cloned(), &mut self.files) else {
            return;
        };
        self.file_selected = Some(row.path.clone());
        match (code, row.open) {
            (KeyCode::Enter, Some(open)) => files.set_open(&row.path, !open),
            (KeyCode::Right, Some(false)) => files.set_open(&row.path, true),
            (KeyCode::Left, Some(true)) => files.set_open(&row.path, false),
            (KeyCode::Left, _) => {
                if let Some(up) = self.file_rows[..i].iter().rposition(|r| r.depth < row.depth) {
                    self.select_file(up);
                }
            }
            _ => {}
        }
    }

    fn navigate(&mut self, code: KeyCode) {
        let step: isize = match code {
            KeyCode::Up => -1,
            KeyCode::Down => 1,
            KeyCode::PageUp => -10,
            KeyCode::PageDown => 10,
            KeyCode::Home => isize::MIN,
            KeyCode::End => isize::MAX,
            _ => return,
        };
        if let Some(logs) = self.logs_tab() {
            let step = if step.unsigned_abs() == 10 {
                // A page, with one line to keep the place.
                step.signum() * logs.rows().room.saturating_sub(1).max(1) as isize
            } else {
                step
            };
            logs.scroll(step);
        } else if self.on_servers() {
            self.follow_server();
            self.select_server(self.fleet_selected.saturating_add_signed(step));
        } else if let Some(list) = self.focus {
            self.scroll_by(list, step);
        } else if self.detail.is_some() || self.view == View::System || self.on_usage() {
            // Drawing limits it to the length of the list.
            self.detail_selected = self.detail_selected.saturating_add_signed(step);
            if self.on_usage() {
                self.select_usage(self.detail_selected);
            } else if self.on_files_tab() {
                self.select_file(self.detail_selected);
            } else if self.on_processes_tab() {
                self.select_process(self.detail_selected);
            }
        } else {
            let keys = self.keys();
            let last = keys.len().saturating_sub(1);
            // The first press picks the line that is already highlighted.
            if self.selected_key.is_some() || step.unsigned_abs() > 1 {
                self.selected = self.selected.saturating_add_signed(step).min(last);
            }
            self.selected_key = keys.get(self.selected).cloned();
        }
    }

    fn popup_key(&mut self, code: KeyCode) -> Effect {
        if matches!(self.popup, Some(Popup::Alerts { .. })) {
            return self.alerts_key(code);
        }
        let all = match &self.popup {
            Some(Popup::Connect { search, add, .. }) => self.places(search, *add),
            _ => Vec::new(),
        };
        match &mut self.popup {
            Some(Popup::Kill {
                choices, selected, ..
            }) => match code {
                KeyCode::Up => *selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Tab => {
                    *selected = (*selected + 1).min(choices.len().saturating_sub(1))
                }
                KeyCode::Enter => {
                    let action = choices.get(*selected).map(|c| c.action.clone());
                    self.popup = None;
                    let Some(action) = action else {
                        return Effect::None;
                    };
                    if action.needs_sudo() {
                        return Effect::Sudo(action);
                    }
                    self.start_kill(action);
                }
                KeyCode::Esc | KeyCode::Char('q' | 'n') => self.popup = None,
                _ => {}
            },
            Some(Popup::Sort { choices, selected }) => match code {
                KeyCode::Up => *selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Tab => {
                    *selected = (*selected + 1).min(choices.len().saturating_sub(1))
                }
                KeyCode::Enter => {
                    if let Some((list, col)) = choices.get(*selected) {
                        self.sorting.choose(*list, *col);
                    }
                    self.popup = None;
                }
                KeyCode::Esc | KeyCode::Char('q' | 's') => self.popup = None,
                _ => {}
            },
            Some(Popup::Connect {
                search,
                selected,
                rights,
                add,
            }) => {
                let last = all.len().saturating_sub(1);
                let place = all.into_iter().nth(*selected).unwrap_or(Place::Other);
                match code {
                    KeyCode::Up => {
                        *selected = selected.saturating_sub(1);
                        *rights = None;
                    }
                    KeyCode::Down => {
                        *selected = (*selected + 1).min(last);
                        *rights = None;
                    }
                    KeyCode::Tab => *rights = Some(rights.unwrap_or(place.rights()).next(place.root())),
                    KeyCode::Enter => {
                        let rights = rights.unwrap_or(place.rights());
                        let typed = std::mem::take(search);
                        let add = *add;
                        self.popup = None;
                        match place {
                            Place::ThisPc => return Effect::Connect(None),
                            Place::Known(server, _) | Place::Typed(server) => {
                                return chosen(Server { rights, ..server }, add);
                            }
                            Place::Other => {
                                let fields = match Server::typed(&typed) {
                                    Ok(s) => [
                                        s.host,
                                        s.port.map_or_else(String::new, |p| p.to_string()),
                                        String::new(),
                                    ],
                                    Err(_) => [typed, String::new(), String::new()],
                                };
                                self.popup = Some(Popup::OtherServer {
                                    fields,
                                    field: 0,
                                    rights,
                                    error: None,
                                    add,
                                });
                            }
                        }
                    }
                    KeyCode::Char(c) => {
                        search.push(c);
                        (*selected, *rights) = (0, None);
                    }
                    KeyCode::Backspace => {
                        search.pop();
                        (*selected, *rights) = (0, None);
                    }
                    KeyCode::Esc if !search.is_empty() => {
                        search.clear();
                        (*selected, *rights) = (0, None);
                    }
                    KeyCode::Esc => self.popup = None,
                    _ => {}
                }
            }
            Some(Popup::OtherServer {
                fields,
                field,
                rights,
                error,
                add,
            }) => match code {
                KeyCode::Up | KeyCode::BackTab => *field = field.saturating_sub(1),
                KeyCode::Down | KeyCode::Tab => *field = (*field + 1).min(fields.len()),
                KeyCode::Enter => match Server::new(&fields[0], &fields[1], &fields[2]) {
                    Ok(server) => {
                        let server = Server {
                            rights: *rights,
                            ..server
                        };
                        let add = *add;
                        self.popup = None;
                        return chosen(server, add);
                    }
                    Err(e) => *error = Some(e.to_string()),
                },
                KeyCode::Esc => self.popup = None,
                // The last line is not text but yes or no.
                KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right if *field == fields.len() => {
                    *rights = rights.next(fields[0].starts_with("root@"));
                }
                KeyCode::Backspace => {
                    if let Some(text) = fields.get_mut(*field) {
                        text.pop();
                    }
                }
                KeyCode::Char(c) => {
                    if let Some(text) = fields.get_mut(*field) {
                        text.push(c);
                        *error = None;
                    }
                }
                _ => {}
            },
            Some(Popup::Themes { before }) => {
                let before = *before;
                let n = ThemeName::ALL.len();
                let i = self.theme_name as usize;
                match code {
                    KeyCode::Up => self.set_theme(ThemeName::ALL[(i + n - 1) % n]),
                    KeyCode::Down | KeyCode::Tab | KeyCode::Char('T') => {
                        self.set_theme(ThemeName::ALL[(i + 1) % n])
                    }
                    KeyCode::Enter => {
                        self.save_theme = true;
                        self.popup = None;
                    }
                    KeyCode::Esc | KeyCode::Char('q') => {
                        self.set_theme(before);
                        self.popup = None;
                    }
                    _ => {}
                }
            }
            Some(Popup::Connecting { .. }) => {
                if code == KeyCode::Esc {
                    self.popup = None;
                    return Effect::CancelConnecting;
                }
            }
            Some(Popup::Question {
                question,
                answer,
                yes,
                ..
            }) => match code {
                KeyCode::Esc => {
                    self.popup = None;
                    return Effect::CancelConnecting;
                }
                KeyCode::Enter if question.yes_or_no => {
                    let word = if *yes { "yes" } else { "no" };
                    return Effect::Answer(Answer::new(word.into()));
                }
                KeyCode::Enter => return Effect::Answer(std::mem::take(answer)),
                KeyCode::Up | KeyCode::Down | KeyCode::Tab if question.yes_or_no => *yes = !*yes,
                KeyCode::Backspace => {
                    answer.pop();
                }
                KeyCode::Char(c) if !question.yes_or_no && answer.len() + 4 <= answer.capacity() => {
                    answer.push(c);
                }
                _ => {}
            },
            Some(Popup::Remove { server, yes }) => match code {
                KeyCode::Up | KeyCode::Down | KeyCode::Tab => *yes = !*yes,
                KeyCode::Enter => {
                    let (server, yes) = (server.clone(), *yes);
                    self.popup = None;
                    if yes {
                        return Effect::RemoveServer(server);
                    }
                }
                KeyCode::Esc | KeyCode::Char('q' | 'n') => self.popup = None,
                _ => {}
            },
            Some(Popup::Message { .. }) => {
                if matches!(code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                    self.popup = None;
                }
            }
            Some(Popup::Help | Popup::Alerts { .. }) | None => self.popup = None,
        }
        Effect::None
    }

    pub fn start_kill(&mut self, action: Action) {
        let text = if action.is_restart() {
            "Restarting…"
        } else {
            "Stopping…"
        };
        self.say(text.into(), false);
        self.commands.push(Command::Kill(action));
    }

    pub fn failed(&mut self, text: String) {
        self.say(text, true);
    }

    pub fn done(&mut self, text: String) {
        self.say(text, false);
    }

    // ---- alerts ----

    /// Opens the window, or shows there whether alerts are on now.
    pub fn show_alerts(&mut self, on: bool) {
        let selected = match self.popup {
            Some(Popup::Alerts { selected, .. }) => selected,
            _ => 0,
        };
        self.told_read = None;
        self.popup = Some(Popup::Alerts { on, selected });
    }

    pub fn alert_lines(&self) -> Vec<AlertLine> {
        let mut out = vec![AlertLine::Switch];
        out.extend(
            Rule::ALL
                .into_iter()
                .filter(|r| !r.on_server())
                .map(AlertLine::Limit),
        );
        // The apps of a server have nothing to do with these alerts.
        let page = self.detail.as_ref().map(|(app, _)| app.clone());
        if let Some(app) = page.or_else(|| self.picked()).filter(|_| self.server.is_none()) {
            out.push(AlertLine::App(app.id));
        }
        out.push(AlertLine::Servers);
        if self.limits.servers {
            out.extend(
                Rule::ALL
                    .into_iter()
                    .filter(|r| r.on_server())
                    .map(AlertLine::Limit),
            );
        }
        out.push(AlertLine::Test);
        out
    }

    fn alerts_key(&mut self, code: KeyCode) -> Effect {
        let lines = self.alert_lines();
        let Some(Popup::Alerts { on, selected }) = &mut self.popup else {
            return Effect::None;
        };
        let line = lines[(*selected).min(lines.len() - 1)].clone();
        let change = matches!(
            code,
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right
        );
        match (code, line) {
            (KeyCode::Up, _) => *selected = selected.saturating_sub(1),
            (KeyCode::Down | KeyCode::Tab, _) => *selected = (*selected + 1).min(lines.len() - 1),
            (KeyCode::Esc | KeyCode::Char('q' | 'a'), _) => self.popup = None,
            (_, AlertLine::Switch) if change => return Effect::SwitchAlerts(!*on),
            (KeyCode::Left | KeyCode::Right, AlertLine::Limit(rule)) => {
                self.limits.step(rule, code == KeyCode::Right);
                self.save_limits = true;
            }
            (_, AlertLine::Servers) if change => {
                self.limits.servers = !self.limits.servers;
                self.save_limits = true;
            }
            (_, AlertLine::App(app)) if change => {
                self.limits.switch_app(&app);
                self.save_limits = true;
            }
            (KeyCode::Enter | KeyCode::Char(' '), AlertLine::Test) => return Effect::TestAlert,
            _ => {}
        }
        Effect::None
    }

    pub fn mouse(&mut self, m: MouseEvent) -> Effect {
        if self.popup.is_some() {
            return Effect::None;
        }
        let at = Position::new(m.column, m.row);
        match m.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = m.kind == MouseEventKind::ScrollDown;
                let under = |b: &&Bar| b.fixed && (b.table.contains(at) || b.track.contains(at));
                if let Some(list) = self.bars.iter().find(under).map(|b| b.list) {
                    self.scroll_by(list, if down { 1 } else { -1 });
                } else {
                    self.focus = None;
                    self.navigate(if down { KeyCode::Down } else { KeyCode::Up });
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(bar) = self.pulling {
                    self.pull(bar, m.row);
                }
            }
            MouseEventKind::Up(_) => self.pulling = None,
            MouseEventKind::Down(MouseButton::Left) => {
                self.focus = None;
                self.pulling = self.bars.iter().find(|b| b.track.contains(at)).copied();
                if let Some(bar) = self.pulling {
                    self.pull(bar, m.row);
                    return Effect::None;
                }
                let hit = self
                    .hits
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(at))
                    .map(|(_, h)| *h);
                match hit {
                    Some(Hit::View(v)) => return self.choose_view(v),
                    Some(Hit::Range(r)) => self.set_range(r),
                    Some(Hit::Tab(t)) => self.set_tab(t),
                    Some(Hit::Sort(list, col)) => self.sorting.choose(list, col),
                    Some(Hit::Row(i)) if self.on_files_tab() => {
                        let again = i == self.detail_selected;
                        self.select_file(i);
                        if again {
                            self.fold(KeyCode::Enter);
                        }
                    }
                    Some(Hit::Row(i)) if self.on_processes_tab() => {
                        let again = i == self.detail_selected;
                        self.select_process(i);
                        if again {
                            self.fold_process(KeyCode::Enter);
                        }
                    }
                    Some(Hit::Row(i)) if self.on_usage() => {
                        let again = i == self.detail_selected;
                        self.select_usage(i);
                        if again {
                            self.usage_key(KeyCode::Enter);
                        }
                    }
                    Some(Hit::Row(i)) if self.on_servers() => {
                        let again = i == self.fleet_selected;
                        self.select_server(i);
                        if again {
                            return self.open_server();
                        }
                    }
                    // A second click on the same line opens it.
                    Some(Hit::Row(i))
                        if self.detail.is_none()
                            && self.view != View::System
                            && i == self.selected
                            && self.selected_key.is_some() =>
                    {
                        self.open_detail();
                    }
                    Some(Hit::Row(i)) => self.pick_row(i),
                    Some(Hit::Alerts) => return Effect::ShowAlerts,
                    None => {}
                }
            }
            _ => {}
        }
        Effect::None
    }

    fn set_search(&mut self, s: String) {
        self.search = s;
        self.selected = 0;
        self.selected_key = None;
    }

    /// The picked app stays picked, to see it from another side.
    fn set_view(&mut self, v: View) {
        if std::mem::take(&mut self.usage.on) {
            self.usage_from_top();
        }
        if self.view != v {
            self.view = v;
            self.scroll.clear();
            self.focus = None;
            self.selected = 0;
            self.offset = 0;
            self.detail_selected = 0;
            self.detail_offset = 0;
        }
    }

    pub fn set_theme(&mut self, name: ThemeName) {
        self.theme_name = name;
        self.theme = Theme::new(name);
    }

    fn set_range(&mut self, r: Range) {
        if self.server.is_some() && r != Range::Live {
            self.say("For a server there is only live data".into(), true);
        } else if self.no_service.is_some() && r != Range::Live {
            self.say("History needs the AppScope service".into(), true);
        } else {
            self.range = r;
        }
    }

    fn set_tab(&mut self, tab: Tab) {
        if let Some((app, t)) = &mut self.detail {
            *t = tab;
            let app = app.clone();
            self.detail_selected = 0;
            self.port_offset = 0;
            self.scroll.clear();
            self.focus = None;
            self.detail_offset = 0;
            self.file_selected = None;
            self.proc_selected = None;
            if tab == Tab::Space {
                self.measure(&app);
            }
            if tab == Tab::Logs && self.logs.as_ref().is_none_or(|l| l.app != app) {
                self.logs = Some(Logs::new(app));
            }
        }
    }

    /// Finds out how much disk space an app takes, unless that is known.
    fn measure(&mut self, id: &AppId) {
        // The folders on this PC say nothing about a server.
        if self.server.is_some() {
            return;
        }
        let fresh = |(at, _): &(Instant, _)| at.elapsed() < SPACE_FRESH;
        if self.measuring(id) || self.space.get(id).is_some_and(fresh) {
            return;
        }
        if let Some(live) = self.live_app(id).cloned() {
            self.measuring = Some(id.clone());
            self.commands.push(Command::Measure(Box::new(live)));
        }
    }

    fn open_detail(&mut self) {
        if let Some(k) = self.current() {
            self.detail_selected = 0;
            self.detail_offset = 0;
            self.selected_key = Some(k.clone());
            self.detail = Some((k.app, Tab::Overview));
            self.set_tab(if k.pid.is_some() {
                Tab::Processes
            } else if k.port.is_some() {
                Tab::Network
            } else if self.view == View::Disk {
                Tab::Files
            } else {
                Tab::Overview
            });
            let live = self.live_app(&self.detail.as_ref().expect("set above").0);
            self.proc_selected = live
                .and_then(|a| a.processes.iter().find(|p| Some(p.pid) == k.pid))
                .map(tree::key);
        }
    }

    // ---- connecting ----

    fn asking(&self) -> bool {
        matches!(
            self.popup,
            Some(Popup::Connecting { .. } | Popup::Question { .. })
        )
    }

    pub fn connecting(&mut self, name: String) {
        let said = String::new();
        self.popup = Some(Popup::Connecting { name, said });
    }

    pub fn ssh_said(&mut self, text: String) {
        if let Some(Popup::Connecting { said, .. } | Popup::Question { said, .. }) = &mut self.popup {
            *said = text;
        }
    }

    pub fn ssh_asks(&mut self, name: String, question: Question) {
        let said = match &mut self.popup {
            Some(Popup::Connecting { said, .. }) => std::mem::take(said),
            _ => String::new(),
        };
        self.popup = Some(Popup::Question {
            name,
            said,
            question,
            // Never grows, because that would leave copies behind.
            answer: Answer::new(String::with_capacity(1024)),
            yes: false,
        });
    }

    pub fn message(&mut self, title: String, text: String) {
        self.popup = Some(Popup::Message { title, text });
    }

    fn ask_server(&mut self) {
        self.ask_which(false);
    }

    fn ask_which(&mut self, add: bool) {
        let now = self.server.as_ref().or(self.previous.as_ref());
        let selected = now.and_then(|s| self.servers.iter().position(|(o, _)| o.same(s)));
        self.popup = Some(Popup::Connect {
            search: String::new(),
            rights: None,
            selected: selected.filter(|_| !add).map_or(0, |i| i + 1),
            add,
        });
    }

    fn ask_kill(&mut self) {
        let (id, pid) = match (&self.detail, self.current()) {
            // The process may belong to another app that this one started.
            (Some((_, Tab::Processes)), _) if self.proc_selected.is_some() => {
                let picked = self
                    .proc_rows
                    .iter()
                    .find(|r| Some(tree::key(&r.proc)) == self.proc_selected);
                let running = |r: &&ProcRow| {
                    let app = self.live_app(&r.app);
                    app.is_some_and(|a| a.processes.iter().any(|p| tree::key(p) == tree::key(&r.proc)))
                };
                let Some(row) = picked.filter(running) else {
                    self.say("That process has already ended".into(), true);
                    return;
                };
                (row.app.clone(), Some(row.proc.pid))
            }
            (Some((app, _)), _) => (app.clone(), None),
            (None, Some(k)) => (k.app, k.pid),
            (None, None) => return,
        };
        let Some(app) = self.live_app(&id) else {
            self.say(format!("{} is not running", id.id), true);
            return;
        };
        if let Some(server) = self.server.as_ref().map(Server::label) {
            match kill::on_server(&server, app, self.server_root, |uid| self.user(uid)) {
                Ok(choices) => {
                    self.popup = Some(Popup::Kill {
                        title: format!("Stop or restart {} on {server}?", id.id),
                        warning: Some(kill::server_warning(app)),
                        choices,
                        // The safer one of the two.
                        selected: 1,
                    })
                }
                Err(why) => self.say(why, true),
            }
            return;
        }
        let process = pid.and_then(|pid| app.processes.iter().find(|p| p.pid == pid));
        let choices = kill::choices(app, process, kill::menu_entry(app));
        if choices.is_empty() {
            self.say("The Linux kernel cannot be stopped".into(), true);
            return;
        }
        let warning = kill::warning(app);
        self.popup = Some(Popup::Kill {
            title: if choices.iter().any(|c| c.action.is_restart()) {
                format!("Stop or restart {}?", id.id)
            } else {
                format!("Stop {}?", id.id)
            },
            warning,
            choices,
            selected: 0,
        });
    }

    // ---- requests ----

    fn since(&self) -> Option<i64> {
        let days = match self.range {
            Range::Live => return None,
            Range::Today => return Some(self.wanted.today),
            Range::Week => 7,
            Range::Month => 30,
        };
        Some(self.wanted.today - (days - 1) * 86400)
    }

    /// The app on screen, once the selection rests on it: watching is work for
    /// the kernel, so not while scrolling past.
    fn settled(&mut self) -> Option<(AppId, Duration)> {
        let page = self.detail.as_ref().map(|(app, _)| app.clone());
        let on_screen = page.or_else(|| self.picked());
        if self.side_app.as_ref().map(|(app, _)| app) != on_screen.as_ref() {
            self.side_app = on_screen.map(|app| (app, Instant::now()));
        }
        let (app, since) = self.side_app.as_ref()?;
        Some((app.clone(), since.elapsed()))
    }

    /// On a server that is a choice, because it runs something in the kernel.
    pub fn follows_files(&self) -> bool {
        self.server.as_ref().is_none_or(|s| s.rights.udp)
    }

    /// Of the app on screen, when names are to be shown for them.
    fn addresses(&self) -> Vec<IpAddr> {
        let page = self.detail.as_ref().map(|(app, _)| app.clone());
        let app = page.or_else(|| self.picked()).filter(|_| self.names.on);
        let live = app.as_ref().and_then(|id| self.live_app(id));
        let connections = live.map(|a| a.connections.as_slice()).unwrap_or_default();
        let mut out: Vec<IpAddr> = connections.iter().map(|c| c.remote).collect();
        out.sort_unstable();
        out.dedup();
        out.truncate(MAX_NAMES);
        out
    }

    fn log_target(&self, id: &AppId) -> LogTarget {
        let live = self.live_app(id);
        let processes = live.map(|a| a.processes.as_slice()).unwrap_or_default();
        let mut pids: Vec<u32> = processes.iter().map(|p| p.pid).collect();
        pids.sort_unstable();
        pids.truncate(MAX_LOG_PIDS);
        LogTarget {
            app: id.clone(),
            unit: live.and_then(|a| a.unit.clone()),
            uid: processes.first().map_or(0, |p| p.uid),
            pids,
        }
    }

    /// Commands to send since the last call.
    pub fn take_commands(&mut self) -> Vec<Command> {
        let mut wanted = Wanted {
            today: today(),
            ..self.wanted.clone()
        };
        self.wanted.today = wanted.today;
        wanted.since = self.since();
        // A finished app has nothing live to show, so its page shows today.
        wanted.history_of = self
            .detail
            .clone()
            .filter(|(app, tab)| {
                *tab == Tab::Overview && (self.range != Range::Live || self.live_app(app).is_none())
            })
            .map(|(app, _)| app);
        let settled = self.settled();
        // On every tab of the page, so that the totals keep counting.
        let files = self.follows_files() && (self.detail.is_some() || self.side_files);
        wanted.files_of = settled
            .clone()
            .filter(|(_, time)| files && (self.detail.is_some() || *time >= SETTLE))
            .map(|(app, _)| app);
        wanted.logs_of = self
            .detail
            .as_ref()
            .filter(|(_, tab)| *tab == Tab::Logs)
            .map(|(id, _)| self.log_target(id));
        wanted.names_of = self.addresses();
        wanted.log = self.logs_tab().and_then(|l| l.reading());
        if let Some((app, _)) = settled.filter(|(_, time)| *time >= SETTLE_SPACE) {
            self.measure(&app);
        }
        let mut out = std::mem::take(&mut self.commands);
        if wanted != self.wanted || !self.sent {
            self.wanted = wanted.clone();
            out.push(Command::Want(wanted));
            self.sent = true;
        }
        out
    }
}

fn chosen(server: Server, add: bool) -> Effect {
    if add {
        Effect::AddServer(server)
    } else {
        Effect::Connect(Some(server))
    }
}

pub fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Processes with the busiest first.
pub fn sorted(app: &appscope_common::App) -> Vec<&Proc> {
    let mut out: Vec<&Proc> = app.processes.iter().collect();
    out.sort_by(|a, b| {
        b.cpu
            .total_cmp(&a.cpu)
            .then(b.memory.cmp(&a.memory))
            .then(a.pid.cmp(&b.pid))
    });
    out
}

/// Midnight in the user's own time zone.
pub fn today() -> i64 {
    let now = jiff::Zoned::now();
    now.start_of_day()
        .map_or_else(|_| now.timestamp(), |d| d.timestamp())
        .as_second()
}
