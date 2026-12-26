//! Everything about the PC that does not belong to one app.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::detail::select_table;
use super::lists::{filesystems, kind_name};
use super::widgets::{
    alarm, alarm_cell, bar, column, gap, graph, panel, scroll_table, sortable, text_column, title,
};
use crate::app::App;
use crate::format::{bytes, duration, percent, rate};
use crate::sort::{Col, List};
use crate::theme::Metric;

pub fn page(f: &mut Frame, app: &mut App, area: Rect) {
    let server = app.server.is_some();
    let theme = app.theme.clone();
    let system = app.snapshot.system.clone();
    let (t, s) = (&theme, &system);
    let [left, right] = Layout::horizontal([Constraint::Fill(1); 2])
        .spacing(gap(t))
        .areas(area);
    let cores = s.cores.len() as u16;
    let [cpu, mem, disks] = Layout::vertical([
        Constraint::Min(5),
        Constraint::Length(6),
        Constraint::Length(s.disks.len() as u16 + 3),
    ])
    .areas(left);

    let text = format!(
        "{}   load {:.1} {:.1} {:.1}",
        percent(f64::from(s.cpu)),
        s.load[0],
        s.load[1],
        s.load[2]
    );
    let inner = panel(
        f,
        t,
        cpu,
        title(t, "CPU", text, Some(Metric::Cpu)),
        Some(Metric::Cpu),
    );
    // Two columns of cores when they do not fit below each other.
    let sides = if cores + 3 > inner.height { 2 } else { 1 };
    let lines = cores.div_ceil(sides).min(inner.height);
    let each = inner.width / sides;
    for (i, busy) in s.cores.iter().enumerate() {
        let (side, row) = (i as u16 / lines.max(1), i as u16 % lines.max(1));
        if side >= sides {
            break;
        }
        let share = f64::from(*busy) / 100.0;
        let mut line = vec![Span::styled(format!("{i:>2} "), t.dimmed())];
        line.extend(bar(t, share, each.saturating_sub(12) as usize, Metric::Cpu));
        line.push(Span::raw(format!("{:>6}", percent(f64::from(*busy)))));
        f.buffer_mut()
            .set_line(inner.x + side * each, inner.y + row, &Line::from(line), each);
    }
    let plot = Rect {
        y: inner.y + lines,
        height: inner.height - lines,
        ..inner
    };
    graph(f.buffer_mut(), t, plot, &app.system.cpu, Some(100.0), Metric::Cpu);

    let share = s.mem_used as f64 / s.mem_total.max(1) as f64;
    let text = format!("{} of {}{}", bytes(s.mem_used), bytes(s.mem_total), alarm(share));
    let inner = panel(
        f,
        t,
        mem,
        title(t, "Memory", text, Some(Metric::Memory)),
        Some(Metric::Memory),
    );
    let plot = Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    };
    graph(
        f.buffer_mut(),
        t,
        plot,
        &app.system.memory,
        Some(1.0),
        Metric::Memory,
    );
    if inner.height > 0 {
        let share = s.swap_used as f64 / s.swap_total.max(1) as f64;
        let mut line = vec![Span::styled("swap ", t.dimmed())];
        line.extend(bar(
            t,
            share,
            inner.width.saturating_sub(22) as usize,
            Metric::Memory,
        ));
        line.push(Span::raw(format!(
            " {} of {}",
            bytes(s.swap_used),
            bytes(s.swap_total)
        )));
        f.buffer_mut()
            .set_line(inner.x, inner.bottom() - 1, &Line::from(line), inner.width);
    }

    let inner = panel(
        f,
        t,
        disks,
        title(t, "Disks", String::new(), None),
        Some(Metric::Disk),
    );
    // The names matter more when there is little room.
    let delay = inner.width >= 44;
    let mut columns = vec![
        (text_column("DISK", 0), Col::Name),
        (column("READ/s", 8), Col::ReadNow),
        (column("WRITE/s", 8), Col::WrittenNow),
        (column("BUSY  ", 8), Col::Busy),
    ];
    if delay {
        columns.push((column("DELAY", 7), Col::Delay));
    }
    let columns = sortable(app, List::Disks, columns);
    let mut list = s.disks.clone();
    app.sorting.sort(List::Disks, &mut list, |col, d| match col {
        Col::Name => d.name.as_str().into(),
        Col::ReadNow => d.rate.read.into(),
        Col::WrittenNow => d.rate.written.into(),
        Col::Delay => d.wait_ms.into(),
        _ => d.busy.into(),
    });
    let rows: Vec<Vec<Line>> = list
        .iter()
        .map(|d| {
            let busy = f64::from(d.busy);
            let mut row = vec![
                Line::raw(d.name.clone()),
                Line::raw(rate(d.rate.read)),
                Line::raw(rate(d.rate.written)),
                Line::raw(percent(busy) + alarm_cell(busy / 100.0)),
            ];
            if delay {
                row.push(Line::raw(format!("{:.1}ms", d.wait_ms)));
            }
            row
        })
        .collect();
    scroll_table(f, app, List::Disks, inner, columns, &rows);

    let gpus = app.gpus.len().max(1) as u16;
    let [state, gpu, net, space] = Layout::vertical([
        Constraint::Length(s.temperatures.len() as u16 + 5),
        Constraint::Length(gpus + 2),
        Constraint::Min(4),
        Constraint::Length(s.filesystems.len() as u16 + 3),
    ])
    .areas(right);

    let inner = panel(f, t, state, title(t, "State", String::new(), None), None);
    let mut lines = vec![Line::from(vec![
        Span::styled("Running for   ", t.dimmed()),
        Span::raw(duration(s.uptime_secs)),
    ])];
    if let Some(b) = &s.battery {
        let low = b.percent <= 15 && b.status == "Discharging";
        let style = Style::new().fg(if low { t.critical } else { t.text });
        lines.push(Line::from(vec![
            Span::styled("Battery       ", t.dimmed()),
            Span::styled(
                format!(
                    "{}% {}{}",
                    b.percent,
                    b.status.to_lowercase(),
                    if low { " !" } else { "" }
                ),
                style,
            ),
        ]));
    }
    for (name, degrees) in &s.temperatures {
        let color = match degrees {
            90.0.. => t.critical,
            80.0.. => t.warn,
            _ => t.text,
        };
        let sign = if *degrees >= 90.0 { " !" } else { "" };
        lines.push(Line::from(vec![
            Span::styled(format!("{name:<14}"), t.dimmed()),
            Span::styled(format!("{degrees:.0}°C{sign}"), Style::new().fg(color)),
        ]));
    }
    // Work that had to wait says more about a bottleneck than a busy percentage.
    let [cpu, memory, disk] = s.pressure;
    let style = Style::new().fg(if cpu.max(memory).max(disk) >= 25.0 {
        t.warn
    } else {
        t.text
    });
    let text = format!("CPU {cpu:.0}%  memory {memory:.0}%  disk {disk:.0}%");
    lines.push(Line::from(vec![
        Span::styled("Work waits    ", t.dimmed()),
        Span::styled(text, style),
    ]));
    for (i, l) in lines.iter().enumerate().take(inner.height as usize) {
        f.buffer_mut()
            .set_line(inner.x, inner.y + i as u16, l, inner.width);
    }

    let inner = panel(f, t, gpu, title(t, "GPU", String::new(), None), Some(Metric::Cpu));
    if server {
        let text = Line::styled("Not available for a server yet", t.dimmed());
        f.buffer_mut().set_line(inner.x, inner.y, &text, inner.width);
    }
    for (i, g) in app.gpus.iter().enumerate().take(inner.height as usize) {
        let mut line = vec![Span::styled(format!("{:<20.20} ", g.name), t.dimmed())];
        if g.asleep {
            line.push(Span::raw("asleep, saving power"));
        } else {
            line.extend(bar(t, f64::from(g.busy) / 100.0, 12, Metric::Cpu));
            line.push(Span::raw(format!(" {}", percent(f64::from(g.busy)))));
            if let Some((used, total)) = g.memory {
                line.push(Span::raw(format!("  {} of {}", bytes(used), bytes(total))));
            }
        }
        f.buffer_mut()
            .set_line(inner.x, inner.y + i as u16, &Line::from(line), inner.width);
    }

    let inner = panel(
        f,
        t,
        net,
        title(t, "Network interfaces", String::new(), None),
        Some(Metric::Net),
    );
    let mut list: Vec<_> = s.interfaces.iter().collect();
    list.sort_by_key(|i| (std::cmp::Reverse(i.rate.total()), !i.physical, i.name.clone()));
    app.sorting.sort(List::Interfaces, &mut list, |col, i| match col {
        Col::Name => i.name.as_str().into(),
        Col::Kind => kind_name(i.kind, server).into(),
        Col::Down => i.rate.received.into(),
        Col::Up => i.rate.sent.into(),
        _ => i.rate.total().into(),
    });
    let columns = vec![
        (text_column("INTERFACE", 0), Col::Name),
        (text_column("TYPE", 8), Col::Kind),
        (column("↓/s", 8), Col::Down),
        (column("↑/s", 8), Col::Up),
    ];
    let columns = sortable(app, List::Interfaces, columns);
    let rows: Vec<Vec<Line>> = list
        .iter()
        .map(|i| {
            vec![
                Line::raw(i.name.clone()),
                Line::styled(kind_name(i.kind, server), t.dimmed()),
                Line::raw(rate(i.rate.received)),
                Line::raw(rate(i.rate.sent)),
            ]
        })
        .collect();
    select_table(f, app, List::Interfaces, inner, columns, &rows);
    filesystems(f, app, space);
}
