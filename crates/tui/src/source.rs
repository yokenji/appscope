//! Gets the data in the background: from the service, directly when it is not
//! running, or from a server.

use std::io::{BufReader, Read, Write};
use std::net::IpAddr;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use appscope_collector::logs;
use appscope_collector::sampler::Sampler;
use appscope_common::logs::{LogSource, LogTarget, LogUpdate};
use appscope_common::protocol::{self, AppTotals, FileUse, HistoryPoint, Request, Response};
use appscope_common::usage::Progress;
use appscope_common::{App, AppId, Snapshot};

use crate::gpu::{Gpu, GpuReader};
use crate::logs::Reading;
use crate::names::Lookup;
use crate::remote::{self, Server};
use crate::space::{self, Item};
use crate::usage;
use crate::{demo, kill};

const EVERY: Duration = Duration::from_secs(1);
const GPU_EVERY: Duration = Duration::from_secs(2);
const HISTORY_EVERY: Duration = Duration::from_secs(30);
const RECONNECT_EVERY: Duration = Duration::from_secs(5);
/// How long to try to reach a server again before giving up.
const GIVE_UP_AFTER: Duration = Duration::from_secs(30);
const HISTORY_POINTS: u32 = 240;
/// An app can open another log file at any time.
const FIND_LOGS_EVERY: Duration = Duration::from_secs(5);
const FIND_NAMES_EVERY: Duration = Duration::from_secs(4);

/// What the screen needs besides the snapshot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Wanted {
    pub today: i64,
    /// Start of the chosen range; `None` is live.
    pub since: Option<i64>,
    pub history_of: Option<AppId>,
    pub files_of: Option<AppId>,
    /// The app whose logs are on screen, and the one that is chosen.
    pub logs_of: Option<LogTarget>,
    pub log: Option<Reading>,
    /// The addresses on screen, when they are to be shown as names.
    pub names_of: Vec<IpAddr>,
}

impl Wanted {
    /// Connections come and go all the time, so that alone is no hurry.
    fn hurries(&self, before: &Self) -> bool {
        let rest = |w: &Self| Self {
            names_of: Vec::new(),
            ..w.clone()
        };
        rest(self) != rest(before) || self.names_of.is_empty() != before.names_of.is_empty()
    }
}

pub enum Command {
    Want(Wanted),
    Measure(Box<App>),
    /// Read what fills the file system mounted here.
    Usage(String),
    Kill(kill::Action),
}

pub enum Update {
    Snapshot(Box<Snapshot>),
    /// Why there is no service, or `None` when connected.
    Service(Option<String>),
    Gpus(Vec<Gpu>),
    Today(Vec<AppTotals>),
    Range(i64, Vec<AppTotals>),
    History(AppId, i64, Vec<HistoryPoint>),
    Files(AppId, Result<Vec<FileUse>, String>),
    /// The logs of an app, and its processes at that time.
    Logs(LogTarget, Vec<LogSource>),
    Log(AppId, Box<(Reading, LogUpdate)>),
    Space(AppId, Vec<Item>),
    Killed(kill::Action, Result<(), String>),
    /// The names on a server, and as which user the helper runs there.
    Users(Vec<(u32, String)>, u32),
    /// What apps asked for, and what the network says.
    Names(Vec<(IpAddr, Vec<String>)>),
    Name(IpAddr, String),
    Usage(String, usage::Progress),
    /// The connection to the server is over, and why.
    Ended(String),
}

/// Decides when to look for logs again.
#[derive(Default)]
struct LogsFound(Option<(AppId, Instant)>);

impl LogsFound {
    /// The app to look for, if it is time.
    fn due<'a>(&mut self, wanted: &'a Wanted) -> Option<&'a LogTarget> {
        let Some(target) = &wanted.logs_of else {
            self.0 = None;
            return None;
        };
        let fresh = |(app, at): &(AppId, Instant)| *app == target.app && at.elapsed() < FIND_LOGS_EVERY;
        if self.0.as_ref().is_some_and(fresh) {
            return None;
        }
        self.0 = Some((target.app.clone(), Instant::now()));
        Some(target)
    }
}

/// Decides when to ask for names, because apps forget them after some minutes.
struct NamesFound {
    asked: Option<(Instant, Vec<IpAddr>)>,
    lookup: Lookup,
}

impl NamesFound {
    fn new(updates: &Sender<Update>, server: bool) -> Self {
        Self {
            asked: None,
            lookup: Lookup::new(updates.clone(), server),
        }
    }

