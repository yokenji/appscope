//! Draws the state of the app.

mod detail;
mod lists;
mod logs;
mod popup;
mod servers;
mod system;
mod usage;
pub mod widgets;

pub use lists::scope_name;

use std::collections::VecDeque;

use appscope_common::AppId;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::{App, Hit, Range, Series, Tab, View, count};
use crate::format::{bytes, percent};
use crate::remote::clean;
use crate::theme::{Metric, Theme};
use appscope_common::UdpCount;
use widgets::{alarm, bar, cut, gap, graph, panel, text_inset, title};

/// From this width the selected app is shown next to the list.
const WIDE: u16 = 110;

/// The empty edge around everything: the same at every size, so that nothing
/// jumps while the window is resized. A row looks as large as two columns.
const SIDE: u16 = 2;
const ABOVE: u16 = 1;
const BELOW: u16 = 1;

pub fn draw(f: &mut Frame, app: &mut App) {
    app.hits.clear();
    app.tables.clear();
    app.bars.clear();
    app.scroll_from_top();
    let area = f.area();
    f.buffer_mut().set_style(area, app.theme.base());
    if area.width < 56 || area.height < 16 {
        f.buffer_mut().set_line(
            area.x,
            area.y,
            &Line::raw("Please make the window larger"),
            area.width,
        );
        return;
    }
    let window = area;
    let area = Rect {
        x: window.x + SIDE,
        y: window.y + ABOVE,
        width: window.width - 2 * SIDE,
        height: window.height - ABOVE - BELOW,
    };
    let banner = banner(app);
    let [head, note, body, foot] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(u16::from(banner.is_some())),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);
    header(f, app, head);
    if let Some(text) = banner {
        let style = Style::new().fg(app.theme.warn);
        let from = text_inset(&app.theme);
        f.buffer_mut().set_line(
            note.x + from,
            note.y,
            &Line::styled(text, style),
            note.width - 2 * from,
        );
    }
    if app.detail.is_some() {
        detail::page(f, app, body);
    } else if app.view == View::System {
        system::page(f, app, body);
    } else if app.on_servers() {
        app.side_files = false;
        servers::page(f, app, body);
    } else if app.on_usage() {
        app.side_files = false;
        usage::page(f, app, body);
    } else {
        app.side_files = false;
        app.follow_selection();
        let picked = app.picked();
        // Grows with the window, one row at a time.
        let top = (body.height / 4).clamp(5, 8);
        let [graphs, rest] = Layout::vertical([Constraint::Length(top), Constraint::Min(0)]).areas(body);
        match &picked {
            Some(id) => app_dashboard(f, app, id, graphs),
            None => dashboard(f, app, graphs),
        }
        // Without a picked app the list gets all the room.
        if window.width >= WIDE && picked.is_some() {
            let [list, side] = Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)])
                .spacing(gap(&app.theme))
                .areas(rest);
            lists::draw(f, app, list);
            detail::side(f, app, side);
        } else {
            lists::draw(f, app, rest);
        }
    }
    app.check_focus();
    footer(f, app, foot);
    popup::draw(f, app, window);
}

/// Why something is missing, where that matters.
fn banner(app: &App) -> Option<String> {
    let network = match &app.detail {
        Some((_, tab)) => *tab == Tab::Network,
        None => app.view == View::Network,
    };
    match (&app.no_service, &app.server, &app.snapshot.udp) {
        (Some(reason), Some(_), _) => Some(format!("! {reason}")),
        (Some(reason), None, _) => Some(format!(
            "! Limited data: {reason}. No traffic per app and no history. See README.md"
        )),
        (None, Some(_), UdpCount::Failed(why)) if network => {
            Some(format!("! UDP is not counted on this server: {}", clean(why)))
        }
        _ => None,
    }
}

/// The machine on the first line, and what to see of it on the second.
fn header(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let buf = f.buffer_mut();
    let from = text_inset(&t);
    let mut line = vec![Span::styled("AppScope", t.strong())];
    if let Some(server) = &app.server {
        let sudo = if server.rights.sudo { " sudo" } else { "" };
        let name = widgets::cut(&server.label(), (area.width as usize).saturating_sub(28));
        let style = Style::new().fg(t.accent).add_modifier(Modifier::BOLD);
        line.push(Span::styled(format!(" @ {name}{sudo}"), style));
    }
    buf.set_line(area.x + from, area.y, &Line::from(line), area.width - from);
    let warn = Style::new().fg(t.warn).add_modifier(Modifier::BOLD);
    let mut right = area.right() - from;
    if app.paused {
        right = right.saturating_sub(6);
        buf.set_string(right, area.y, "PAUSED", warn);
        right = right.saturating_sub(2);
    }
    // On a server only what is about that server.
    let here = app.server.as_ref().map(|s| s.label());
    let shown = |a: &&crate::alerts::Alert| a.active && (here.is_none() || a.server == here);
    let active = app.told.alerts.iter().filter(shown).count();
    if active > 0 {
        let text = format!("! {}: a", count(active, "alert", "alerts"));
        let w = text.len() as u16;
        right = right.saturating_sub(w);
        buf.set_string(right, area.y, &text, warn);
        app.hits.push((Rect::new(right, area.y, w, 1), Hit::Alerts));
    }
    let area = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };
    // The colour of a chosen tab is one wider than its text.
    let mut x = area.x + from - 1;
    let tab = |on: bool| {
        if on {
            Style::new()
                .fg(t.accent)
                .bg(t.selected)
                .add_modifier(Modifier::BOLD)
        } else {
            t.dimmed()
        }
    };
    for (i, v) in View::ALL.into_iter().enumerate() {
        // Inside an app the numbers belong to its tabs.
        let number = if app.detail.is_none() {
            (i + 1).to_string()
        } else {
            " ".into()
        };
        let text = format!(" {number} {} ", v.label());
        let w = text.len() as u16;
        buf.set_string(x, area.y, &text, tab(app.view == v && app.detail.is_none()));
        app.hits.push((Rect::new(x, area.y, w, 1), Hit::View(v)));
        x += w;
    }
    let label = |r: Range| match r {
        Range::Week => "7d",
        Range::Month => "30d",
        r => r.label(),
    };
    let width: u16 = Range::ALL.iter().map(|r| label(*r).len() as u16 + 2).sum();
    let mut right = (area.right() + 1 - from).saturating_sub(width);
    // A server keeps no history, so there is nothing to choose.
    if right > x && app.server.is_none() && !app.on_servers() {
        for r in Range::ALL {
            let text = format!(" {} ", label(r));
            let w = text.len() as u16;
            buf.set_string(right, area.y, &text, tab(app.range == r));
            app.hits.push((Rect::new(right, area.y, w, 1), Hit::Range(r)));
            right += w;
        }
    }
}

/// Four boxes of the same width; the last one takes what is left over.
fn four(t: &Theme, area: Rect) -> [Rect; 4] {
    let each = (area.width - 3 * gap(t)) / 4;
    let [a, b, c] = [Constraint::Length(each); 3];
    Layout::horizontal([a, b, c, Constraint::Min(0)])
        .spacing(gap(t))
        .areas(area)
}

/// Without decimals, to fit a narrow panel.
fn whole(n: u64) -> String {
    let text = bytes(n);
    match text.split_once('.') {
        Some((n, rest)) => format!("{n}{}", &rest[1..]),
        None => text,
    }
}

