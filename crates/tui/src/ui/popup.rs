//! Windows on top of the screen.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};

use super::widgets::{cut, cut_start, panel, scrollbar, title};
use crate::app::{AlertLine, App, Place, Popup};
use crate::remote::{Rights, clean};
use crate::theme::{Theme, ThemeName};
use crate::ui::count;

const HELP: &[(&str, &str)] = &[
    ("/", "Search by name, command, user, PID or :port"),
    ("↑ ↓", "Pick an app; PgUp PgDn: faster; Esc: whole PC"),
    ("Enter", "Open the app; Esc goes back"),
    ("1-6  Tab", "Inside an app: choose a tab"),
    ("b", "Scroll the next box with a scrollbar; Esc: back"),
    ("o", "Open ports, and who can reach them"),
    ("f", "Files the app opens, reads and writes"),
    ("u", "What fills the disk; there f: the largest files"),
    ("n", "Connections: show names or IP addresses"),
    ("l", "Logs of the app; / searches in them, → ← other log"),
    ("→ ←", "Open or close: processes, folders"),
    ("▸", "Closed branch: the numbers are for all processes in it"),
    ("k", "Stop or restart an app or service (asks first)"),
    ("s  S", "Choose the column to sort by; reverse the order"),
    ("t", "Live, today, 7 days or 30 days"),
    ("1-5", "Apps, Network, Disk, System, Servers"),
    ("+  -", "On the page Servers: add or take off a server"),
    ("c", "Connect to a server"),
    ("a", "Alerts: notifications on your desktop, and their limits"),
    ("T", "Choose a theme"),
    ("Space", "Pause"),
    ("Esc", "Back, or clear the search"),
    ("q", "On a server: go back; otherwise quit"),
    (
        "Mouse",
        "Click a row, tab or column title; scroll or pull the bar",
    ),
];

/// The lines for choices, above the empty line and the hint.
fn sort_room(screen: Rect) -> usize {
    (screen.height as usize).saturating_sub(6).max(1)
}

/// The same, with the search line on top and two lines about sudo and UDP.
fn connect_room(screen: Rect) -> usize {
    sort_room(screen).saturating_sub(4).max(1)
}

const UDP_NOTE: &str = "UDP and files need a small program in the server's kernel";

/// What the helper may do on the server, and the key that changes it.
fn rights_line(t: &Theme, rights: Rights, root: bool, key: &str) -> Line<'static> {
    let (mark, what, does) = match (rights.sudo || root, rights.udp) {
        (false, _) => (
            "[ ] without sudo",
            ": you only see your own apps",
            " turns sudo on",
        ),
        (true, false) if root => ("[x] as ROOT", ": apps of all users", " adds UDP and files"),
        (true, false) => ("[x] with SUDO", ": apps of all users", " adds UDP and files"),
        (true, true) if root => ("[x] as ROOT, UDP and files", ": all users", " turns them off"),
        (true, true) => ("[x] with SUDO, UDP and files", ": all users", " turns off"),
    };
    let color = if rights.sudo || root { t.accent } else { t.warn };
    let mut line = Line::from(vec![
        Span::styled(mark, Style::new().fg(color).add_modifier(Modifier::BOLD)),
        Span::styled(what, Style::new().fg(color)),
    ]);
    if !key.is_empty() {
        line.push_span(Span::styled(format!("   {key}"), t.strong()));
        line.push_span(Span::styled(does, t.dimmed()));
    }
    line
}

/// Who asks: ssh and sudo each have their own colour, and say their name too.
fn asker_color(t: &Theme, sudo: bool) -> Color {
    if sudo { t.warn } else { t.accent }
}

fn verb(add: bool) -> &'static str {
    if add { "add" } else { "connect" }
}

const LAST_ALERTS: usize = 4;

