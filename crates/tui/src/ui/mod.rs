//! Draws the state of the app.

mod detail;
mod lists;
mod popup;
mod system;
mod widgets;

pub use lists::scope_name;

use std::collections::VecDeque;

use appscope_common::AppId;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::{App, Hit, Range, Series, Tab, View};
use crate::format::{bytes, percent};
use crate::theme::{Metric, Theme};
use widgets::{alarm, bar, cut, graph, panel, title};

/// From this width the selected app is shown next to the list.
const WIDE: u16 = 110;

pub fn draw(f: &mut Frame, app: &mut App) {
    app.hits.clear();
    app.tables.clear();
    app.bars.clear();
    app.scroll_from_top();
    let area = f.area();
    f.buffer_mut().set_style(area, app.theme.base());
    if area.width < 50 || area.height < 14 {
        f.buffer_mut().set_line(
            area.x,
            area.y,
            &Line::raw("Please make the window larger"),
            area.width,
        );
        return;
    }
    let banner = u16::from(app.no_service.is_some());
    let [head, note, body, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(banner),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);
    header(f, app, head);
    if let Some(reason) = &app.no_service {
        let text = format!(" ! Limited data: {reason}. No traffic per app and no history. See README.md");
        let style = Style::new().fg(app.theme.warn);
        f.buffer_mut()
            .set_line(note.x, note.y, &Line::styled(text, style), note.width);
    }
    if app.detail.is_some() {
        detail::page(f, app, body);
    } else if app.view == View::System {
        system::page(f, app, body);
    } else {
        app.side_files = false;
        app.follow_selection();
        let picked = app.picked();
        let top = if area.height >= 34 { 8 } else { 5 };
        let [graphs, rest] = Layout::vertical([Constraint::Length(top), Constraint::Min(0)]).areas(body);
        match &picked {
            Some(id) => app_dashboard(f, app, id, graphs),
            None => dashboard(f, app, graphs),
        }
        // Without a picked app the list gets all the room.
        if area.width >= WIDE && picked.is_some() {
            let [list, side] =
                Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)]).areas(rest);
            lists::draw(f, app, list);
            detail::side(f, app, side);
        } else {
            lists::draw(f, app, rest);
        }
    }
    app.check_focus();
    footer(f, app, foot);
    popup::draw(f, app, area);
}

fn header(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let buf = f.buffer_mut();
    let mut x = area.x + 1;
    buf.set_string(x, area.y, "AppScope", t.strong());
    x += 10;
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
    let width: u16 = Range::ALL.iter().map(|r| r.label().len() as u16 + 2).sum();
    let mut right = area.right().saturating_sub(width + 1);
    if app.paused {
        let at = right.saturating_sub(9).max(x);
        buf.set_string(
            at,
            area.y,
            "PAUSED",
            Style::new().fg(t.warn).add_modifier(Modifier::BOLD),
        );
    }
    if right > x {
        for r in Range::ALL {
            let text = format!(" {} ", r.label());
            let w = text.len() as u16;
            buf.set_string(right, area.y, &text, tab(app.range == r));
            app.hits.push((Rect::new(right, area.y, w, 1), Hit::Range(r)));
            right += w;
        }
    }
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
    let areas: [Rect; 4] = Layout::horizontal([Constraint::Fill(1); 4]).areas(area);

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
    let areas: [Rect; 4] = Layout::horizontal([Constraint::Fill(1); 4]).areas(area);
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

    let text = of(live.map(|a| match app.snapshot.full {
        true if small => format!("{}/s", bytes(a.net.total())),
        true => format!("{}, PC {}/s", size(a.net.total()), size(s.net.total())),
        false => "no service".into(),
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
        true => format!("{}, PC {}/s", size(a.disk.total()), size(s.disk.total())),
        false => "no service".into(),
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

fn footer(f: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let line = if app.searching {
        Line::from(vec![
            Span::styled(" / ", t.strong()),
            Span::raw(app.search.clone()),
            Span::styled("▏", Style::new().fg(t.accent)),
            Span::styled(
                "  name, command, user, PID or :port   Enter done   Esc clear",
                t.dimmed(),
            ),
        ])
    } else if let Some((text, bad, _)) = &app.toast {
        let color = if *bad { t.critical } else { t.accent };
        Line::styled(
            format!(" {}{text}", if *bad { "! " } else { "" }),
            Style::new().fg(color),
        )
    } else {
        let boxes = app.bars.iter().any(|b| b.fixed);
        let on_tree = matches!(app.detail, Some((_, Tab::Files | Tab::Processes)));
        let keys: &[(&str, &str)] = if app.focus.is_some() {
            &[
                ("↑↓", "scroll this box"),
                ("b", "next box"),
                ("Esc", "back to the list"),
                ("s", "sort"),
                ("?", "help"),
            ]
        } else if on_tree {
            &[
                ("Esc", "back"),
                ("1-5 Tab", "choose tab"),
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
                ("1-5 Tab", "choose tab"),
                ("↑↓", "select"),
                ("b", "scroll boxes"),
                ("k", "stop"),
                ("s", "sort"),
                ("t", "range"),
                ("?", "help"),
            ]
        } else {
            &[
                ("Esc", "whole PC"),
                ("/", "search"),
                ("Enter", "details"),
                ("f", "files"),
                ("→", "expand"),
                ("o", "open ports"),
                ("b", "scroll boxes"),
                ("k", "stop"),
                ("s", "sort"),
                ("t", "range"),
                ("T", "theme"),
                ("?", "help"),
                ("q", "quit"),
            ]
        };
        let mut spans = vec![Span::raw(" ")];
        for (key, what) in keys.iter().filter(|(key, _)| match *key {
            "Esc" => app.focus.is_some() || app.detail.is_some() || app.selected_key.is_some(),
            "b" => boxes,
            "o" => app.view == View::Network,
            "→" => app.view == View::Apps && area.width >= 120,
            "f" => area.width >= 120,
            _ => true,
        }) {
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

    use super::*;
    use crate::sort::{Col, List};
    use crate::source::Update;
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
            assert_eq!(a.detail.as_ref().unwrap().1, tab);
            insta::assert_snapshot!(format!("tab-{}", tab.label()), render(&mut a, 120, 36));
            press(&mut a, "\t");
        }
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
                    "", "→", "2", "3", "4", "1\n", "\t", "\t", "\t", "\t", "\t", "?", "\u{1b}", "T",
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
        for (key, tab) in ["1", "2", "3", "4", "5"].into_iter().zip(Tab::ALL) {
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
        a.snapshot.full = false;
        press(&mut a, "↓");
        let screen = render(&mut a, 120, 30);
        assert!(screen.contains("Limited data") && screen.contains("Network no service"));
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
