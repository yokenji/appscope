//! The app, network and disk lists.

use appscope_common::{AppId, AppKind, LinkKind, Proto, Reach, Scope, UdpCount};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::widgets::{
    alarm_cell, bar, column, cut, panel, scroll_table, sort_table, sortable, text_column, title,
};
use crate::app::{App, Entry, Hit, Range, View, count};
use crate::format::{bytes, duration, percent, port_name, rate};
use crate::sort::{Col, List, Value};
use crate::theme::{Metric, Theme};

pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    match app.view {
        View::Network => network(f, app, area),
        View::Disk => {
            let rows = app.snapshot.system.filesystems.len() as u16;
            let [list, disks] =
                Layout::vertical([Constraint::Min(6), Constraint::Length(rows + 3)]).areas(area);
            apps(f, app, list);
            filesystems(f, app, disks);
        }
        _ => apps(f, app, area),
    }
}

fn heading(app: &App, name: &str, n: usize) -> Line<'static> {
    let t = &app.theme;
    let mut line = title(t, name, n.to_string(), None);
    if !app.search.is_empty() {
        line.push_span(Span::styled(format!("  / {}", app.search), t.strong()));
    }
    if app.loading_range() {
        line.push_span(Span::styled("  loading…", t.dimmed()));
    } else if app.range != Range::Live {
        line.push_span(Span::styled(
            format!("  totals: {}", app.range.label().to_lowercase()),
            t.dimmed(),
        ));
    }
    line
}

pub fn name(t: &Theme, id: &AppId, running: bool) -> Line<'static> {
    let mut spans = vec![Span::styled(
        id.id.clone(),
        if running {
            Style::new().fg(t.text)
        } else {
            t.dimmed()
        },
    )];
    let tag = match id.kind {
        _ if !running => " (ended)",
        AppKind::Container => " docker",
        AppKind::Service => " service",
        _ => "",
    };
    spans.push(Span::styled(
        tag,
        Style::new().fg(t.dim).remove_modifier(Modifier::BOLD),
    ));
    Line::from(spans)
}

fn apps(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let entries = app.entries();
    let inner = panel(
        f,
        &t,
        area,
        heading(
            app,
            if app.view == View::Disk {
                "Disk use"
            } else {
                "Apps"
            },
            entries.len(),
        ),
        None,
    );
    let w = inner.width;
    let live = app.range == Range::Live;
    let disk_view = app.view == View::Disk;
    let show_up = w >= 72;
    let show_disk = w >= 92 || disk_view;
    let show_port = w >= 104;
    let show_gpu = w >= 112 && live;

    let list = if disk_view { List::DiskUse } else { List::Apps };
    let mut columns = vec![(text_column("APP", 0), Col::Name)];
    if !disk_view {
        if live {
            columns.push((text_column("", 8), Col::Cpu));
        }
        columns.push((column(if live { "CPU  " } else { "CPU" }, 8), Col::Cpu));
        columns.push((column("MEM", 6), Col::Memory));
        columns.push((column("↓", 7), Col::Down));
        if show_up {
            columns.push((column("↑", 7), Col::Up));
        }
    }
    if show_disk {
        columns.push((column("READ", 7), Col::Read));
        columns.push((column("WRITE", 7), Col::Written));
    }
    if show_port && !disk_view {
        columns.push((column("PORT", 6), Col::Port));
    }
    if show_gpu && !disk_view {
        columns.push((column("GPU", 6), Col::Gpu));
    }
    let columns = sortable(app, list, columns);

    let number = |n: u64, m: Metric| {
        let style = if n == 0 {
            t.dimmed()
        } else {
            Style::new().fg(t.metric(m))
        };
        Line::styled(rate(n), style)
    };
    let cells = |e: &Entry| -> Vec<Line<'static>> {
        let mut row = vec![name(&t, &e.id, e.live.is_some())];
        if !disk_view {
            if live {
                row.push(Line::from(bar(&t, e.cpu / 100.0, 8, Metric::Cpu)));
                let share = e.cpu / 100.0;
                let style = Style::new().fg(if share >= 0.75 {
                    t.level(Metric::Cpu, share)
                } else {
                    t.text
                });
                row.push(Line::styled(percent(e.cpu) + alarm_cell(share), style));
            } else {
                row.push(Line::raw(duration(e.cpu as u64)));
            }
            row.push(if e.live.is_some() {
                Line::raw(bytes(e.memory))
            } else {
                Line::styled("·", t.dimmed())
            });
            // Not counted is not the same as zero.
            let known = !live || e.live.is_none_or(|i| app.snapshot.apps[i].net_known);
            let traffic = |n| {
                if known {
                    number(n, Metric::Net)
                } else {
                    Line::styled("?", t.dimmed())
                }
            };
            row.push(traffic(e.net.received));
            if show_up {
                row.push(traffic(e.net.sent));
            }
        }
        let running = e.live.map(|i| &app.snapshot.apps[i]);
        if show_disk {
            // Say so when a number is unknown instead of showing a wrong zero.
            let unknown = live && running.is_some_and(|a| !a.disk_known) && e.disk.total() == 0;
            for n in [e.disk.read, e.disk.written] {
                row.push(if unknown {
                    Line::styled("?", t.dimmed())
                } else {
                    number(n, Metric::Disk)
                });
            }
        }
        if show_port && !disk_view {
            row.push(
                e.top_port
                    .map_or_else(|| Line::raw(""), |p| Line::raw(p.to_string())),
            );
        }
        if show_gpu && !disk_view {
            let gpu = running.map(|a| app.gpu_of(a).busy).unwrap_or_default();
            row.push(if gpu < 0.05 {
                Line::styled("·", t.dimmed())
            } else {
                Line::raw(percent(f64::from(gpu)))
            });
        }
        row
    };

    let mut rows = Vec::new();
    for e in &entries {
        rows.push(cells(e));
        let running = e.live.map(|i| &app.snapshot.apps[i]);
        if app.view == View::Apps && app.expanded.contains(&e.id) {
            for p in running.map(|a| app.expanded_processes(a)).unwrap_or_default() {
                let mut row = vec![Line::from(vec![
                    Span::styled(format!("  └ {:>7} ", p.pid), t.dimmed()),
                    Span::raw(p.name.clone()),
                ])];
                if live {
                    row.push(Line::from(bar(&t, f64::from(p.cpu) / 100.0, 8, Metric::Cpu)));
                    row.push(Line::raw(percent(f64::from(p.cpu)) + alarm_cell(0.0)));
                } else {
                    row.push(Line::raw(""));
                }
                row.push(Line::raw(bytes(p.memory)));
                row.push(Line::raw(""));
                if show_up {
                    row.push(Line::raw(""));
                }
                if show_disk && live {
                    row.push(number(p.disk.read, Metric::Disk));
                    row.push(number(p.disk.written, Metric::Disk));
                }
                rows.push(row);
            }
        }
    }
    if rows.is_empty() {
        let text = if app.search.is_empty() {
            "Loading…"
        } else {
            "Nothing matches your search"
        };
        f.buffer_mut()
            .set_line(inner.x, inner.y + 1, &Line::styled(text, t.dimmed()), inner.width);
    }
    let selected = app.row;
    let mut offset = app.offset;
    let drawn = sort_table(f, app, list, inner, columns, &rows, selected, &mut offset);
    app.offset = offset;
    app.hits.extend(drawn.into_iter().map(|(i, r)| (r, Hit::Row(i))));
}

