//! Runs on a server for as long as someone watches it over SSH. Its file is
//! removed as soon as it has started, and it opens no port. It changes nothing,
//! except for a service or container that its user chose to stop or restart.

mod bpf;
mod files;
mod udp;
mod usage;

use std::io::{self, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{fs, process, thread};

use appscope_collector::files::Tracing;
use appscope_collector::sampler::Sampler;
use appscope_collector::sockets::Sockets;
use appscope_collector::{logs, manage, names};
use appscope_common::Snapshot;
use appscope_common::protocol::{self, READY, Request, Response};
use appscope_common::usage::Progress;

use crate::files::FileHooks;
use crate::udp::{Counters, Udp};
use crate::usage::Readers;

/// The screen asks every second. Without questions the connection is dead, even
/// when the server has not noticed that yet.
const ALONE: Duration = Duration::from_secs(60);
const AT_MOST_EVERY: Duration = Duration::from_millis(500);
const MAX_REQUEST: u32 = 64 << 10;
/// Nobody looks at the log or the files any more.
const IDLE: Duration = Duration::from_secs(5);
/// Less than on a PC, because they are sent every second.
const MAX_FILES: usize = 500;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        // Only proves that this server can run it.
        ["--check"] => {}
        ["--serve", dir, options @ ..] => {
            // A running program does not need its file any more.
            remove(&PathBuf::from(dir));
            let mut job = None;
            // An error means that the other side left.
            let _ = serve(options.contains(&"kernel"), &mut job);
            // What was started must not stay half done.
            if let Some(job) = job {
                let _ = job.join();
            }
        }
        _ => {
            eprintln!("AppScope starts this by itself, see: appscope --ssh");
            process::exit(2);
        }
    }
}

/// Removes our own file and its folder, and nothing else.
fn remove(dir: &std::path::Path) {
    if let Ok(me) = std::env::current_exe()
        && me.parent() == Some(dir)
    {
        let _ = fs::remove_file(me);
        let _ = fs::remove_dir(dir);
    }
}

type Job = JoinHandle<Result<(), String>>;

/// `in_kernel` is whether it may run programs in the kernel, to count what Linux
/// does not: UDP and files.
fn serve(in_kernel: bool, job: &mut Option<Job>) -> io::Result<()> {
    static ASKED: AtomicU64 = AtomicU64::new(0);
    let start = Instant::now();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(5));
            let asked = Duration::from_secs(ASKED.load(Ordering::Relaxed));
            if start.elapsed().saturating_sub(asked) > ALONE {
                process::exit(0);
            }
        }
    });
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = io::stdout().lock();
    writeln!(output, "{READY}")?;
    output.flush()?;

    let mut sampler = Sampler::new(vec![
        "/usr/share/applications".into(),
        "/usr/local/share/applications".into(),
    ]);
    let counters = Counters {
        tcp: Sockets::default(),
        udp: in_kernel.then(Udp::attach),
    };
    let mut last: Option<(Instant, Snapshot)> = None;
    let mut log = logs::Reader::default();
    let mut log_asked = Instant::now();
    let mut files = Tracing::<FileHooks>::default();
    let mut files_asked = Instant::now();
    let mut disks = Readers::default();
    loop {
        let request: Request = protocol::read(&mut input, Some(MAX_REQUEST))?;
        ASKED.store(start.elapsed().as_secs(), Ordering::Relaxed);
        if log_asked.elapsed() > IDLE {
            log.stop();
        }
        if files_asked.elapsed() > IDLE {
            files.rest();
        }
        let answer = match request {
            Request::Hello { .. } => Response::Hello {
                version: protocol::VERSION,
            },
            Request::Snapshot => {
                let snapshot = match last.take() {
                    Some((at, s)) if at.elapsed() < AT_MOST_EVERY => (at, s),
                    _ => (Instant::now(), sampler.sample(Some(&counters)).0),
                };
                last = Some(snapshot.clone());
                Response::Snapshot(Box::new(snapshot.1))
            }
            Request::Users => {
                let me = rustix::process::geteuid().as_raw();
                Response::Users(appscope_collector::users(), me)
            }
            Request::Files { .. } if !in_kernel => Response::Error("that was not chosen".into()),
            Request::Files { app } => {
                files_asked = Instant::now();
                let now = last.as_ref().map(|(_, s)| s);
                match now.map(|s| files.read(&app, s, MAX_FILES)) {
                    Some(Ok(list)) => Response::Files(list),
                    Some(Err(why)) => Response::Error(why),
                    None => Response::Files(Vec::new()),
                }
            }
            Request::Names(addresses) => Response::Names(names::recent(&addresses)),
            Request::Usage(mount) => {
                // Only what is on screen as a disk of this server.
                let known = last.as_ref().is_some_and(|(_, s)| {
                    let mut all = s.system.filesystems.iter();
                    all.any(|f| f.mount == mount)
                });
                Response::Usage(if known {
                    disks.ask(&mount)
                } else {
                    Progress::Failed
                })
            }
            Request::FindLogs(target) => {
                let open = logs::open_logs(&target.pids);
                Response::Logs(logs::find(&target, open))
            }
            Request::ReadLog { source, round } => {
                log_asked = Instant::now();
                Response::Log(log.read(&source, round))
            }
            Request::Manage(_) if job.as_ref().is_some_and(|j| !j.is_finished()) => {
                Response::Error("something else is still stopping or restarting".into())
            }
            Request::Manage(order) => {
                *job = Some(thread::spawn(move || manage::run(&order)));
                Response::Managed(None)
            }
            Request::Managed => Response::Managed(match job.take_if(|j| j.is_finished()) {
                Some(done) => Some(done.join().unwrap_or_else(|_| Err("the helper failed".into()))),
                None if job.is_some() => None,
                None => Some(Err("nothing was asked".into())),
            }),
            _ => Response::Error("not available for a server".into()),
        };
        protocol::write(&mut output, &answer)?;
    }
}
