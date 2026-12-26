//! Finds the logs of an app and follows one of them: the Linux journal, the
//! log of a container, or a file. It only reads.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use appscope_common::logs::{Level, LogLine, LogSource, LogState, LogTarget, LogUpdate, OpenLog};
use appscope_common::{AppKind, Unit};
use rustix::fs::OFlags;
use rustix::process::Signal;

use crate::{containers, identity};

/// How much of the past to show.
const LAST_LINES: usize = 1000;
const LAST_BYTES: u64 = 512 << 10;
/// Lines that wait until someone asks for them.
const WAITING: usize = 2000;
const MAX_CHARS: usize = 4000;
const MAX_RAW: usize = 1 << 20;
const FILE_EVERY: Duration = Duration::from_millis(400);
/// A log without messages does not say so.
const QUIET: Duration = Duration::from_secs(2);
const MAX_PIDS: usize = 200;
const MAX_FILES: usize = 30;

// ---- finding ----

/// Log files that these processes have open for writing.
pub fn open_logs(pids: &[u32]) -> Vec<OpenLog> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for pid in pids.iter().take(MAX_PIDS) {
        let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Some(path) = fs::read_link(fd.path())
                .ok()
                .and_then(|p| p.into_os_string().into_string().ok())
            else {
                continue;
            };
            let number = fd.file_name();
            // The normal output and errors of a program are a log under any name.
            let output = number == "1" || number == "2";
            if !may_be_log(&path, output) || seen.contains(&path) {
                continue;
            }
            let info = format!("/proc/{pid}/fdinfo/{}", number.to_string_lossy());
            if !fs::read_to_string(info).is_ok_and(|i| for_writing(&i)) {
                continue;
            }
            if let Ok(m) = fs::metadata(fd.path())
                && m.is_file()
                && out.len() < MAX_FILES
            {
                seen.insert(path.clone());
                out.push(OpenLog {
                    path,
                    device: m.dev(),
                    inode: m.ino(),
                });
            }
        }
    }
    out
}

fn may_be_log(path: &str, output: bool) -> bool {
    if !path.starts_with('/') || path.ends_with(" (deleted)") {
        return false;
    }
    if ["/dev/", "/proc/", "/sys/", "/memfd:"]
        .iter()
        .any(|p| path.starts_with(p))
    {
        return false;
    }
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = name.split('.').next().unwrap_or(name);
    // Databases such as LevelDB keep files called 000040.log.
    if name.ends_with(".journal") || (name.ends_with(".log") && stem.bytes().all(|b| b.is_ascii_digit())) {
        return false;
    }
    let mut parts = name.split('.').skip(1);
    output
        || parts.any(|p| matches!(p, "log" | "out" | "err"))
        || folder
            .split('/')
            .any(|p| p.eq_ignore_ascii_case("log") || p.eq_ignore_ascii_case("logs"))
}

fn for_writing(fdinfo: &str) -> bool {
    fdinfo
        .lines()
        .find_map(|l| l.strip_prefix("flags:"))
        .and_then(|f| u32::from_str_radix(f.trim(), 8).ok())
        .is_some_and(|f| f & 3 != 0)
}