    /// `client` is the service or the helper, when there is one.
    fn update<R: Read, W: Write>(
        &mut self,
        client: Option<&mut Client<R, W>>,
        wanted: &[IpAddr],
    ) -> Result<Option<Update>> {
        let fresh = |(at, last): &(Instant, Vec<IpAddr>)| at.elapsed() < FIND_NAMES_EVERY && last == wanted;
        if wanted.is_empty() || self.asked.as_ref().is_some_and(fresh) {
            return Ok(None);
        }
        self.asked = Some((Instant::now(), wanted.to_vec()));
        let found = match client.map(|c| c.ask(&Request::Names(wanted.to_vec()))) {
            Some(Ok(Response::Names(found))) => found,
            Some(Err(e)) => return Err(e),
            _ => Vec::new(),
        };
        let unknown = wanted.iter().filter(|a| !found.iter().any(|(b, _)| b == *a));
        self.lookup.want(unknown.copied());
        Ok(Some(Update::Names(found)))
    }
}

/// The service, or the helper on a server.
pub struct Client<R, W> {
    input: R,
    output: W,
}

impl Client<BufReader<UnixStream>, UnixStream> {
    pub fn connect(socket: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket).context("The AppScope service is not running")?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut client = Self {
            input: BufReader::new(stream.try_clone()?),
            output: stream,
        };
        if !client.hello().context("The AppScope service refused this user")? {
            bail!("The AppScope service has another version; run install.sh again");
        }
        Ok(client)
    }
}

impl<R: Read, W: Write> Client<R, W> {
    /// Whether the other side speaks the same version.
    fn hello(&mut self) -> Result<bool> {
        let version = protocol::VERSION;
        Ok(self.ask(&Request::Hello { version })? == Response::Hello { version })
    }

    pub fn ask(&mut self, request: &Request) -> Result<Response> {
        protocol::write(&mut self.output, request)?;
        Ok(protocol::read(&mut self.input, None)?)
    }
}

pub fn start(socket: PathBuf, commands: Receiver<Command>, updates: Sender<Update>) {
    thread::spawn(move || {
        // Sending fails only when the program is ending.
        let _ = run(&socket, &commands, &updates);
    });
}

type Sent = Result<(), std::sync::mpsc::SendError<Update>>;

fn run(socket: &Path, commands: &Receiver<Command>, updates: &Sender<Update>) -> Sent {
    let mut client: Option<Client<_, _>> = None;
    let mut tried: Option<Instant> = None;
    let mut local: Option<Sampler> = None;
    let mut gpu = GpuReader::default();
    let mut gpu_at: Option<Instant> = None;
    let mut wanted = Wanted::default();
    let mut history_at: Option<Instant> = None;
    let mut measuring: Arc<AtomicBool> = Arc::default();
    let mut logs_found = LogsFound::default();
    let mut log = logs::Reader::default();
    let mut names = NamesFound::new(updates, false);
    let mut next = Instant::now();
    loop {
        match commands.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(Command::Want(w)) => {
                if w != wanted {
                    // Watching other files is no reason to ask for the history again.
                    let history = |w: &Wanted| (w.today, w.since, w.history_of.clone());
                    if history(&w) != history(&wanted) {
                        history_at = None;
                    }
                    if w.hurries(&wanted) {
                        next = Instant::now();
                    }
                    wanted = w;
                }
                continue;
            }
            Ok(Command::Measure(app)) => {
                measuring.store(true, Ordering::Relaxed); // cancel the previous one
                measuring = Arc::default();
                let (updates, cancel) = (updates.clone(), measuring.clone());
                thread::spawn(move || {
                    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
                    let items = space::measure(&app, &home, &cancel);
                    if !cancel.load(Ordering::Relaxed) {
                        let _ = updates.send(Update::Space(app.id, items));
                    }
                });
                continue;
            }
            Ok(Command::Usage(mount)) => {
                let updates = updates.clone();
                thread::spawn(move || usage::read(&mount, &updates));
                continue;
            }
            Ok(Command::Kill(action)) => {
                let updates = updates.clone();
                thread::spawn(move || {
                    let result = action.run().map_err(|e| format!("{e:#}"));
                    let _ = updates.send(Update::Killed(action, result));
                });
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => next = Instant::now() + EVERY,
        }

        if client.is_none() && tried.is_none_or(|t| t.elapsed() >= RECONNECT_EVERY) {
            tried = Some(Instant::now());
            match Client::connect(socket) {
                Ok(c) => {
                    client = Some(c);
                    local = None;
                    history_at = None;
                    updates.send(Update::Service(None))?;
                }
                Err(e) => updates.send(Update::Service(Some(e.to_string())))?,
            }
        }
        if let Some(c) = &mut client {
            match poll(c, &wanted, &mut history_at, updates) {
                Ok(()) => {}
                Err(_) => {
                    client = None;
                    continue;
                }
            }
        } else {
            let sampler = local.get_or_insert_with(|| Sampler::new(desktop_dirs()));
            updates.send(Update::Snapshot(Box::new(sampler.sample(None).0)))?;
        }
        // When the service fails here, the next round notices it.
        if let Ok(Some(found)) = names.update(client.as_mut(), &wanted.names_of) {
            updates.send(found)?;
        }
        // The service only knows the names of the log files; we read them.
        if let Some(target) = logs_found.due(&wanted) {
            let pids = target.pids.clone();
            let open = match client.as_mut().map(|c| c.ask(&Request::OpenLogs { pids })) {
                Some(Ok(Response::OpenLogs(open))) => open,
                _ => logs::open_logs(&target.pids),
            };
            updates.send(Update::Logs(target.clone(), logs::find(target, open)))?;
        }
        match (&wanted.logs_of, &wanted.log) {
            (Some(target), Some(reading)) => {
                let new = log.read(&reading.source, reading.round);
                updates.send(Update::Log(target.app.clone(), Box::new((reading.clone(), new))))?;
            }
            _ => log.stop(),
        }
        if gpu_at.is_none_or(|t| t.elapsed() >= GPU_EVERY) {
            gpu_at = Some(Instant::now());
            updates.send(Update::Gpus(gpu.read()))?;
        }
    }
}

