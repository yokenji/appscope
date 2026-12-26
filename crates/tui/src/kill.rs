//! Stopping things, always after the user confirmed it.

use std::fs;
use std::io;
use std::process::Command;

use anyhow::{Context, Result, bail};
use appscope_collector::process;
use appscope_common::{App, AppKind, Proc, Unit};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub pid: u32,
    pub start_ticks: u64,
    pub uid: u32,
}

impl From<&Proc> for Target {
    fn from(p: &Proc) -> Self {
        Self {
            pid: p.pid,
            start_ticks: p.start_ticks,
            uid: p.uid,
        }
    }
}

impl Target {
    /// Still the same process, and not merely one that got the same number.
    pub fn alive(self) -> bool {
        process::stat(self.pid).is_some_and(|s| s.start_ticks == self.start_ticks && s.state != 'Z')
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Signal { targets: Vec<Target>, force: bool },
    StopUnit(Unit),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub label: String,
    pub action: Action,
}

pub fn choices(app: &App, process: Option<&Proc>) -> Vec<Choice> {
    let mut out = Vec::new();
    if app.id.kind == AppKind::Kernel {
        return out;
    }
    let signal = |targets| Action::Signal {
        targets,
        force: false,
    };
    if let Some(p) = process {
        out.push(Choice {
            label: format!("Stop only process {} ({})", p.pid, p.name),
            action: signal(vec![p.into()]),
        });
    }
    if let Some(unit) = &app.unit {
        let what = match unit {
            Unit::Container(_) => "container",
            _ => "service",
        };
        out.push(Choice {
            label: format!("Stop the {what} properly"),
            action: Action::StopUnit(unit.clone()),
        });
    }
    let all: Vec<Target> = app.processes.iter().map(Into::into).collect();
    if !all.is_empty() && !(process.is_some() && all.len() == 1) {
        let label = match all.len() {
            1 => "Stop its process".to_owned(),
            n => format!("Stop all {n} processes"),
        };
        out.push(Choice {
            label,
            action: signal(all),
        });
    }
    out
}

/// A reason to think twice.
pub fn warning(app: &App) -> Option<&'static str> {
    let id = app.id.id.as_str();
    let desktop = [
        "kwin",
        "plasma-",
        "sddm",
        "dbus",
        "systemd-logind",
        "startplasma",
        "Xorg",
        "gnome-shell",
    ];
    if desktop.iter().any(|d| id.contains(d)) || app.processes.iter().any(|p| p.pid == 1) {
        return Some("This is part of your desktop session: you may lose unsaved work.");
    }
    if id == "NetworkManager" || id == "wpa_supplicant" {
        return Some("This will disconnect your network.");
    }
    if id == "docker" || id == "containerd" {
        return Some("This stops or disrupts all your containers.");
    }
    if app.processes.iter().any(|p| p.pid == std::process::id()) {
        return Some("AppScope itself is part of this app.");
    }
    None
}

impl Action {
    /// Whether it needs the terminal for sudo's password question.
    pub fn needs_sudo(&self) -> bool {
        let me = rustix::process::geteuid().as_raw();
        match self {
            _ if me == 0 => false,
            Self::Signal { targets, .. } => targets.iter().any(|t| t.uid != me),
            Self::StopUnit(unit) => matches!(unit, Unit::System(_)),
        }
    }

    pub fn run(&self) -> Result<()> {
        match self {
            Self::Signal { targets, force } => signal_all(targets, *force),
            Self::StopUnit(Unit::Container(id)) => quiet(Command::new("docker").args(["stop", "--", id])),
            Self::StopUnit(Unit::User(name)) => {
                quiet(Command::new("systemctl").args(["--user", "stop", "--", name]))
            }
            Self::StopUnit(Unit::System(name)) => {
                let mut c = Command::new(if self.needs_sudo() { "sudo" } else { "systemctl" });
                if self.needs_sudo() {
                    c.args(["-n", "systemctl"]);
                }
                quiet(c.args(["stop", "--", name]))
            }
        }
    }
}

/// Asks for the password now, so the time spent typing cannot make a PID stale.
pub fn ask_password() -> Result<()> {
    let ok = Command::new("sudo")
        .arg("-v")
        .status()
        .context("cannot run sudo")?
        .success();
    if ok { Ok(()) } else { bail!("sudo was not allowed") }
}