/// Every log of an app, the most useful first.
pub fn find(target: &LogTarget, open: Vec<OpenLog>) -> Vec<LogSource> {
    let id = &target.app.id;
    let journal = match (target.app.kind, &target.unit) {
        // The files of a container are out of reach, and its output is here.
        (AppKind::Container, Some(Unit::Container(id))) => return vec![LogSource::Docker(id.clone())],
        (AppKind::Container, _) => return vec![LogSource::Docker(id.clone())],
        (AppKind::Kernel, _) => return vec![LogSource::Kernel],
        (_, Some(Unit::System(name))) => LogSource::Service(name.clone()),
        (_, Some(Unit::User(name))) => LogSource::UserUnits(vec![name.clone()], target.uid),
        // It is not running, so this is the best guess.
        (AppKind::Service, _) => LogSource::Service(format!("{id}.service")),
        (AppKind::Desktop, _) => match desktop_units(&target.pids) {
            units if units.is_empty() => LogSource::Processes(target.pids.clone()),
            units => LogSource::UserUnits(units, target.uid),
        },
        (AppKind::Program, _) => LogSource::Processes(target.pids.clone()),
    };
    let mut files: Vec<(SystemTime, String)> = open.into_iter().filter_map(readable).collect();
    files.sort_by(|a, b| b.cmp(a));
    let mut out: Vec<LogSource> = files.into_iter().map(|(_, p)| LogSource::File(p)).collect();
    if target.app.kind == AppKind::Service {
        out.insert(0, journal);
    } else if !target.pids.is_empty() {
        out.push(journal);
    }
    out
}

fn desktop_units(pids: &[u32]) -> Vec<String> {
    let mut out: Vec<String> = pids
        .iter()
        .take(MAX_PIDS)
        .filter_map(|pid| fs::read_to_string(format!("/proc/{pid}/cgroup")).ok())
        .filter_map(|text| identity::desktop_unit(text.trim().rsplit("::").next()?))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// When it was last written, if it is the same file for us and holds text.
fn readable(log: OpenLog) -> Option<(SystemTime, String)> {
    let m = fs::metadata(&log.path).ok()?;
    if (m.dev(), m.ino()) != (log.device, log.inode) || m.len() == 0 {
        return None;
    }
    // Without permission it stays in the list, to say so.
    if let Ok(mut f) = open_file(&log.path) {
        let mut end = Vec::new();
        f.seek(SeekFrom::Start(m.len().saturating_sub(4096))).ok()?;
        f.take(4096).read_to_end(&mut end).ok()?;
        if end.contains(&0) {
            return None;
        }
    }
    Some((m.modified().unwrap_or(SystemTime::UNIX_EPOCH), log.path))
}

/// Never waits for a pipe and does not follow a link that was put in its place.
fn open_file(path: &str) -> io::Result<File> {
    let flags = OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a normal file"));
    }
    Ok(f)
}

// ---- following ----

/// Keeps the log that is asked for open between the questions.
#[derive(Default)]
pub struct Reader {
    now: Option<(LogSource, u32, Follower)>,
}

impl Reader {
    /// What is new. Another source or round starts from the beginning.
    pub fn read(&mut self, source: &LogSource, round: u32) -> LogUpdate {
        let same = self
            .now
            .as_ref()
            .is_some_and(|(s, r, _)| s == source && *r == round);
        if !same {
            self.stop();
            self.now = Some((source.clone(), round, Follower::start(source.clone())));
        }
        let (_, _, follower) = self.now.as_ref().expect("set above");
        LogUpdate {
            fresh: !same,
            ..follower.take()
        }
    }

    pub fn stop(&mut self) {
        self.now = None;
    }
}

enum Stop {
    Child(Child),
    Socket(UnixStream),
}

#[derive(Default)]
struct Inner {
    lines: VecDeque<LogLine>,
    skipped: u64,
    state: LogState,
    limited: bool,
    stopped: bool,
    stop: Option<Stop>,
}

#[derive(Default)]
struct Shared(Mutex<Inner>);

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().expect("a thread panicked")
    }

    fn stopped(&self) -> bool {
        self.lock().stopped
    }

    fn add(&self, lines: impl IntoIterator<Item = LogLine>) {
        let mut inner = self.lock();
        inner.state = LogState::Live;
        for line in lines {
            if inner.lines.len() == WAITING {
                inner.lines.pop_front();
                inner.skipped += 1;
            }
            inner.lines.push_back(line);
        }
    }

    /// Remembers how to end the reading, or ends it at once.
    fn on_stop(&self, stop: Stop) -> bool {
        let mut inner = self.lock();
        inner.stop = Some(stop);
        if inner.stopped {
            end(&mut inner);
        }
        !inner.stopped
    }
}

