//! Answers the UI on a local socket. Read-only: no request changes the PC.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use appscope_collector::{logs, names};
use appscope_common::AppId;
use appscope_common::protocol::{self, FileUse, Request, Response};

use crate::history::History;

const MAX_CLIENTS: usize = 8;
const MAX_REQUEST: u32 = 64 << 10;

#[derive(Default)]
pub struct State {
    /// The latest snapshot, already encoded as a response.
    pub snapshot: Option<Arc<Vec<u8>>>,
    pub asked_at: Option<Instant>,
    pub files_wanted: Option<(AppId, Instant)>,
    pub files: Option<(AppId, Result<Vec<FileUse>, String>)>,
    pub stop: bool,
}

pub struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    pub history: Mutex<History>,
}

impl Shared {
    pub fn new(history: History) -> Self {
        Self {
            state: Mutex::default(),
            wake: Condvar::new(),
            history: Mutex::new(history),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("a thread panicked")
    }

    pub fn wake(&self) {
        self.wake.notify_all();
    }

    /// Waits until `until`, or until `early` says there is something to do.
    pub fn wait(&self, until: Instant, early: impl Fn(&State) -> bool) {
        let mut state = self.state();
        while !early(&state) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = self.wake.wait_timeout(state, left).expect("a thread panicked").0;
        }
    }
}

pub fn unix_time() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Serves in the background. Only root and `uid` are answered.
pub fn start(shared: Arc<Shared>, socket: &Path, uid: u32) -> Result<()> {
    match fs::remove_file(socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(e).context("cannot remove the old socket");
        }
        _ => {}
    }
    let listener = UnixListener::bind(socket).with_context(|| format!("cannot open {}", socket.display()))?;
    // Anyone may connect, but the kernel tells us who it is and we check that.
    fs::set_permissions(socket, fs::Permissions::from_mode(0o666))?;
    let clients = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                thread::sleep(Duration::from_millis(100));
                continue;
            };
            let allowed = rustix::net::sockopt::socket_peercred(&stream)
                .is_ok_and(|c| c.uid.as_raw() == uid || c.uid.is_root());
            if !allowed || clients.load(Ordering::Relaxed) >= MAX_CLIENTS {
                continue;
            }
            clients.fetch_add(1, Ordering::Relaxed);
            let (shared, clients) = (shared.clone(), clients.clone());
            thread::spawn(move || {
                // An error here means the client left.
                let _ = serve(&shared, stream);
                clients.fetch_sub(1, Ordering::Relaxed);
            });
        }
    });
    Ok(())
}

fn serve(shared: &Shared, mut stream: UnixStream) -> io::Result<()> {
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let hello: Request = protocol::read(&mut stream, Some(MAX_REQUEST))?;
    protocol::write(
        &mut stream,
        &Response::Hello {
            version: protocol::VERSION,
        },
    )?;
    if hello
        != (Request::Hello {
            version: protocol::VERSION,
        })
    {
        return Ok(());
    }
    loop {
        let request = protocol::read(&mut stream, Some(MAX_REQUEST))?;
        if matches!(request, Request::Snapshot | Request::Latest) {
            let watching = request == Request::Snapshot;
            let body = {
                let mut state = shared.state();
                if watching {
                    state.asked_at = Some(Instant::now());
                }
                state.snapshot.clone()
            };
            if watching {
                shared.wake();
            }
            match body {
                Some(body) => protocol::write_raw(&mut stream, &body)?,
                None => protocol::write(&mut stream, &Response::Error("starting".into()))?,
            }
            continue;
        }
        protocol::write(&mut stream, &answer(shared, request))?;
    }
}

fn answer(shared: &Shared, request: Request) -> Response {
    let history = || shared.history.lock().expect("a thread panicked");
    let result = match request {
        Request::Hello { .. }
        | Request::Snapshot
        | Request::Latest
        | Request::Users
        | Request::FindLogs(_)
        | Request::Manage(_)
        | Request::Managed
        | Request::Usage(_)
        | Request::ReadLog { .. } => {
            return Response::Error("unexpected request".into());
        }
        Request::Names(addresses) => return Response::Names(names::recent(&addresses)),
        // Only the names: the user reads the files with their own rights.
        Request::OpenLogs { pids } => return Response::OpenLogs(logs::open_logs(&pids)),
        Request::History { since } => history().totals(unix_time(), since).map(Response::History),
        Request::AppHistory { app, since, points } => history()
            .app(unix_time(), &app, since.max(0), points)
            .map(|(step_secs, points)| Response::AppHistory { step_secs, points }),
        Request::Files { app } => {
            let mut state = shared.state();
            state.files_wanted = Some((app.clone(), Instant::now()));
            return match &state.files {
                Some((a, Ok(files))) if *a == app => Response::Files(files.clone()),
                Some((a, Err(e))) if *a == app => Response::Error(e.clone()),
                _ => Response::Files(Vec::new()),
            };
        }
    };
    result.unwrap_or_else(|e| Response::Error(format!("{e:#}")))
}
