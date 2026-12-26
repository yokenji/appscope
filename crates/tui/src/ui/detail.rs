//! One app: the panel next to the list and the full page with tabs.

use std::collections::VecDeque;

use appscope_common::protocol::{FileOps, HistoryPoint};
use appscope_common::{AppId, AppKind, Connection, Port, Reach, Unit};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::lists::{kind_name, port_text, reach_text, scope_name};
use super::widgets::{
    Column, column, cut, cut_start, gap, graph, panel, rest, scroll_table, sort_table, sortable, text_column,
    text_inset, title,
};
use crate::app::{App, Hit, Range, Series, Tab, View, count, sorted};
use crate::files::{Files, Row};
use crate::format::{bytes, duration, percent, rate};
use crate::sort::{Col, List, Value};
use crate::space::Item;
use crate::theme::{Metric, Theme};
use crate::tree::{ProcRow, Tree, state_name};

type Live = appscope_common::App;

fn put(f: &mut Frame, area: Rect, lines: &[Line<'static>]) {
    for (i, l) in lines.iter().enumerate().take(area.height as usize) {
        f.buffer_mut().set_line(area.x, area.y + i as u16, l, area.width);
    }
}

fn no_traffic(app: &App, known: bool) -> &'static str {
    match (known, &app.server) {
        (true, _) => "No traffic yet",
        (false, Some(_)) => "Another user's app: connect with sudo",
        (false, None) => "Needs the AppScope service",
    }
}

fn today(app: &App, id: &AppId) -> String {
    match app.today.get(id) {
        Some(t) => format!(
            "↓ {}  ↑ {}  read {}  write {}",
            bytes(t.net.received),
            bytes(t.net.sent),
            bytes(t.disk.read),
            bytes(t.disk.written)
        ),
        None if app.server.is_some() => "not kept for a server".into(),
        None if app.no_service.is_some() => "needs the service".into(),
        None => "nothing yet".into(),
    }
}

/// The selected app, next to the list.
/// Everything about the picked app that the boxes at the top do not show.
pub fn side(f: &mut Frame, app: &mut App, area: Rect) {
    let t = &app.theme.clone();
    let Some(id) = app.picked() else {
        return;
    };
    let live = app.live_app(&id).cloned();
    let big = area.height >= 30;
    let [about, rest] =
        Layout::vertical([Constraint::Length(if big { 4 } else { 3 }), Constraint::Min(0)]).areas(area);
    let kind = live.as_ref().map_or_else(|| "not running".to_owned(), kind_of);
    let kind = cut(&kind, (area.width as usize / 2).saturating_sub(4));
    let name = cut(
        &id.id,
        (area.width as usize).saturating_sub(kind.chars().count() + 6),
    );
    let inner = panel(f, t, about, title(t, &name, kind, None), None);
    let mut totals = today(app, &id);
    // A number that is cut off would be a wrong number.
    if totals.chars().count() + 7 > inner.width as usize {
        for (long, short) in [("↓ ", "↓"), ("↑ ", "↑"), ("read ", "R"), ("write ", "W")] {
            totals = totals.replace(long, short);
        }
    }
    let mut lines = vec![Line::from(vec![
        Span::styled("Today  ", t.dimmed()),
        Span::raw(totals),
    ])];
    if let Some(a) = &live {
        let text = format!("{}, running for {}", users(app, a), duration(uptime(app, a)));
        lines.insert(if big { 0 } else { 1 }, Line::raw(text));
    }
    put(f, inner, &lines);
    let Some(live) = &live else {
        return;
    };
    match app.view {
        View::Network => {
            let links = live.links.len().max(1) as u16 + 3;
            let ports = live.ports.len().max(1) as u16 + 3;
            let [links, ports, connected] = Layout::vertical([
                Constraint::Length(links.min(6)),
                Constraint::Length(ports.min(rest.height / 3)),
                Constraint::Min(0),
            ])
            .areas(rest);
            link_table(f, app, live, links);
            port_table(f, app, live, ports, None);
            side_connections(f, app, live, connected);
        }
        View::Disk => {
            let items = app.space.get(&id).map_or(1, |(_, i)| i.len().max(1)) as u16 + 3;
            let [space, tree] =
                Layout::vertical([Constraint::Length(items.min(rest.height / 3)), Constraint::Min(0)])
                    .areas(rest);
            space_table(f, app, &id, space, false);
            // With less room there are only column titles in it.
            app.side_files = tree.height >= 4;
            if app.side_files {
                side_tree(f, app, &id, tree);
            }
        }
        _ => {
            let links = live.links.len().clamp(1, 2) as u16;
            let connected = live.connections.len().min(if big { 4 } else { 1 }) as u16;
            let running = live.processes.len() as u16 + 3;
            let [net, space, processes, tree] = Layout::vertical([
                Constraint::Length(2 + links + if connected > 0 { connected + 1 } else { 0 }),
                Constraint::Length(3),
                Constraint::Length(running.min(if big { 8 } else { 5 })),
                Constraint::Min(0),
            ])
            .areas(rest);
            side_network(f, app, live, links, net);
            side_space(f, app, &id, space);
            side_processes(f, app, live, processes);
            // With less room there are only column titles in it.
            app.side_files = tree.height >= 4;
            if app.side_files {
                side_tree(f, app, &id, tree);
            }
        }
    }
}