fn end(inner: &mut Inner) {
    match inner.stop.take() {
        Some(Stop::Child(mut child)) => {
            let _ = child.kill();
            let _ = child.wait();
        }
        Some(Stop::Socket(s)) => {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        None => {}
    }
}

struct Follower {
    shared: Arc<Shared>,
    started: Instant,
}

impl Follower {
    fn start(source: LogSource) -> Self {
        let shared = Arc::<Shared>::default();
        let mine = shared.clone();
        thread::spawn(move || {
            let why = match &source {
                LogSource::Docker(id) => follow_container(&mine, id),
                LogSource::File(path) => follow_file(&mine, path),
                _ => follow_journal(&mine, &source),
            };
            let mut inner = mine.lock();
            end(&mut inner);
            inner.state = LogState::Ended(why.unwrap_or_else(|e| e.to_string()));
        });
        Self {
            shared,
            started: Instant::now(),
        }
    }

    fn take(&self) -> LogUpdate {
        let mut inner = self.shared.lock();
        if inner.state == LogState::Reading && self.started.elapsed() > QUIET {
            inner.state = LogState::Live;
        }
        LogUpdate {
            fresh: false,
            lines: inner.lines.drain(..).collect(),
            skipped: std::mem::take(&mut inner.skipped),
            state: inner.state.clone(),
            limited: inner.limited,
        }
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        let mut inner = self.shared.lock();
        inner.stopped = true;
        end(&mut inner);
    }
}

// ---- the journal ----

fn journal_args(source: &LogSource) -> Vec<String> {
    let mut args: Vec<String> = [
        "--no-pager",
        "--follow",
        "--all",
        "--output=json",
        "--output-fields=MESSAGE,PRIORITY",
    ]
    .map(Into::into)
    .into();
    args.push(format!("--lines={LAST_LINES}"));
    match source {
        LogSource::Service(name) => args.push(format!("--unit={name}")),
        LogSource::UserUnits(names, uid) => {
            // Its own messages, and those of systemd about it.
            for (i, field) in ["_SYSTEMD_USER_UNIT", "USER_UNIT"].into_iter().enumerate() {
                if i > 0 {
                    args.push("+".into());
                }
                args.push(format!("_UID={uid}"));
                args.extend(names.iter().map(|n| format!("{field}={n}")));
            }
        }
        LogSource::Processes(pids) => {
            // After a restart of the PC the numbers belong to others.
            args.push("--boot".into());
            args.extend(pids.iter().take(MAX_PIDS).map(|p| format!("_PID={p}")));
        }
        _ => args.push("--dmesg".into()),
    }
    args
}

fn follow_journal(shared: &Arc<Shared>, source: &LogSource) -> io::Result<String> {
    if matches!(source, LogSource::Processes(p) if p.is_empty()) {
        // Without a filter it would show everything.
        return Ok("the app is not running".into());
    }
    let mut command = Command::new("journalctl");
    command
        .args(journal_args(source))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: only makes one system call. It ends journalctl together with this
    // thread, also when we are killed.
    unsafe {
        command.pre_exec(|| {
            rustix::process::set_parent_process_death_signal(Some(Signal::KILL)).map_err(Into::into)
        });
    }
    let mut child = command.spawn().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => io::Error::other("there is no Linux journal (systemd) here"),
        _ => e,
    })?;
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(io::Error::other("no output"));
    };
    if !shared.on_stop(Stop::Child(child)) {
        return Ok(String::new());
    }
    shared.lock().limited = hidden_from_us(&["/var/log/journal", "/run/log/journal"]);
    let said = thread::spawn(move || {
        let lines = BufReader::new(err).lines().map_while(Result::ok);
        clean(&lines.last().unwrap_or_default())
    });
    let mut out = BufReader::new(out);
    let mut line = Vec::new();
    while read_line(&mut out, &mut line)? {
        shared.add(journal_lines(&line));
    }
    let said = said.join().unwrap_or_default();
    Ok(if said.is_empty() {
        "the journal stopped".into()
    } else {
        said
    })
}

