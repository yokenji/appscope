//! The page that shows what fills the disks.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::detail::select_table;
use super::widgets::{bar, column, cut_start, panel, rest, sortable, text_column, title};
use crate::app::App;
use crate::format::{bytes, percent, rate};
use crate::sort::{Col, List};
use crate::theme::{Metric, Theme};
use crate::usage::{Kind, Row};

pub fn page(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    app.follow_usage();
    let largest = app.usage.largest;
    let name = if largest {
        "Largest files"
    } else {
        "What fills the disk"
    };
    let inner = panel(
        f,
        &t,
        area,
        title(&t, name, String::new(), None),
        Some(Metric::Disk),
    );
    if app.usage.rows.is_empty() {
        let text = match (largest, app.usage.reading()) {
            (true, true) => "Reading the disk…",
            (true, false) => "Press f to go back and open a disk first",
            _ => "Loading…",
        };
        f.buffer_mut()
            .set_line(inner.x, inner.y, &Line::styled(text, t.dimmed()), inner.width);
        return;
    }
    // The whole path of the selected line, because the list may cut it.
    let at = app.detail_selected.min(app.usage.rows.len() - 1);
    let about = cut_start(&app.usage.rows[at].about, inner.width as usize);
    f.buffer_mut()
        .set_line(inner.x, inner.y, &Line::styled(about, t.dimmed()), inner.width);
    let area = Rect {
        y: inner.y + 1,
        height: inner.height.saturating_sub(1),
        ..inner
    };
    let wide = if area.width >= 90 { 20 } else { 8 };
    let mut columns = vec![
        (text_column("FOLDERS AND FILES", 0), Col::Name),
        (text_column("", wide), Col::Size),
        (column("SHARE", 6), Col::Size),
        (column("SIZE", 7), Col::Size),
    ];
    if !largest {
        columns.push((column("FILES", 9), Col::Files));
    }
    let columns = sortable(app, List::Usage, columns);
    let width = rest(area, &columns);
    let rows: Vec<Vec<Line>> = app
        .usage
        .rows
        .iter()
        .map(|r| {
            let share = r.share.map(|s| s.min(1.0));
            let mut row = vec![
                name_of(&t, r, width),
                // Red says that a disk is full; a large folder is no problem.
                share.map_or_else(Line::default, |s| {
                    let level = if r.kind == Kind::Disk { s } else { s * 0.74 };
                    let mut dots = bar(&t, s, wide as usize, Metric::Disk);
                    dots[0].style = Style::new().fg(t.level(Metric::Disk, level));
                    Line::from(dots)
                }),
                Line::raw(share.map(|s| percent(s * 100.0)).unwrap_or_default()),
                Line::raw(r.bytes.map(bytes).unwrap_or_default()),
            ];
            if !largest {
                row.push(Line::styled(
                    if r.files == 0 {
                        rate(0)
                    } else {
                        r.files.to_string()
                    },
                    t.dimmed(),
                ));
            }
            row
        })
        .collect();
    select_table(f, app, List::Usage, area, columns, &rows);
}

fn name_of(t: &Theme, r: &Row, width: usize) -> Line<'static> {
    let sign = match r.open {
        Some(true) => "▾ ",
        Some(false) => "▸ ",
        None => "  ",
    };
    let indent = "  ".repeat(r.depth);
    let room = width.saturating_sub(indent.len() + 2);
    let style = match r.kind {
        Kind::Disk => t.strong(),
        Kind::Folder => Style::new().fg(t.text),
        Kind::File => Style::new().fg(t.metric(Metric::Disk)),
        Kind::Note => t.dimmed(),
    };
    Line::from(vec![
        Span::raw(indent),
        Span::styled(sign, t.dimmed()),
        Span::styled(cut_start(&r.name, room), style),
    ])
}