/// The interfaces, with the busiest connections below.
fn side_network(f: &mut Frame, app: &mut App, live: &Live, links: u16, area: Rect) {
    let t = &app.theme.clone();
    let text = count(live.connections.len(), "connection", "connections");
    let inner = panel(
        f,
        t,
        area,
        title(t, "Network", text, Some(Metric::Net)),
        Some(Metric::Net),
    );
    if live.links.is_empty() {
        let text = no_traffic(app, live.net_known);
        return put(f, inner, &[Line::styled(text, t.dimmed())]);
    }
    let shown = live.links.iter().take(links as usize);
    let lines: Vec<Line> = shown
        .map(|l| {
            let speed = format!("↓{}/s ↑{}/s", bytes(l.rate.received), bytes(l.rate.sent));
            let room = (inner.width as usize).saturating_sub(speed.chars().count() + 1);
            let name = cut(
                &format!("{} ({})", l.name, kind_name(l.kind, app.server.is_some())),
                room,
            );
            Line::from(vec![
                Span::raw(format!("{name:<room$} ")),
                Span::styled(speed, Style::new().fg(t.metric(Metric::Net))),
            ])
        })
        .collect();
    put(f, inner, &lines);
    let below = Rect {
        y: inner.y + links.min(inner.height),
        height: inner.height.saturating_sub(links),
        ..inner
    };
    connection_rows(f, app, live, below, false);
}

fn side_connections(f: &mut Frame, app: &mut App, live: &Live, area: Rect) {
    let t = &app.theme.clone();
    let text = live.connections.len().to_string();
    let heading = title(t, "Connected with", text, Some(Metric::Net));
    let inner = panel(f, t, area, heading, Some(Metric::Net));
    connection_rows(f, app, live, inner, true);
}

/// A short table of connections, for the narrow side.
fn connection_rows(f: &mut Frame, app: &mut App, live: &Live, area: Rect, delay: bool) {
    let delay = delay && area.width >= 44;
    let name = if area.width >= 44 {
        "CONNECTED WITH"
    } else {
        "ADDRESS"
    };
    let mut columns = vec![
        (text_column(name, 0), Col::Where),
        (column("PORT", 6), Col::Port),
        (column("↓/s", 6), Col::Down),
        (column("↑/s", 6), Col::Up),
    ];
    if delay {
        columns.insert(2, (column("DELAY", 6), Col::Delay));
    }
    let columns = sortable(app, List::Connections, columns);
    let width = rest(area, &columns);
    let rows: Vec<Vec<Line>> = sorted_connections(app, live)
        .iter()
        .map(|c| {
            let mut row = vec![
                Line::raw(app.names.text(c.remote, width)),
                Line::raw(c.remote_port.to_string()),
                Line::raw(rate(c.rate.received)),
                Line::raw(rate(c.rate.sent)),
            ];
            if delay {
                row.insert(2, Line::raw(delay_text(c)));
            }
            row
        })
        .collect();
    scroll_table(f, app, List::Connections, area, columns, &rows);
}

fn sorted_connections(app: &App, live: &Live) -> Vec<Connection> {
    let mut list = live.connections.clone();
    app.sorting
        .sort(List::Connections, &mut list, |col, c| match col {
            Col::Where => match app.names.name(c.remote) {
                Some(name) => name.into(),
                None => Value::Address(c.remote),
            },
            Col::Port => u64::from(c.remote_port).into(),
            Col::OwnPort => u64::from(c.local_port).into(),
            Col::Pid => u64::from(c.pid).into(),
            Col::Via => c.via.as_deref().map_or(Value::Unknown, Value::from),
            Col::Delay if c.rtt_us == 0 => Value::Unknown,
            Col::Delay => u64::from(c.rtt_us).into(),
            Col::Resent => u64::from(c.resent).into(),
            Col::Down => c.rate.received.into(),
            Col::Up => c.rate.sent.into(),
            _ => c.rate.total().into(),
        });
    list
}

/// Time to the other end and back; UDP does not measure it.
fn delay_text(c: &Connection) -> String {
    match f64::from(c.rtt_us) / 1000.0 {
        0.0 => "·".into(),
        ms if ms < 10.0 => format!("{ms:.1}ms"),
        ms => format!("{ms:.0}ms"),
    }
}

fn link_table(f: &mut Frame, app: &mut App, live: &Live, area: Rect) {
    let t = &app.theme.clone();
    let heading = title(
        t,
        "Network interfaces",
        live.links.len().to_string(),
        Some(Metric::Net),
    );
    let inner = panel(f, t, area, heading, Some(Metric::Net));
    if live.links.is_empty() {
        let text = no_traffic(app, live.net_known);
        return put(f, inner, &[Line::styled(text, t.dimmed())]);
    }
    let mut list = live.links.clone();
    app.sorting.sort(List::Links, &mut list, |col, l| match col {
        Col::Name => l.name.as_str().into(),
        Col::Kind => kind_name(l.kind, app.server.is_some()).into(),
        Col::Down => l.rate.received.into(),
        Col::Up => l.rate.sent.into(),
        _ => l.rate.total().into(),
    });
    let columns = vec![
        (text_column("INTERFACE", 0), Col::Name),
        (text_column("TYPE", 8), Col::Kind),
        (column("↓/s", 7), Col::Down),
        (column("↑/s", 7), Col::Up),
    ];
    let columns = sortable(app, List::Links, columns);
    let rows: Vec<Vec<Line>> = list
        .iter()
        .map(|l| {
            vec![
                Line::raw(l.name.clone()),
                Line::styled(kind_name(l.kind, app.server.is_some()), t.dimmed()),
                Line::raw(rate(l.rate.received)),
                Line::raw(rate(l.rate.sent)),
            ]
        })
        .collect();
    scroll_table(f, app, List::Links, inner, columns, &rows);
}

