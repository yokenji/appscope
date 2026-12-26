//! AppScope: what every application on this PC or a server is doing.

mod alerts;
mod app;
mod ask;
mod config;
mod demo;
mod files;
mod format;
mod gpu;
mod kill;
mod logs;
mod remote;
mod search;
mod sort;
mod source;
mod space;
mod theme;
mod tree;
mod ui;
mod watch;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Result, bail};
use app::{App, Effect};
use appscope_common::protocol;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind};
use ratatui::crossterm::execute;

const USAGE: &str = "AppScope shows what every application on this PC is doing.

Usage: appscope [--ssh SERVER [--port N] [--key FILE] [--sudo [--udp]]] [--demo]
                [--socket PATH]
       appscope --alerts

  --ssh SERVER    watch a Linux server; nothing is installed there
  --port N        its SSH port, when that is not in your SSH config
  --key FILE      the SSH key to use, when that is not in your SSH config
  --sudo          see the apps of all users there, with sudo on the server
  --udp           also count UDP there, with a small program in its kernel
  --demo          show made-up data
  --socket PATH   use a service at another place
  --alerts        no screen, only notifications; the key a turns this on
                  in the background
Press ? inside the program for all keys.";

fn main() -> ExitCode {
    // Started by ssh, only to ask something on the screen of the real one.
    if let Some(socket) = std::env::var_os(ask::SOCKET) {
        let text: Vec<String> = std::env::args().skip(1).collect();
        return ask::for_ssh(&socket, &text.join(" "));
    }
    match start() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn start() -> Result<()> {
    let mut socket = PathBuf::from(protocol::SOCKET);
    let mut demo = false;
    let mut alerts = false;
    let (mut host, mut port, mut key) = (None, String::new(), String::new());
    let mut rights = remote::Rights::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.len()) {
            ("--demo", _) => demo = true,
            ("--alerts", _) => alerts = true,
            ("--socket", 1..) => socket = args.next().unwrap_or_default().into(),
            ("--ssh", 1..) => host = args.next(),
            ("--sudo", _) => rights.sudo = true,
            ("--udp", _) => rights.udp = true,
            ("--port", 1..) => port = args.next().unwrap_or_default(),
            ("--key", 1..) => key = args.next().unwrap_or_default(),
            ("-h" | "--help", _) => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => bail!("unknown option {arg}\n\n{USAGE}"),
        }
    }
    if host.is_none() && (rights != remote::Rights::default() || !port.is_empty() || !key.is_empty()) {
        bail!("--port, --key, --sudo and --udp belong to --ssh\n\n{USAGE}");
    }
    let config = config::path();
    if alerts {
        return watch::run(&socket, config.as_deref());
    }
    let theme = config
        .as_deref()
        .map_or(theme::ThemeName::ModernDark, config::load);
    let start = Start { socket, demo, config };
    let server = match host {
        Some(host) => {
            let server = remote::Server::new(&host, &port, &key)?;
            if rights.udp && !rights.sudo && !server.root_login() {
                bail!("--udp needs --sudo");
            }
            Some(remote::Server { rights, ..server })
        }
        None => None,
    };
    let mut terminal = open();
    let result = run(&mut terminal, &start, theme, server);
    close();
    result
}

/// What is needed to look at this PC or a server.
struct Start {
    socket: PathBuf,
    demo: bool,
    config: Option<PathBuf>,
}

/// One machine that is being watched.
struct Session {
    app: App,
    commands: mpsc::Sender<source::Command>,
    updates: mpsc::Receiver<source::Update>,
}

