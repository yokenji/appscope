//! This PC and the servers below each other, to see which one needs attention.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::widgets::{
    alarm_cell, bar, column, cut, cut_start, panel, sort_table, sortable, text_column, title,
};
use crate::app::{App, FleetRow, Hit};
use crate::fleet::{Health, State};
use crate::format::{percent, rate};
use crate::sort::{Col, List};
use crate::theme::{Metric, Theme};

const BAR: u16 = 8;
const DISK: u16 = 16;

pub fn page(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let rows = app.follow_server();
    let servers = rows.iter().filter(|r| r.server.is_some()).count();
    let mut heading = title(&t, "Servers", servers.to_string(), None);
    if !app.fleet_search.is_empty() {
        heading.push_span(Span::styled(format!("  / {}", app.fleet_search), t.strong()));
    }
    let inner = panel(f, &t, area, heading, None);
    // The traffic goes first when there is little room, and then the app.
    let (show_net, show_app) = (inner.width >= 100, inner.width >= 84);
    let longest = rows.iter().map(|r| r.name().chars().count()).max().unwrap_or(0);
    let name = (longest as u16).clamp(9, if show_app { 28 } else { 18 });

    let mut columns = vec![
        (text_column("SERVER", name), Col::Name),
        (text_column("", BAR), Col::Cpu),
        (column("CPU  ", 8), Col::Cpu),
        (text_column("", BAR), Col::Memory),
        (column("MEM  ", 6), Col::Memory),
        (column("DISK  ", DISK), Col::Used),
    ];
    if show_net {
        columns.push((column("↓", 7), Col::Down));
        columns.push((column("↑", 7), Col::Up));
    }
    if show_app {
        columns.push((text_column("  BUSIEST APP", 0), Col::Busiest));
    }
    let columns = sortable(app, List::Servers, columns);
    let name = columns[0].0.width;

    let cells = |row: &FleetRow| -> Vec<Line<'static>> {
        let style = Style::new().fg(if row.server.is_none() { t.accent } else { t.text });
        let mut out = vec![Line::styled(cut(&row.name(), name as usize), style)];
        if let State::Connected(h) = &row.state {
            out.extend(numbers(&t, h, show_net, show_app));
        }
        out
    };
    let lines: Vec<_> = rows.iter().map(cells).collect();
    let mut offset = app.fleet_offset;
    let drawn = sort_table(
        f,
        app,
        List::Servers,
        inner,
        columns,
        &lines,
        Some(app.fleet_selected),
        &mut offset,
    );
    app.fleet_offset = offset;
    let bottom = drawn.last().map_or(inner.y + 1, |(_, r)| r.bottom());
    for (i, line) in drawn {
        // Instead of numbers, and so over all their columns.
        if let Some(text) = missing(&t, &rows[i].state) {
            let x = line.x + name + 1;
            f.buffer_mut()
                .set_line(x, line.y, &text, line.right().saturating_sub(x));
        }
        app.hits.push((line, Hit::Row(i)));
    }
    let hint = if servers == 0 && app.fleet.is_empty() {
        "Press + to add a server."
    } else if rows.is_empty() {
        "No server is called that."
    } else {
        return;
    };
    if bottom + 1 < inner.bottom() {
        f.buffer_mut()
            .set_line(inner.x, bottom + 1, &Line::styled(hint, t.dimmed()), inner.width);
    }
}

fn numbers(t: &Theme, h: &Health, net: bool, app: bool) -> Vec<Line<'static>> {
    let number = |share: f64, m: Metric, text: String| {
        let color = if share >= 0.75 { t.level(m, share) } else { t.text };
        Line::styled(text + alarm_cell(share), Style::new().fg(color))
    };
    let cpu = h.cpu / 100.0;
    let mut out = vec![
        Line::from(bar(t, cpu, BAR.into(), Metric::Cpu)),
        number(cpu, Metric::Cpu, percent(h.cpu)),
        Line::from(bar(t, h.memory, BAR.into(), Metric::Memory)),
        number(h.memory, Metric::Memory, whole(h.memory)),
        match &h.disk {
            Some((mount, share)) => {
                let text = whole(*share);
                let room = (DISK as usize).saturating_sub(text.len() + alarm_cell(*share).len() + 1);
                let text = format!("{} {text}", cut_start(mount, room));
                number(*share, Metric::Disk, text)
            }
            None => Line::styled("?", t.dimmed()),
        },
    ];
    if net {
        for n in [h.net.received, h.net.sent] {
            let color = if n == 0 { t.dim } else { t.metric(Metric::Net) };
            out.push(Line::styled(rate(n), Style::new().fg(color)));
        }
    }
    if app {
        out.push(match &h.busiest {
            Some(id) => {
                let mut line = super::lists::name(t, id, true);
                line.spans.insert(0, Span::raw("  "));
                line
            }
            None => Line::raw(""),
        });
    }
    out
}

fn whole(share: f64) -> String {
    format!("{:.0}%", share * 100.0)
}

/// Why a server has no numbers, and what will happen.
fn missing(t: &Theme, state: &State) -> Option<Line<'static>> {
    let warn = Style::new().fg(t.warn);
    Some(match state {
        State::Connected(_) => return None,
        State::Waiting => Line::styled("waiting for its turn…", t.dimmed()),
        State::Connecting => Line::styled("connecting…", t.dimmed()),
        State::Asks(why) => Line::from(vec![
            Span::styled(format!("{why}: press "), warn),
            Span::styled("Enter", warn.add_modifier(Modifier::BOLD)),
        ]),
        State::Failed { why, retry } => {
            let (text, style) = match retry {
                Some(at) => {
                    let secs = at.saturating_duration_since(std::time::Instant::now()).as_secs();
                    (format!("not reachable, trying again in {secs} s"), warn)
                }
                None => ("not possible".to_owned(), warn),
            };
            // Only the end of what ssh says is about this server.
            let why = why.rsplit(": ").next().unwrap_or(why);
            Line::from(vec![
                Span::styled(text, style),
                Span::styled(format!("  ({why})"), t.dimmed()),
            ])
        }
    })
}