fn poll<R: Read, W: Write>(
    c: &mut Client<R, W>,
    wanted: &Wanted,
    history_at: &mut Option<Instant>,
    out: &Sender<Update>,
) -> Result<()> {
    if let Response::Snapshot(s) = c.ask(&Request::Snapshot)? {
        out.send(Update::Snapshot(s))?;
    }
    if let Some(app) = &wanted.files_of {
        out.send(ask_files(c, app)?)?;
    }
    if history_at.is_none_or(|t| t.elapsed() >= HISTORY_EVERY) {
        *history_at = Some(Instant::now());
        if let Response::History(t) = c.ask(&Request::History { since: wanted.today })? {
            out.send(Update::Today(t))?;
        }
        if let Some(since) = wanted.since
            && let Response::History(t) = c.ask(&Request::History { since })?
        {
            out.send(Update::Range(since, t))?;
        }
        if let Some(app) = &wanted.history_of {
            let since = wanted.since.unwrap_or(wanted.today);
            let ask = Request::AppHistory {
                app: app.clone(),
                since,
                points: HISTORY_POINTS,
            };
            if let Response::AppHistory { step_secs, points } = c.ask(&ask)? {
                out.send(Update::History(app.clone(), step_secs, points))?;
            }
        }
    }
    Ok(())
}

fn ask_files<R: Read, W: Write>(c: &mut Client<R, W>, app: &AppId) -> Result<Update> {
    let files = match c.ask(&Request::Files { app: app.clone() })? {
        Response::Files(f) => Ok(f),
        Response::Error(e) => Err(e),
        _ => bail!("unexpected answer"),
    };
    Ok(Update::Files(app.clone(), files))
}

/// Watches a server through a connection that was just made.
pub fn start_remote(
    server: Server,
    link: remote::Link,
    commands: Receiver<Command>,
    updates: Sender<Update>,
) {
    thread::spawn(move || run_remote(&server, &mut Some(link), &commands, &updates));
}

/// The helper on the server is not the one that belongs to this program.
pub const OTHER_VERSION: &str = "the helper has another version";

/// Asks a server for its numbers once.
pub fn look(link: &mut remote::Link, first: bool) -> Result<Box<Snapshot>> {
    let mut client = Client {
        input: &mut link.input,
        output: &mut link.output,
    };
    if first && !client.hello()? {
        bail!(OTHER_VERSION);
    }
    match client.ask(&Request::Snapshot)? {
        Response::Snapshot(s) => Ok(s),
        _ => bail!("unexpected answer"),
    }
}

