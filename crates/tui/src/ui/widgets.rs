//! Building blocks shared by all views.

use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;

use crate::app::{App, Bar, Hit};
use crate::sort::{Col, List};
use crate::theme::{Metric, Theme};

/// From the edge of a box to its text. The lines outside the boxes use it too,
/// so that all text starts below each other.
pub fn text_inset(t: &Theme) -> u16 {
    if t.frame.is_some() { 2 } else { 1 }
}

/// The room between boxes next to each other. Without frames their titles keep
/// them apart.
pub fn gap(t: &Theme) -> u16 {
    u16::from(t.frame.is_some())
}

/// Draws a titled panel and returns the room inside it.
pub fn panel(f: &mut Frame, t: &Theme, area: Rect, title: Line<'static>, m: Option<Metric>) -> Rect {
    if area.height < 2 || area.width < 4 {
        return Rect::ZERO;
    }
    if let Some(kind) = t.frame {
        let mut title = title;
        title.spans.insert(0, Span::raw(" "));
        title.spans.push(Span::raw(" "));
        let block = Block::bordered()
            .border_type(kind)
            .border_style(Style::new().fg(t.border_of(m)))
            .title_top(title);
        f.render_widget(block, area);
        area.inner(Margin::new(2, 1))
    } else {
        f.buffer_mut()
            .set_line(area.x + 1, area.y, &title, area.width - 2);
        // A thin line instead of a frame keeps the parts of a page apart.
        let from = area.x + 2 + title.width() as u16;
        for x in from..area.right().saturating_sub(1) {
            f.buffer_mut()
                .set_string(x, area.y, "─", Style::new().fg(t.border));
        }
        Rect {
            x: area.x + 1,
            y: area.y + 1,
            // The last column is for a scrollbar, with a space before it.
            width: area.width - 3,
            height: area.height - 2,
        }
    }
}

/// `Title 12%`, with the number in the colour of its metric.
pub fn title(t: &Theme, name: &str, value: String, m: Option<Metric>) -> Line<'static> {
    let color = m.map_or(t.text, |m| t.metric(m));
    let mut line = Line::styled(
        name.to_owned(),
        Style::new().fg(t.text).add_modifier(Modifier::BOLD),
    );
    if !value.is_empty() {
        line.push_span(Span::raw(" "));
        line.push_span(Span::styled(value, Style::new().fg(color)));
    }
    line
}

/// A filled graph in braille dots, newest value at the right.
/// `max` fixes the scale; otherwise it follows the largest visible value.
pub fn graph(buf: &mut Buffer, t: &Theme, area: Rect, data: &VecDeque<f64>, max: Option<f64>, m: Metric) {
    // Dots of the left and right half of a cell, from the bottom up.
    const LEFT: [u8; 4] = [0x40, 0x04, 0x02, 0x01];
    const RIGHT: [u8; 4] = [0x80, 0x20, 0x10, 0x08];
    let (w, h) = (area.width as usize, area.height as usize);
    if w == 0 || h == 0 {
        return;
    }
    let points = w * 2;
    let skip = data.len().saturating_sub(points);
    let blank = points - (data.len() - skip);
    let max = max.unwrap_or_else(|| data.iter().skip(skip).fold(0.0, |a: f64, b| a.max(*b)));
    let dots = |i: usize| -> usize {
        let Some(v) = i.checked_sub(blank).and_then(|i| data.get(skip + i)) else {
            return 0;
        };
        let share = if max > 0.0 { (v / max).clamp(0.0, 1.0) } else { 0.0 };
        // Always one dot, so the time line stays visible.
        ((share * (h * 4) as f64).round() as usize).max(1)
    };
    for x in 0..w {
        let (l, r) = (dots(x * 2), dots(x * 2 + 1));
        for row in 0..h {
            let base = row * 4;
            let mut bits = 0;
            for dot in 0..4 {
                bits |= if l > base + dot { LEFT[dot] } else { 0 };
                bits |= if r > base + dot { RIGHT[dot] } else { 0 };
            }
            if bits != 0 {
                let c = char::from_u32(0x2800 + u32::from(bits)).unwrap_or(' ');
                let color = t.graph(m, (row as f64 + 0.5) / h as f64);
                buf[(area.x + x as u16, area.bottom() - 1 - row as u16)]
                    .set_char(c)
                    .set_fg(color);
            }
        }
    }
}

