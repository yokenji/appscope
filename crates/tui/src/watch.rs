//! The background program: `appscope --alerts`. It runs as the user, asks the
//! service for its latest measurement and shows desktop notifications.

use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use appscope_common::protocol::{Request, Response};

use crate::alerts::{Alert, Engine, Limits, Rule, Told};
use crate::app::today;
use crate::config;
use crate::guard::Guard;
use crate::source::Client;

/// As often as the service measures when nobody looks at the screen.
const EVERY: Duration = Duration::from_secs(10);
/// The service adds to its totals once a minute.
const TOTALS_EVERY: Duration = Duration::from_secs(60);
/// The desktop may still be starting. Later the news is old.
const TRY_FOR: i64 = 600;
const UNIT: &str = "appscope-alerts.service";

/// Runs until this program is replaced by a newer one; systemd then starts that.
pub fn run(socket: &Path, config: Option<&Path>) -> Result<()> {
    let path = Told::path().context("XDG_RUNTIME_DIR is not set")?;
    let start = Instant::now();
    let mut engine = Engine::new(Told::read(&path));
    let mut limits = Limits::default();
    let mut client = None;
    let mut totals_at: Option<Instant> = None;
    let mut waiting: Vec<Alert> = Vec::new();
    let mut guard = Guard::new();
    while !replaced() {
        if let Some((new, page)) = config.and_then(config::watched) {
            guard.follow(if new.servers { &page } else { &[] });
            limits = new;
        }
        let before = engine.told.clone();
        let now = jiff::Timestamp::now().as_second();
        let servers = guard.look(start.elapsed());
        waiting.extend(engine.look_at_servers(&limits, start.elapsed(), now, &servers));
        engine.told.servers = guard.notes();
        let mut round = |again: bool| -> Result<()> {
            if again {
                client = None;
            }
            let c = match &mut client {
                Some(c) => c,
                None => client.insert(Client::connect(socket)?),
            };
            let Response::Snapshot(s) = c.ask(&Request::Latest)? else {
                // It has only just started.
                return Ok(());
            };
            let mut today_now = None;
            if limits.get(Rule::Internet) > 0 && totals_at.is_none_or(|t| t.elapsed() >= TOTALS_EVERY) {
                totals_at = Some(Instant::now());
                if let Response::History(t) = c.ask(&Request::History { since: today() })? {
                    today_now = Some(t);
                }
            }
            let unix = jiff::Timestamp::now().as_second();
            waiting.extend(engine.look(&limits, start.elapsed(), unix, &s, today_now.as_deref()));
            Ok(())
        };
        let mut result = round(false);
        if result.is_err() {
            // The service may have started again; if not, this tells why.
            result = round(true);
        }
        let mut problem = result.err().map(|e| e.to_string());
        let now = jiff::Timestamp::now().as_second();
        waiting.retain(|a| match notify(&a.title, &a.text) {
            Ok(()) => false,
            Err(e) => {
                problem = Some(format!("{e:#}"));
                now - a.at < TRY_FOR
            }
        });
        if problem != before.problem
            && let Some(p) = &problem
        {
            eprintln!("{p}");
        }
        engine.told.problem = problem;
        if engine.told != before {
            engine.told.write(&path).context("cannot save what was told")?;
        }
        thread::sleep(EVERY);
    }
    Ok(())
}

/// Whether install.sh put another version in our place.
fn replaced() -> bool {
    std::fs::read_link("/proc/self/exe").is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)"))
}

/// Shows a notification on the desktop.
pub fn notify(title: &str, text: &str) -> Result<()> {
    const NAME: &str = "org.freedesktop.Notifications";
    // The text may have markup, so an app name could otherwise add some.
    let text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    // Everything after `--` is text, whatever it starts with.
    let mut busctl = Command::new("busctl");
    busctl.args(["--user", "--quiet", "--timeout=5", "call", "--", NAME]);
    busctl.args(["/org/freedesktop/Notifications", NAME, "Notify", "susssasa{sv}i"]);
    busctl.args(["AppScope", "0", "utilities-system-monitor", title, &text]);
    // No buttons; normal urgency; the desktop decides how long it stays.
    busctl.args(["0", "1", "urgency", "y", "1", "-1"]);
    output(&mut busctl)
        .map(drop)
        .context("cannot show a notification")
}

/// Runs it, and gives what it printed or its last error.
fn output(command: &mut Command) -> Result<String> {
    let out = command
        .stdin(Stdio::null())
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("cannot start {}", command.get_program().display()))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        bail!("{}", said.trim().lines().last().unwrap_or("it failed"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn systemctl(args: &[&str]) -> Result<String> {
    output(Command::new("systemctl").arg("--user").args(args))
}

/// Whether alerts are on, also after the next login.
pub fn is_on() -> bool {
    systemctl(&["is-enabled", UNIT]).is_ok_and(|s| s == "enabled")
}

pub fn switch(on: bool) -> Result<()> {
    if on {
        systemctl(&["daemon-reload"])?;
        if systemctl(&["show", "--property=LoadState", "--value", UNIT])? != "loaded" {
            bail!("run install.sh first");
        }
        systemctl(&["enable", "--now", UNIT])?;
    } else {
        systemctl(&["disable", "--now", UNIT])?;
        if let Some(path) = Told::path() {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}