fn dashboard(f: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let s = &app.snapshot.system;
    let areas = four(t, area);

    let share = f64::from(s.cpu) / 100.0;
    let heading = title(
        t,
        "CPU",
        percent(f64::from(s.cpu)) + alarm(share),
        Some(Metric::Cpu),
    );
    let inner = panel(f, t, areas[0], heading, Some(Metric::Cpu));
    graph(
        f.buffer_mut(),
        t,
        inner,
        &app.system.cpu,
        Some(100.0),
        Metric::Cpu,
    );

    let share = s.mem_used as f64 / s.mem_total.max(1) as f64;
    let text = format!("{}/{}{}", whole(s.mem_used), whole(s.mem_total), alarm(share));
    let inner = panel(
        f,
        t,
        areas[1],
        title(t, "Memory", text, Some(Metric::Memory)),
        Some(Metric::Memory),
    );
    let mut lines = vec![Line::from(bar(t, share, inner.width as usize, Metric::Memory))];
    if s.swap_total > 0 {
        let share = s.swap_used as f64 / s.swap_total as f64;
        let mut line = vec![Span::styled("swap ", t.dimmed())];
        line.extend(bar(
            t,
            share,
            inner.width.saturating_sub(11) as usize,
            Metric::Memory,
        ));
        line.push(Span::styled(format!("{:>6}", bytes(s.swap_used)), t.dimmed()));
        lines.push(Line::from(line));
    }
    if let Some(g) = app.gpus.iter().find(|g| !g.asleep) {
        let mut line = vec![Span::styled("gpu  ", t.dimmed())];
        line.extend(bar(
            t,
            f64::from(g.busy) / 100.0,
            inner.width.saturating_sub(11) as usize,
            Metric::Cpu,
        ));
        line.push(Span::styled(
            format!("{:>6}", percent(f64::from(g.busy))),
            t.dimmed(),
        ));
        lines.push(Line::from(line));
    }
    for (i, l) in lines.iter().enumerate().take(inner.height as usize) {
        f.buffer_mut()
            .set_line(inner.x, inner.y + i as u16, l, inner.width);
    }
    let used = lines.len() as u16;
    if inner.height > used + 1 {
        let rest = Rect {
            y: inner.y + used,
            height: inner.height - used,
            ..inner
        };
        graph(
            f.buffer_mut(),
            t,
            rest,
            &app.system.memory,
            Some(1.0),
            Metric::Memory,
        );
    }

    let text = format!("{}/s", bytes(s.net.total()));
    let halves = [
        ("↓", s.net.received, &app.system.down),
        ("↑", s.net.sent, &app.system.up),
    ];
    two_graphs(
        f,
        t,
        areas[2],
        title(t, "Network", text, Some(Metric::Net)),
        Metric::Net,
        halves,
    );
    let text = format!("{}/s", bytes(s.disk.total()));
    let halves = [
        ("R", s.disk.read, &app.system.read),
        ("W", s.disk.written, &app.system.written),
    ];
    two_graphs(
        f,
        t,
        areas[3],
        title(t, "Disk", text, Some(Metric::Disk)),
        Metric::Disk,
        halves,
    );
}

/// The same boxes for one app, with the whole PC next to it.
fn app_dashboard(f: &mut Frame, app: &App, id: &AppId, area: Rect) {
    let t = &app.theme;
    let s = &app.snapshot.system;
    let areas = four(t, area);
    let empty = Series::default();
    let series = app.series.get(id).unwrap_or(&empty);
    let live = app.live_app(id);
    let size = if areas[0].width >= 32 { bytes } else { whole };
    // A box this small only has room for the app itself.
    let small = areas[0].width < 26;
    let of = |text: Option<String>| text.unwrap_or_else(|| "not running".into());

    let text = of(live.map(|a| {
        let all = f64::from(s.cpu).max(a.cpu.into());
        match small {
            true => format!("{:.0}% of {all:.0}%", a.cpu),
            false => format!("{} of {}", percent(a.cpu.into()), percent(all)),
        }
    }));
    let inner = panel(
        f,
        t,
        areas[0],
        title(t, "CPU", text, Some(Metric::Cpu)),
        Some(Metric::Cpu),
    );
    graph(f.buffer_mut(), t, inner, &series.cpu, None, Metric::Cpu);

    let all = if app.server.is_some() { "all" } else { "PC" };
    let unknown = if app.server.is_some() {
        "unknown"
    } else {
        "no service"
    };
    let text = of(live.map(|a| format!("{} of {}", size(a.memory), size(s.mem_used))));
    let heading = title(t, "Memory", text, Some(Metric::Memory));
    let mut inner = panel(f, t, areas[1], heading, Some(Metric::Memory));
    let gpu = live.map(|a| app.gpu_of(a)).unwrap_or_default();
    if (gpu.busy >= 0.05 || gpu.memory > 0) && inner.height > 1 {
        let text = format!("gpu  {}  {}", percent(f64::from(gpu.busy)), bytes(gpu.memory));
        f.buffer_mut()
            .set_line(inner.x, inner.y, &Line::styled(text, t.dimmed()), inner.width);
        inner.y += 1;
        inner.height -= 1;
    }
    graph(f.buffer_mut(), t, inner, &series.memory, None, Metric::Memory);

    let text = of(live.map(|a| match a.net_known {
        true if small => format!("{}/s", bytes(a.net.total())),
        true => format!("{}, {all} {}/s", size(a.net.total()), size(s.net.total())),
        false => unknown.into(),
    }));
    let net = live.map(|a| a.net).unwrap_or_default();
    let halves = [("↓", net.received, &series.down), ("↑", net.sent, &series.up)];
    two_graphs(
        f,
        t,
        areas[2],
        title(t, "Network", text, Some(Metric::Net)),
        Metric::Net,
        halves,
    );

    let text = of(live.map(|a| match a.disk_known {
        true if small => format!("{}/s", bytes(a.disk.total())),
        true => format!("{}, {all} {}/s", size(a.disk.total()), size(s.disk.total())),
        false => unknown.into(),
    }));
    let disk = live.map(|a| a.disk).unwrap_or_default();
    let halves = [
        ("R", disk.read, &series.read),
        ("W", disk.written, &series.written),
    ];
    two_graphs(
        f,
        t,
        areas[3],
        title(t, "Disk", text, Some(Metric::Disk)),
        Metric::Disk,
        halves,
    );

    // The name in the lower border says whose numbers these are.
    if t.frame.is_some() {
        for a in areas {
            let name = format!(" {} ", cut(&id.id, a.width.saturating_sub(6) as usize));
            f.buffer_mut()
                .set_string(a.x + 2, a.bottom() - 1, name, t.strong());
        }
    }
}

fn two_graphs(
    f: &mut Frame,
    t: &Theme,
    area: Rect,
    heading: Line<'static>,
    m: Metric,
    halves: [(&str, u64, &VecDeque<f64>); 2],
) {
    let inner = panel(f, t, area, heading, Some(m));
    let parts: [Rect; 2] = Layout::vertical([Constraint::Fill(1); 2]).areas(inner);
    for (part, (sign, now, data)) in parts.into_iter().zip(halves) {
        if part.height == 0 {
            continue;
        }
        let label = Line::from(vec![
            Span::styled(format!("{sign} "), t.dimmed()),
            Span::raw(bytes(now)),
        ]);
        f.buffer_mut().set_line(part.x, part.y, &label, part.width);
        let plot = Rect {
            x: part.x + 8,
            width: part.width.saturating_sub(8),
            ..part
        };
        graph(f.buffer_mut(), t, plot, data, None, m);
    }
}

/// What to leave out first when the line with keys is too long. The other keys
/// always stay, such as `?`, which shows them all.
const LEAVE_OUT: [&str; 24] = [
    "r", "a", "T", "→", "l", "f", "b", "t", "s", "c", "o", "Space", "End", "← →", "→ ←", "n", "k", "/", "-",
    "+", "1-6 Tab", "↑↓", "Enter", "Esc",
];