/// A usage bar of `width` cells in the same dots as the graphs, two steps per
/// cell. The unused part is a quiet line of dots.
pub fn bar(t: &Theme, share: f64, width: usize, m: Metric) -> Vec<Span<'static>> {
    let share = if share.is_finite() {
        share.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut halves = (share * (width * 2) as f64).round() as usize;
    if share > 0.0 && width > 0 {
        halves = halves.max(1);
    }
    let mut used = "⣿".repeat(halves / 2);
    if halves % 2 == 1 {
        used.push('⣇');
    }
    let rest = "⣀".repeat(width - halves.div_ceil(2));
    vec![
        Span::styled(used, Style::new().fg(t.level(m, share))),
        Span::styled(rest, Style::new().fg(t.track)),
    ]
}

/// Warns with a sign as well as a colour.
pub fn alarm(share: f64) -> &'static str {
    if share >= 0.9 { " !" } else { "" }
}

/// The same in a table, where the digits stay below each other.
/// Its column gets two spaces behind the title.
pub fn alarm_cell(share: f64) -> &'static str {
    if share >= 0.9 { " !" } else { "  " }
}

pub struct Column {
    pub title: String,
    /// 0 takes the room that is left.
    pub width: u16,
    pub right: bool,
}

pub fn column(title: &str, width: u16) -> Column {
    Column {
        title: title.to_owned(),
        width,
        right: true,
    }
}

pub fn text_column(title: &str, width: u16) -> Column {
    Column {
        title: title.to_owned(),
        width,
        right: false,
    }
}

/// Marks the sorted column, and makes every column wide enough for the mark.
pub fn sortable(app: &App, list: List, columns: Vec<(Column, Col)>) -> Vec<(Column, Col)> {
    let mut marked = false;
    let mark = |(mut c, col): (Column, Col)| {
        // A bar next to its number shares the column, but not the mark.
        if !c.title.trim().is_empty() {
            if c.width > 0 {
                c.width = c.width.max(c.title.chars().count() as u16 + 1);
            }
            let sign = app.sorting.mark(list, col);
            if !marked && !sign.is_empty() {
                // Above the digits, and not above the room for a warning.
                let end = c.title.trim_end().len();
                c.title.insert_str(end, sign);
                marked = true;
            }
        }
        (c, col)
    };
    columns.into_iter().map(mark).collect()
}

/// The room that is left for the one column without a fixed width.
pub fn rest(area: Rect, columns: &[(Column, Col)]) -> usize {
    let used: u16 = columns.iter().map(|(c, _)| c.width + 1).sum();
    (area.width + 1).saturating_sub(used) as usize
}

