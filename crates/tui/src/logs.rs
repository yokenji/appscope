//! The log on screen: which one, its lines, and what part of it is visible.

use std::collections::VecDeque;
use std::ops::Range;

use appscope_common::AppId;
use appscope_common::logs::{Level, LogLine, LogSource, LogState, LogUpdate};
use jiff::tz::TimeZone;
use unicode_width::UnicodeWidthChar;

/// The oldest lines go when there are more.
const KEEP: usize = 5000;

/// The log to read; another round reads it again from the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub source: LogSource,
    pub round: u32,
}

pub struct Logs {
    pub app: AppId,
    /// `None` while looking for them.
    pub sources: Option<Vec<LogSource>>,
    pub chosen: usize,
    round: u32,
    /// The processes at the time the reading started.
    pids: Vec<u32>,
    lines: VecDeque<LogLine>,
    /// The number of the first line that is kept.
    first: u64,
    pub state: LogState,
    pub limited: bool,
    pub search: String,
    /// The line and the part of it at the top of the screen; `None` follows
    /// the newest line.
    top: Option<(u64, usize)>,
    /// The rows of the last drawing, to scroll through.
    drawn: Rows,
    pub zone: TimeZone,
}

/// Where each visible line starts when long lines are folded.
#[derive(Default)]
pub struct Rows {
    /// The number of a line, and its first row.
    starts: Vec<(u64, usize)>,
    pub total: usize,
    pub room: usize,
    pub offset: usize,
}

impl Logs {
    pub fn new(app: AppId) -> Self {
        Self {
            app,
            sources: None,
            chosen: 0,
            round: 0,
            pids: Vec::new(),
            lines: VecDeque::new(),
            first: 0,
            state: LogState::Reading,
            limited: false,
            search: String::new(),
            top: None,
            drawn: Rows::default(),
            zone: TimeZone::system(),
        }
    }

    pub fn source(&self) -> Option<&LogSource> {
        self.sources.as_ref()?.get(self.chosen)
    }

    pub fn reading(&self) -> Option<Reading> {
        Some(Reading {
            source: self.source()?.clone(),
            round: self.round,
        })
    }

    /// Takes the logs that were found, without moving those on screen.
    pub fn found(&mut self, new: Vec<LogSource>, pids: Vec<u32>) {
        let known = self.sources.get_or_insert_default();
        if pids.is_empty() && !known.is_empty() {
            // It stopped, and what it wrote last is what matters now.
            return;
        }
        // A file stays: an app may open it only now and then.
        let stays = |s: &LogSource| matches!(s, LogSource::File(_)) || new.iter().any(|n| same(n, s));
        if let Some(gone) = known.get(self.chosen).filter(|s| !stays(s)).cloned() {
            known.retain(|s| *s == gone || stays(s));
        } else {
            let chosen = known.get(self.chosen).cloned();
            known.retain(stays);
            self.chosen = chosen
                .and_then(|c| known.iter().position(|s| *s == c))
                .unwrap_or(0);
        }
        for s in new {
            match known.iter_mut().find(|k| same(k, &s)) {
                // New processes are no reason to start again, unless all are new.
                Some(LogSource::Processes(old)) if matches!(&s, LogSource::Processes(new) if old.iter().any(|p| new.contains(p))) =>
                    {}
                Some(k) => *k = s,
                None => known.push(s),
            }
        }
        // It was started again after its log had ended.
        let ended = matches!(self.state, LogState::Ended(_));
        if ended && !pids.iter().any(|p| self.pids.contains(p)) {
            self.round += 1;
            self.state = LogState::Reading;
        }
        self.pids = pids;
    }

    pub fn choose(&mut self, step: isize) -> bool {
        let n = self.sources.as_ref().map_or(0, Vec::len);
        if n < 2 {
            return false;
        }
        self.chosen = (self.chosen as isize + step).rem_euclid(n as isize) as usize;
        self.clear();
        true
    }

