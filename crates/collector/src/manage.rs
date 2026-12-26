//! Stops and restarts a service or container on a server, when its user asks
//! for that.

use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;
use std::{fs, thread};

use appscope_common::Unit;
use appscope_common::manage::{Order, keeps_reachable};

use crate::containers;

/// How long something must keep running before it counts as started.
const SETTLE: Duration = Duration::from_millis(1500);
const FAILED_AGAIN: &str = "it started, but stopped again; its logs may say why";
pub const NEEDS_SUDO: &str = "connect with sudo for this";

/// Returns when it is done, which can take minutes.
pub fn run(order: &Order) -> Result<(), String> {
    let verb = if order.restart { "restart" } else { "stop" };
    match &order.unit {
        Unit::Container(id) => {
            containers::manage(id, verb).map_err(|e| e.to_string())?;
            if order.restart {
                thread::sleep(SETTLE);
                if containers::failed(id) {
                    return Err(FAILED_AGAIN.into());
                }
            }
            Ok(())
        }
        Unit::System(name) => systemd(name, order, || {
            root().then(systemctl).ok_or_else(|| NEEDS_SUDO.to_owned())
        }),
        Unit::User(name) => systemd(name, order, || of_user(order.uid)),
    }
}

fn root() -> bool {
    rustix::process::geteuid().is_root()
}

fn systemctl() -> Command {
    let mut c = Command::new("systemctl");
    // Our own input and output are the connection to the screen.
    c.stdin(Stdio::null()).arg("--no-ask-password");
    c
}

/// Speaks to the services of one user, as that user.
fn of_user(uid: u32) -> Result<Command, String> {
    let dir = format!("/run/user/{uid}");
    let mut c = systemctl();
    if rustix::process::geteuid().as_raw() != uid {
        if !root() {
            return Err(NEEDS_SUDO.into());
        }
        let gid = fs::metadata(&dir)
            .map_err(|_| "its user is not logged in".to_owned())?
            .gid();
        // This also drops the groups of root.
        c.uid(uid).gid(gid);
    }
    c.env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("XDG_RUNTIME_DIR", dir)
        .arg("--user");
    Ok(c)
}

fn systemd(name: &str, order: &Order, command: impl Fn() -> Result<Command, String>) -> Result<(), String> {
    if !name.ends_with(".service") || name.contains('/') {
        return Err("it has an unknown name".into());
    }
    if keeps_reachable(name) {
        return Err("without it you could lose the way into the server".into());
    }
    let verb = if order.restart { "restart" } else { "stop" };
    output(command()?.args([verb, "--", name]))?;
    if order.restart {
        thread::sleep(SETTLE);
        let state = output(command()?.args(["show", "--property=ActiveState,SubState", "--", name]))?;
        if gave_up(&state) {
            return Err(FAILED_AGAIN.into());
        }
    }
    Ok(())
}

/// A service that ends well after its work is no failure.
fn gave_up(state: &str) -> bool {
    state
        .lines()
        .any(|l| l == "ActiveState=failed" || l.starts_with("SubState=auto-restart"))
}

fn output(command: &mut Command) -> Result<String, String> {
    let out = command
        .output()
        .map_err(|e| format!("cannot run systemctl: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    Err(text
        .lines()
        .next()
        .unwrap_or("it failed without a message")
        .to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_before_doing_anything() {
        let order = |unit| Order {
            unit,
            uid: 0,
            restart: true,
        };
        let run = |name: &str| run(&order(Unit::System(name.into()))).unwrap_err();
        assert!(run("ssh.service").contains("lose the way"));
        assert!(run("sshd@3.service").contains("lose the way"));
        assert!(run("../x.service").contains("unknown name"));
        assert!(run("reboot.target").contains("unknown name"));
        let odd = Unit::Container("../../images".into());
        assert!(super::run(&order(odd)).unwrap_err().contains("unknown name"));
    }

    #[test]
    fn knows_what_did_not_stay_up() {
        assert!(gave_up("ActiveState=failed\nSubState=failed\n"));
        assert!(gave_up("ActiveState=activating\nSubState=auto-restart\n"));
        assert!(!gave_up("ActiveState=active\nSubState=running\n"));
        assert!(!gave_up("ActiveState=inactive\nSubState=dead\n"));
    }
}
