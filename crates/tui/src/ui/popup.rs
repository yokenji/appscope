//! Windows on top of the screen.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};

use super::widgets::{panel, scrollbar, title};
use crate::app::{App, Popup};
use crate::theme::ThemeName;

const HELP: &[(&str, &str)] = &[
    ("/", "Search by name, command, user, PID or :port"),
    ("PgUp PgDn", "Move faster"),
    ("↑ ↓", "Pick an app: everything shows that app; Esc: whole PC"),
    ("Enter", "Open the app; Esc goes back"),
    ("1-5  Tab", "Inside an app: choose a tab"),
    ("b", "Scroll the next box with a scrollbar; Esc: back"),
    ("o", "Open ports, and who can reach them"),
    ("f", "Files the app opens, reads and writes"),
    ("→ ←", "Open or close: processes, folders"),
    ("▸", "Closed branch: the numbers are for all processes in it"),
    ("k", "Stop an app or process (asks first)"),
    ("s  S", "Choose the column to sort by; reverse the order"),
    ("t", "Live, today, 7 days or 30 days"),
    ("1 2 3 4", "On the main screen: Apps, Network, Disk, System"),
    ("T", "Choose a theme"),
    ("Space", "Pause"),
    ("Esc", "Back, or clear the search"),
    ("q", "Quit"),
    ("", ""),
    (
        "Mouse",
        "Click a row, tab or column title; scroll or pull the bar",
    ),
];

/// The lines for choices, above the empty line and the hint.
fn sort_room(screen: Rect) -> usize {
    (screen.height as usize).saturating_sub(4).max(1)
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
    let width = width.min(screen.width.saturating_sub(2));
    let wrapped: u16 = lines
        .iter()
        .map(|l| (l.width() as u16).div_ceil(width.saturating_sub(4).max(1)).max(1))
        .sum();
    let height = (wrapped + 2).min(screen.height);
    let area = Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    };
    f.render_widget(Clear, area);
    // A terminal-coloured background would let the screen shine through.
    let base = if t.frame.is_none() {
        t.base().bg(t.selected)
    } else {
        t.base()
    };
    f.buffer_mut().set_style(area, base);
    let inner = panel(f, t, area, title(t, &name, String::new(), None), None);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    if let Some(Popup::Sort { choices, selected }) = &app.popup {
        let room = sort_room(screen);
        let track = Rect {
            x: inner.right() + u16::from(t.frame.is_some()),
            width: 1,
            height: (room as u16).min(inner.height),
            ..inner
        };
        let skip = (selected + 1).saturating_sub(room);
        scrollbar(f.buffer_mut(), t, track, choices.len(), skip, true);
    }
}