#[allow(clippy::too_many_arguments)]
/// Draws a table whose column titles sort it. Returns the lines for clicks.
pub fn sort_table(
    f: &mut Frame,
    app: &mut App,
    list: List,
    area: Rect,
    columns: Vec<(Column, Col)>,
    rows: &[Vec<Line<'static>>],
    selected: Option<usize>,
    offset: &mut usize,
) -> Vec<(usize, Rect)> {
    let (columns, cols): (Vec<Column>, Vec<Col>) = columns.into_iter().unzip();
    let drawn = table(f.buffer_mut(), &app.theme, area, &columns, rows, selected, offset);
    let track = Rect {
        // On the frame, so that the table keeps its full width.
        x: area.right() + 1,
        y: area.y + 1,
        width: 1,
        height: area.height.saturating_sub(1),
    };
    let focused = app.focus == Some(list);
    if scrollbar(f.buffer_mut(), &app.theme, track, rows.len(), *offset, focused) {
        app.bars.push(Bar {
            list,
            table: area,
            track,
            rows: rows.len(),
            first: 0,
            fixed: false,
        });
    }
    let titles = drawn.headers.into_iter().zip(&cols);
    app.hits.extend(titles.map(|(r, col)| (r, Hit::Sort(list, *col))));
    if area.height > 0 {
        app.tables.push((list, cols));
    }
    drawn.rows
}

/// A table without a selected line, which scrolls by itself.
pub fn scroll_table(
    f: &mut Frame,
    app: &mut App,
    list: List,
    area: Rect,
    columns: Vec<(Column, Col)>,
    rows: &[Vec<Line<'static>>],
) -> Vec<(usize, Rect)> {
    let mut offset = app.scroll.get(&list).copied().unwrap_or(0);
    let bars = app.bars.len();
    let drawn = sort_table(f, app, list, area, columns, rows, None, &mut offset);
    app.scroll.insert(list, offset);
    if let Some(bar) = app.bars.get_mut(bars) {
        bar.fixed = true;
    }
    drawn
}

/// Shows which part of a list is visible. Draws nothing, and returns false,
/// when everything fits.
pub fn scrollbar(
    buf: &mut Buffer,
    t: &Theme,
    track: Rect,
    rows: usize,
    offset: usize,
    focused: bool,
) -> bool {
    let room = track.height as usize;
    let track = track.intersection(buf.area);
    if room == 0 || rows <= room || track.is_empty() {
        return false;
    }
    let size = (room * room / rows).max(1);
    let hidden = rows - room;
    // Rounded, but the ends are kept for the real begin and end of the list.
    let free = room - size;
    let mut at = (offset * free + hidden / 2) / hidden;
    if free > 1 {
        if offset > 0 {
            at = at.max(1);
        }
        if offset < hidden {
            at = at.min(free - 1);
        }
    }
    let color = if focused { t.accent } else { t.text };
    for (i, y) in (track.y..track.bottom()).enumerate() {
        let (sign, color) = if (at..at + size).contains(&i) {
            ("⣿", color)
        } else {
            ("⡇", t.track)
        };
        buf.set_string(track.x, y, sign, Style::new().fg(color));
    }
    true
}

/// The areas a table used, for mouse clicks.
pub struct Drawn {
    pub headers: Vec<Rect>,
    pub rows: Vec<(usize, Rect)>,
}

/// Draws a table and scrolls it so that the selected row is visible.
pub fn table(
    buf: &mut Buffer,
    t: &Theme,
    area: Rect,
    columns: &[Column],
    rows: &[Vec<Line<'static>>],
    selected: Option<usize>,
    offset: &mut usize,
) -> Drawn {
    let mut drawn = Drawn {
        headers: Vec::new(),
        rows: Vec::new(),
    };
    if area.height == 0 || area.width == 0 {
        return drawn;
    }
    let gaps = columns.len().saturating_sub(1) as u16;
    let fixed: u16 = columns.iter().map(|c| c.width).sum::<u16>() + gaps;
    let flexible = columns.iter().filter(|c| c.width == 0).count().max(1) as u16;
    let rest = area.width.saturating_sub(fixed) / flexible;
    let mut x = area.x;
    let mut places = Vec::new();
    for c in columns {
        let w = if c.width == 0 { rest } else { c.width };
        let w = w.min(area.right().saturating_sub(x));
        places.push((x, w));
        drawn.headers.push(Rect::new(x, area.y, w, 1));
        x = (x + w + 1).min(area.right());
    }
    let put = |buf: &mut Buffer, y: u16, i: usize, line: &Line<'static>| {
        let (x, w) = places[i];
        let shift = if columns[i].right {
            w.saturating_sub(line.width() as u16)
        } else {
            0
        };
        buf.set_line(x + shift, y, line, w - shift);
    };
    for (i, c) in columns.iter().enumerate() {
        put(buf, area.y, i, &Line::styled(c.title.clone(), t.dimmed()));
    }
    let room = area.height as usize - 1;
    if let Some(s) = selected {
        *offset = (*offset).min(s).max((s + 1).saturating_sub(room));
    }
    *offset = (*offset).min(rows.len().saturating_sub(room));
    for (n, (i, row)) in rows.iter().enumerate().skip(*offset).take(room).enumerate() {
        let line = Rect::new(area.x, area.y + 1 + n as u16, area.width, 1);
        if selected == Some(i) {
            buf.set_style(line, Style::new().bg(t.selected).add_modifier(Modifier::BOLD));
        }
        for (c, cell) in row.iter().enumerate().take(columns.len()) {
            put(buf, line.y, c, cell);
        }
        drawn.rows.push((i, line));
    }
    drawn
}

/// Shortens to `width` characters, marking that something is missing.
pub fn cut(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let mut s: String = text.chars().take(width.saturating_sub(1)).collect();
    s.push('…');
    s
}

/// Like `cut`, but keeps the end, which says most about a path.
pub fn cut_start(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n <= width {
        return text.to_owned();
    }
    let end: String = text.chars().skip(n + 1 - width.max(1)).collect();
    format!("…{end}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeName;

    #[test]
    fn bars_and_cuts_have_exact_widths() {
        let t = Theme::new(ThemeName::ModernDark);
        for share in [0.0, 0.001, 0.33, 0.999, 1.0, 7.0, f64::NAN] {
            assert_eq!(Line::from(bar(&t, share, 10, Metric::Cpu)).width(), 10, "{share}");
        }
        assert_eq!(
            (cut("abcdef", 4), cut_start("abcdef", 4)),
            ("abc…".into(), "…def".into())
        );
        assert_eq!(cut("abc", 3), "abc");
    }

    #[test]
    fn scrollbar_shows_begin_and_end_only_when_they_are_visible() {
        let t = Theme::new(ThemeName::ModernDark);
        let area = Rect::new(0, 0, 1, 10);
        let draw = |rows, offset| {
            let mut buf = Buffer::empty(area);
            let shown = scrollbar(&mut buf, &t, area, rows, offset, false);
            let text: String = (0..10).map(|y| buf[(0, y)].symbol().to_owned()).collect();
            (shown, text)
        };
        assert_eq!(draw(10, 0), (false, " ".repeat(10)));
        assert_eq!(draw(20, 0), (true, "⣿⣿⣿⣿⣿⡇⡇⡇⡇⡇".into()));
        assert_eq!(draw(20, 1).1, "⡇⣿⣿⣿⣿⣿⡇⡇⡇⡇");
        assert_eq!(draw(20, 9).1, "⡇⡇⡇⡇⣿⣿⣿⣿⣿⡇");
        assert_eq!(draw(20, 10).1, "⡇⡇⡇⡇⡇⣿⣿⣿⣿⣿");
        assert_eq!(draw(9000, 8990).1, "⡇⡇⡇⡇⡇⡇⡇⡇⡇⣿");
        assert_eq!(draw(11, 1).1, "⡇⣿⣿⣿⣿⣿⣿⣿⣿⣿");
    }

    #[test]
    fn graph_fills_from_the_right() {
        let t = Theme::new(ThemeName::Colorful);
        let area = Rect::new(0, 0, 3, 1);
        let mut buf = Buffer::empty(area);
        graph(
            &mut buf,
            &t,
            area,
            &VecDeque::from([0.0, 100.0]),
            Some(100.0),
            Metric::Cpu,
        );
        assert_eq!((buf[(1, 0)].symbol(), buf[(2, 0)].symbol()), (" ", "⣸"));
    }
}