/// The limits, and what was told last.
fn alerts(app: &App, on: bool, selected: usize, screen: Rect) -> Vec<Line<'static>> {
    let t = &app.theme;
    let mut out = Vec::new();
    let all = app.alert_lines();
    let selected = selected.min(all.len() - 1);
    for (i, line) in all.iter().enumerate() {
        let (name, value) = match line {
            AlertLine::Switch if on => (
                "[x] Notifications are ON".to_owned(),
                "also when AppScope is closed".into(),
            ),
            AlertLine::Switch => ("[ ] Notifications are off".into(), "Enter turns them on".into()),
            AlertLine::Limit(rule) => (rule.label().into(), rule.text(app.limits.get(*rule))),
            AlertLine::App(app_id) => {
                let ignored = app.limits.ignores(app_id);
                let value = if ignored { "never" } else { "yes" };
                (format!("Alerts about {}", cut(app_id, 18)), value.into())
            }
            AlertLine::Servers => {
                let sign = if app.limits.servers { "x" } else { " " };
                let value = match app.fleet.len() {
                    _ if app.server.is_some() => "those on page 5".into(),
                    0 => "first add one on page 5".into(),
                    n => format!("{} on page 5", count(n, "server", "servers")),
                };
                (format!("[{sign}] Also watch my servers"), value)
            }
            AlertLine::Test => ("Send a test notification".into(), String::new()),
        };
        let mut style = Style::new().fg(t.text);
        if matches!(line, AlertLine::Switch) {
            let color = if on { t.accent } else { t.warn };
            style = style.fg(color).add_modifier(Modifier::BOLD);
        }
        if i == selected {
            style = style.fg(t.accent).bg(t.selected).add_modifier(Modifier::BOLD);
        }
        let sign = if i == selected { "▸" } else { " " };
        // Only what the arrows change gets arrows.
        let value = match line {
            AlertLine::Limit(_) | AlertLine::App(_) if i == selected => format!("← {value} →"),
            _ => format!("  {value}  "),
        };
        out.push(Line::styled(format!("{sign} {name:<33}{value:<33}"), style));
        if matches!(line, AlertLine::Switch) {
            out.push(Line::raw(""));
        }
    }
    out.push(Line::raw(""));
    if let Some(p) = app.told.problem.as_ref().filter(|_| on) {
        let text = format!("! Alerts do not work now: {}", clean(p));
        out.push(Line::styled(text, Style::new().fg(t.warn)));
        out.push(Line::raw(""));
    }
    if on && app.limits.servers {
        let bad: Vec<_> = app
            .told
            .servers
            .iter()
            .filter(|(_, note)| !note.is_empty())
            .collect();
        // One line each, and the page shows the rest.
        for (name, note) in bad.iter().take(2) {
            let text = format!("! {}: {}", cut(&clean(name), 24), cut(&clean(note), 42));
            out.push(Line::styled(text, Style::new().fg(t.warn)));
        }
        if bad.len() > 2 {
            out.push(Line::styled(format!("  and {} more", bad.len() - 2), t.dimmed()));
        }
        if !bad.is_empty() {
            out.push(Line::raw(""));
        }
    }
    // The choices matter more than what was told before. Below come an empty
    // line and the keys, and around it the frame.
    let room = (screen.height as usize).saturating_sub(out.len() + 4) / 2;
    let recent = app.told.alerts.len().min(LAST_ALERTS).min(room);
    for a in app.told.alerts.iter().rev().take(recent) {
        let at = jiff::Timestamp::from_second(a.at).unwrap_or_default();
        let at = at.to_zoned(app.zone.clone()).strftime("%a %H:%M").to_string();
        let (sign, style) = if a.active {
            ("!", Style::new().fg(t.warn))
        } else {
            (" ", t.dimmed())
        };
        out.push(Line::styled(
            format!("{sign} {at}  {}", cut(&clean(&a.title), 56)),
            style,
        ));
        out.push(Line::styled(
            format!("             {}", cut(&clean(&a.text), 56)),
            t.dimmed(),
        ));
    }
    if recent > 0 {
        out.push(Line::raw(""));
    }
    out.push(Line::styled("↑↓ choose   ← → change   Esc close", t.dimmed()));
    out
}

