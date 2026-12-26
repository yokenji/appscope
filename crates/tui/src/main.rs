//! AppScope: what every application on this PC is doing.

mod app;
mod config;
mod demo;
mod files;
mod format;
mod gpu;
mod kill;
mod search;
mod sort;
mod source;
mod space;
mod theme;
mod tree;
mod ui;

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Result, bail};
use app::{App, Effect};
use appscope_common::protocol;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind};
use ratatui::crossterm::execute;

const USAGE: &str = "AppScope shows what every application on this PC is doing.

Usage: appscope [--demo] [--socket PATH]

  --demo          show made-up data
  --socket PATH   use a service at another place
Press ? inside the program for all keys.";

fn main() -> Result<()> {
    let mut socket = PathBuf::from(protocol::SOCKET);
    let mut demo = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.len()) {
            ("--demo", _) => demo = true,
            ("--socket", 1..) => socket = args.next().unwrap_or_default().into(),
            ("-h" | "--help", _) => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => bail!("unknown option {arg}\n\n{USAGE}"),
        }
    }
    let (commands, command_rx) = mpsc::channel();
    let (update_tx, updates) = mpsc::channel();
    if demo {
        source::start_demo(command_rx, update_tx);
    } else {
        source::start(socket, command_rx, update_tx);
    }
    let config = config::path();
    let theme = config
        .as_deref()
        .map_or(theme::ThemeName::ModernDark, config::load);
    let mut terminal = open();
    let result = run(&mut terminal, App::new(theme), config, &commands, &updates);
    close();
    result
}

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

fn run(
    terminal: &mut DefaultTerminal,
    mut app: App,
    config: Option<PathBuf>,
    commands: &mpsc::Sender<source::Command>,
    updates: &mpsc::Receiver<source::Update>,
) -> Result<()> {
    let mut changed = true;
    loop {
        for update in updates.try_iter() {
            app.update(update);
            changed = true;
        }
        changed |= app.tick();
        for command in app.take_commands() {
            commands.send(command)?;
        }
        if std::mem::take(&mut app.save_theme)
            && let Some(path) = &config
            && let Err(e) = config::save(path, app.theme_name)
        {
            app.failed(format!("Could not save the theme: {e}"));
        }
        if std::mem::take(&mut changed) {
            terminal.draw(|f| ui::draw(f, &mut app))?;
        }
        let mut wait = Duration::from_millis(100);
        // Handle everything that is waiting before drawing once.
        while event::poll(wait)? {
            wait = Duration::ZERO;
            changed = true;
            let effect = match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => app.key(key),
                Event::Mouse(mouse) => {
                    app.mouse(mouse);
                    Effect::None
                }
                _ => Effect::None,
            };
            match effect {
                Effect::None => {}
                Effect::Quit => return Ok(()),
                Effect::Sudo(action) => {
                    close();
                    println!("AppScope needs your password to stop this:");
                    let allowed = kill::ask_password();
                    *terminal = open();
                    terminal.clear()?;
                    match allowed {
                        Ok(()) => app.start_kill(action),
                        Err(e) => app.failed(format!("Not stopped: {e}")),
                    }
                }
            }
        }
    }
}