/// How to call the machine on screen.
fn here(server: bool) -> &'static str {
    if server { "itself" } else { "this PC" }
}

pub fn scope_name(s: Option<Scope>, server: bool) -> &'static str {
    match s {
        Some(Scope::Internet) => "internet",
        Some(Scope::Lan) => "network",
        Some(Scope::Local) => here(server),
        None => "",
    }
}

/// Who can connect to an open port.
pub fn reach_text(reach: Reach, published: Option<u16>, server: bool) -> String {
    let who = match reach {
        Reach::ThisPc => format!("only {}", here(server)),
        Reach::Docker => "only Docker containers".into(),
        Reach::Network => "the network".into(),
    };
    match published {
        Some(port) => format!("{who}, as port {port}"),
        None => who,
    }
}

fn reach_line(t: &Theme, reach: Reach, published: Option<u16>, server: bool) -> Line<'static> {
    let style = match reach {
        Reach::Network => Style::new().fg(t.warn),
        _ => t.dimmed(),
    };
    Line::styled(reach_text(reach, published, server), style)
}

pub fn kind_name(kind: LinkKind, server: bool) -> &'static str {
    match kind {
        LinkKind::Wifi => "Wi-Fi",
        LinkKind::Ethernet => "cable",
        LinkKind::Vpn => "VPN",
        LinkKind::Docker => "Docker",
        LinkKind::ThisPc => here(server),
        LinkKind::Other => "virtual",
    }
}

pub fn port_text(proto: Proto, port: u16) -> String {
    let proto = if proto == Proto::Tcp { "tcp" } else { "udp" };
    format!("{port:>5} {proto} {}", port_name(port))
}

