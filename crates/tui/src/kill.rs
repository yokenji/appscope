//! Stopping and restarting things, always after the user confirmed it.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use anyhow::{Context, Result, bail};
use appscope_collector::identity::{self, MenuEntry};
use appscope_collector::process;
use appscope_common::manage::{Order, keeps_reachable};
use appscope_common::{App, AppKind, Proc, Unit};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

/// How long an app may take to close before it is started again.
const CLOSING: Duration = Duration::from_secs(15);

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
    Signal {
        targets: Vec<Target>,
        force: bool,
    },
    StopUnit(Unit),
    RestartUnit(Unit),
    /// Close it, and start it again as the menu of the desktop does.
    RestartApp {
        targets: Vec<Target>,
        entry: MenuEntry,
    },
    /// Never on this PC, and only while that server is on screen.
    OnServer {
        server: String,
        order: Order,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub label: String,
    pub action: Action,
}

/// The menu entry of a desktop app of this user, if it can be restarted.
pub fn menu_entry(app: &App) -> Option<MenuEntry> {
    let me = rustix::process::geteuid().as_raw();
    let targets: Vec<Target> = app.processes.iter().map(Into::into).collect();
    let mine = !targets.is_empty() && targets.iter().all(|t| t.uid == me);
    if app.id.kind != AppKind::Desktop || !mine || targets.iter().any(|t| runs_us(t.pid)) {
        return None;
    }
    let cgroups: Vec<String> = targets
        .iter()
        .filter(|t| t.alive())
        .filter_map(|t| fs::read_to_string(format!("/proc/{}/cgroup", t.pid)).ok())
        .filter_map(|text| Some(text.trim().rsplit("::").next()?.to_owned()))
        .collect();
    if cgroups.is_empty() {
        return None;
    }
    identity::menu_entry(&app.id.id, &cgroups, &menu_dirs())
}

/// Whether AppScope runs inside this process, such as its terminal.
fn runs_us(pid: u32) -> bool {
    let mut at = std::process::id();
    while at > 1 {
        if at == pid {
            return true;
        }
        let Some(stat) = process::stat(at) else {
            return false;
        };
        at = stat.ppid;
    }
    false
}

fn menu_dirs() -> Vec<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let home = var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(var("HOME")?).join(".local/share")));
    let system = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home.into_iter()
        .chain(std::env::split_paths(&system))
        .map(|d| d.join("applications"))
        .collect()
}

pub fn choices(app: &App, process: Option<&Proc>, entry: Option<MenuEntry>) -> Vec<Choice> {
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
    let me = rustix::process::geteuid().as_raw();
    // Ours with the same name would be the wrong one.
    let of_other =
        matches!(app.unit, Some(Unit::User(_))) && app.processes.first().is_some_and(|p| p.uid != me);
    if let Some(unit) = app.unit.as_ref().filter(|_| !of_other) {
        let what = match unit {
            Unit::Container(_) => "container",
            _ => "service",
        };
        out.push(Choice {
            label: format!("Stop the {what} properly"),
            action: Action::StopUnit(unit.clone()),
        });
        out.push(Choice {
            label: format!("Restart the {what}"),
            action: Action::RestartUnit(unit.clone()),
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
            action: signal(all.clone()),
        });
    }
    if let Some(entry) = entry {
        out.push(Choice {
            label: "Restart the app".into(),
            action: Action::RestartApp { targets: all, entry },
        });
    }
    out
}

/// What can be done on a server, or why nothing can. `user` gives the name of
/// a user there.
pub fn on_server(
    server: &str,
    app: &App,
    root: bool,
    user: impl Fn(u32) -> String,
) -> Result<Vec<Choice>, String> {
    let id = &app.id.id;
    let Some(unit) = &app.unit else {
        return Err("On a server only services and containers can be stopped".into());
    };
    // The unit is the one of the first process.
    let uid = app.processes.first().map_or(0, |p| p.uid);
    let what = match unit {
        Unit::Container(_) => "container".to_owned(),
        Unit::System(name) | Unit::User(name) => {
            if keeps_reachable(name) {
                return Err(format!(
                    "{id} stays on: without it you could lose the way into the server"
                ));
            }
            // Several users can have a service with the same name.
            match unit {
                Unit::User(_) => format!("service of {}", user(uid)),
                _ => "system service".to_owned(),
            }
        }
    };
    if matches!(unit, Unit::System(_)) && !root {
        return Err(format!("Connect with sudo to stop or restart {id}"));
    }
    let choice = |label, restart| Choice {
        label,
        action: Action::OnServer {
            server: server.to_owned(),
            order: Order {
                unit: unit.clone(),
                uid,
                restart,
            },
        },
    };
    Ok(vec![
        choice(format!("Stop the {what}"), false),
        choice(format!("Restart the {what}"), true),
    ])
}