/// One line: how much, and where most of it is.
fn side_space(f: &mut Frame, app: &App, id: &AppId, area: Rect) {
    let t = &app.theme;
    let (total, text) = match app.space.get(id) {
        Some((_, items)) if items.is_empty() => (String::new(), "No package or folders found".into()),
        Some((_, items)) => {
            // One number for each kind, the biggest first.
            let mut kinds: Vec<(&str, u64)> = Vec::new();
            for i in items {
                match kinds.iter_mut().find(|(what, _)| *what == i.what) {
                    Some((_, sum)) => *sum += i.bytes,
                    None => kinds.push((i.what, i.bytes)),
                }
            }
            kinds.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
            let parts: Vec<String> = kinds
                .iter()
                .map(|(what, n)| format!("{} {}", what.to_lowercase(), bytes(*n)))
                .collect();
            (bytes(items.iter().map(|i| i.bytes).sum()), parts.join("   "))
        }
        None if app.server.is_some() => (String::new(), "Not available for a server yet".into()),
        None => (String::new(), "Measuring…".into()),
    };
    let heading = title(t, "Disk space", total, Some(Metric::Disk));
    let inner = panel(f, t, area, heading, Some(Metric::Disk));
    put(f, inner, &[Line::raw(cut(&text, inner.width as usize))]);
}

fn side_processes(f: &mut Frame, app: &mut App, live: &Live, area: Rect) {
    let t = &app.theme.clone();
    let text = live.processes.len().to_string();
    let area = panel(f, t, area, title(t, "Processes", text, None), None);
    let columns = vec![
        (text_column("PID", 8), Col::Pid),
        (text_column("PROCESS", 0), Col::Name),
        (column("CPU", 6), Col::Cpu),
        (column("MEM", 6), Col::Memory),
    ];
    let columns = sortable(app, List::TopProcesses, columns);
    let mut list = sorted(live);
    app.sorting
        .sort(List::TopProcesses, &mut list, |col, p| match col {
            Col::Pid => u64::from(p.pid).into(),
            Col::Name => p.name.as_str().into(),
            Col::Memory => p.memory.into(),
            _ => p.cpu.into(),
        });
    let rows: Vec<Vec<Line>> = list
        .iter()
        .map(|p| {
            vec![
                Line::raw(p.pid.to_string()),
                Line::raw(p.name.clone()),
                Line::raw(percent(f64::from(p.cpu))),
                Line::raw(bytes(p.memory)),
            ]
        })
        .collect();
    scroll_table(f, app, List::TopProcesses, area, columns, &rows);
}

fn kind_of(a: &Live) -> String {
    match (&a.unit, a.id.kind) {
        (Some(Unit::Container(id)), _) => format!("Docker container {}", &id[..id.len().min(12)]),
        (Some(Unit::System(n)), _) => format!("System service {n}"),
        (Some(Unit::User(n)), _) => format!("Your service {n}"),
        (_, AppKind::Desktop) => "Desktop app".into(),
        (_, AppKind::Kernel) => "Part of Linux itself".into(),
        _ => "Program".into(),
    }
}

fn users(app: &App, a: &Live) -> String {
    let mut users: Vec<String> = a.processes.iter().map(|p| app.user(p.uid)).collect();
    users.sort();
    users.dedup();
    users.join(", ")
}

/// Seconds since its first process started.
fn uptime(app: &App, a: &Live) -> u64 {
    let first = a.processes.iter().map(|p| p.start_ticks).min().unwrap_or(0);
    app.snapshot.system.uptime_secs.saturating_sub(first / 100)
}

/// A graph in its own box, with the value in the title.
fn graph_box(
    f: &mut Frame,
    t: &Theme,
    area: Rect,
    name: &str,
    value: String,
    data: &VecDeque<f64>,
    m: Metric,
) {
    let inner = panel(f, t, area, title(t, name, value, Some(m)), Some(m));
    graph(f.buffer_mut(), t, inner, data, None, m);
}

/// Without the name of the port when there is no room for it.
fn cut_plain(port: String, narrow: bool) -> String {
    if narrow {
        port.chars().take(9).collect()
    } else {
        port
    }
}

