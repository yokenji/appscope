//! The messages of one app.

use appscope_common::AppId;
use appscope_common::AppKind;
use appscope_common::logs::{Level, LogLine, LogSource, LogState};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::widgets::{cut_start, panel, scrollbar, title};
use crate::app::{App, Bar, count};
use crate::logs::{Logs, marks, sign};
use crate::sort::List;
use crate::theme::Theme;

pub fn page(f: &mut Frame, app: &mut App, id: &AppId, area: Rect) {
    let t = app.theme.clone();
    let server = app.server.is_some();
    let paused = app.paused;
    let running = app.live_app(id).is_some();
    let Some(logs) = app.logs.as_mut().filter(|l| l.app == *id) else {
        return;
    };
    let name = match logs.source() {
        Some(s) => name(s, (area.width as usize).saturating_sub(24)),
        None => String::new(),
    };
    let mut head = if name.is_empty() {
        Line::styled("Logs", t.strong())
    } else {
        title(&t, "Logs", name, None)
    };
    if let Some(n) = logs.sources.as_ref().map(Vec::len).filter(|n| *n > 1) {
        let which = format!(" ({} of {n})", logs.chosen + 1);
        head.spans.push(Span::styled(which, t.dimmed()));
    }
    let inner = panel(f, &t, area, head, None);
    if inner.height < 2 {
        return;
    }
    let body = Rect {
        y: inner.y + 1,
        height: inner.height - 1,
        ..inner
    };
    if logs.count() == 0 {
        let lines = empty(logs, id, server, running);
        for (i, l) in lines.into_iter().enumerate().take(inner.height as usize) {
            let line = Line::styled(l, t.dimmed());
            f.buffer_mut()
                .set_line(inner.x, inner.y + i as u16, &line, inner.width);
        }
        return;
    }
    let today = jiff::Zoned::now().with_time_zone(logs.zone.clone()).date();
    // A narrow window needs the room for the text.
    let stamp = match logs.oldest() {
        Some(at) if inner.width >= 70 && at.date() == today => 9,
        Some(_) if inner.width >= 70 => 16,
        _ => 0,
    };
    let width = (inner.width as usize).saturating_sub(stamp + 2);
    let words = logs.words();
    let rows = logs.visible(width, body.height as usize);
    let status = status(&t, logs, paused);
    f.buffer_mut().set_line(inner.x, inner.y, &status, inner.width);
    for (i, (line, range, part)) in rows.into_iter().enumerate() {
        let y = body.y + i as u16;
        let color = match line.level {
            Level::Normal => t.text,
            Level::Warning => t.warn,
            Level::Error => t.critical,
        };
        let mut spans = Vec::new();
        if part == 0 {
            if stamp > 0 {
                spans.push(Span::styled(time(&line, logs, stamp), t.dimmed()));
            }
            let bold = Style::new().fg(color).add_modifier(Modifier::BOLD);
            spans.push(Span::styled(format!("{} ", sign(line.level)), bold));
        } else {
            spans.push(Span::raw(" ".repeat(stamp + 2)));
        }
        text(&t, &line.text[range], &words, Style::new().fg(color), &mut spans);
        f.buffer_mut().set_line(body.x, y, &Line::from(spans), body.width);
    }
    let track = Rect {
        x: inner.right() + u16::from(t.frame.is_some()),
        width: 1,
        ..body
    };
    let rows = logs.rows();
    if scrollbar(f.buffer_mut(), &t, track, rows.total, rows.offset, false) {
        app.bars.push(Bar {
            list: List::Logs,
            table: body,
            track,
            rows: rows.total,
            first: 0,
            fixed: false,
        });
    }
}

fn name(source: &LogSource, width: usize) -> String {
    match source {
        LogSource::Docker(_) => "from Docker".into(),
        LogSource::Kernel => "Linux kernel, since the last start".into(),
        LogSource::File(path) => cut_start(path, width),
        _ => "Linux journal".into(),
    }
}

/// The time in the zone of the user, with the date if there is room for it.
fn time(line: &LogLine, logs: &Logs, width: usize) -> String {
    let format = if width > 9 { "%d %b %H:%M:%S" } else { "%H:%M:%S" };
    let text = match logs.at(line) {
        Some(at) => at.strftime(format).to_string(),
        None => String::new(),
    };
    format!("{text:<width$}")
}

fn status(t: &Theme, logs: &Logs, paused: bool) -> Line<'static> {
    let mut spans = match &logs.state {
        LogState::Ended(why) => vec![Span::styled(format!("Ended: {why}"), Style::new().fg(t.warn))],
        _ if paused => vec![Span::styled("Paused", Style::new().fg(t.warn))],
        _ if logs.follows() => vec![Span::styled("Live", Style::new().fg(t.accent))],
        _ => vec![Span::styled(
            "Stopped here, End goes to the newest",
            Style::new().fg(t.warn),
        )],
    };
    let all = count(logs.count(), "line", "lines");
    let text = if logs.search.is_empty() {
        format!("  {all}")
    } else {
        format!("  {} of {all} with \"{}\"", logs.found_lines(), logs.search)
    };
    spans.push(Span::styled(text, t.dimmed()));
    Line::from(spans)
}

/// Shows what was searched for.
fn text(t: &Theme, text: &str, words: &[String], style: Style, out: &mut Vec<Span<'static>>) {
    let mut at = 0;
    for r in marks(text, words) {
        out.push(Span::styled(text[at..r.start].to_owned(), style));
        let found = style
            .bg(t.selected)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        out.push(Span::styled(text[r.clone()].to_owned(), found));
        at = r.end;
    }
    out.push(Span::styled(text[at..].to_owned(), style));
}

/// Why there is nothing to see, and what to do about it.
fn empty(logs: &Logs, id: &AppId, server: bool, running: bool) -> Vec<String> {
    let lines = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let journal = matches!(
        logs.source(),
        Some(LogSource::Service(_) | LogSource::UserUnits(..) | LogSource::Processes(_) | LogSource::Kernel)
    );
    match (&logs.sources, &logs.state) {
        (None, _) => lines(&["Looking for logs…"]),
        (Some(s), _) if s.is_empty() && !running => {
            lines(&["Not running now, and it left no log that can be found."])
        }
        (Some(s), _) if s.is_empty() => lines(&["No log found."]),
        (_, LogState::Reading) => lines(&["Reading…"]),
        (_, LogState::Ended(why)) => vec![format!("Cannot show this log: {why}.")],
        _ if logs.limited && server => lines(&[
            "This server does not let you read these messages.",
            "Connect with sudo to see them.",
        ]),
        _ if logs.limited => lines(&[
            "Linux does not let you read these messages.",
            "A user in the group systemd-journal or adm can.",
        ]),
        (Some(s), _) if journal && s.len() > 1 => lines(&[
            "No messages from it in the Linux journal.",
            "Press → for its other log.",
        ]),
        _ if journal && id.kind == AppKind::Program => lines(&[
            "No messages in the Linux journal, and no log file open.",
            "A program in a terminal often writes only to that terminal. That cannot be read afterwards.",
        ]),
        _ => lines(&["No messages yet."]),
    }
}