/// A reason to think twice about it on a server.
pub fn server_warning(app: &App) -> &'static str {
    match app.id.id.as_str() {
        "docker" | "containerd" => {
            "This is on the server, and stops or disrupts all its containers. AppScope cannot start it again."
        }
        _ => "This is on the server, not on this PC. After a stop, AppScope cannot start it again.",
    }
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
    pub fn is_restart(&self) -> bool {
        match self {
            Self::RestartUnit(_) | Self::RestartApp { .. } => true,
            Self::OnServer { order, .. } => order.restart,
            Self::Signal { .. } | Self::StopUnit(_) => false,
        }
    }

    /// Whether it needs the terminal for sudo's password question.
    pub fn needs_sudo(&self) -> bool {
        let me = rustix::process::geteuid().as_raw();
        match self {
            _ if me == 0 => false,
            Self::RestartApp { .. } | Self::OnServer { .. } => false,
            Self::Signal { targets, .. } => targets.iter().any(|t| t.uid != me),
            Self::StopUnit(unit) | Self::RestartUnit(unit) => matches!(unit, Unit::System(_)),
        }
    }

    pub fn run(&self) -> Result<()> {
        match self {
            Self::Signal { targets, force } => signal_all(targets, *force),
            Self::StopUnit(unit) => self.manage(unit, "stop"),
            Self::RestartUnit(unit) => self.manage(unit, "restart"),
            Self::RestartApp { targets, entry } => restart_app(targets, entry),
            Self::OnServer { server, .. } => bail!("{server} is not on screen any more"),
        }
    }

    fn manage(&self, unit: &Unit, verb: &str) -> Result<()> {
        let mut c = match unit {
            Unit::System(_) if self.needs_sudo() => {
                let mut c = Command::new("sudo");
                c.args(["-n", "systemctl"]);
                c
            }
            Unit::System(_) => Command::new("systemctl"),
            Unit::User(_) => {
                let mut c = Command::new("systemctl");
                c.arg("--user");
                c
            }
            Unit::Container(_) => Command::new("docker"),
        };
        let (Unit::System(name) | Unit::User(name) | Unit::Container(name)) = unit;
        quiet(c.args([verb, "--", name]))
    }
}

fn restart_app(targets: &[Target], entry: &MenuEntry) -> Result<()> {
    // First whether it can be started again, because after that it is closed.
    quiet(Command::new("gio").arg("version"))?;
    let env = Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
        .context("cannot run systemctl")?;
    if !String::from_utf8_lossy(&env.stdout).contains("DISPLAY=") {
        bail!("there is no desktop to start it on");
    }
    signal_all(targets, false)?;
    let start = Instant::now();
    while targets.iter().any(|t| t.alive()) {
        if start.elapsed() > CLOSING {
            bail!("it does not close; maybe it asks you something");
        }
        thread::sleep(Duration::from_millis(100));
    }
    // In a unit of its own, named as the desktop does. Started from here it
    // would belong to our terminal, and end together with it.
    let now = jiff::Timestamp::now().as_nanosecond();
    let unit = format!("app-{}@{now:x}.service", identity::escape(&entry.id));
    quiet(
        Command::new("systemd-run")
            .args(["--user", "--quiet", "--slice=app.slice"])
            .args(["--property=ExitType=cgroup", &format!("--unit={unit}")])
            .args(["--", "gio", "launch"])
            .arg(&entry.file),
    )
    .context("it is closed, but did not start again")?;
    thread::sleep(Duration::from_millis(1500));
    let failed = Command::new("systemctl")
        .args(["--user", "--quiet", "is-failed", "--", &unit])
        .status();
    if failed.is_ok_and(|s| s.success()) {
        let _ = quiet(Command::new("systemctl").args(["--user", "reset-failed", "--", &unit]));
        bail!("it is closed, but did not start again");
    }
    Ok(())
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
        let db = choices(app("shop-postgres-1"), None, None);
        assert!(matches!(db[0].action, Action::StopUnit(Unit::Container(_))));
        assert_eq!(db[1].label, "Restart the container");
        assert!(matches!(db[1].action, Action::RestartUnit(Unit::Container(_))));
        assert_eq!(db[2].label, "Stop all 3 processes");
        assert!(choices(app("Linux kernel"), None, None).is_empty());
        let chrome = app("Google Chrome");
        assert_eq!(choices(chrome, chrome.processes.first(), None).len(), 2);
        // The processes of the demo do not exist, so nothing can be started again.
        assert_eq!(menu_entry(chrome), None);
        let entry = MenuEntry {
            id: "google-chrome".into(),
            file: "/usr/share/applications/google-chrome.desktop".into(),
        };
        let all = choices(chrome, None, Some(entry));
        assert_eq!((all.len(), all[1].label.as_str()), (2, "Restart the app"));
        assert!(all[1].action.is_restart() && !all[0].action.is_restart());
    }

    #[test]
    fn the_terminal_around_us_is_recognised() {
        assert!(
            runs_us(std::process::id())
                && runs_us(rustix::process::getppid().unwrap().as_raw_nonzero().get() as u32)
        );
        let (mut child, target) = sleeper("exec sleep 30");
        assert!(!runs_us(target.pid));
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