fn port_table(
    f: &mut Frame,
    app: &mut App,
    live: &Live,
    area: Rect,
    // `None` is a table to look at only.
    select: Option<Option<usize>>,
) -> Vec<(usize, Rect)> {
    let t = &app.theme.clone();
    let heading = title(t, "Ports", live.ports.len().to_string(), Some(Metric::Net));
    let area = panel(f, t, area, heading, Some(Metric::Net));
    let (short, narrow) = (area.width < 80, area.width < 50);
    let port_width = if narrow { 9 } else { 20 };
    let columns = vec![
        (text_column(" PORT", port_width), Col::Port),
        (text_column("WHERE", 0), Col::Where),
        (column("↓/s", 7), Col::Down),
        (column("↑/s", 7), Col::Up),
    ];
    let columns = sortable(app, List::Ports, columns);
    let server = app.server.is_some();
    let place = |p: &Port| match (p.listening, p.scope) {
        // The Network tab of the app has room for the whole story.
        (true, _) if short => match p.reach {
            Some(Reach::ThisPc) => format!("open, {}", if server { "itself" } else { "this PC" }),
            Some(Reach::Docker) => "open, Docker".into(),
            Some(Reach::Network) => "open, network".into(),
            None => "open".into(),
        },
        (true, s) => {
            let who = p
                .reach
                .map(|r| format!(" to {}", reach_text(r, p.published, server)));
            let used = s.map(|_| format!(", used from {}", scope_name(s, server)));
            format!("open{}{}", who.unwrap_or_default(), used.unwrap_or_default())
        }
        (false, s) => format!("to {}", scope_name(s, server)),
    };
    let mut list = live.ports.clone();
    app.sorting.sort(List::Ports, &mut list, |col, p| match col {
        Col::Port => u64::from(p.port).into(),
        Col::Where => place(p).as_str().into(),
        Col::Down => p.rate.received.into(),
        Col::Up => p.rate.sent.into(),
        _ => p.rate.total().into(),
    });
    let rows: Vec<Vec<Line>> = list
        .iter()
        .map(|p| {
            vec![
                Line::raw(cut_plain(port_text(p.proto, p.port), narrow)),
                Line::styled(place(p), t.dimmed()),
                Line::raw(rate(p.rate.received)),
                Line::raw(rate(p.rate.sent)),
            ]
        })
        .collect();
    if rows.is_empty() {
        put(f, area, &[Line::styled("No ports in use", t.dimmed())]);
        return Vec::new();
    }
    let Some(selected) = select else {
        return scroll_table(f, app, List::Ports, area, columns, &rows);
    };
    let mut offset = app.port_offset;
    let drawn = sort_table(f, app, List::Ports, area, columns, &rows, selected, &mut offset);
    app.port_offset = offset;
    drawn
}

pub fn page(f: &mut Frame, app: &mut App, area: Rect) {
    let Some((id, tab)) = app.detail.clone() else {
        return;
    };
    let t = app.theme.clone();
    let live = app.live_app(&id).cloned();
    // Tabs first need their room, the name gets what is left.
    let tabs: Vec<String> = Tab::ALL
        .into_iter()
        .enumerate()
        .map(|(i, tb)| format!(" {} {} ", i + 1, tb.label()))
        .collect();
    let used: usize = tabs.iter().map(String::len).sum();
    let from = area.x + text_inset(&t);
    let room = (area.right() - from) as usize;
    let name = cut(&id.id, room.saturating_sub(used + 2).max(8));
    f.buffer_mut().set_string(from, area.y, &name, t.strong());
    let mut x = from + 2 + name.chars().count() as u16;
    for (tb, text) in Tab::ALL.into_iter().zip(tabs) {
        let w = text.len() as u16;
        if x + w > area.right() {
            break;
        }
        let style = if tb == tab {
            Style::new()
                .fg(t.accent)
                .bg(t.selected)
                .add_modifier(Modifier::BOLD)
        } else {
            t.dimmed()
        };
        f.buffer_mut().set_string(x, area.y, &text, style);
        app.hits.push((Rect::new(x, area.y, w, 1), Hit::Tab(tb)));
        x += w;
    }
    let body = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    match (tab, live) {
        (Tab::Overview, live) => overview(f, app, &id, live.as_ref(), body),
        (Tab::Processes, Some(a)) => processes(f, app, &a, body),
        (Tab::Network, Some(a)) => {
            let links = (a.links.len().max(1) as u16 + 3).min(body.height / 4);
            let ports = (a.ports.len().max(1) as u16 + 3).min(body.height / 3);
            let [links, ports, rest] = Layout::vertical([
                Constraint::Length(links),
                Constraint::Length(ports),
                Constraint::Min(0),
            ])
            .areas(body);
            link_table(f, app, &a, links);
            // One selection runs through the ports and the connections.
            let last = (a.ports.len() + a.connections.len()).saturating_sub(1);
            app.detail_selected = app.detail_selected.min(last);
            let here = Some(app.detail_selected).filter(|i| *i < a.ports.len());
            let drawn = port_table(f, app, &a, ports, Some(here));
            app.hits.extend(drawn.into_iter().map(|(i, r)| (r, Hit::Row(i))));
            connections(f, app, &a, rest);
        }
        (Tab::Files, Some(_)) => files(f, app, &id, body),
        (Tab::Space, _) => space_table(f, app, &id, body, true),
        (Tab::Logs, _) => super::logs::page(f, app, &id, body),
        (_, None) => put(
            f,
            Rect {
                x: from,
                width: body.right() - from,
                ..body
            },
            &[Line::styled(
                "Not running now. The Overview tab shows what it used.",
                t.dimmed(),
            )],
        ),
    }
}