impl Start {
    fn this_pc(&self, theme: theme::ThemeName) -> Session {
        let (commands, command_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        if self.demo {
            source::start_demo(command_rx, update_tx);
        } else {
            source::start(self.socket.clone(), command_rx, update_tx);
        }
        let mut app = App::new(theme);
        app.servers = self.servers();
        self.alerts(&mut app);
        Session {
            app,
            commands,
            updates,
        }
    }

    fn server(&self, server: &remote::Server, link: remote::Link, theme: theme::ThemeName) -> Session {
        if let Some(path) = &self.config {
            // Not being able to remember it is no reason to stop.
            let _ = config::remember(path, server);
        }
        let (commands, command_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        source::start_remote(server.clone(), link, command_rx, update_tx);
        let mut app = App::new(theme);
        app.watch_server(server.clone());
        app.servers = self.servers();
        self.alerts(&mut app);
        Session {
            app,
            commands,
            updates,
        }
    }

    fn alerts(&self, app: &mut App) {
        app.limits = self
            .config
            .as_deref()
            .and_then(config::limits)
            .unwrap_or_default();
        app.told_path = alerts::Told::path().filter(|_| !self.demo);
    }

    /// Servers used before, and then the others from the SSH config.
    fn servers(&self) -> Vec<(remote::Server, bool)> {
        let used = self.config.as_deref().map(config::servers).unwrap_or_default();
        let mut out: Vec<_> = used.into_iter().map(|s| (s, true)).collect();
        for host in remote::from_ssh_config() {
            if !out.iter().any(|(s, _)| s.host == host)
                && let Ok(s) = remote::Server::new(&host, "", "")
            {
                out.push((s, false));
            }
        }
        out
    }
}

/// The new screen is empty, so everything is drawn again.
fn open() -> DefaultTerminal {
    let terminal = ratatui::init();
    // Without a mouse everything still works.
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    terminal
}

fn close() {
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
}

/// What happened to a connection in the making. True when it is no longer needed.
fn follow(c: &mut remote::Connecting, session: &mut Session, start: &Start, changed: &mut bool) -> bool {
    let name = c.server.label();
    for event in c.events.try_iter() {
        *changed = true;
        match event {
            ask::Event::Said(text) => session.app.ssh_said(text),
            ask::Event::Ask(question, reply) => {
                c.reply = Some(reply);
                session.app.ssh_asks(name.clone(), question);
            }
        }
    }
    match c.done.try_recv() {
        Err(_) => return false,
        Ok(Ok(link)) => *session = start.server(&c.server, link, session.app.theme_name),
        Ok(Err(e)) => {
            let title = format!("Not connected to {name}");
            session.app.message(title, format!("{e:#}"));
        }
    }
    *changed = true;
    true
}

fn run(
    terminal: &mut DefaultTerminal,
    start: &Start,
    theme: theme::ThemeName,
    server: Option<remote::Server>,
) -> Result<()> {
    let mut session = start.this_pc(theme);
    let mut connecting = None;
    if let Some(server) = server {
        session.app.connecting(server.label());
        connecting = Some(remote::begin(server));
    }
    let mut changed = true;
    loop {
        if let Some(c) = &mut connecting
            && follow(c, &mut session, start, &mut changed)
        {
            connecting = None;
        }
        if let Some(why) = session.app.ended.take() {
            // Back to this PC, with the server one key away.
            let previous = session.app.server.take();
            let name = previous.as_ref().map(remote::Server::label).unwrap_or_default();
            session = start.this_pc(session.app.theme_name);
            session.app.previous = previous;
            let title = format!("Disconnected from {name}");
            let text = format!("The connection was lost: {why}. Press c to connect again.");
            session.app.message(title, text);
            changed = true;
        }
        let Session {
            app,
            commands,
            updates,
        } = &mut session;
        for update in updates.try_iter() {
            app.update(update);
            changed = true;
        }
        changed |= app.tick();
        for command in app.take_commands() {
            commands.send(command)?;
        }
        if std::mem::take(&mut app.save_theme)
            && let Some(path) = &start.config
            && let Err(e) = config::save(path, app.theme_name)
        {
            app.failed(format!("Could not save the theme: {e}"));
        }
        if std::mem::take(&mut app.save_limits)
            && let Some(path) = &start.config
            && let Err(e) = config::save_limits(path, &app.limits)
        {
            app.failed(format!("Could not save the limits: {e}"));
        }
        if std::mem::take(&mut changed) {
            terminal.draw(|f| ui::draw(f, app))?;
        }
        let mut wait = Duration::from_millis(100);
        // Handle everything that is waiting before drawing once.
        while event::poll(wait)? {
            wait = Duration::ZERO;
            changed = true;
            let effect = match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => app.key(key),
                Event::Mouse(mouse) => app.mouse(mouse),
                _ => Effect::None,
            };
            match effect {
                Effect::None => {}
                Effect::Quit => return Ok(()),
                Effect::Connect(Some(server)) => {
                    app.connecting(server.label());
                    connecting = Some(remote::begin(server));
                }
                Effect::Connect(None) => {
                    if app.server.is_some() {
                        let previous = app.server.take();
                        session = start.this_pc(app.theme_name);
                        session.app.previous = previous;
                        // The rest of the keys were not meant for the new screen.
                        break;
                    }
                }
                Effect::ShowAlerts => app.show_alerts(watch::is_on()),
                Effect::SwitchAlerts(on) => {
                    if let Err(e) = watch::switch(on) {
                        app.failed(format!("Alerts are not changed: {e:#}"));
                    }
                    app.show_alerts(watch::is_on());
                }
                Effect::TestAlert => {
                    let text = "This is how AppScope tells you about a problem.";
                    match watch::notify("Alerts work", text) {
                        Ok(()) => app.done("Sent: you should see it on your desktop now".into()),
                        Err(e) => app.failed(format!("{e:#}")),
                    }
                }
                Effect::Answer(answer) => {
                    if let Some(c) = &mut connecting {
                        app.connecting(c.server.label());
                        if let Some(reply) = c.reply.take() {
                            // Fails when ssh gave up waiting; that is told then.
                            let _ = reply.send(answer);
                        }
                    }
                }
                Effect::CancelConnecting => {
                    connecting = None;
                    app.failed("Cancelled".into());
                }
                Effect::Sudo(action) => {
                    close();
                    println!("AppScope needs your password for this:");
                    let allowed = kill::ask_password();
                    *terminal = open();
                    match allowed {
                        Ok(()) => app.start_kill(action),
                        Err(e) => app.failed(format!("Nothing was done: {e}")),
                    }
                }
            }
        }
    }
}