/// Whether we may not read the journal of the system. While it follows a log,
/// journalctl does not say so.
fn hidden_from_us(folders: &[&str]) -> bool {
    folders
        .iter()
        .filter_map(|f| fs::read_dir(f).ok())
        .flat_map(|machines| machines.flatten())
        .any(|m| {
            File::open(m.path().join("system.journal"))
                .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
        })
}

fn journal_lines(json: &[u8]) -> Vec<LogLine> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(json) else {
        return vec![LogLine {
            text: "(a message that is too long to show)".into(),
            ..Default::default()
        }];
    };
    let number = |name: &str| v[name].as_str()?.parse::<i64>().ok();
    let time = number("__REALTIME_TIMESTAMP");
    let priority = match number("PRIORITY") {
        Some(0..=3) => Some(Level::Error),
        Some(4) => Some(Level::Warning),
        _ => None,
    };
    let text = match &v["MESSAGE"] {
        serde_json::Value::String(s) => s.clone(),
        // Text that is not valid UTF-8 comes as numbers.
        serde_json::Value::Array(list) => {
            let bytes: Vec<u8> = list.iter().filter_map(|b| b.as_u64()?.try_into().ok()).collect();
            String::from_utf8_lossy(&bytes).into_owned()
        }
        _ => return Vec::new(),
    };
    text.trim_end()
        .lines()
        .map(|l| {
            let mut line = plain(l.as_bytes());
            line.time = time;
            line.level = line.level.max(priority.unwrap_or_default());
            line
        })
        .collect()
}

// ---- containers ----

fn follow_container(shared: &Shared, id: &str) -> io::Result<String> {
    let (tty, stream) = containers::logs(id, LAST_LINES)?;
    if !shared.on_stop(Stop::Socket(stream.get_ref().try_clone()?)) {
        return Ok(String::new());
    }
    let mut stream = stream;
    if tty {
        let mut line = Vec::new();
        while read_line(&mut stream, &mut line)? {
            shared.add([container_line(&line)]);
        }
    } else {
        // Two mixed streams, in pieces with a header: kind, 3 empty bytes, length.
        let mut open = [Vec::new(), Vec::new()];
        let mut head = [0; 8];
        while stream.read_exact(&mut head).is_ok() {
            let size = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
            let line = &mut open[usize::from(head[0] == 2)];
            stream.by_ref().take(u64::from(size)).read_to_end(line)?;
            let mut done = Vec::new();
            while let Some(end) = line.iter().position(|b| *b == b'\n') {
                done.push(container_line(&line[..end]));
                line.drain(..=end);
            }
            if line.len() > MAX_RAW {
                line.clear();
            }
            shared.add(done);
        }
    }
    Ok("the container stopped".into())
}

/// Docker puts the time and a space before every line.
fn container_line(raw: &[u8]) -> LogLine {
    let split = raw.iter().position(|b| *b == b' ').unwrap_or(raw.len());
    let time = std::str::from_utf8(&raw[..split]).ok().and_then(utc_micros);
    let mut line = plain(if time.is_some() {
        raw.get(split + 1..).unwrap_or_default()
    } else {
        raw
    });
    line.time = time;
    line
}