fn overview(f: &mut Frame, app: &App, id: &AppId, live: Option<&Live>, area: Rect) {
    let t = &app.theme;
    let mut facts = Vec::new();
    if let Some(a) = live {
        let threads: u32 = a.processes.iter().map(|p| p.threads).sum();
        let threads = count(threads as usize, "thread", "threads");
        let since = duration(uptime(app, a));
        facts.push(("Kind", format!("{}, running for {since}", kind_of(a))));
        facts.push(("User", users(app, a)));
        facts.push(("Processes", format!("{}, {threads}", a.processes.len())));
        let links: Vec<String> = a
            .links
            .iter()
            .map(|l| format!("{} ({})", l.name, kind_name(l.kind, app.server.is_some())))
            .collect();
        let none = no_traffic(app, a.net_known);
        let links = if links.is_empty() {
            none.to_owned()
        } else {
            links.join(", ")
        };
        facts.push(("Interface", links));
        let gpu = app.gpu_of(a);
        if gpu.busy >= 0.05 || gpu.memory > 0 {
            let text = format!("{}, {}", percent(f64::from(gpu.busy)), bytes(gpu.memory));
            facts.push(("GPU", text));
        }
    }
    let space = match app.space.get(id) {
        Some((_, items)) => bytes(items.iter().map(|i| i.bytes).sum()),
        None if app.server.is_some() => "not available for a server yet".into(),
        None if live.is_some() => "measuring…".into(),
        None => "known only while it runs".into(),
    };
    facts.push(("Disk space", space));
    facts.push(("Today", today(app, id)));
    if let Some(p) = live.and_then(|a| a.processes.iter().min_by_key(|p| p.start_ticks)) {
        // On a low screen the graphs matter more.
        if area.height >= 26 {
            facts.push(("Program", p.exe.clone()));
        }
        facts.push(("Command", p.command.clone()));
    }
    let lines: Vec<Line> = facts
        .into_iter()
        .map(|(k, v)| Line::from(vec![Span::styled(format!("{k:<13}"), t.dimmed()), Span::raw(v)]))
        .collect();
    let [top, plots] =
        Layout::vertical([Constraint::Length(lines.len() as u16 + 2), Constraint::Min(0)]).areas(area);
    let state = if live.is_some() { "" } else { "not running" };
    let top = panel(f, t, top, title(t, "About", state.to_owned(), None), None);
    put(f, top, &lines);
    let Some(a) = live.filter(|_| app.range == Range::Live) else {
        return history(f, app, id, plots);
    };
    let empty = Series::default();
    let s = app.series.get(id).unwrap_or(&empty);
    charts(
        f,
        app,
        plots,
        [
            ("CPU", percent(f64::from(a.cpu)), &s.cpu, Metric::Cpu),
            ("Memory", bytes(a.memory), &s.memory, Metric::Memory),
            (
                "Download",
                format!("{}/s", bytes(a.net.received)),
                &s.down,
                Metric::Net,
            ),
            ("Upload", format!("{}/s", bytes(a.net.sent)), &s.up, Metric::Net),
            (
                "Disk read",
                format!("{}/s", bytes(a.disk.read)),
                &s.read,
                Metric::Disk,
            ),
            (
                "Disk write",
                format!("{}/s", bytes(a.disk.written)),
                &s.written,
                Metric::Disk,
            ),
        ],
    );
}

/// Six graphs, two next to each other.
fn charts(f: &mut Frame, app: &App, area: Rect, list: [Chart; 6]) {
    let rows: [Rect; 3] = Layout::vertical([Constraint::Fill(1); 3]).areas(area);
    let cells = rows.into_iter().flat_map(|r| {
        let two: [Rect; 2] = Layout::horizontal([Constraint::Fill(1); 2])
            .spacing(gap(&app.theme))
            .areas(r);
        two
    });
    for (cell, (name, value, data, m)) in cells.zip(list) {
        graph_box(f, &app.theme, cell, name, value, data, m);
    }
}

/// Name, value, points and colour of a graph.
type Chart<'a> = (&'static str, String, &'a VecDeque<f64>, Metric);