fn network(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let rows = app.port_rows();
    let open = app.open_ports;
    let list_name = match (open, &app.server) {
        (true, _) => "Open ports",
        (false, Some(_)) if app.snapshot.udp != UdpCount::Yes => "Apps by port, TCP only",
        (false, _) => "Apps by port",
    };
    let mut head = heading(app, list_name, rows.len());
    if app.snapshot.missed_net > 0 {
        let text = format!("  ! {} not counted", bytes(app.snapshot.missed_net));
        head.push_span(Span::styled(text, Style::new().fg(t.warn)));
    }
    let inner = panel(f, &t, area, head, Some(Metric::Net));
    let max = rows.iter().map(|r| r.traffic.total()).max().unwrap_or(0).max(1) as f64;
    let wide = inner.width >= 84;
    let port_width = if inner.width >= 76 { 24 } else { 20 };
    let mut columns = vec![
        (text_column("APP", 0), Col::Name),
        (text_column(" PORT", port_width), Col::Port),
        if open {
            (
                text_column("CAN BE REACHED BY", if wide { 34 } else { 22 }),
                Col::Where,
            )
        } else {
            (text_column("WHERE", 8), Col::Where)
        },
        (column("↓", 7), Col::Down),
        (column("↑", 7), Col::Up),
    ];
    let wide = wide && !open;
    if wide {
        columns.push((text_column("SHARE", 12), Col::Total));
    }
    let columns = sortable(app, List::AppPorts, columns);
    let lines: Vec<Vec<Line>> = rows
        .iter()
        .map(|r| {
            let running = app.live_app(&r.app).is_some();
            let mut port = port_text(r.proto, r.port);
            if r.listening && !open {
                port.push_str(" (own)");
            }
            let number = |n: u64| {
                Line::styled(
                    rate(n),
                    Style::new().fg(if n == 0 { t.dim } else { t.metric(Metric::Net) }),
                )
            };
            let mut row = vec![
                name(&t, &r.app, running),
                Line::raw(cut(&port, port_width as usize)),
                match r.reach.filter(|_| open) {
                    Some(reach) => reach_line(&t, reach, r.published, app.server.is_some()),
                    None => Line::styled(scope_name(r.scope, app.server.is_some()), t.dimmed()),
                },
                number(r.traffic.received),
                number(r.traffic.sent),
            ];
            if wide {
                // Never red here: a big share is not a problem.
                let share = r.traffic.total() as f64 / max;
                row.push(Line::from(bar(&t, share * 0.74, 12, Metric::Net)));
            }
            row
        })
        .collect();
    if lines.is_empty() {
        let text = match (&app.no_service, app.search.is_empty()) {
            (_, true) if open => "No open ports found",
            _ if app.server.as_ref().is_some_and(|s| s.as_root()) && app.search.is_empty() => {
                match app.snapshot.udp {
                    UdpCount::Yes => "No traffic at the moment",
                    _ => "No TCP traffic at the moment",
                }
            }
            _ if app.server.is_some() && app.search.is_empty() => {
                "No TCP traffic of your own apps; connect with sudo to see the others"
            }
            (Some(_), _) => "Traffic per app needs the AppScope service",
            (None, true) => "No traffic at the moment",
            (None, false) => "Nothing matches your search",
        };
        f.buffer_mut()
            .set_line(inner.x, inner.y + 1, &Line::styled(text, t.dimmed()), inner.width);
    }
    let selected = app.row;
    let mut offset = app.offset;
    let drawn = sort_table(
        f,
        app,
        List::AppPorts,
        inner,
        columns,
        &lines,
        selected,
        &mut offset,
    );
    app.offset = offset;
    app.hits.extend(drawn.into_iter().map(|(i, r)| (r, Hit::Row(i))));
}

pub fn filesystems(f: &mut Frame, app: &mut App, area: Rect) {
    let t = &app.theme.clone();
    let mut list = app.snapshot.system.filesystems.clone();
    let share = |d: &appscope_common::Filesystem| d.used as f64 / d.total.max(1) as f64;
    app.sorting
        .sort(List::FileSystems, &mut list, |col, d| match col {
            Col::Name => d.mount.as_str().into(),
            Col::Free => d.total.saturating_sub(d.used).into(),
            _ => Value::Number(share(d)),
        });
    let text = count(list.len(), "file system", "file systems");
    let inner = panel(f, t, area, title(t, "Disk space", text, None), Some(Metric::Disk));
    let width = (inner.width / 3).max(8);
    let rows: Vec<Vec<Line>> = list
        .iter()
        .map(|d| {
            let share = share(d);
            vec![
                Line::raw(d.mount.clone()),
                Line::from(bar(t, share, width as usize, Metric::Disk)),
                Line::raw(format!("{:.0}%{}", share * 100.0, alarm_cell(share))),
                Line::raw(bytes(d.total.saturating_sub(d.used))),
            ]
        })
        .collect();
    let columns = vec![
        (text_column("MOUNTED AT", 0), Col::Name),
        (text_column("", width), Col::Used),
        (column("USED  ", 7), Col::Used),
        (column("FREE", 7), Col::Free),
    ];
    let columns = sortable(app, List::FileSystems, columns);
    scroll_table(f, app, List::FileSystems, inner, columns, &rows);
}