fn quiet(command: &mut Command) -> Result<()> {
    let out = command
        .output()
        .with_context(|| format!("cannot run {:?}", command.get_program()))?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    bail!("{}", text.lines().next().unwrap_or("it failed without a message"))
}

fn signal_all(targets: &[Target], force: bool) -> Result<()> {
    let me = rustix::process::geteuid().as_raw();
    let own_pid = std::process::id();
    let (mine, others): (Vec<Target>, Vec<Target>) = targets
        .iter()
        .filter(|t| t.pid != own_pid)
        .partition(|t| me == 0 || t.uid == me);
    let mut failed = None;
    for t in mine {
        if let Err(e) = signal_one(t, force) {
            failed = Some(anyhow::Error::from(e).context(format!("process {}", t.pid)));
        }
    }
    let others: Vec<String> = others
        .into_iter()
        .filter(|t| t.alive())
        .map(|t| t.pid.to_string())
        .collect();
    if !others.is_empty() {
        let flag = if force { "-KILL" } else { "-TERM" };
        quiet(Command::new("sudo").args(["-n", "kill", flag, "--"]).args(others))?;
    }
    failed.map_or(Ok(()), Err)
}

/// Holds on to the process before checking it, so a reused PID is never hit.
fn signal_one(t: Target, force: bool) -> io::Result<()> {
    let Some(pid) = i32::try_from(t.pid).ok().and_then(Pid::from_raw) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let handle = match pidfd_open(pid, PidfdFlags::empty()) {
        Err(rustix::io::Errno::SRCH) => return Ok(()),
        other => other?,
    };
    if !t.alive() {
        return Ok(());
    }
    match pidfd_send_signal(&handle, if force { Signal::KILL } else { Signal::TERM }) {
        Err(rustix::io::Errno::SRCH) => Ok(()),
        other => Ok(other?),
    }
}

/// User names from `/etc/passwd`.
pub fn users() -> std::collections::HashMap<u32, String> {
    let text = fs::read_to_string("/etc/passwd").unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let name = f.next()?;
            Some((f.nth(1)?.parse().ok()?, name.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::process::Child;

    use super::*;
    use crate::demo;

    fn sleeper(command: &str) -> (Child, Target) {
        let child = Command::new("sh").args(["-c", command]).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(150));
        let stat = process::stat(child.id()).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        (
            child,
            Target {
                pid: stat.pid,
                start_ticks: stat.start_ticks,
                uid,
            },
        )
    }

    #[test]
    fn stops_only_the_exact_process() {
        let (mut child, target) = sleeper("exec sleep 30");
        let reused = Target {
            start_ticks: target.start_ticks + 1,
            ..target
        };
        Action::Signal {
            targets: vec![reused],
            force: true,
        }
        .run()
        .unwrap();
        assert!(target.alive() && !reused.alive());
        Action::Signal {
            targets: vec![target],
            force: false,
        }
        .run()
        .unwrap();
        child.wait().unwrap();
        assert!(!target.alive());
        // Already gone is not an error.
        Action::Signal {
            targets: vec![target],
            force: false,
        }
        .run()
        .unwrap();
    }

    #[test]
    fn force_works_when_asking_nicely_does_not() {
        let (mut child, target) = sleeper("trap '' TERM; while :; do sleep 0.05; done");
        Action::Signal {
            targets: vec![target],
            force: false,
        }
        .run()
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(target.alive());
        Action::Signal {
            targets: vec![target],
            force: true,
        }
        .run()
        .unwrap();
        child.wait().unwrap();
        assert!(!target.alive());
    }

    #[test]
    fn offers_the_proper_way_first() {
        let snap = demo::snapshot(0);
        let app = |id: &str| snap.apps.iter().find(|a| a.id.id == id).unwrap();
        let db = choices(app("shop-postgres-1"), None);
        assert!(matches!(db[0].action, Action::StopUnit(Unit::Container(_))));
        assert_eq!(db[1].label, "Stop all 3 processes");
        assert!(choices(app("Linux kernel"), None).is_empty());
        let chrome = app("Google Chrome");
        assert_eq!(choices(chrome, chrome.processes.first()).len(), 2);
    }
}