/// A table that uses the page's selection and can be clicked.
pub fn select_table(
    f: &mut Frame,
    app: &mut App,
    list: List,
    area: Rect,
    columns: Vec<(Column, Col)>,
    rows: &[Vec<Line<'static>>],
) {
    app.detail_selected = app.detail_selected.min(rows.len().saturating_sub(1));
    let selected = (!rows.is_empty()).then_some(app.detail_selected);
    let mut offset = app.detail_offset;
    let drawn = sort_table(f, app, list, area, columns, rows, selected, &mut offset);
    app.detail_offset = offset;
    app.hits.extend(drawn.into_iter().map(|(i, r)| (r, Hit::Row(i))));
}

fn processes(f: &mut Frame, app: &mut App, a: &Live, area: Rect) {
    app.follow_process(&a.id);
    let t = app.theme.clone();
    let [area, about] = Layout::vertical([Constraint::Min(0), Constraint::Length(4)]).areas(area);
    if let Some(row) = app.proc_rows.get(app.detail_selected) {
        let heading = title(
            &t,
            "Selected",
            format!("{} {}", row.proc.name, row.proc.pid),
            None,
        );
        let inner = panel(f, &t, about, heading, None);
        let callers = Tree::new(&app.snapshot.apps).callers(row.proc.pid);
        let names: Vec<String> = callers.iter().map(|p| format!("{} {}", p.name, p.pid)).collect();
        let room = inner.width.saturating_sub(12) as usize;
        let path = match (names.is_empty(), row.proc.ppid) {
            (true, 0) => "the kernel".to_owned(),
            (true, _) => "unknown".to_owned(),
            // The nearest callers matter most, so a long line loses its start.
            _ => cut_start(&names.join(" › "), room),
        };
        let line = |name: &str, text: String| {
            Line::from(vec![
                Span::styled(format!("{name:<12}"), t.dimmed()),
                Span::raw(text),
            ])
        };
        let command = cut(&row.proc.command, room);
        put(f, inner, &[line("Started by", path), line("Command", command)]);
    }
    let text = format!(
        "{}   CPU {}   memory {}",
        a.processes.len(),
        percent(f64::from(a.cpu)),
        bytes(a.memory)
    );
    let area = panel(f, &t, area, title(&t, "Processes", text, None), None);
    let mut columns = vec![
        (text_column("PROCESS", 0), Col::Name),
        (text_column("PID", 8), Col::Pid),
        (column("CPU", 6), Col::Cpu),
        (column("MEM", 6), Col::Memory),
        (column("READ/s", 7), Col::ReadNow),
        (column("WRITE/s", 7), Col::WrittenNow),
    ];
    let wide = area.width >= 90;
    if wide {
        columns.insert(2, (text_column("USER", 9), Col::User));
    }
    let more = area.width >= 112;
    if more {
        columns.push((column("FILES", 6), Col::OpenFiles));
        columns.push((text_column("STATE", 9), Col::State));
    }
    let columns = sortable(app, List::Processes, columns);
    let width = rest(area, &columns);
    let rows: Vec<Vec<Line>> = app
        .proc_rows
        .iter()
        .map(|r| {
            let mut row = vec![
                process_name(&t, r, &a.id, width),
                Line::raw(r.proc.pid.to_string()),
                Line::raw(percent(f64::from(r.cpu))),
                Line::raw(bytes(r.memory)),
                Line::raw(rate(r.disk.read)),
                Line::raw(rate(r.disk.written)),
            ];
            if wide {
                row.insert(2, Line::raw(app.user(r.proc.uid)));
            }
            if more {
                let files = r.proc.open_files.map_or_else(|| "?".into(), |n| n.to_string());
                // Close to its limit an app starts to fail.
                let limit = r.proc.files_limit.unwrap_or(u64::MAX);
                let full = u64::from(r.proc.open_files.unwrap_or(0)) * 10 >= limit.saturating_mul(8);
                let warn = |on: bool| Style::new().fg(if on { t.warn } else { t.text });
                let sign = if full { "!" } else { "" };
                row.push(Line::styled(format!("{files}{sign}"), warn(full)));
                let stuck = matches!(r.proc.state, 'D' | 'Z');
                row.push(Line::styled(state_name(r.proc.state), warn(stuck)));
            }
            row
        })
        .collect();
    select_table(f, app, List::Processes, area, columns, &rows);
}

/// `├─▾ name  command`, with the app's name when it is another app.
fn process_name(t: &Theme, r: &ProcRow, own: &AppId, width: usize) -> Line<'static> {
    let sign = match r.open {
        Some(true) => "▾ ",
        Some(false) => "▸ ",
        None if r.guide.is_empty() => "  ",
        None => "─ ",
    };
    let mut name = r.proc.name.clone();
    if r.open == Some(false) {
        name.push_str(&format!(" ({})", r.count));
    }
    let mut extra = r.proc.command.clone();
    if r.app != *own {
        extra = format!("app: {}  {extra}", r.app.id);
    }
    let room = width.saturating_sub(r.guide.chars().count() + 2);
    let name = cut(&name, room);
    let rest = room.saturating_sub(name.chars().count() + 2);
    Line::from(vec![
        Span::styled(r.guide.clone(), t.dimmed()),
        Span::styled(sign, t.dimmed()),
        Span::raw(name),
        Span::styled(format!("  {}", cut(&extra, rest)), t.dimmed()),
    ])
}

fn connections(f: &mut Frame, app: &mut App, a: &Live, area: Rect) {
    let heading = title(
        &app.theme,
        "Connections",
        a.connections.len().to_string(),
        Some(Metric::Net),
    );
    let area = panel(f, &app.theme, area, heading, Some(Metric::Net));
    if a.connections.is_empty() {
        put(
            f,
            area,
            &[Line::styled("No recent connections", app.theme.dimmed())],
        );
        return;
    }
    let (quality, own) = (area.width >= 92, area.width >= 128);
    let mut columns = vec![
        (text_column("CONNECTED WITH", 0), Col::Where),
        (text_column(" PORT", 18), Col::Port),
        (text_column("INTERFACE", 15), Col::Via),
    ];
    if quality {
        columns.push((column("DELAY", 7), Col::Delay));
        columns.push((column("RESENT", 7), Col::Resent));
    }
    if own {
        columns.push((column("OWN PORT", 8), Col::OwnPort));
        columns.push((column("PID", 8), Col::Pid));
    }
    columns.push((column("↓/s", 7), Col::Down));
    columns.push((column("↑/s", 7), Col::Up));
    let columns = sortable(app, List::Connections, columns);
    let width = rest(area, &columns);
    let rows: Vec<Vec<Line>> = sorted_connections(app, a)
        .iter()
        .map(|c| {
            let mut row = vec![
                Line::raw(app.names.text(c.remote, width)),
                Line::raw(cut(&port_text(c.proto, c.remote_port), 18)),
                Line::raw(cut(c.via.as_deref().unwrap_or("?"), 15)),
            ];
            if quality {
                row.push(Line::raw(delay_text(c)));
                row.push(Line::raw(match c.resent {
                    0 => "·".to_owned(),
                    n => n.to_string(),
                }));
            }
            if own {
                row.push(Line::raw(c.local_port.to_string()));
                row.push(Line::raw(c.pid.to_string()));
            }
            row.push(Line::raw(rate(c.rate.received)));
            row.push(Line::raw(rate(c.rate.sent)));
            row
        })
        .collect();
    let before = a.ports.len();
    let selected = app.detail_selected.checked_sub(before);
    let mut offset = app.detail_offset;
    let bars = app.bars.len();
    let drawn = sort_table(
        f,
        app,
        List::Connections,
        area,
        columns,
        &rows,
        selected,
        &mut offset,
    );
    app.detail_offset = offset;
    if let Some(bar) = app.bars.get_mut(bars) {
        bar.first = before;
    }
    app.hits
        .extend(drawn.into_iter().map(|(i, r)| (r, Hit::Row(before + i))));
}