    fn clear(&mut self) {
        self.lines.clear();
        self.first = 0;
        self.top = None;
        self.state = LogState::Reading;
        self.limited = false;
    }

    pub fn add(&mut self, reading: &Reading, update: LogUpdate) {
        if self.reading().as_ref() != Some(reading) {
            // The answer to an earlier choice.
            return;
        }
        if update.fresh {
            self.clear();
        }
        if update.skipped > 0 {
            let lines = crate::app::count(update.skipped as usize, "line", "lines");
            self.lines.push_back(LogLine {
                text: format!("… {lines} came too fast to show"),
                ..Default::default()
            });
        }
        self.lines.extend(update.lines);
        while self.lines.len() > KEEP {
            self.lines.pop_front();
            self.first += 1;
        }
        self.state = update.state;
        self.limited = update.limited;
    }

    pub fn at(&self, line: &LogLine) -> Option<jiff::Zoned> {
        let time = jiff::Timestamp::from_microsecond(line.time?).ok()?;
        Some(time.to_zoned(self.zone.clone()))
    }

    /// The time of the oldest line, if the lines have one.
    pub fn oldest(&self) -> Option<jiff::Zoned> {
        self.lines.iter().find_map(|l| self.at(l))
    }

    pub fn count(&self) -> usize {
        self.lines.len()
    }

    pub fn follows(&self) -> bool {
        self.top.is_none()
    }

    pub fn follow(&mut self) {
        self.top = None;
    }

    /// Stays at the lines that are visible now.
    pub fn hold(&mut self) {
        if self.top.is_none() {
            self.stay_at(self.drawn.offset);
        }
    }

    /// Moves the visible part; at the end it follows the newest line again.
    pub fn scroll(&mut self, step: isize) {
        let row = self.drawn.offset.saturating_add_signed(step);
        if row >= self.drawn.hidden() {
            self.top = None;
        } else {
            self.stay_at(row);
        }
        self.drawn.offset = row.min(self.drawn.hidden());
    }

    fn stay_at(&mut self, row: usize) {
        let i = self.drawn.starts.partition_point(|(_, start)| *start <= row);
        if let Some((line, start)) = i.checked_sub(1).map(|i| self.drawn.starts[i]) {
            self.top = Some((line, row - start));
        }
    }

    /// Whether a line contains every word of the search.
    fn matches(words: &[String], line: &LogLine) -> bool {
        if words.is_empty() {
            return true;
        }
        let text = line.text.to_lowercase();
        words.iter().all(|w| text.contains(w))
    }

    pub fn words(&self) -> Vec<String> {
        self.search.split_whitespace().map(str::to_lowercase).collect()
    }

    /// The lines to draw in `room` rows of `width`: each with the part of its
    /// text for that row, which is 0 for the first part.
    pub fn visible(&mut self, width: usize, room: usize) -> Vec<(LogLine, Range<usize>, usize)> {
        let words = self.words();
        let mut rows = Rows {
            room,
            ..Default::default()
        };
        for (i, line) in self.lines.iter().enumerate() {
            if Self::matches(&words, line) {
                rows.starts.push((self.first + i as u64, rows.total));
                rows.total += fold(&line.text, width).len();
            }
        }
        rows.offset = match self.top {
            None => rows.hidden(),
            Some((line, part)) => {
                // A line that is gone gives way to the first one after it.
                let i = rows.starts.partition_point(|(n, _)| *n < line);
                match rows.starts.get(i) {
                    Some((n, start)) if *n == line => start + part,
                    Some((_, start)) => *start,
                    None => rows.hidden(),
                }
                .min(rows.hidden())
            }
        };
        let mut out = Vec::new();
        let mut i = rows
            .starts
            .partition_point(|(_, start)| *start <= rows.offset)
            .saturating_sub(1);
        while let Some((n, start)) = rows.starts.get(i).copied() {
            if start >= rows.offset + room {
                break;
            }
            let line = &self.lines[(n - self.first) as usize];
            for (part, range) in fold(&line.text, width).into_iter().enumerate() {
                if (rows.offset..rows.offset + room).contains(&(start + part)) {
                    out.push((line.clone(), range, part));
                }
            }
            i += 1;
        }
        self.drawn = rows;
        out
    }