/// Runs until the other side of `commands` is gone, and keeps the connection.
/// Says why when the connection is over.
pub fn run_remote(
    server: &Server,
    link: &mut Option<remote::Link>,
    commands: &Receiver<Command>,
    updates: &Sender<Update>,
) -> Option<String> {
    follow_remote(server, link, commands, updates).unwrap_or(None)
}

fn follow_remote(
    server: &Server,
    link: &mut Option<remote::Link>,
    commands: &Receiver<Command>,
    updates: &Sender<Update>,
) -> Result<Option<String>, std::sync::mpsc::SendError<Update>> {
    let mut greeted = false;
    let mut lost = Instant::now();
    let mut retry = Instant::now();
    let mut wanted = Wanted::default();
    let mut logs_found = LogsFound::default();
    let mut names = NamesFound::new(updates, true);
    // The disks that the server is reading.
    let mut disks: Vec<String> = Vec::new();
    // What the server is stopping or restarting.
    let mut job: Option<kill::Action> = None;
    let mut next = Instant::now();
    loop {
        match commands.recv_timeout(next.saturating_duration_since(Instant::now())) {
            // A server only offers live data, files and logs.
            Ok(Command::Want(w)) => {
                if w.log != wanted.log
                    || w.logs_of.is_some() != wanted.logs_of.is_some()
                    || w.files_of != wanted.files_of
                    || w.names_of.is_empty() != wanted.names_of.is_empty()
                {
                    next = Instant::now();
                }
                wanted = w;
                continue;
            }
            Ok(Command::Measure(_)) => continue,
            Ok(Command::Usage(mount)) => {
                disks.push(mount);
                next = Instant::now();
                continue;
            }
            Ok(Command::Kill(action)) => {
                let started = match link {
                    _ if job.is_some() => Err("something else is still stopping or restarting".into()),
                    Some(l) if greeted => manage(l, server, &action),
                    _ => Err("there is no connection, so nothing was done".into()),
                };
                match started {
                    Ok(()) => job = Some(action),
                    Err(e) => updates.send(Update::Killed(action, Err(e)))?,
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => next = Instant::now() + EVERY,
        }
        if let Some(l) = link {
            match poll_remote(
                l,
                &mut greeted,
                &wanted,
                &mut logs_found,
                &mut names,
                &mut disks,
                &mut job,
            ) {
                Ok(list) => {
                    for update in list {
                        updates.send(update)?;
                    }
                }
                Err(_) => {
                    (*link, greeted) = (None, false);
                    if let Some(action) = job.take() {
                        updates.send(Update::Killed(action, Err(UNKNOWN.into())))?;
                    }
                    for mount in disks.drain(..) {
                        updates.send(Update::Usage(mount, usage::Progress::Failed))?;
                    }
                    lost = Instant::now();
                    retry = lost + EVERY * 2;
                    let text = format!("Lost the connection to {}, trying again…", server.label());
                    updates.send(Update::Service(Some(text)))?;
                }
            }
        } else if Instant::now() >= retry {
            match remote::reconnect(server) {
                Ok(l) => {
                    *link = Some(l);
                    updates.send(Update::Service(None))?;
                }
                Err(e) => {
                    let e = e.to_string();
                    // After a refusal, trying again could lock the user out.
                    if remote::refused(&e) || lost.elapsed() >= GIVE_UP_AFTER {
                        updates.send(Update::Ended(e.clone()))?;
                        return Ok(Some(e));
                    }
                    retry = Instant::now() + RECONNECT_EVERY;
                }
            }
        }
    }
}

const UNKNOWN: &str = "the connection was lost, so check whether it happened";

/// Starts it on the server that the user saw in the question, and on no other.
fn manage(link: &mut remote::Link, server: &Server, action: &kill::Action) -> Result<(), String> {
    let order = match action {
        kill::Action::OnServer { server: asked, order } if *asked == server.label() => order,
        _ => return Err("that is not on this server".into()),
    };
    let mut client = Client {
        input: &mut link.input,
        output: &mut link.output,
    };
    match client.ask(&Request::Manage(order.clone())) {
        Ok(Response::Managed(_)) => Ok(()),
        Ok(Response::Error(e)) => Err(e),
        Ok(_) => Err("unexpected answer".into()),
        Err(_) => Err(UNKNOWN.into()),
    }
}

fn poll_remote(
    link: &mut remote::Link,
    greeted: &mut bool,
    wanted: &Wanted,
    logs_found: &mut LogsFound,
    names: &mut NamesFound,
    disks: &mut Vec<String>,
    job: &mut Option<kill::Action>,
) -> Result<Vec<Update>> {
    let mut client = Client {
        input: &mut link.input,
        output: &mut link.output,
    };
    let mut out = Vec::new();
    if !*greeted {
        if !client.hello()? {
            bail!(OTHER_VERSION);
        }
        if let Response::Users(u, me) = client.ask(&Request::Users)? {
            out.push(Update::Users(u, me));
        }
        *greeted = true;
    }
    if let Response::Snapshot(s) = client.ask(&Request::Snapshot)? {
        out.push(Update::Snapshot(s));
    }
    if let Some(app) = &wanted.files_of {
        out.push(ask_files(&mut client, app)?);
    }
    out.extend(names.update(Some(&mut client), &wanted.names_of)?);
    for mount in std::mem::take(disks) {
        let progress = match client.ask(&Request::Usage(mount.clone()))? {
            Response::Usage(Progress::Reading(amount)) => {
                disks.push(mount.clone());
                Progress::Reading(amount)
            }
            Response::Usage(Progress::Ready(packed)) => usage::ready(packed.unpack()),
            _ => Progress::Failed,
        };
        out.push(Update::Usage(mount, progress));
    }
    if job.is_some()
        && let Response::Managed(Some(result)) = client.ask(&Request::Managed)?
        && let Some(action) = job.take()
    {
        out.push(Update::Killed(action, result));
    }
    if let Some(target) = logs_found.due(wanted)
        && let Response::Logs(found) = client.ask(&Request::FindLogs(target.clone()))?
    {
        out.push(Update::Logs(target.clone(), found));
    }
    if let (Some(target), Some(reading)) = (&wanted.logs_of, &wanted.log) {
        let ask = Request::ReadLog {
            source: reading.source.clone(),
            round: reading.round,
        };
        if let Response::Log(new) = client.ask(&ask)? {
            out.push(Update::Log(target.app.clone(), Box::new((reading.clone(), new))));
        }
    }
    Ok(out)
}

fn unix_micros() -> i64 {
    jiff::Timestamp::now().as_microsecond()
}

fn desktop_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        "/usr/local/share/applications",
        "/usr/share/applications",
        "/var/lib/snapd/desktop/applications",
        "/var/lib/flatpak/exports/share/applications",
    ]
    .map(Into::into)
    .into();
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join(".local/share/applications"));
    }
    dirs
}