/// What to say when there is no tree to show.
fn no_files(app: &App, id: &AppId) -> Option<String> {
    match &app.files {
        _ if !app.follows_files() => Some("To follow files: press c, then Tab until it says files".into()),
        _ if app.server.is_none() && app.no_service.is_some() => {
            Some("Watching files needs the AppScope service".into())
        }
        Some(f) if f.app == *id => match &f.error {
            Some(e) => Some(format!("Cannot watch files: {e}")),
            None if f.is_empty() => Some("Watching… no file touched yet".into()),
            None => None,
        },
        _ => Some("Watching… no file touched yet".into()),
    }
}

/// `26   read 1.2M/s   write 3.4M/s   56 operations/s`
fn activity(files: &Files) -> String {
    let (n, _, now) = files.summary();
    format!(
        "{n}   read {}/s   write {}/s   {} operations/s",
        bytes(now.io.read),
        bytes(now.io.written),
        now.reads + now.writes + now.opens
    )
}

fn tree_name(t: &Theme, r: &Row, width: usize) -> Line<'static> {
    let sign = match r.open {
        Some(true) => "▾ ",
        Some(false) => "▸ ",
        None => "  ",
    };
    let count = if r.open == Some(false) {
        format!(" ({})", r.files)
    } else {
        String::new()
    };
    let indent = "  ".repeat(r.depth);
    let room = width.saturating_sub(indent.len() + 2 + count.len());
    // Files in use right now stand out, folders only through their sign.
    let busy = r.now != FileOps::default();
    let style = match (r.open, busy) {
        (None, true) => Style::new().fg(t.metric(Metric::Disk)),
        (None, false) => t.dimmed(),
        _ => Style::new().fg(t.text),
    };
    let sign_style = if busy {
        Style::new().fg(t.metric(Metric::Disk))
    } else {
        t.dimmed()
    };
    Line::from(vec![
        Span::raw(indent),
        Span::styled(sign, sign_style),
        Span::styled(cut_start(&r.name, room), style),
        Span::styled(count, t.dimmed()),
    ])
}

fn side_tree(f: &mut Frame, app: &mut App, id: &AppId, area: Rect) {
    let t = &app.theme.clone();
    let text = no_files(app, id);
    let (Some(files), None) = (&app.files, &text) else {
        let inner = files_box(f, t, area, String::new());
        return put(f, inner, &[Line::styled(text.unwrap_or_default(), t.dimmed())]);
    };
    let (n, _, now) = files.summary();
    let head = format!("{n}   {} operations/s", now.reads + now.writes + now.opens);
    let area = files_box(f, t, area, head);
    let columns = vec![
        (text_column("FILES (f for all)", 0), Col::Name),
        (column("READ", 6), Col::Read),
        (column("WRITE", 6), Col::Written),
    ];
    let columns = sortable(app, List::Files, columns);
    let width = rest(area, &columns);
    let rows: Vec<Vec<Line>> = files
        .rows(&app.sorting)
        .iter()
        .map(|r| {
            vec![
                tree_name(t, r, width),
                Line::raw(rate(r.total.io.read)),
                Line::raw(rate(r.total.io.written)),
            ]
        })
        .collect();
    scroll_table(f, app, List::Files, area, columns, &rows);
}

fn files_box(f: &mut Frame, t: &Theme, area: Rect, value: String) -> Rect {
    panel(
        f,
        t,
        area,
        title(t, "Files", value, Some(Metric::Disk)),
        Some(Metric::Disk),
    )
}

fn files(f: &mut Frame, app: &mut App, id: &AppId, area: Rect) {
    let t = app.theme.clone();
    let text = no_files(app, id);
    let (Some(files), None) = (&app.files, &text) else {
        let inner = files_box(f, &t, area, String::new());
        return put(f, inner, &[Line::styled(text.unwrap_or_default(), t.dimmed())]);
    };
    let area = files_box(f, &t, area, activity(files));
    let note = "Since you selected this app. Includes reads from memory; colored files are in use now.";
    put(f, area, &[Line::styled(note, t.dimmed())]);
    let area = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    let all = files.rows(&app.sorting);
    app.follow_file(all);
    let mut columns = vec![
        (text_column("FOLDERS AND FILES", 0), Col::Name),
        (column("READ/s", 7), Col::ReadNow),
        (column("WRITE/s", 7), Col::WrittenNow),
    ];
    let wide = area.width >= 90;
    if wide {
        columns.extend([
            (column("READ", 7), Col::Read),
            (column("WRITTEN", 7), Col::Written),
            (column("OPENED", 7), Col::Opened),
            (column("OPS/s", 7), Col::Ops),
        ]);
    }
    let columns = sortable(app, List::Files, columns);
    let width = rest(area, &columns);
    let amount = |n: u64| {
        let style = if n == 0 {
            t.dimmed()
        } else {
            Style::new().fg(t.metric(Metric::Disk))
        };
        Line::styled(rate(n), style)
    };
    let number = |n: u64| {
        if n == 0 {
            Line::styled("·", t.dimmed())
        } else {
            Line::raw(n.to_string())
        }
    };
    let rows: Vec<Vec<Line>> = app
        .file_rows
        .iter()
        .map(|r| {
            let mut row = vec![
                tree_name(&t, r, width),
                amount(r.now.io.read),
                amount(r.now.io.written),
            ];
            if wide {
                row.extend([
                    Line::raw(rate(r.total.io.read)),
                    Line::raw(rate(r.total.io.written)),
                    number(r.total.opens),
                    number(r.now.reads + r.now.writes + r.now.opens),
                ]);
            }
            row
        })
        .collect();
    select_table(f, app, List::Files, area, columns, &rows);
}