    pub fn rows(&self) -> &Rows {
        &self.drawn
    }

    /// Lines that match the search.
    pub fn found_lines(&self) -> usize {
        self.drawn.starts.len()
    }
}

impl Rows {
    fn hidden(&self) -> usize {
        self.total.saturating_sub(self.room)
    }
}

/// Whether two logs are the same one, perhaps with other processes.
fn same(a: &LogSource, b: &LogSource) -> bool {
    match (a, b) {
        (LogSource::File(a), LogSource::File(b)) => a == b,
        (LogSource::File(_), _) | (_, LogSource::File(_)) => false,
        // An app has only one log that is not a file.
        _ => true,
    }
}

/// Folds text to `width`, after a space where possible. At least one part.
fn fold(text: &str, width: usize) -> Vec<Range<usize>> {
    let width = width.max(2);
    let mut out = Vec::new();
    let (mut start, mut used) = (0, 0);
    // The place after the last space, and the width up to there.
    let mut space = (0, 0);
    for (i, c) in text.char_indices() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            let (at, before) = if space.1 > width / 2 { space } else { (i, used) };
            out.push(start..at);
            used -= before;
            start = at;
            space = (0, 0);
        }
        used += w;
        if c == ' ' {
            space = (i + 1, used);
        }
    }
    out.push(start..text.len());
    out
}

/// The parts of `text` that contain a word of the search.
pub fn marks(text: &str, words: &[String]) -> Vec<Range<usize>> {
    let lower = text.to_lowercase();
    if words.is_empty() || lower.len() != text.len() {
        // Lowercase of some signs is longer, so the places do not fit.
        return Vec::new();
    }
    let mut out: Vec<Range<usize>> = Vec::new();
    for w in words {
        out.extend(lower.match_indices(w.as_str()).map(|(i, w)| i..i + w.len()));
    }
    out.retain(|r| text.is_char_boundary(r.start) && text.is_char_boundary(r.end));
    out.sort_by_key(|r| (r.start, r.end));
    let mut end = 0;
    for r in &mut out {
        r.start = r.start.max(end);
        end = end.max(r.end);
    }
    out.retain(|r| r.start < r.end);
    out
}

pub fn sign(level: Level) -> &'static str {
    match level {
        Level::Normal => " ",
        Level::Warning => "W",
        Level::Error => "E",
    }
}

#[cfg(test)]
mod tests {
    use appscope_common::AppKind;

    use super::*;

    fn logs(files: &[&str]) -> Logs {
        let mut l = Logs::new(AppId {
            kind: AppKind::Program,
            id: "x".into(),
        });
        l.found(
            files.iter().map(|f| LogSource::File((*f).into())).collect(),
            vec![1],
        );
        l
    }

    fn add(l: &mut Logs, from: usize, to: usize) {
        let lines = (from..to)
            .map(|i| LogLine {
                text: format!("line {i}"),
                ..Default::default()
            })
            .collect();
        let update = LogUpdate {
            lines,
            state: LogState::Live,
            ..Default::default()
        };
        l.add(&l.reading().unwrap(), update);
    }

    fn shown(l: &mut Logs) -> Vec<String> {
        l.visible(20, 3)
            .into_iter()
            .map(|(l, r, _)| l.text[r].to_owned())
            .collect()
    }