/// Reads `2026-12-26T13:22:07.123456789Z`.
fn utc_micros(text: &str) -> Option<i64> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
    let numbers = |s: &str, by: char| -> Option<[i64; 3]> {
        let list: Vec<i64> = s.split(by).map(|n| n.parse().ok()).collect::<Option<_>>()?;
        list.try_into().ok()
    };
    let (time, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let ([y, m, d], [h, min, s]) = (numbers(date, '-')?, numbers(time, ':')?);
    let micros: i64 = format!("{fraction:0<6}").get(..6)?.parse().ok()?;
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    // Days since 1970, with the year starting in March.
    let (y, m) = if m > 2 { (y, m - 3) } else { (y - 1, m + 9) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d - 1 - 719_468;
    Some((((days * 24 + h) * 60 + min) * 60 + s) * 1_000_000 + micros)
}

// ---- files ----

fn follow_file(shared: &Shared, path: &str) -> io::Result<String> {
    let denied = |e: io::Error| match e.kind() {
        io::ErrorKind::PermissionDenied => io::Error::other("you are not allowed to read this file"),
        io::ErrorKind::NotFound => io::Error::other("the file is gone"),
        _ => e,
    };
    let mut file = open_file(path).map_err(denied)?;
    let mut at = file.metadata()?.len().saturating_sub(LAST_BYTES);
    file.seek(SeekFrom::Start(at))?;
    // It rarely starts at the begin of a line.
    let mut partial = at > 0;
    let mut open: Vec<u8> = Vec::new();
    let mut idle = 0;
    let mut first = true;
    while !shared.stopped() {
        let mut new = Vec::new();
        (&mut file).take(MAX_RAW as u64).read_to_end(&mut new)?;
        at += new.len() as u64;
        idle = if new.is_empty() { idle + 1 } else { 0 };
        let more = new.len() == MAX_RAW;
        open.append(&mut new);
        let mut done: Vec<LogLine> = Vec::new();
        if let Some(end) = open.iter().rposition(|b| *b == b'\n') {
            let rest = open.split_off(end + 1);
            let lines = open[..end].split(|b| *b == b'\n').skip(usize::from(partial));
            done.extend(lines.map(plain));
            partial = false;
            open = rest;
        }
        // A last line without an end, such as a question or progress.
        if (idle == 2 || open.len() > MAX_RAW) && !open.is_empty() {
            done.push(plain(&open));
            open.clear();
        }
        if first {
            done.drain(..done.len().saturating_sub(LAST_LINES));
        }
        first = false;
        shared.add(done);
        if more {
            continue;
        }
        let now = file.metadata()?;
        if now.len() < at {
            // Emptied, to start again.
            at = 0;
            file.seek(SeekFrom::Start(0))?;
            continue;
        }
        // Renamed, with a new file in its place.
        if fs::metadata(path).is_ok_and(|m| (m.dev(), m.ino()) != (now.dev(), now.ino()))
            && idle > 0
            && let Ok(new) = open_file(path)
        {
            (file, at) = (new, 0);
            continue;
        }
        thread::sleep(FILE_EVERY);
    }
    Ok(String::new())
}

// ---- lines ----

/// Reads one line without its end. The part of a line above `MAX_RAW` is lost.
fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<bool> {
    line.clear();
    let mut any = false;
    loop {
        let part = input.fill_buf()?;
        if part.is_empty() {
            return Ok(any);
        }
        any = true;
        let end = part.iter().position(|b| *b == b'\n');
        let take = end.unwrap_or(part.len());
        line.extend_from_slice(&part[..take.min(MAX_RAW.saturating_sub(line.len()))]);
        input.consume(take + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(true);
        }
    }
}

fn plain(raw: &[u8]) -> LogLine {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    // Progress that overwrites itself: only the last state counts.
    let last = raw.rsplit(|b| *b == b'\r').next().unwrap_or(raw);
    let text = clean(&String::from_utf8_lossy(last));
    LogLine {
        time: None,
        level: level(&text).unwrap_or_default(),
        text,
    }
}

/// Removes colours and everything else that controls a terminal: anyone who
/// can make an app log something could use that.
fn clean(text: &str) -> String {
    let mut out = String::new();
    let mut length = 0;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                Some('(' | ')') => {
                    chars.next();
                }
                _ => {}
            },
            '\t' => {
                out.push_str("    ");
                length += 4;
            }
            c if c.is_control() || turns(c) => {}
            c => {
                out.push(c);
                length += 1;
            }
        }
        if length >= MAX_CHARS {
            out.push('…');
            break;
        }
    }
    out.truncate(out.trim_end().len());
    out
}