/// `full` is the tab of its own; otherwise it is a part of the side.
fn space_table(f: &mut Frame, app: &mut App, id: &AppId, area: Rect, full: bool) {
    let t = app.theme.clone();
    let items = app.space.get(id).map(|(_, items)| items.clone());
    let total = items
        .as_ref()
        .map_or_else(String::new, |list| bytes(list.iter().map(|i| i.bytes).sum()));
    let heading = title(&t, "Disk space", total, Some(Metric::Disk));
    let mut area = panel(f, &t, area, heading, Some(Metric::Disk));
    let text = match &items {
        Some(list) if list.is_empty() => "No package or folders found for this app",
        Some(_) if full => "Folders are matched by name, so check them before you delete anything.",
        Some(_) => "",
        None if app.server.is_some() => "Not available for a server yet",
        None if app.live_app(id).is_none() => "Not running, so its folders are not known",
        None => "Measuring… big folders can take a while",
    };
    if !text.is_empty() {
        put(f, area, &[Line::styled(text, t.dimmed())]);
        area.y += 1;
        area.height = area.height.saturating_sub(1);
    }
    let Some(mut items) = items.filter(|list| !list.is_empty()) else {
        return;
    };
    let mut columns = vec![
        (text_column("WHAT", if full { 24 } else { 12 }), Col::What),
        (column("SIZE", 7), Col::Size),
        (text_column("WHERE", 0), Col::Where),
    ];
    if full {
        columns.push((text_column("FOUND BY", 9), Col::Match));
    }
    let columns = sortable(app, List::Space, columns);
    let width = rest(area, &columns);
    let found = |i: &Item| if i.guess { "name" } else { "package" };
    app.sorting.sort(List::Space, &mut items, |col, i| match col {
        Col::What => i.what.into(),
        Col::Where => i.place.as_str().into(),
        Col::Match => found(i).into(),
        _ => i.bytes.into(),
    });
    let rows: Vec<Vec<Line>> = items
        .iter()
        .map(|i| {
            let mut row = vec![
                Line::raw(i.what),
                Line::raw(bytes(i.bytes)),
                Line::raw(cut_start(&i.place, width)),
            ];
            if full {
                row.push(Line::styled(found(i), t.dimmed()));
            }
            row
        })
        .collect();
    if full {
        select_table(f, app, List::Space, area, columns, &rows);
    } else {
        scroll_table(f, app, List::Space, area, columns, &rows);
    }
}

fn history(f: &mut Frame, app: &App, id: &AppId, area: Rect) {
    let t = &app.theme;
    let (step, points) = match &app.history {
        _ if app.server.is_some() => {
            let text = "For a server there is only live data";
            return put(f, area, &[Line::styled(text, t.dimmed())]);
        }
        _ if app.no_service.is_some() => {
            return put(
                f,
                area,
                &[Line::styled("History needs the AppScope service", t.dimmed())],
            );
        }
        Some((a, step, points)) if a == id && !points.is_empty() => (*step, points),
        _ => return put(f, area, &[Line::styled("Loading…", t.dimmed())]),
    };
    let sum = |get: fn(&HistoryPoint) -> f64| -> f64 { points.iter().map(get).sum() };
    let width = (area.width.saturating_sub(3) / 2) as usize * 2;
    // Stretch or shrink to fill the width: the graph draws one dot per value.
    let fit = |get: fn(&HistoryPoint) -> f64| -> VecDeque<f64> {
        let n = points.len();
        (0..width)
            .map(|i| {
                let from = i * n / width;
                let to = ((i + 1) * n / width).clamp(from + 1, n);
                points[from..to].iter().map(get).fold(0.0, f64::max)
            })
            .collect()
    };
    let range = if app.range == Range::Live {
        Range::Today
    } else {
        app.range
    };
    let text = format!(
        "{} in steps of {}. Press t for another range; updated every minute.",
        range.label(),
        duration(step as u64)
    );
    put(
        f,
        Rect {
            x: area.x + 1,
            ..area
        },
        &[Line::styled(text, t.dimmed())],
    );
    let area = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    let cpu = fit(|p| p.cpu_secs);
    let down = fit(|p| p.net.received as f64);
    let up = fit(|p| p.net.sent as f64);
    let read = fit(|p| p.disk.read as f64);
    let written = fit(|p| p.disk.written as f64);
    let both = fit(|p| p.net.total() as f64);
    let size = |get: fn(&HistoryPoint) -> f64| bytes(sum(get) as u64);
    charts(
        f,
        app,
        area,
        [
            (
                "CPU time",
                duration(sum(|p| p.cpu_secs) as u64),
                &cpu,
                Metric::Cpu,
            ),
            ("All traffic", size(|p| p.net.total() as f64), &both, Metric::Net),
            ("Downloaded", size(|p| p.net.received as f64), &down, Metric::Net),
            ("Uploaded", size(|p| p.net.sent as f64), &up, Metric::Net),
            (
                "Read from disk",
                size(|p| p.disk.read as f64),
                &read,
                Metric::Disk,
            ),
            (
                "Written to disk",
                size(|p| p.disk.written as f64),
                &written,
                Metric::Disk,
            ),
        ],
    );
}