    #[test]
    fn folds_after_spaces_and_never_inside_a_character() {
        let parts = |t: &str, w| {
            fold(t, w)
                .into_iter()
                .map(|r| t[r].to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(parts("", 10), [""]);
        assert_eq!(parts("hello big world", 10), ["hello big ", "world"]);
        assert_eq!(parts("abcdefghijkl", 5), ["abcde", "fghij", "kl"]);
        assert_eq!(parts("日本語日本", 5), ["日本", "語日", "本"]);
        assert_eq!(parts("a bcdefghijkl", 6), ["a bcde", "fghijk", "l"]);
    }

    #[test]
    fn follows_the_end_and_stays_put_when_scrolled_up() {
        let mut l = logs(&["/a.log"]);
        add(&mut l, 0, 10);
        assert_eq!(shown(&mut l), ["line 7", "line 8", "line 9"]);
        l.scroll(-2);
        add(&mut l, 10, 20);
        assert_eq!(shown(&mut l), ["line 5", "line 6", "line 7"]);
        assert!(!l.follows());
        l.scroll(isize::MIN);
        assert_eq!(shown(&mut l), ["line 0", "line 1", "line 2"]);
        // The oldest lines go, and with them the place on screen.
        add(&mut l, 20, KEEP + 5);
        assert_eq!(shown(&mut l), ["line 5", "line 6", "line 7"]);
        l.scroll(isize::MAX);
        assert!(l.follows());
        assert_eq!(shown(&mut l)[2], format!("line {}", KEEP + 4));
        l.hold();
        add(&mut l, 0, 1);
        assert_eq!(shown(&mut l)[2], format!("line {}", KEEP + 4));
    }

    #[test]
    fn search_shows_only_lines_with_every_word() {
        let mut l = logs(&["/a.log"]);
        add(&mut l, 0, 30);
        l.search = "LINE 12".into();
        assert_eq!(shown(&mut l), ["line 12"]);
        assert_eq!((l.found_lines(), l.count()), (1, 30));
        assert_eq!(marks("a line 12", &l.words()), [2..6, 7..9]);
        assert_eq!(marks("aaa", &["aa".into(), "a".into()]), [0..1, 1..2, 2..3]);
        assert!(marks("İx", &["x".into()]).is_empty());
    }

    #[test]
    fn keeps_the_chosen_log_when_others_come_and_go() {
        let mut l = logs(&["/a.log", "/b.log"]);
        assert!(l.choose(1));
        add(&mut l, 0, 3);
        let file = |f: &str| LogSource::File(f.into());
        l.found(vec![file("/c.log"), LogSource::Processes(vec![1, 2])], vec![1, 2]);
        assert_eq!(l.source(), Some(&file("/b.log")));
        assert_eq!(l.sources.as_ref().unwrap().len(), 4);
        assert_eq!(l.count(), 3);
        // Other processes are no reason to read again, unless all are new.
        l.choose(2);
        l.found(vec![LogSource::Processes(vec![2, 3])], vec![2, 3]);
        assert_eq!(l.source(), Some(&LogSource::Processes(vec![1, 2])));
        l.found(vec![LogSource::Processes(vec![8])], vec![8]);
        assert_eq!(l.source(), Some(&LogSource::Processes(vec![8])));
    }

    #[test]
    fn reads_again_after_a_restart() {
        let mut l = logs(&[]);
        let docker = || vec![LogSource::Docker("ab".into())];
        l.found(docker(), vec![1]);
        let ended = LogUpdate {
            state: LogState::Ended("the container stopped".into()),
            ..Default::default()
        };
        let before = l.reading().unwrap();
        l.add(&before, ended.clone());
        l.found(docker(), vec![1]);
        // Once it stopped, only its name is known.
        l.found(vec![LogSource::Docker("shop".into())], vec![]);
        assert_eq!(l.reading().unwrap(), before);
        l.found(docker(), vec![9]);
        assert_eq!(l.reading().unwrap().round, 1);
        l.add(&before, ended);
        assert_eq!(l.state, LogState::Reading);
    }
}
