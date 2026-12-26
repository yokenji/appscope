//! Gets the data in the background: from the service, or directly when it is
//! not running.

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use appscope_collector::sampler::Sampler;
use appscope_common::protocol::{self, AppTotals, FileUse, HistoryPoint, Request, Response};
use appscope_common::{App, AppId, Snapshot};

use crate::gpu::{Gpu, GpuReader};
use crate::space::{self, Item};
use crate::{demo, kill};

const EVERY: Duration = Duration::from_secs(1);
const GPU_EVERY: Duration = Duration::from_secs(2);
const HISTORY_EVERY: Duration = Duration::from_secs(30);
const RECONNECT_EVERY: Duration = Duration::from_secs(5);
const HISTORY_POINTS: u32 = 240;

/// What the screen needs besides the snapshot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Wanted {
    pub today: i64,
    /// Start of the chosen range; `None` is live.
    pub since: Option<i64>,
    pub history_of: Option<AppId>,
    pub files_of: Option<AppId>,
}

pub enum Command {
    Want(Wanted),
    Measure(Box<App>),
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
    Space(AppId, Vec<Item>),
    Killed(kill::Action, Result<(), String>),
}

struct Client(BufReader<UnixStream>);

impl Client {
    fn connect(socket: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket).context("The AppScope service is not running")?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut client = Self(BufReader::new(stream));
        let hello = client.ask(&Request::Hello {
            version: protocol::VERSION,
        });
        match hello.context("The AppScope service refused this user")? {
            Response::Hello {
                version: protocol::VERSION,
            } => Ok(client),
            _ => bail!("The AppScope service has another version; run install.sh again"),
        }
    }

    fn ask(&mut self, request: &Request) -> Result<Response> {
        protocol::write(self.0.get_mut(), request)?;
        Ok(protocol::read(&mut self.0, None)?)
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
    let mut client: Option<Client> = None;
    let mut tried: Option<Instant> = None;
    let mut local: Option<Sampler> = None;
    let mut gpu = GpuReader::default();
    let mut gpu_at: Option<Instant> = None;
    let mut wanted = Wanted::default();
    let mut history_at: Option<Instant> = None;
    let mut measuring: Arc<AtomicBool> = Arc::default();
    let mut next = Instant::now();
    loop {
        match commands.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(Command::Want(w)) => {
                if w != wanted {
                    // Watching other files is no reason to ask for the history again.
                    let files_of = w.files_of.clone();
                    if w != (Wanted {
                        files_of,
                        ..wanted.clone()
                    }) {
                        history_at = None;
                    }
                    wanted = w;
                    next = Instant::now();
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
        if gpu_at.is_none_or(|t| t.elapsed() >= GPU_EVERY) {
            gpu_at = Some(Instant::now());
            updates.send(Update::Gpus(gpu.read()))?;
        }
    }
}

fn poll(
    c: &mut Client,
    wanted: &Wanted,
    history_at: &mut Option<Instant>,
    out: &Sender<Update>,
) -> Result<()> {
    if let Response::Snapshot(s) = c.ask(&Request::Snapshot)? {
        out.send(Update::Snapshot(s))?;
    }
    if let Some(app) = &wanted.files_of {
        let files = match c.ask(&Request::Files { app: app.clone() })? {
            Response::Files(f) => Ok(f),
            Response::Error(e) => Err(e),
            _ => bail!("unexpected answer"),
        };
        out.send(Update::Files(app.clone(), files))?;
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
                    watching = w.files_of.clone();
                    if let Some(app) = w.files_of {
                        let _ = updates.send(Update::Files(app, Ok(demo::files(step))));
                    }
                }
                Ok(Command::Measure(app)) => {
                    let _ = updates.send(Update::Space(app.id, demo::space()));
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