pub fn draw(f: &mut Frame, app: &App, screen: Rect) {
    let t = &app.theme;
    let chosen = |on: bool, text: &str| {
        let style = if on {
            Style::new()
                .fg(t.accent)
                .bg(t.selected)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(t.text)
        };
        Line::styled(format!("{} {text} ", if on { "▸" } else { " " }), style)
    };
    let (name, lines) = match &app.popup {
        None => return,
        Some(Popup::Help) => {
            let line = |(k, what): &(&str, &str)| {
                Line::from(vec![
                    Span::styled(format!("{k:<15}"), t.strong()),
                    Span::raw(what.to_string()),
                ])
            };
            ("Keys".to_owned(), HELP.iter().map(line).collect::<Vec<_>>())
        }
        Some(Popup::Themes { .. }) => {
            let mut lines: Vec<Line> = ThemeName::ALL
                .into_iter()
                .map(|n| chosen(n == app.theme_name, n.label()))
                .collect();
            lines.push(Line::raw(""));
            lines.push(Line::styled("↑↓ try   Enter keep   Esc cancel", t.dimmed()));
            ("Theme".to_owned(), lines)
        }
        Some(Popup::Connect {
            search,
            selected,
            rights,
            add,
        }) => {
            let room = connect_room(screen);
            let skip = (selected + 1).saturating_sub(room);
            let mut lines = vec![
                Line::from(vec![
                    Span::styled("/ ", t.strong()),
                    Span::raw(cut_start(search, 40)),
                    Span::styled("▏", Style::new().fg(t.accent)),
                    Span::styled(
                        if search.is_empty() {
                            "type to search, or a new server as user@name:port"
                        } else {
                            ""
                        },
                        t.dimmed(),
                    ),
                ]),
                Line::raw(""),
            ];
            let all = app.places(search, *add);
            lines.extend(all.iter().enumerate().skip(skip).take(room).map(|(i, place)| {
                let (name, note) = match place {
                    Place::ThisPc => ("This PC".to_owned(), ""),
                    Place::Known(s, true) => (s.label(), "used before"),
                    Place::Known(s, false) => (s.label(), "from your SSH config"),
                    Place::Typed(s) if *add => (s.label(), "add this new server"),
                    Place::Typed(s) => (s.label(), "connect to this new server"),
                    Place::Other => ("Other server…".to_owned(), "with a port or key file"),
                };
                chosen(i == *selected, &format!("{:<28} {note}", cut(&name, 28)))
            }));
            lines.push(Line::raw(""));
            let place = all.get(*selected);
            if let Some(place) = place.filter(|p| !matches!(p, Place::ThisPc)) {
                let rights = rights.unwrap_or(place.rights());
                lines.push(rights_line(t, rights, place.root(), "Tab"));
                let note = if rights.udp { UDP_NOTE } else { "" };
                lines.push(Line::styled(note, t.dimmed()));
            } else {
                lines.extend([Line::raw(""), Line::raw("")]);
            }
            let esc = if search.is_empty() { "cancel" } else { "clear" };
            lines.push(Line::styled(
                format!("↑↓ choose   Enter {}   Esc {esc}", verb(*add)),
                t.dimmed(),
            ));
            let name = if *add {
                "Add a server to the page"
            } else {
                "Connect"
            };
            (name.to_owned(), lines)
        }
        Some(Popup::OtherServer {
            fields,
            field,
            rights,
            error,
            add,
        }) => {
            let labels = [
                ("Server", "name or user@name"),
                ("Port", "automatic"),
                ("Key file", "automatic"),
            ];
            let mut lines: Vec<Line> = labels
                .iter()
                .zip(fields)
                .enumerate()
                .map(|(i, ((label, empty), text))| {
                    let on = i == *field;
                    let mut line = vec![Span::styled(
                        format!("{} {label:<10}", if on { "▸" } else { " " }),
                        if on { t.strong() } else { t.dimmed() },
                    )];
                    // The end of a long path is the part being typed.
                    let start = text.chars().count().saturating_sub(40);
                    line.push(Span::raw(text.chars().skip(start).collect::<String>()));
                    if on {
                        line.push(Span::styled("▏", Style::new().fg(t.accent)));
                    }
                    if text.is_empty() {
                        line.push(Span::styled(*empty, t.dimmed()));
                    }
                    Line::from(line)
                })
                .collect();
            let on = *field == fields.len();
            let mut last = rights_line(
                t,
                *rights,
                fields[0].starts_with("root@"),
                if on { "Space" } else { "" },
            );
            last.spans.insert(
                0,
                Span::styled(
                    format!("{} {:<10}", if on { "▸" } else { " " }, "Sudo"),
                    if on { t.strong() } else { t.dimmed() },
                ),
            );
            lines.push(last);
            if rights.udp {
                lines.push(Line::styled(UDP_NOTE, t.dimmed()));
            }
            lines.push(Line::raw(""));
            if let Some(e) = error {
                lines.push(Line::styled(format!("! {e}"), Style::new().fg(t.warn)));
            }
            lines.push(Line::styled(
                format!("↑↓ choose a field   Enter {}   Esc cancel", verb(*add)),
                t.dimmed(),
            ));
            ("Other server".to_owned(), lines)
        }
        Some(Popup::Sort { choices, selected }) => {
            let several = choices.iter().any(|(list, _)| *list != choices[0].0);
            // A long list scrolls to keep the choice in view.
            let room = sort_room(screen);
            let skip = (selected + 1).saturating_sub(room);
            let mut lines: Vec<Line> = choices
                .iter()
                .enumerate()
                .skip(skip)
                .take(room)
                .map(|(i, (list, col))| {
                    let table = if several {
                        format!("{:<13}", list.label())
                    } else {
                        String::new()
                    };
                    let mark = app.sorting.mark(*list, *col);
                    chosen(i == *selected, &format!("{table}{} {mark}", col.label()))
                })
                .collect();
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                "↑↓ choose   Enter sort, again to reverse   Esc cancel",
                t.dimmed(),
            ));
            ("Sort by".to_owned(), lines)
        }
        Some(Popup::Connecting { name, said }) => {
            let mut lines = vec![Line::raw("One moment…")];
            if !said.is_empty() {
                lines.push(Line::styled(said.clone(), t.dimmed()));
            }
            lines.push(Line::raw(""));
            lines.push(Line::styled("Esc cancel", t.dimmed()));
            (format!("Connecting to {}", cut(name, 40)), lines)
        }
        Some(Popup::Question {
            name,
            said,
            question,
            answer,
            yes,
        }) => {
            let color = asker_color(t, question.sudo);
            let (badge, what) = match (question.sudo, question.yes_or_no) {
                (true, _) => (" SUDO ", "  your password on the server, for sudo"),
                (false, false) => (" SSH ", "  to log in to the server"),
                (false, true) => (" SSH ", "  has a question"),
            };
            let bold = Style::new().fg(color).add_modifier(Modifier::BOLD);
            let mut lines = vec![
                Line::from(vec![
                    Span::styled(badge, bold.add_modifier(Modifier::REVERSED)),
                    Span::styled(what, bold),
                ]),
                Line::raw(""),
            ];
            if !said.is_empty() {
                lines.push(Line::styled(format!("! {said}"), Style::new().fg(t.critical)));
                lines.push(Line::raw(""));
            }
            // Nothing from a server may control the terminal.
            lines.extend(question.text.lines().map(|l| Line::raw(clean(l))));
            lines.push(Line::raw(""));
            if question.yes_or_no {
                lines.push(chosen(!*yes, "No"));
                lines.push(chosen(*yes, "Yes"));
                lines.push(Line::raw(""));
                lines.push(Line::styled("↑↓ choose   Enter answer   Esc cancel", t.dimmed()));
            } else {
                let dots = "•".repeat(answer.chars().count().min(40));
                lines.push(Line::from(vec![
                    Span::styled(dots, bold),
                    Span::styled("▏", bold),
                ]));
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    "Enter answer   Esc cancel   AppScope does not save it",
                    t.dimmed(),
                ));
            }
            (format!("Connecting to {}", cut(name, 40)), lines)
        }
        Some(Popup::Alerts { on, selected }) => ("Alerts".to_owned(), alerts(app, *on, *selected, screen)),
        Some(Popup::Remove { server, yes }) => {
            let lines = vec![
                Line::raw("Its connection is closed. Nothing changes on the server."),
                Line::raw(""),
                chosen(!*yes, "No"),
                chosen(*yes, "Yes"),
                Line::raw(""),
                Line::styled("↑↓ choose   Enter answer   Esc cancel", t.dimmed()),
            ];
            (format!("Take {} off the page?", cut(&server.label(), 40)), lines)
        }
        Some(Popup::Message { title, text }) => {
            let lines = vec![
                Line::raw(text.clone()),
                Line::raw(""),
                Line::styled("Enter close", t.dimmed()),
            ];
            (title.clone(), lines)
        }
        Some(Popup::Kill {
            title,
            warning,
            choices,
            selected,
        }) => {
            let mut lines = Vec::new();
            if let Some(w) = warning {
                lines.push(Line::styled(format!("! {w}"), Style::new().fg(t.warn)));
                lines.push(Line::raw(""));
            }
            for (i, c) in choices.iter().enumerate() {
                let sudo = if c.action.needs_sudo() {
                    " (asks for your password)"
                } else {
                    ""
                };
                lines.push(chosen(i == *selected, &format!("{}{sudo}", c.label)));
            }
            lines.push(Line::raw(""));
            lines.push(Line::styled("↑↓ choose   Enter do it   Esc cancel", t.dimmed()));
            (title.clone(), lines)
        }
    };
    let width = lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .max(name.chars().count() + 4) as u16
        + 6;
    // Long texts read better in a narrow window.
    let width = width.min(screen.width.saturating_sub(2)).min(100);
    let wrapped: u16 = lines
        .iter()
        .map(|l| (l.width() as u16).div_ceil(width.saturating_sub(6).max(1)).max(1))
        .sum();
    // An empty row above and below the text, unless that would hide some of it.
    let above = u16::from(wrapped + 4 <= screen.height);
    let height = (wrapped + 2 + 2 * above).min(screen.height);
    let area = Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    };
    // The text behind the window does not touch its frame.
    let around = Rect {
        x: area.x.saturating_sub(1),
        width: area.width + 2,
        ..area
    }
    .intersection(screen);
    f.render_widget(Clear, around);
    f.buffer_mut().set_style(around, t.base());
    // A terminal-coloured background would let the screen shine through.
    let base = if t.frame.is_none() {
        t.base().bg(t.selected)
    } else {
        t.base()
    };
    f.buffer_mut().set_style(area, base);
    let mut look = t.clone();
    if let Some(Popup::Question { question, .. }) = &app.popup {
        look.border = asker_color(t, question.sudo);
    }
    panel(f, &look, area, title(t, &name, String::new(), None), None);
    // As much room at the right as at the left.
    let inner = Rect {
        x: area.x + 3,
        y: area.y + 1 + above,
        width: area.width.saturating_sub(6),
        height: area.height.saturating_sub(2 + 2 * above),
    };
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    let list = match &app.popup {
        Some(Popup::Sort { choices, selected }) => Some((choices.len(), selected, sort_room(screen), 0)),
        Some(Popup::Connect {
            search,
            selected,
            add,
            ..
        }) => {
            let count = app.places(search, *add).len();
            Some((count, selected, connect_room(screen), 2))
        }
        _ => None,
    };
    if let Some((count, selected, room, above)) = list {
        let track = Rect {
            x: area.right() - 1,
            width: 1,
            y: inner.y + above,
            height: (room as u16).min(inner.height.saturating_sub(above)),
        };
        let skip = (selected + 1).saturating_sub(room);
        scrollbar(f.buffer_mut(), t, track, count, skip, true);
    }
}