/// Invisible signs that change the direction or order of text.
fn turns(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// The level that a line says it has.
fn level(text: &str) -> Option<Level> {
    let head = match text.char_indices().nth(200) {
        Some((i, _)) => &text[..i],
        None => text,
    };
    if head.starts_with("Traceback (most recent") {
        return Some(Level::Error);
    }
    let mut at = 0;
    for word in head.split(|c: char| !c.is_ascii_alphanumeric()) {
        let start = at;
        at += word.len();
        let next = head[at..].chars().next();
        at += next.map_or(0, char::len_utf8);
        // As in E1226 12:00:00, used by Google and Kubernetes.
        if start == 0
            && word.len() == 5
            && let Some(level) = match word.as_bytes()[0] {
                b'E' | b'F' => Some(Level::Error),
                b'W' => Some(Level::Warning),
                b'I' => Some(Level::Normal),
                _ => None,
            }
            && word[1..].bytes().all(|b| b.is_ascii_digit())
        {
            return Some(level);
        }
        let found = match word.to_ascii_lowercase().as_str() {
            "error" | "err" | "fatal" | "critical" | "crit" | "panic" | "severe" | "emerg" | "alert" => {
                Level::Error
            }
            "warn" | "warning" => Level::Warning,
            "info" | "debug" | "trace" | "notice" | "log" => Level::Normal,
            _ if next == Some(':') && (word.ends_with("Error") || word.ends_with("Exception")) => {
                Level::Error
            }
            _ => continue,
        };
        // In normal text these words mean little: "0 errors", "no error found".
        let before = &head[..start];
        let named = before.trim_end_matches(['"', ' ', ':', '=']);
        let named =
            named.len() < before.len() && ["level", "lvl", "severity"].iter().any(|k| named.ends_with(k));
        let in_brackets = before.ends_with('[') && next == Some(']');
        let capitals = word.len() > 2 && word.bytes().all(|b| b.is_ascii_uppercase());
        if named || in_brackets || capitals || next == Some(':') {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use appscope_common::AppId;

    use super::*;

    fn target(kind: AppKind, id: &str, unit: Option<Unit>, pids: Vec<u32>) -> LogTarget {
        let id = id.to_owned();
        LogTarget {
            app: AppId { kind, id },
            unit,
            uid: 1000,
            pids,
        }
    }

    /// Reads until `done` or two seconds have passed.
    fn read_until(reader: &mut Reader, source: &LogSource, done: impl Fn(&[String]) -> bool) -> Vec<String> {
        let start = Instant::now();
        let mut out = Vec::new();
        while !done(&out) && start.elapsed() < QUIET * 2 {
            out.extend(reader.read(source, 0).lines.into_iter().map(|l| l.text));
            thread::sleep(Duration::from_millis(20));
        }
        out
    }

    #[test]
    fn only_real_log_files_are_found() {
        for (path, output, log) in [
            ("/var/log/nginx/access.log", false, true),
            ("/var/log/syslog", false, true),
            ("/home/a/.config/Slack/logs/browser.log.1", false, true),
            ("/srv/app/server.out", false, true),
            ("/home/a/result.txt", true, true),
            ("/home/a/result.txt", false, false),
            ("/home/a/.config/chrome/Session Storage/000040.log", false, false),
            ("/var/log/journal/x/system.journal", false, false),
            ("/home/a/old.log (deleted)", true, false),
            ("/dev/pts/3", true, false),
            ("pipe:[123]", true, false),
        ] {
            assert_eq!(may_be_log(path, output), log, "{path}");
        }
        assert!(for_writing("pos:\t0\nflags:\t0102001\n") && !for_writing("pos:\t0\nflags:\t0100000\n"));
    }

    #[test]
    fn finds_our_own_open_file_and_nothing_that_was_replaced() {
        let dir = std::env::temp_dir().join(format!("appscope-logs-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.log");
        let mut file = File::create(&path).unwrap();
        io::Write::write_all(&mut file, b"hello\n").unwrap();
        let open: Vec<OpenLog> = open_logs(&[std::process::id()])
            .into_iter()
            .filter(|l| l.path.ends_with("test.log"))
            .collect();
        assert_eq!(open.len(), 1);
        let app = target(AppKind::Program, "test", None, vec![1]);
        let found = find(&app, open.clone());
        let source = LogSource::File(path.to_str().unwrap().into());
        assert_eq!(found, [source, LogSource::Processes(vec![1])]);
        fs::remove_file(&path).unwrap();
        fs::write(&path, "another file").unwrap();
        assert_eq!(find(&app, open), [LogSource::Processes(vec![1])]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn finds_the_log_of_every_kind_of_app() {
        let one = |kind, id: &str, unit, pids| find(&target(kind, id, unit, pids), Vec::new());
        let system = Some(Unit::System("nginx.service".into()));
        let service = [LogSource::Service("nginx.service".into())];
        assert_eq!(one(AppKind::Service, "nginx", system, vec![5]), service);
        // Also when it is not running, which is when its log matters most.
        assert_eq!(one(AppKind::Service, "nginx", None, vec![]), service);
        let user = Some(Unit::User("sync.service".into()));
        assert_eq!(
            one(AppKind::Service, "sync", user, vec![5]),
            [LogSource::UserUnits(vec!["sync.service".into()], 1000)]
        );
        let docker = Some(Unit::Container("ab12".into()));
        assert_eq!(
            one(AppKind::Container, "shop", docker, vec![5]),
            [LogSource::Docker("ab12".into())]
        );
        assert_eq!(
            one(AppKind::Container, "shop", None, vec![]),
            [LogSource::Docker("shop".into())]
        );
        assert_eq!(
            one(AppKind::Kernel, "Linux kernel", None, vec![2]),
            [LogSource::Kernel]
        );
        assert!(one(AppKind::Program, "a.py", None, vec![]).is_empty());
    }

    #[test]
    fn follows_a_file_that_grows_is_emptied_and_replaced() {
        let dir = std::env::temp_dir().join(format!("appscope-follow-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.log");
        let old: String = (0..3000).map(|i| format!("old {i}\n")).collect();
        fs::write(&path, old).unwrap();
        let source = LogSource::File(path.to_str().unwrap().into());
        let mut reader = Reader::default();
        assert!(reader.read(&source, 0).fresh);
        let lines = read_until(&mut reader, &source, |l| !l.is_empty());
        assert_eq!((lines.len(), lines[0].as_str()), (LAST_LINES, "old 2000"));
        assert!(!reader.read(&source, 0).fresh);

        let add = |text: &str| {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            io::Write::write_all(&mut f, text.as_bytes()).unwrap();
        };
        add("one\ntwo with");
        let lines = read_until(&mut reader, &source, |l| !l.is_empty());
        assert_eq!(lines, ["one"]);
        add("out end\n");
        assert_eq!(
            read_until(&mut reader, &source, |l| !l.is_empty()),
            ["two without end"]
        );
        fs::write(&path, "emptied\n").unwrap();
        assert_eq!(read_until(&mut reader, &source, |l| !l.is_empty()), ["emptied"]);
        fs::rename(&path, dir.join("app.log.1")).unwrap();
        fs::write(&path, "a new file with more text than before\n").unwrap();
        let lines = read_until(&mut reader, &source, |l| !l.is_empty());
        assert_eq!(lines, ["a new file with more text than before"]);
        assert!(reader.read(&source, 1).fresh);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_messages_of_the_journal() {
        let json = br#"{"MESSAGE":"one\n\ttwo\n","PRIORITY":"4","__REALTIME_TIMESTAMP":"5"}"#;
        let lines = journal_lines(json);
        let level = Level::Warning;
        let line = |text: &str| LogLine {
            time: Some(5),
            level,
            text: text.into(),
        };
        assert_eq!(lines, [line("one"), line("    two")]);
        let bytes = journal_lines(br#"{"MESSAGE":[72,105,255],"PRIORITY":"6"}"#);
        assert_eq!(bytes[0].text, "Hi\u{fffd}");
        assert!(journal_lines(br#"{"PRIORITY":"6"}"#).is_empty());
        assert!(journal_lines(b"{").len() == 1);

        // Without a filter the journal would show everything.
        let all = [
            LogSource::Service("a.service".into()),
            LogSource::UserUnits(vec!["b.scope".into()], 1000),
            LogSource::Processes(vec![7]),
            LogSource::Kernel,
        ];
        for source in all {
            let args = journal_args(&source).join(" ");
            assert!(
                ["--unit=", "_SYSTEMD_USER_UNIT=", "_PID=7", "--dmesg"]
                    .iter()
                    .any(|f| args.contains(f)),
                "{args}"
            );
        }
        let mut reader = Reader::default();
        let source = LogSource::Processes(Vec::new());
        reader.read(&source, 0);
        thread::sleep(Duration::from_millis(100));
        assert!(matches!(reader.read(&source, 0).state, LogState::Ended(_)));
    }

    #[test]
    fn reads_the_time_and_text_of_container_lines() {
        let line = container_line(b"2026-12-26T13:22:07.123456789Z \x1b[31mERROR\x1b[0m no disk");
        assert_eq!(line.time, Some(1_798_291_327_123_456));
        assert_eq!((line.text.as_str(), line.level), ("ERROR no disk", Level::Error));
        assert_eq!(utc_micros("2024-02-29T00:00:00Z"), Some(1_709_164_800_000_000));
        assert_eq!(utc_micros("2026-13-01T00:00:00Z"), None);
        assert_eq!(container_line(b"no time here").text, "no time here");
    }

    #[test]
    fn text_cannot_control_the_terminal() {
        assert_eq!(
            clean("a\x1b[1;31mb\x1b[0m\x1b]0;title\x07c\x1b]8;;x\x1b\\d"),
            "abcd"
        );
        assert_eq!(clean("a\u{202e}b\u{0}\u{9b}2Jc\td  "), "ab2Jc    d");
        assert_eq!(clean("x\x1b"), "x");
        assert_eq!(clean(&"é".repeat(5000)).chars().count(), MAX_CHARS + 1);
        assert_eq!(plain(b" 10%\r 50%\r100%\r").text, "100%");
    }

    #[test]
    fn recognises_errors_and_warnings_but_not_the_mere_words() {
        use Level::{Error, Normal, Warning};
        for (text, expected) in [
            ("2026-12-26 12:00:00 ERROR no disk", Some(Error)),
            ("2026/12/26 12:00:00 [error] 12#12: *1 open() failed", Some(Error)),
            ("[warn] old setting", Some(Warning)),
            (r#"{"level":"error","msg":"x"}"#, Some(Error)),
            (r#"{"time":1, "level": "warning"}"#, Some(Warning)),
            ("time=x level=info msg=\"an error: y\"", Some(Normal)),
            ("INFO 3 ERROR pages served", Some(Normal)),
            ("E1226 12:00:00.1 1 server.go:1] bad", Some(Error)),
            ("ValueError: bad", Some(Error)),
            ("error: cannot open", Some(Error)),
            ("finished with 0 errors and no warning", None),
            ("log in as admin", None),
            ("é errör ERR", Some(Error)),
        ] {
            assert_eq!(level(text), expected, "{text}");
        }
    }
}