/// Feeds made-up data, for a look at the program without a service.
pub fn start_demo(commands: Receiver<Command>, updates: Sender<Update>) {
    thread::spawn(move || {
        let mut step = 0;
        let mut watching = None;
        let mut read = None;
        loop {
            match commands.recv_timeout(Duration::from_millis(500)) {
                Ok(Command::Want(w)) => {
                    let _ = updates.send(Update::Today(demo::totals()));
                    if let Some(since) = w.since {
                        let _ = updates.send(Update::Range(since, demo::totals()));
                    }
                    if let Some(app) = w.history_of {
                        let (step, points) = demo::history();
                        let _ = updates.send(Update::History(app, step, points));
                    }
                    if let Some(target) = w.logs_of {
                        let app = target.app.clone();
                        let _ = updates.send(Update::Logs(target, demo::log_sources()));
                        if let Some(reading) = w.log.filter(|r| read.as_ref() != Some(r)) {
                            read = Some(reading.clone());
                            let _ =
                                updates.send(Update::Log(app, Box::new((reading, demo::log(unix_micros())))));
                        }
                    } else {
                        read = None;
                    }
                    let _ = updates.send(Update::Names(demo::names()));
                    watching = w.files_of.clone();
                    if let Some(app) = w.files_of {
                        let _ = updates.send(Update::Files(app, Ok(demo::files(step))));
                    }
                }
                Ok(Command::Measure(app)) => {
                    let _ = updates.send(Update::Space(app.id, demo::space()));
                }
                Ok(Command::Usage(mount)) => {
                    let _ = updates.send(Update::Usage(
                        mount,
                        usage::Progress::Ready(Box::new(demo::usage())),
                    ));
                }
                Ok(Command::Kill(action)) => {
                    let _ = updates.send(Update::Killed(action, Err("this is only a demo".into())));
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    if updates
                        .send(Update::Snapshot(Box::new(demo::snapshot(step))))
                        .is_err()
                    {
                        return;
                    }
                    step += 1;
                    if let Some(app) = watching.clone() {
                        let _ = updates.send(Update::Files(app, Ok(demo::files(step))));
                    }
                }
            }
        }
    });
}
