//! The root service: samples the PC, keeps the history and answers the UI.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use appscope_collector::kernel::KernelCounters;
use appscope_collector::sampler::{Sampler, Usage};
use appscope_common::protocol::{self, FileUse, Response};
use appscope_common::{AppId, Snapshot};
use appscope_daemon::files::FileTrace;
use appscope_daemon::history::History;
use appscope_daemon::kernel::Kernel;
use appscope_daemon::server::{self, Shared, State};

const BUSY: Duration = Duration::from_secs(1);
/// Nobody is watching: sample just often enough for the history.
const QUIET: Duration = Duration::from_secs(10);
const WATCHED_FOR: Duration = Duration::from_secs(4);
/// Loading the file hooks is expensive, keeping them for a while is not.
const UNLOAD_AFTER: Duration = Duration::from_secs(120);
const SAVE_EVERY: Duration = Duration::from_secs(60);

struct Args {
    uid: Option<u32>,
    socket: PathBuf,
    db: PathBuf,
    kernel: bool,
}

fn args() -> Result<Args> {
    let mut out = Args {
        uid: None,
        socket: protocol::SOCKET.into(),
        db: "/var/lib/appscope/history.db".into(),
        kernel: true,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--uid" => out.uid = Some(value()?.parse().context("--uid must be a number")?),
            "--socket" => out.socket = value()?.into(),
            "--db" => out.db = value()?.into(),
            // For testing without root.
            "--no-kernel" => out.kernel = false,
            _ => bail!("unknown option {arg}"),
        }
    }
    Ok(out)
}

fn main() -> Result<()> {
    let args = args()?;
    let kernel = args.kernel.then(Kernel::attach).transpose()?;
    let shared = Arc::new(Shared::new(
        History::open(&args.db).context("cannot open the history")?,
    ));
    server::start(shared.clone(), &args.socket, args.uid.unwrap_or(0))?;
    stop_on_signal(shared.clone())?;
    eprintln!("appscoped is running");

    let mut sampler = Sampler::new(desktop_dirs(args.uid));
    let mut files = Tracing::default();
    let mut pending = Usage::default();
    let mut saved = Instant::now();
    loop {
        let started = Instant::now();
        let (snapshot, usage) = sampler.sample(kernel.as_ref().map(|k| k as &dyn KernelCounters));
        merge(&mut pending, usage);
        files.update(&shared, &snapshot, kernel.is_some());
        let body = protocol::encode(&Response::Snapshot(Box::new(snapshot)))?;
        let stop = {
            let mut state = shared.state();
            state.snapshot = Some(Arc::new(body));
            state.stop
        };
        if stop || saved.elapsed() >= SAVE_EVERY {
            let mut history = shared.history.lock().expect("a thread panicked");
            // Keep running, and keep the numbers, when the disk is full for example.
            match history.add(server::unix_time(), &pending) {
                Ok(()) => pending = Usage::default(),
                Err(e) => eprintln!("cannot save the history: {e:#}"),
            }
            saved = Instant::now();
        }
        if stop {
            eprintln!("appscoped stopped");
            return Ok(());
        }
        let watched = |s: &State| s.asked_at.is_some_and(|t| t.elapsed() < WATCHED_FOR);
        if watched(&shared.state()) {
            shared.wait(started + BUSY, |s| s.stop);
        } else {
            shared.wait(started + QUIET, |s| {
                s.stop || (watched(s) && started.elapsed() >= Duration::from_millis(300))
            });
        }
    }
}

fn desktop_dirs(uid: Option<u32>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        "/usr/local/share/applications",
        "/usr/share/applications",
        "/var/lib/snapd/desktop/applications",
        "/var/lib/flatpak/exports/share/applications",
    ]
    .map(Into::into)
    .into();
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let home = passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.get(2)?.parse::<u32>().ok() == uid).then(|| f.get(5).map(PathBuf::from))?
    });
    if let Some(home) = home {
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    dirs
}

fn stop_on_signal(shared: Arc<Shared>) -> Result<()> {
    let flag = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        // A second signal stops at once, should the first get stuck.
        signal_hook::flag::register_conditional_shutdown(signal, 1, flag.clone())?;
        signal_hook::flag::register(signal, flag.clone())?;
    }
    std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
        }
        shared.state().stop = true;
        shared.wake();
    });
    Ok(())
}

fn merge(into: &mut Usage, from: Usage) {
    for (app, secs) in from.cpu_secs {
        *into.cpu_secs.entry(app).or_default() += secs;
    }
    for (app, disk) in from.disk {
        *into.disk.entry(app).or_default() += disk;
    }
    for (key, traffic) in from.net {
        *into.net.entry(key).or_default() += traffic;
    }
}

/// The file hooks stay loaded while the user goes from app to app.
#[derive(Default)]
struct Tracing {
    trace: Option<FileTrace>,
    app: Option<AppId>,
    unused_since: Option<Instant>,
}

impl Tracing {
    fn update(&mut self, shared: &Shared, snapshot: &Snapshot, kernel: bool) {
        let wanted = {
            let mut state = shared.state();
            state.files_wanted.take_if(|(_, at)| at.elapsed() > WATCHED_FOR);
            state.files_wanted.as_ref().map(|(app, _)| app.clone())
        };
        let Some(app) = wanted else {
            self.rest();
            shared.state().files = None;
            return;
        };
        let result = self.read(&app, snapshot, kernel).map_err(|e| {
            // Start over next time.
            self.trace = None;
            format!("{e:#}")
        });
        shared.state().files = Some((app, result));
    }

    fn read(&mut self, app: &AppId, snapshot: &Snapshot, kernel: bool) -> Result<Vec<FileUse>> {
        if !kernel {
            bail!("file tracing needs the kernel hooks");
        }
        self.unused_since = None;
        if self.trace.is_none() {
            self.trace = Some(FileTrace::attach()?);
        }
        let trace = self.trace.as_mut().expect("set above");
        if self.app.as_ref() != Some(app) {
            trace.forget();
            self.app = Some(app.clone());
        }
        trace.watch(snapshot.apps.iter().find(|a| a.id == *app))?;
        Ok(trace.read())
    }

    /// Follows nothing, and later takes the hooks out of the kernel.
    fn rest(&mut self) {
        let Some(trace) = &mut self.trace else {
            return;
        };
        if self.app.take().is_some() {
            trace.forget();
        }
        if self.unused_since.get_or_insert_with(Instant::now).elapsed() >= UNLOAD_AFTER {
            self.trace = None;
            self.unused_since = None;
        }
    }
}