fn footer(f: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let area = Rect {
        x: area.x + text_inset(t),
        width: area.width - 2 * text_inset(t),
        ..area
    };
    let line = if app.searching {
        Line::from(vec![
            Span::styled("/ ", t.strong()),
            Span::raw(app.searched().to_owned()),
            Span::styled("▏", Style::new().fg(t.accent)),
            Span::styled(
                if app.on_logs_tab() {
                    "  words in the log   Enter done   Esc clear"
                } else if app.on_servers() {
                    "  name of a server   Enter done   Esc clear"
                } else {
                    "  name, command, user, PID or :port   Enter done   Esc clear"
                },
                t.dimmed(),
            ),
        ])
    } else if let Some((text, bad, _)) = &app.toast {
        let color = if *bad { t.critical } else { t.accent };
        Line::styled(
            format!("{}{text}", if *bad { "! " } else { "" }),
            Style::new().fg(color),
        )
    } else {
        let boxes = app.bars.iter().any(|b| b.fixed);
        let server = app.server.is_some();
        let on_tree = matches!(app.detail, Some((_, Tab::Files | Tab::Processes)));
        let quit = match (server, app.from_page) {
            (true, true) => "back to the servers",
            (true, false) => "back to this PC",
            _ => "quit",
        };
        let names = if app.names.on { "show IPs" } else { "show names" };
        let keys: &[(&str, &str)] = if app.focus.is_some() {
            &[
                ("↑↓", "scroll this box"),
                ("b", "next box"),
                ("Esc", "back to the list"),
                ("s", "sort"),
                ("?", "help"),
            ]
        } else if app.on_usage() {
            &[
                ("Esc", "back"),
                ("↑↓", "select"),
                ("→ ←", "open"),
                (
                    "f",
                    if app.usage.largest {
                        "folders"
                    } else {
                        "largest files"
                    },
                ),
                ("r", "read again"),
                ("s", "sort"),
                ("?", "help"),
                ("q", quit),
            ]
        } else if app.on_servers() {
            &[
                ("↑↓", "select"),
                ("Enter", "open"),
                ("+", "add"),
                ("-", "take off"),
                ("/", "search"),
                ("s", "sort"),
                ("?", "help"),
                ("q", "quit"),
            ]
        } else if app.on_logs_tab() {
            &[
                ("Esc", "back"),
                ("1-6 Tab", "choose tab"),
                ("↑↓", "scroll"),
                ("End", "newest"),
                ("← →", "other log"),
                ("/", "search"),
                ("Space", "pause"),
                ("?", "help"),
            ]
        } else if on_tree {
            &[
                ("Esc", "back"),
                ("1-6 Tab", "choose tab"),
                ("↑↓", "select"),
                ("→ ←", "open or close"),
                ("k", "stop"),
                ("s", "sort"),
                ("Space", "pause"),
                ("?", "help"),
            ]
        } else if app.detail.is_some() {
            &[
                ("Esc", "back"),
                ("1-6 Tab", "choose tab"),
                ("↑↓", "select"),
                ("n", names),
                ("b", "scroll boxes"),
                ("k", "stop"),
                ("s", "sort"),
                ("t", "range"),
                ("?", "help"),
            ]
        } else {
            &[
                ("Esc", if server { "whole server" } else { "whole PC" }),
                ("/", "search"),
                ("Enter", "details"),
                ("f", "files"),
                ("l", "logs"),
                ("→", "expand"),
                ("o", "open ports"),
                ("u", "what fills the disk"),
                ("n", names),
                ("b", "scroll boxes"),
                ("k", "stop"),
                ("s", "sort"),
                ("t", "range"),
                ("T", "theme"),
                ("?", "help"),
                ("c", "connect"),
                ("a", "alerts"),
                ("q", quit),
            ]
        };
        let useful = keys.iter().filter(|(key, _)| match *key {
            "Esc" | "f" if app.on_usage() => true,
            "→ ←" | "r" if app.on_usage() => !app.usage.largest,
            "u" => app.view == View::Disk,
            "Esc" => app.focus.is_some() || app.detail.is_some() || app.selected_key.is_some(),
            "b" => boxes,
            "o" => app.view == View::Network,
            // Only where connections are on screen.
            "n" => match app.detail {
                Some((_, tab)) => tab == Tab::Network,
                None => app.view == View::Network && app.selected_key.is_some(),
            },
            "→" => app.view == View::Apps,
            "f" => app.follows_files(),
            "t" => !server,
            "← →" => app
                .logs
                .as_ref()
                .is_some_and(|l| l.sources.as_ref().is_some_and(|s| s.len() > 1)),
            _ => true,
        });
        let mut keys: Vec<_> = useful.collect();
        // Two spaces between them, and none after the last one.
        let long = |keys: &[&(&str, &str)]| {
            let each = keys
                .iter()
                .map(|(k, what)| Span::raw(*k).width() + what.len() + 3);
            each.sum::<usize>() > area.width as usize + 2
        };
        for less in LEAVE_OUT {
            if long(&keys) {
                keys.retain(|(key, _)| *key != less);
            }
        }
        let mut spans = Vec::new();
        for (key, what) in keys {
            spans.push(Span::styled(*key, t.strong()));
            spans.push(Span::styled(format!(" {what}  "), t.dimmed()));
        }
        Line::from(spans)
    };
    f.buffer_mut().set_line(area.x, area.y, &line, area.width);
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    use appscope_common::logs::{LogState, LogUpdate};

    use super::*;
    use crate::alerts::{Alert, Rule, Told};
    use crate::app::Effect;
    use crate::remote::{Rights, Server};
    use crate::sort::{Col, List};
    use crate::source::{Command, Update};
    use crate::theme::ThemeName;
    use crate::{demo, gpu};

    fn app(theme: ThemeName) -> App {
        let mut app = App::new(theme);
        app.users = [(0, "root".into()), (1000, "alice".into())].into();
        for i in 0..80 {
            app.update(Update::Snapshot(Box::new(demo::snapshot(i))));
        }
        app.update(Update::Today(demo::totals()));
        let gpu = gpu::Gpu {
            name: "Intel".into(),
            busy: 12.0,
            ..Default::default()
        };
        app.update(Update::Gpus(vec![gpu]));
        app
    }

    fn render(app: &mut App, w: u16, h: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        terminal.backend().to_string()
    }

    fn press(app: &mut App, keys: &str) {
        for c in keys.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '\t' => KeyCode::Tab,
                '\u{1b}' => KeyCode::Esc,
                '→' => KeyCode::Right,
                '↓' => KeyCode::Down,
                c => KeyCode::Char(c),
            };
            app.key(KeyEvent::from(code));
        }
    }

    #[test]
    fn main_screen_in_every_theme_and_size() {
        for theme in ThemeName::ALL {
            for (w, h) in [(80, 24), (200, 50)] {
                insta::assert_snapshot!(
                    format!("main-{}-{w}x{h}", theme.key()),
                    render(&mut app(theme), w, h)
                );
            }
        }
    }

    #[test]
    fn other_views_and_tabs() {
        let mut a = app(ThemeName::ModernDark);
        for (key, name) in [("2", "network"), ("3", "disk"), ("4", "system")] {
            press(&mut a, key);
            insta::assert_snapshot!(name, render(&mut a, 140, 40));
        }
        press(&mut a, "↓↓↓");
        render(&mut a, 140, 40);
        assert_eq!(a.detail_selected, 0);
        press(&mut a, "1/chrome\n\n");
        for tab in Tab::ALL {
            let (step, points) = demo::history();
            let id = a.detail.clone().unwrap().0;
            a.update(Update::History(id.clone(), step, points));
            a.update(Update::Files(id, Ok(demo::files(3))));
            if tab == Tab::Logs {
                show_log(&mut a, demo::log(DEMO_TIME));
            }
            assert_eq!(a.detail.as_ref().unwrap().1, tab);
            insta::assert_snapshot!(format!("tab-{}", tab.label()), render(&mut a, 120, 36));
            press(&mut a, "\t");
        }
    }

    fn told() -> Told {
        let alert = |rule, title: &str, text: &str, active| Alert {
            rule,
            server: None,
            about: String::new(),
            title: title.into(),
            text: text.into(),
            at: DEMO_TIME / 1_000_000,
            active,
        };
        Told {
            alerts: vec![
                alert(
                    Rule::Cpu,
                    "llama-server uses a lot of CPU",
                    "63% of the whole PC, during the last 5 minutes.",
                    false,
                ),
                alert(
                    Rule::Disk,
                    "The disk /home is almost full",
                    "91% used: 91.0G of 100G.",
                    true,
                ),
            ],
            problem: None,
            servers: Vec::new(),
        }
    }

    #[test]
    fn alerts_are_shown_and_their_limits_can_be_changed() {
        let mut a = app(ThemeName::ModernDark);
        a.zone = jiff::tz::TimeZone::UTC;
        a.told = told();
        let text = render(&mut a, 120, 34);
        assert!(text.lines().nth(1).unwrap().contains("! 1 alert: a"));
        assert!(matches!(
            a.key(KeyEvent::from(KeyCode::Char('a'))),
            Effect::ShowAlerts
        ));
        a.show_alerts(false);
        assert!(render(&mut a, 120, 34).contains("Notifications are off"));
        assert!(matches!(
            a.key(KeyEvent::from(KeyCode::Enter)),
            Effect::SwitchAlerts(true)
        ));
        a.show_alerts(true);
        // Without a chosen app there is no line about one.
        assert_eq!(a.alert_lines().len(), 8);
        press(&mut a, "\u{1b}/chrome\n");
        a.show_alerts(true);
        press(&mut a, "↓→");
        assert_eq!((a.limits.get(Rule::Cpu), a.save_limits), (75, true));
        press(&mut a, "↓↓↓↓↓ ");
        assert!(a.limits.ignores("Google Chrome"));
        insta::assert_snapshot!("alerts", render(&mut a, 120, 34));
        // The limits for servers only show when they are watched.
        press(&mut a, "↓ ");
        assert!(a.limits.servers);
        press(&mut a, "↓→");
        assert_eq!(a.limits.get(Rule::ServerAway), 15);
        a.fleet = crate::demo::fleet();
        a.told.servers = vec![
            ("web".into(), String::new()),
            ("nas".into(), "needs you to log in".into()),
        ];
        insta::assert_snapshot!("alerts-servers", render(&mut a, 120, 38));
        // In a low window the choices and the keys stay complete.
        let low = render(&mut a, 80, 24);
        for text in [
            "Notifications are ON",
            "Send a test",
            "nas: needs you",
            "Esc close",
        ] {
            assert!(low.contains(text), "{text}\n{low}");
        }
        press(&mut a, "↓↓↓↓↓");
        assert!(matches!(a.key(KeyEvent::from(KeyCode::Enter)), Effect::TestAlert));
        a.told.problem = Some("the service is not running".into());
        assert!(render(&mut a, 80, 24).contains("Alerts do not work now: the service"));
        press(&mut a, "a");
        assert!(a.popup.is_none());
    }

    const DEMO_TIME: i64 = 1_700_000_000_000_000;

    /// Gives the Logs tab what the background work would find.
    fn show_log(a: &mut App, update: LogUpdate) {
        let wanted = |a: &mut App| {
            a.take_commands().into_iter().find_map(|c| match c {
                crate::source::Command::Want(w) => Some(w),
                _ => None,
            })
        };
        let target = wanted(a).unwrap().logs_of.unwrap();
        let app = target.app.clone();
        a.logs.as_mut().unwrap().zone = jiff::tz::TimeZone::UTC;
        a.update(Update::Logs(target, demo::log_sources()));
        let reading = wanted(a).unwrap().log.unwrap();
        a.update(Update::Log(app, Box::new((reading, update))));
    }

    #[test]
    fn log_follows_searches_and_goes_to_the_other_log() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "/chrome\nl");
        assert!(render(&mut a, 120, 30).contains("Looking for logs"));
        show_log(&mut a, demo::log(DEMO_TIME));
        let end = render(&mut a, 120, 30);
        assert!(end.contains("Live  60 lines") && end.contains("(1 of 3)") && end.contains('⡇'));
        a.key(KeyEvent::from(KeyCode::Up));
        assert!(render(&mut a, 120, 30).contains("Stopped here"));
        a.key(KeyEvent::from(KeyCode::End));
        assert_eq!(render(&mut a, 120, 30), end);
        // Pause stays at the same lines, and going on shows the newest.
        press(&mut a, " ");
        let mut more = demo::log(DEMO_TIME);
        more.fresh = false;
        let app = a.logs.as_ref().unwrap().app.clone();
        let reading = a.logs.as_ref().unwrap().reading().unwrap();
        a.update(Update::Log(app, Box::new((reading, more))));
        let paused = render(&mut a, 120, 30);
        assert!(paused.contains("Paused  120 lines"));
        let text = |s: &str| s.lines().nth(26).unwrap().replace(['⡇', '⣿'], "");
        assert_eq!(text(&paused), text(&end));
        press(&mut a, " ");
        assert!(render(&mut a, 120, 30).contains("Live  120 lines"));

        press(&mut a, "/disk full");
        let found = render(&mut a, 120, 30);
        assert!(found.contains("16 of 120 lines with") && !found.contains("GET /basket"));
        insta::assert_snapshot!("logs-search", found);
        // Esc first clears the search, and then closes the page.
        press(&mut a, "\n\u{1b}");
        assert!(render(&mut a, 120, 30).contains("GET /basket"));
        assert_eq!(a.search, "chrome");

        press(&mut a, "→");
        let other = render(&mut a, 120, 30);
        assert!(other.contains("access.log (2 of 3)") && other.contains("Reading"));
        press(&mut a, "\u{1b}");
        assert!(a.detail.is_none());
    }

    #[test]
    fn log_folds_long_lines_and_explains_an_empty_one() {
        let mut a = app(ThemeName::Minimal);
        press(&mut a, "/chrome\nl");
        let mut update = demo::log(DEMO_TIME);
        update.lines.truncate(8);
        update.lines[6].text = "a long message ".repeat(20);
        show_log(&mut a, update);
        insta::assert_snapshot!("logs-long-minimal", render(&mut a, 80, 24));
        a.logs = None;
        press(&mut a, "l");
        show_log(
            &mut a,
            LogUpdate {
                fresh: true,
                state: LogState::Ended("you are not allowed to read this file".into()),
                ..Default::default()
            },
        );
        let text = render(&mut a, 100, 24);
        assert!(text.contains("Cannot show this log: you are not allowed to read this file."));
    }

    #[test]
    fn nothing_panics_at_any_size() {
        for theme in ThemeName::ALL {
            for (w, h) in [
                (1, 1),
                (50, 14),
                (51, 15),
                (79, 20),
                (109, 18),
                (110, 14),
                (400, 100),
            ] {
                let mut a = app(theme);
                for keys in [
                    "", "→", "2", "3", "4", "1\n", "\t", "\t", "\t", "\t", "\t", "\t", "?", "\u{1b}", "T",
                    "\u{1b}", "k",
                ] {
                    press(&mut a, keys);
                    render(&mut a, w, h);
                }
                render(&mut App::new(theme), w, h);
            }
        }
    }

    #[test]
    fn search_select_and_stop() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "/:5432\n");
        assert_eq!(a.current().unwrap().app.id, "shop-postgres-1");
        press(&mut a, "k");
        assert!(render(&mut a, 100, 30).contains("Stop the container properly"));
        press(&mut a, "\u{1b}");
        assert!(
            a.popup.is_none()
                && !a
                    .commands
                    .iter()
                    .any(|c| matches!(c, crate::source::Command::Kill(_)))
        );
        press(&mut a, "\u{1b}\u{1b}");
        assert!(a.search.is_empty());
    }

    #[test]
    fn numbers_choose_tabs_inside_an_app() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "\n");
        for (key, tab) in ["1", "2", "3", "4", "5", "6"].into_iter().zip(Tab::ALL) {
            press(&mut a, key);
            assert_eq!(a.detail.as_ref().unwrap().1, tab);
        }
        press(&mut a, "\u{1b}3");
        assert!(a.detail.is_none() && a.view == View::Disk);
    }

    #[test]
    fn every_port_can_be_reached() {
        let mut a = app(ThemeName::ModernDark);
        let chrome = a
            .snapshot
            .apps
            .iter_mut()
            .find(|x| x.id.id == "Google Chrome")
            .unwrap();
        let first = chrome.ports[0].clone();
        chrome
            .ports
            .extend((9000..9060).map(|port| appscope_common::Port {
                port,
                ..first.clone()
            }));
        press(&mut a, "/chrome\n\n3");
        assert!(!render(&mut a, 120, 30).contains("9059"));
        for _ in 0..60 {
            press(&mut a, "↓");
        }
        assert!(render(&mut a, 120, 30).contains("9059"));
        press(&mut a, "↓↓↓");
        render(&mut a, 120, 30);
        assert_eq!(a.detail_selected, 61);
    }

    #[test]
    fn process_tree_folds_and_stops_the_selected_process() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "/chrome\n\n2");
        assert!(render(&mut a, 120, 36).contains("├─▾"));
        let all = a.proc_rows.len();
        press(&mut a, "↓↓");
        a.key(KeyEvent::from(KeyCode::Left));
        render(&mut a, 120, 36);
        assert!(a.proc_rows.len() < all && a.proc_rows[2].open == Some(false));
        press(&mut a, "→");
        render(&mut a, 120, 36);
        assert_eq!(a.proc_rows.len(), all);
        // An older process that ends moves the lines, not the selection.
        press(&mut a, "↓");
        let picked = a.proc_rows[3].proc.pid;
        let chrome = a
            .snapshot
            .apps
            .iter_mut()
            .find(|x| x.id.id == "Google Chrome")
            .unwrap();
        chrome.processes.remove(0);
        render(&mut a, 120, 36);
        assert_eq!(a.proc_rows[a.detail_selected].proc.pid, picked);
        press(&mut a, "k");
        assert!(render(&mut a, 120, 36).contains(&picked.to_string()));
        assert!(matches!(a.popup, Some(crate::app::Popup::Kill { .. })));
        a.popup = None;
        let chrome = a
            .snapshot
            .apps
            .iter_mut()
            .find(|x| x.id.id == "Google Chrome")
            .unwrap();
        chrome.processes.retain(|p| p.pid != picked);
        press(&mut a, "k");
        assert!(a.popup.is_none());
    }

    /// Every column title on screen sorts its table, with the mouse and with `s`.
    #[test]
    fn every_column_can_be_sorted() {
        for (keys, w) in [
            ("1", 200),
            ("2", 200),
            ("3", 200),
            ("4", 200),
            ("1/chrome\n\n2", 160),
        ]
        .into_iter()
        .chain([("1/chrome\n\n3", 160), ("1/chrome\n\n4", 160)])
        {
            let mut a = app(ThemeName::ModernDark);
            press(&mut a, keys);
            if let Some((id, Tab::Files)) = a.detail.clone() {
                a.update(Update::Files(id, Ok(demo::files(3))));
            }
            render(&mut a, w, 50);
            let titles: Vec<_> = a
                .hits
                .iter()
                .filter(|(_, h)| matches!(h, Hit::Sort(..)))
                .copied()
                .collect();
            let columns: usize = a.tables.iter().map(|(_, c)| c.len()).sum();
            assert!(columns > 0 && titles.len() == columns, "{keys}");
            for (r, hit) in titles {
                let Hit::Sort(list, col) = hit else { continue };
                a.sorting = Default::default();
                let before = a.sorting.of(list);
                a.mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: r.x,
                    row: r.y,
                    modifiers: KeyModifiers::NONE,
                });
                assert_eq!(
                    a.sorting.of(list),
                    (col, before.0 == col),
                    "{keys} {list:?} {col:?}"
                );
                let screen = render(&mut a, w, 50);
                assert!(screen.contains(a.sorting.mark(list, col)));
            }
            a.sorting = Default::default();
            press(&mut a, "s");
            let Some(crate::app::Popup::Sort { choices, .. }) = &a.popup else {
                panic!("{keys}")
            };
            for (list, cols) in &a.tables {
                assert!(
                    cols.iter().all(|c| choices.contains(&(*list, *c))),
                    "{keys} {list:?}"
                );
            }
            let last = *choices.last().unwrap();
            for _ in 0..choices.len() {
                press(&mut a, "↓");
            }
            press(&mut a, "\n");
            assert_eq!(a.sorting.of(last.0).0, last.1);
        }
    }

    #[test]
    fn file_tree_next_to_the_list_and_on_its_tab() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "3/chrome\n");
        let id = a.current().unwrap().app;
        for i in 0..3 {
            a.update(Update::Files(id.clone(), Ok(demo::files(i))));
        }
        insta::assert_snapshot!("disk-side-tree", render(&mut a, 150, 44));
        press(&mut a, "f");
        assert!(render(&mut a, 120, 36).contains("Code Cache"));
        // Closing the first folder hides what is inside.
        press(&mut a, "↓");
        a.key(KeyEvent::from(KeyCode::Up));
        a.key(KeyEvent::from(KeyCode::Left));
        assert!(!render(&mut a, 120, 36).contains("Code Cache"));
        press(&mut a, "→");
        assert!(render(&mut a, 120, 36).contains("Code Cache"));
    }

    #[test]
    fn long_lists_get_a_scrollbar_that_moves() {
        for theme in ThemeName::ALL {
            let mut a = app(theme);
            let many = |a: &mut App| {
                let app = a.snapshot.apps.iter_mut().find(|x| x.id.id == "Google Chrome");
                let app = app.unwrap();
                let first = app.processes[0].clone();
                app.processes.extend((0..40).map(|i| appscope_common::Proc {
                    pid: 7000 + i,
                    name: format!("tab{i:02}"),
                    cpu: 0.0,
                    ..first.clone()
                }));
            };
            press(&mut a, "/chrome\n");
            render(&mut a, 150, 44);
            assert!(a.bars.is_empty());
            press(&mut a, "b");
            assert!(a.focus.is_none() && a.toast.is_some());
            many(&mut a);
            let before = render(&mut a, 150, 44);
            assert!(before.contains("⡇") && !before.contains("tab39"));
            // With the keyboard; the picked app stays the same.
            let picked = a.picked();
            press(&mut a, "b");
            assert_eq!(a.focus, Some(List::TopProcesses));
            a.key(KeyEvent::from(KeyCode::End));
            assert!(render(&mut a, 150, 44).contains("tab39"));
            press(&mut a, "\u{1b}");
            assert!(a.focus.is_none() && a.picked() == picked);
            // With the wheel, and by pulling the bar.
            let bar = a.bars[0];
            let mouse = |a: &mut App, kind, x, y| {
                a.mouse(MouseEvent {
                    kind,
                    column: x,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                });
            };
            let end = a.scroll[&bar.list];
            mouse(&mut a, MouseEventKind::ScrollUp, bar.table.x, bar.table.y + 1);
            render(&mut a, 150, 44);
            assert_eq!(a.scroll[&bar.list], end - 1);
            let left = MouseButton::Left;
            mouse(&mut a, MouseEventKind::Down(left), bar.track.x, bar.track.y);
            render(&mut a, 150, 44);
            assert_eq!(a.scroll[&bar.list], 0);
            mouse(&mut a, MouseEventKind::Drag(left), 0, 43);
            render(&mut a, 150, 44);
            assert_eq!((a.scroll[&bar.list], a.picked()), (end, picked));
            mouse(&mut a, MouseEventKind::Up(left), 0, 43);
            mouse(&mut a, MouseEventKind::Drag(left), 0, 0);
            assert_eq!(a.scroll[&bar.list], end);
            // Another app starts at the top.
            press(&mut a, "\u{1b}\u{1b}/slack\n");
            render(&mut a, 150, 44);
            assert_eq!(a.scroll.get(&bar.list).copied().unwrap_or(0), 0);
            // The process tab scrolls with its selection.
            press(&mut a, "\u{1b}\u{1b}/chrome\n\n2");
            render(&mut a, 150, 30);
            let bar = a.bars[0];
            mouse(
                &mut a,
                MouseEventKind::Down(left),
                bar.track.x,
                bar.track.bottom() - 1,
            );
            render(&mut a, 150, 30);
            assert_eq!(a.detail_selected, a.proc_rows.len() - 1);
        }
    }

    #[test]
    fn picking_an_app_turns_everything_to_that_app() {
        let mut a = app(ThemeName::ModernDark);
        let pc = render(&mut a, 150, 44);
        assert!(a.picked().is_none() && !pc.contains("Disk space"));
        press(&mut a, "/chrome\n");
        let id = a.picked().unwrap();
        assert_eq!(id.id, "Google Chrome");
        a.update(Update::Space(id.clone(), demo::space()));
        a.update(Update::Files(id.clone(), Ok(demo::files(3))));
        let screen = render(&mut a, 150, 44);
        for text in [
            "wlan0 (Wi-Fi)",
            "Disk space 6.4G",
            "Processes 5",
            "203.0.113.7",
            "% of ",
        ] {
            assert!(screen.contains(text), "{text}\n{screen}");
        }
        insta::assert_snapshot!("app-picked", screen);
        // The same app from every side, never another one.
        for (key, name) in [("2", "network"), ("3", "disk"), ("4", "system"), ("1", "apps")] {
            press(&mut a, key);
            let screen = render(&mut a, 150, 44);
            assert_eq!(a.picked(), Some(id.clone()), "{name}");
            if name == "network" || name == "disk" {
                insta::assert_snapshot!(format!("app-picked-{name}"), screen);
            }
        }
        // One step back at a time: the app, then the search.
        press(&mut a, "\u{1b}");
        assert!(a.picked().is_none() && a.search == "chrome");
        press(&mut a, "\u{1b}");
        assert!(a.search.is_empty());
    }

    #[test]
    fn a_picked_app_without_a_line_stays_picked() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "/slack\n");
        press(&mut a, "2");
        render(&mut a, 150, 44);
        assert_eq!(a.picked().unwrap().id, "Slack");
        assert_eq!(a.row, None);
    }

    #[test]
    fn open_ports_say_who_can_reach_them() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "o");
        let screen = render(&mut a, 150, 40);
        assert!(screen.contains("Open ports 2"), "{screen}");
        assert!(screen.contains("the network, as port 5433") && screen.contains("only this PC"));
        press(&mut a, "o");
        assert!(render(&mut a, 150, 40).contains("Apps by port"));
    }

    #[test]
    fn disk_space_is_measured_once_the_selection_rests() {
        let measures = |a: &mut App| {
            let sent = a.take_commands();
            sent.iter()
                .filter(|c| matches!(c, crate::source::Command::Measure(_)))
                .count()
        };
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "↓");
        assert_eq!(measures(&mut a), 0);
        std::thread::sleep(std::time::Duration::from_millis(1600));
        assert_eq!(measures(&mut a), 1);
        assert_eq!(measures(&mut a), 0);
    }

    #[test]
    fn selection_follows_the_app_when_the_order_changes() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "↓");
        let before = a.current();
        a.sorting.choose(List::Apps, Col::Name);
        render(&mut a, 100, 30);
        assert_eq!(a.current(), before);
    }

    #[test]
    fn ranges_include_apps_that_no_longer_run() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "t");
        let wanted = a.take_commands();
        assert!(!render(&mut a, 120, 30).contains("backup.py"));
        let since = wanted.iter().find_map(|c| match c {
            crate::source::Command::Want(w) => w.since,
            _ => None,
        });
        a.update(Update::Range(since.unwrap(), demo::totals()));
        assert!(render(&mut a, 120, 30).contains("backup.py"));
    }

    #[test]
    fn without_the_service_it_says_so_and_stays_live() {
        let mut a = app(ThemeName::ModernDark);
        a.update(Update::Service(Some(
            "The AppScope service is not running".into(),
        )));
        press(&mut a, "t");
        assert_eq!(a.range, Range::Live);
        for one in &mut a.snapshot.apps {
            one.net_known = false;
        }
        press(&mut a, "↓");
        let screen = render(&mut a, 120, 30);
        assert!(screen.contains("Limited data") && screen.contains("Network no service"));
    }

    #[test]
    fn shows_what_fills_the_disk() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "3");
        assert!(render(&mut a, 80, 24).contains("u what fills the disk"));
        // With a single disk it starts at once.
        press(&mut a, "u");
        let reads = |a: &mut App| {
            let all = a.take_commands().into_iter();
            all.filter(|c| matches!(c, Command::Usage(m) if m == "/")).count()
        };
        assert_eq!(reads(&mut a), 1);
        assert!(render(&mut a, 80, 24).contains("Reading…"));
        let done = || Update::Usage("/".into(), crate::usage::Progress::Ready(Box::new(demo::usage())));
        a.update(done());
        render(&mut a, 80, 24);
        for keys in ["↓", "→", "↓", "→", "↓", "→"] {
            press(&mut a, keys);
            render(&mut a, 80, 24);
        }
        assert!(render(&mut a, 80, 24).contains("f largest files"));
        for (w, h) in [(80, 24), (130, 30)] {
            insta::assert_snapshot!(format!("usage-{w}x{h}"), render(&mut a, w, h));
        }
        // Nothing here can stop, delete or open an app.
        press(&mut a, "klnotb ");
        assert!(a.popup.is_none() && a.detail.is_none() && a.on_usage());
        press(&mut a, "f");
        insta::assert_snapshot!("usage-largest", render(&mut a, 80, 24));
        press(&mut a, "fr");
        assert_eq!(reads(&mut a), 1);
        a.update(done());
        for theme in ThemeName::ALL {
            a.set_theme(theme);
            for (w, h) in [(56, 16), (60, 20), (109, 18), (400, 100)] {
                render(&mut a, w, h);
            }
        }
        press(&mut a, "\u{1b}");
        assert!(!a.on_usage() && a.view == View::Disk);
        // It is still known, so it is not read again.
        press(&mut a, "u");
        assert_eq!(reads(&mut a), 0);
        press(&mut a, "3");
        assert!(!a.on_usage());
    }

    #[test]
    fn shows_what_fills_the_disk_of_a_server() {
        let mut a = app(ThemeName::ModernDark);
        a.watch_server(Server::new("me@web", "", "").unwrap());
        a.update(Update::Users(vec![(1000, "admin".into())], 1000));
        press(&mut a, "3u");
        let mut asked = a.take_commands().into_iter();
        assert!(asked.any(|c| matches!(c, Command::Usage(m) if m == "/")));
        a.update(Update::Usage(
            "/".into(),
            crate::usage::Progress::Ready(Box::new(demo::usage())),
        ));
        render(&mut a, 120, 30);
        press(&mut a, "↓↓↓↓");
        let screen = render(&mut a, 120, 30);
        assert!(
            screen.contains("@ me@web") && screen.contains("q back to this PC"),
            "{screen}"
        );
        assert!(
            screen.contains("3 folders here can only be opened with admin rights. Connect with sudo"),
            "{screen}"
        );
        // As root there is nothing more to see.
        a.update(Update::Users(vec![(0, "root".into())], 0));
        press(&mut a, "\u{1b}u");
        render(&mut a, 120, 30);
        press(&mut a, "↓↓↓↓");
        assert!(!render(&mut a, 120, 30).contains("Connect with sudo"));
        // The connection was lost while it was reading.
        press(&mut a, "r");
        a.take_commands();
        a.update(Update::Usage("/".into(), crate::usage::Progress::Failed));
        render(&mut a, 120, 30);
        press(&mut a, "↓");
        let up = KeyEvent::from(KeyCode::Home);
        a.key(up);
        assert!(render(&mut a, 120, 30).contains("could not be read"));
        press(&mut a, "\n");
        assert!(a.take_commands().iter().any(|c| matches!(c, Command::Usage(_))));
    }

    #[test]
    fn connections_show_names_or_addresses() {
        let mut a = app(ThemeName::ModernDark);
        let id = a
            .snapshot
            .apps
            .iter()
            .find(|a| {
                a.connections
                    .iter()
                    .any(|c| c.remote.to_string() == "203.0.113.7")
            })
            .unwrap()
            .id
            .clone();
        a.detail = Some((id, Tab::Network));
        let wanted = |a: &mut App| {
            let all = a.take_commands().into_iter();
            let mut last = all.filter_map(|c| match c {
                Command::Want(w) => Some(w.names_of),
                _ => None,
            });
            last.next_back()
        };
        assert_eq!(wanted(&mut a), Some(Vec::new()));
        let screen = render(&mut a, 120, 38);
        assert!(screen.contains("203.0.113.7") && screen.contains("n show names"));
        press(&mut a, "n");
        assert!(a.names.on && std::mem::take(&mut a.save_names));
        assert!(render(&mut a, 120, 38).contains("Connections now show names"));
        a.toast = None;
        assert!(wanted(&mut a).unwrap().contains(&[203, 0, 113, 7].into()));
        // Until a name is found, the address stays.
        assert!(render(&mut a, 120, 38).contains("203.0.113.7"));
        a.update(Update::Names(demo::names()));
        insta::assert_snapshot!("names", render(&mut a, 120, 38));
        a.detail = None;
        press(&mut a, "2↓");
        let side = render(&mut a, 120, 38);
        assert!(side.contains("n show IPs"), "{side}");
        press(&mut a, "n");
        assert!(!render(&mut a, 120, 38).contains("example.com"));
    }

    #[test]
    fn a_server_shows_nothing_of_this_pc() {
        let mut a = app(ThemeName::ModernDark);
        a.gpus.clear();
        a.today.clear();
        a.watch_server(Server::new("me@web", "", "").unwrap());
        a.update(Update::Users(vec![(1000, "admin".into())], 1000));
        let other = a.snapshot.apps[0].id.clone();
        a.snapshot.apps[0].net_known = false;
        a.snapshot.apps[0].links.clear();
        a.snapshot.udp = UdpCount::No;
        insta::assert_snapshot!("server", render(&mut a, 200, 50));
        assert!(render(&mut a, 80, 24).contains("@ me@web"));
        press(&mut a, "2");
        assert!(render(&mut a, 120, 30).contains("Apps by port, TCP only"));
        a.snapshot.udp = UdpCount::Failed("its Linux is too old".into());
        assert!(
            render(&mut a, 120, 30).contains("! UDP is not counted on this server: its Linux is too old")
        );
        a.snapshot.udp = UdpCount::Yes;
        let counted = render(&mut a, 120, 30);
        assert!(!counted.contains("TCP only") && !counted.contains("not counted"));
        press(&mut a, "1");
        // A program without a service would be a process of this PC here.
        press(&mut a, "k");
        assert!(a.popup.is_none());
        assert!(render(&mut a, 120, 30).contains("only services and containers"));
        press(&mut a, "t");
        assert_eq!(a.range, Range::Live);
        a.detail = Some((other.clone(), Tab::Files));
        let wants_files = |a: &mut App| {
            let commands = a.take_commands();
            commands
                .into_iter()
                .any(|c| matches!(c, Command::Want(w) if w.files_of.is_some()))
        };
        // Following files is a choice there, just like UDP.
        assert!(render(&mut a, 120, 30).contains("To follow files: press c, then Tab until it says files"));
        assert!(!wants_files(&mut a));
        a.server.as_mut().unwrap().rights = Rights {
            sudo: true,
            udp: true,
        };
        assert!(render(&mut a, 120, 30).contains("Watching… no file touched yet"));
        assert!(wants_files(&mut a));
        a.update(Update::Files(other.clone(), Err("its Linux is too old".into())));
        assert!(render(&mut a, 80, 24).contains("Cannot watch files: its Linux is too old"));
        a.update(Update::Files(other.clone(), Ok(crate::demo::files(1))));
        a.update(Update::Files(other.clone(), Ok(crate::demo::files(2))));
        insta::assert_snapshot!("server-files", render(&mut a, 100, 24));
        a.server.as_mut().unwrap().rights = Rights::default();
        a.detail = Some((other, Tab::Network));
        let network = render(&mut a, 200, 50);
        assert!(network.contains("connect with sudo"));
        for key in ["1", "2", "4", "5"] {
            press(&mut a, key);
            assert!(!render(&mut a, 200, 50).contains("alice (you)"), "{key}");
        }
        assert!(render(&mut a, 200, 50).contains("Not available for a server yet"));
        let asked = a.take_commands();
        let measures = |c: &crate::source::Command| matches!(c, crate::source::Command::Measure(_));
        assert!(!asked.iter().any(measures));
    }

    #[test]
    fn stops_and_restarts_on_the_server_that_is_on_screen() {
        use appscope_common::{AppKind, Unit};

        use crate::{kill, source::Command};
        let open = |id: &str, me: u32| {
            let mut a = app(ThemeName::ModernDark);
            a.watch_server(Server::new("me@web", "", "").unwrap());
            a.update(Update::Users(Vec::new(), me));
            a.snapshot.apps[0].id.id = id.into();
            a.snapshot.apps[0].id.kind = AppKind::Service;
            a.snapshot.apps[0].unit = Some(Unit::System(format!("{id}.service")));
            a.detail = Some((a.snapshot.apps[0].id.clone(), Tab::Overview));
            a.take_commands();
            press(&mut a, "k");
            a
        };
        let mut a = open("nginx", 0);
        insta::assert_snapshot!("restart-on-server", render(&mut a, 100, 30));
        assert!(render(&mut a, 80, 24).contains("Restart the system service"));
        // Restart is chosen first, and nothing asks for the password of this PC.
        assert!(matches!(a.key(KeyCode::Enter.into()), Effect::None));
        let asked = a.take_commands();
        let Some(Command::Kill(action)) = asked.iter().find(|c| matches!(c, Command::Kill(_))) else {
            panic!("nothing was asked");
        };
        let kill::Action::OnServer { server, order } = action else {
            panic!("this would happen on this PC");
        };
        assert_eq!((server.as_str(), order.restart), ("me@web", true));
        // It never does anything on this PC, whatever happens around it.
        assert!(action.run().is_err() && !action.needs_sudo());

        let mut a = open("nginx", 1000);
        assert!(a.popup.is_none() && render(&mut a, 120, 30).contains("Connect with sudo"));
        // Several users can have a service with the same name.
        a.snapshot.apps[0].unit = Some(Unit::User("nginx.service".into()));
        a.snapshot.apps[0].processes[0].uid = 1001;
        a.update(Update::Users(vec![(1001, "bob".into())], 0));
        press(&mut a, "k");
        assert!(render(&mut a, 120, 30).contains("Restart the service of bob"));
        let mut a = open("ssh", 0);
        assert!(a.popup.is_none() && render(&mut a, 120, 30).contains("ssh stays on"));
    }

    #[test]
    fn ssh_asks_in_a_window() {
        let mut a = app(ThemeName::ModernDark);
        let question = |text: &str, yes_or_no| crate::ask::Question {
            text: text.into(),
            yes_or_no,
            sudo: false,
        };
        let answer = |a: &mut App| match a.key(KeyEvent::from(KeyCode::Enter)) {
            Effect::Answer(text) => text.to_string(),
            _ => panic!("no answer"),
        };
        a.connecting("me@web".into());
        a.ssh_said("Permission denied, please try again.".into());
        a.ssh_asks("me@web".into(), question("me@web's password:", false));
        press(&mut a, "gq eheim");
        let screen = render(&mut a, 80, 24);
        assert!(!screen.contains("heim"));
        insta::assert_snapshot!("question-password", screen);
        assert_eq!(answer(&mut a), "gq eheim");
        // Sudo looks different, so that it is clear which password it wants.
        let mut sudo = question("Password for sudo on me@web:", false);
        sudo.sudo = true;
        a.ssh_asks("me@web".into(), sudo);
        for theme in ThemeName::ALL {
            a.set_theme(theme);
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal.draw(|f| draw(f, &mut a)).unwrap();
            let (buffer, warn) = (terminal.backend().buffer(), a.theme.warn);
            assert!(
                buffer.content.iter().filter(|c| c.fg == warn).count() > 20,
                "{theme:?}"
            );
        }
        a.set_theme(ThemeName::ModernDark);
        insta::assert_snapshot!("question-sudo", render(&mut a, 80, 24));
        assert_eq!(answer(&mut a), "");
        // Trusting a new server is never the answer by accident.
        let text = "The authenticity of host 'web' can't be established.\n\u{1b}[2JAre you sure (yes/no)?";
        a.ssh_asks("me@web".into(), question(text, true));
        insta::assert_snapshot!("question-trust", render(&mut a, 80, 24));
        assert_eq!(answer(&mut a), "no");
        press(&mut a, "↓");
        assert_eq!(answer(&mut a), "yes");
        assert!(matches!(
            a.key(KeyEvent::from(KeyCode::Esc)),
            Effect::CancelConnecting
        ));
        // Ctrl+C cancels as well, instead of ending the program.
        a.connecting("me@web".into());
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(a.key(ctrl_c), Effect::CancelConnecting));
        assert!(matches!(a.key(ctrl_c), Effect::Quit));
    }

    #[test]
    fn disconnecting_goes_back_to_this_pc() {
        let mut a = app(ThemeName::ModernDark);
        let d = KeyEvent::from(KeyCode::Char('d'));
        assert!(matches!(a.key(d), Effect::None));
        a.watch_server(Server::new("web", "", "").unwrap());
        assert!(render(&mut a, 120, 30).contains("q back to this PC"));
        assert!(matches!(a.key(d), Effect::Connect(None)));
        // The same with q, also from inside an app; Ctrl+C ends the program.
        let q = KeyEvent::from(KeyCode::Char('q'));
        assert!(matches!(a.key(q), Effect::Connect(None)));
        press(&mut a, "↓\n");
        assert!(a.detail.is_some() && matches!(a.key(q), Effect::Connect(None)));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(a.key(ctrl_c), Effect::Quit));
        a.server = None;
        assert!(matches!(a.key(q), Effect::Quit));
        a.update(Update::Ended("timed out".into()));
        assert_eq!(a.ended.as_deref(), Some("timed out"));
    }

    #[test]
    fn a_long_list_of_servers_scrolls() {
        let mut a = app(ThemeName::ModernDark);
        let server = |i| (Server::new(&format!("server-{i}"), "", "").unwrap(), false);
        a.servers = (0..40).map(server).collect();
        press(&mut a, "c");
        for _ in 0..30 {
            press(&mut a, "↓");
        }
        let screen = render(&mut a, 80, 24);
        assert!(screen.contains("▸ server-29") && screen.contains("type to search"));
        assert!(screen.contains("Enter connect"));
    }

    #[test]
    fn choosing_a_server() {
        let connect = |a: &mut App, code| match a.key(KeyEvent::from(code)) {
            Effect::Connect(s) => Some(s.map(|s| s.label())),
            _ => None,
        };
        let mut a = app(ThemeName::ModernDark);
        a.servers = vec![
            (Server::new("me@nas", "2222", "").unwrap(), true),
            (Server::new("web", "", "").unwrap(), false),
        ];
        press(&mut a, "c");
        insta::assert_snapshot!("connect", render(&mut a, 80, 24));
        assert_eq!(connect(&mut a, KeyCode::Enter), Some(None));
        press(&mut a, "c↓");
        assert_eq!(connect(&mut a, KeyCode::Enter), Some(Some("me@nas:2222".into())));
        // Typing searches, and offers what was typed as a new server.
        press(&mut a, "cWE");
        insta::assert_snapshot!("connect-search", render(&mut a, 80, 24));
        assert_eq!(connect(&mut a, KeyCode::Enter), Some(Some("web".into())));
        press(&mut a, "cQ@new:2200");
        assert_eq!(connect(&mut a, KeyCode::Enter), Some(Some("Q@new:2200".into())));
        press(&mut a, "cQ@new:2200↓\n");
        assert!(render(&mut a, 80, 24).contains("Port      2200"));
        assert_eq!(connect(&mut a, KeyCode::Enter), Some(Some("Q@new:2200".into())));
        // Tab chooses sudo, and a server keeps what was used the last time.
        a.servers[1].0.rights.sudo = true;
        press(&mut a, "c↓↓");
        insta::assert_snapshot!("connect-sudo", render(&mut a, 80, 24));
        let rights = |a: &mut App| match a.key(KeyEvent::from(KeyCode::Enter)) {
            Effect::Connect(Some(s)) => Some((s.rights.sudo, s.rights.udp)),
            _ => None,
        };
        assert_eq!(rights(&mut a), Some((true, false)));
        // UDP is a choice of its own, and never without sudo.
        press(&mut a, "c↓↓\t");
        insta::assert_snapshot!("connect-udp", render(&mut a, 80, 24));
        assert_eq!(rights(&mut a), Some((true, true)));
        press(&mut a, "c↓↓\t\t");
        assert_eq!(rights(&mut a), Some((false, false)));
        press(&mut a, "c↓\t");
        assert_eq!(rights(&mut a), Some((true, false)));
        press(&mut a, "croot@new\t");
        assert_eq!(rights(&mut a), Some((false, true)));
        press(&mut a, "cq@new↓\n↓↓↓ x");
        assert_eq!(rights(&mut a), Some((true, false)));
        press(&mut a, "cq@new↓\n↓↓↓  ");
        assert!(render(&mut a, 80, 24).contains("SUDO, UDP and files: all users   Space turns off"));
        assert_eq!(rights(&mut a), Some((true, true)));
        // Esc first clears the search and then closes.
        press(&mut a, "cxyz\u{1b}");
        assert!(a.popup.is_some());
        press(&mut a, "\u{1b}");
        assert!(a.popup.is_none());
        press(&mut a, "c↓↓↓↓\n");
        // Without a name nothing happens but an explanation.
        assert_eq!(connect(&mut a, KeyCode::Enter), None);
        press(&mut a, "me@db↓22↓~/.ssh/key");
        insta::assert_snapshot!("other-server", render(&mut a, 80, 24));
        assert_eq!(connect(&mut a, KeyCode::Enter), Some(Some("me@db:22".into())));
    }

    /// The page with servers, and the lines that are visible on it.
    fn servers(theme: ThemeName) -> App {
        let mut a = app(theme);
        a.fleet = demo::fleet();
        a.servers = [("web-1", true), ("web-2", false)]
            .map(|(s, used)| (Server::new(s, "", "").unwrap(), used))
            .into();
        press(&mut a, "5");
        a
    }

    #[test]
    fn servers_page_in_every_theme_and_size() {
        for theme in ThemeName::ALL {
            for (w, h) in [(80, 24), (130, 24)] {
                let screen = render(&mut servers(theme), w, h);
                insta::assert_snapshot!(format!("servers-{}-{w}x{h}", theme.key()), screen);
            }
        }
        for (w, h) in [(50, 14), (60, 20), (300, 90)] {
            render(&mut servers(ThemeName::ModernDark), w, h);
        }
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "5");
        assert!(render(&mut a, 80, 24).contains("Press + to add a server."));
    }

    #[test]
    fn servers_page_opens_adds_and_takes_off() {
        let mut a = servers(ThemeName::ModernDark);
        let label = |e: Effect| match e {
            Effect::Connect(Some(s)) => format!("open {}", s.label()),
            Effect::AddServer(s) => format!("add {}", s.label()),
            Effect::RemoveServer(s) => format!("remove {}", s.label()),
            Effect::Servers => "page".into(),
            Effect::Connect(None) => "this pc".into(),
            Effect::None => String::new(),
            _ => "other".into(),
        };
        let enter = |a: &mut App| label(a.key(KeyEvent::from(KeyCode::Enter)));
        // By name, below this PC.
        render(&mut a, 130, 24);
        press(&mut a, "↓");
        assert_eq!(enter(&mut a), "open alice@backup");
        // The same server stays selected in another order.
        press(&mut a, "↓s↓\n");
        assert_eq!(a.sorting.of(List::Servers).0, Col::Cpu);
        let names = |a: &App| a.fleet_rows().iter().map(|r| r.name()).collect::<Vec<_>>();
        assert_eq!(
            names(&a),
            ["This PC", "web-1", "database", "alice@backup", "old-server"]
        );
        assert_eq!(enter(&mut a), "open database");

        press(&mut a, "/web");
        assert_eq!(names(&a), ["web-1"]);
        press(&mut a, "\n");
        assert_eq!((a.search.as_str(), a.selected_key.is_none()), ("", true));
        assert_eq!(enter(&mut a), "open web-1");
        press(&mut a, "-");
        assert!(render(&mut a, 80, 24).contains("Take web-1 off the page?"));
        assert_eq!(enter(&mut a), "");
        press(&mut a, "-↓");
        assert_eq!(enter(&mut a), "remove web-1");
        press(&mut a, "\u{1b}");
        assert_eq!(names(&a).len(), 5);

        // Only what is not there yet can be added.
        press(&mut a, "+");
        assert!(render(&mut a, 80, 24).contains("Add a server to the page"));
        assert_eq!(a.places("", true).len(), 2);
        assert_eq!(enter(&mut a), "add web-2");
        press(&mut a, "+me@new:2222");
        assert_eq!(enter(&mut a), "add me@new:2222");

        // Keys about apps do nothing here, and this PC always stays.
        press(&mut a, "/this\nkflot -");
        assert!(a.popup.is_none() && a.detail.is_none() && a.on_servers() && !a.paused);
        assert_eq!((enter(&mut a).as_str(), a.view), ("", View::Apps));

        // On a server the same key goes back to the page, and Tab stays there.
        a.watch_server(Server::new("web-1", "", "").unwrap());
        (a.from_page, a.toast) = (true, None);
        assert!(render(&mut a, 200, 24).contains("q back to the servers"));
        press(&mut a, "4\t");
        assert_eq!(a.view, View::Apps);
        assert_eq!(label(a.key(KeyEvent::from(KeyCode::Char('5')))), "page");
    }

    #[test]
    fn a_server_that_is_connecting_is_not_opened_twice() {
        let mut a = servers(ThemeName::Minimal);
        a.fleet[0].1 = crate::fleet::State::Connecting;
        press(&mut a, "/web\n");
        assert!(matches!(a.key(KeyEvent::from(KeyCode::Enter)), Effect::None));
        assert!(render(&mut a, 100, 24).contains("Still connecting to web-1"));
        // A click selects, and a second one opens.
        press(&mut a, "\u{1b}");
        render(&mut a, 100, 24);
        let (at, _) = *a
            .hits
            .iter()
            .rfind(|(_, h)| matches!(h, crate::app::Hit::Row(1)))
            .unwrap();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: at.x + 3,
            row: at.y,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(a.mouse(click), Effect::None));
        assert!(matches!(a.mouse(click), Effect::Connect(Some(_))));
    }

    /// The lines of the screen without the quotes around them.
    fn lines(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let screen = render(app, w, h);
        screen.lines().map(|l| l[1..l.len() - 1].to_owned()).collect()
    }

    #[test]
    fn the_edge_is_the_same_at_every_size() {
        for theme in ThemeName::ALL {
            for keys in ["", "/chrome\n", "/chrome\n\n", "2", "4", "5"] {
                let mut a = app(theme);
                press(&mut a, keys);
                for (w, h) in (56..180).step_by(7).zip((16..70).step_by(3)) {
                    let all = lines(&mut a, w, h);
                    let at = format!("{w}x{h} {keys} {}", theme.key());
                    let start = |l: &String| l.chars().take_while(|c| *c == ' ').count();
                    let end = |l: &String| l.chars().rev().take_while(|c| *c == ' ').count();
                    // Without a frame the text is the first thing.
                    let side = (SIDE + 1 - gap(&a.theme)) as usize;
                    assert_eq!(all.iter().map(start).min(), Some(side), "{at}");
                    assert!(all.iter().map(end).min().unwrap() >= SIDE as usize, "{at}");
                    let used = |l: &String| !l.trim().is_empty();
                    assert_eq!(all.iter().position(used), Some(ABOVE as usize), "{at}");
                    let keys_at = (h - 1 - BELOW) as usize;
                    assert_eq!(all.iter().rposition(used), Some(keys_at), "{at}");
                    // The boxes touch the menu above and the keys below alike.
                    // An open app has its own tabs, and graphs that need room.
                    let open = a.detail.is_some();
                    if a.theme.frame.is_some() && (!open || h >= 31) {
                        let first = |y: usize| all[y].trim().chars().next();
                        let menu = ABOVE as usize + 1 + usize::from(open);
                        assert_eq!(first(menu + 1), Some('╭'), "{at}");
                        assert_eq!(first(keys_at - 1), Some('╰'), "{at}");
                    }
                }
            }
        }
    }

    #[test]
    fn keys_at_the_bottom_are_complete_or_left_out() {
        let whole = ["help", "quit", "back", "back to the list", "back to this PC"];
        for keys in [
            "",
            "2",
            "3",
            "4",
            "5",
            "/chrome\n",
            "/chrome\n\n",
            "/chrome\n\n4",
            "l",
        ] {
            for server in [false, true] {
                let mut a = app(ThemeName::ModernDark);
                if server {
                    a.watch_server(Server::new("web", "", "").unwrap());
                }
                press(&mut a, keys);
                for w in (56..220).step_by(3) {
                    let all = lines(&mut a, w, 24);
                    let foot = all.iter().rfind(|l| !l.trim().is_empty()).unwrap().trim();
                    assert!(foot.contains("? help"), "{w} {keys}: {foot}");
                    assert!(whole.iter().any(|end| foot.ends_with(end)), "{w} {keys}: {foot}");
                }
            }
        }
    }

    #[test]
    fn theme_picker_previews_and_cancels() {
        let mut a = app(ThemeName::ModernDark);
        press(&mut a, "T↓");
        assert_eq!(a.theme_name, ThemeName::Colorful);
        press(&mut a, "\u{1b}");
        assert_eq!((a.theme_name, a.save_theme), (ThemeName::ModernDark, false));
        press(&mut a, "T↓↓\n");
        assert_eq!((a.theme_name, a.save_theme), (ThemeName::Minimal, true));
    }
}
