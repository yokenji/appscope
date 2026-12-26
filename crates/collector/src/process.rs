//! Reads single processes from `/proc`.

use std::fs;
use std::io::{self, Read};

use appscope_common::DiskIo;

const PF_KTHREAD: u32 = 0x0020_0000;

/// What changes between samples. Counters are totals since the process started.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stat {
    pub pid: u32,
    pub ppid: u32,
    pub comm: String,
    pub state: char,
    pub kernel_thread: bool,
    /// Clock ticks after boot; with the PID it identifies a process uniquely.
    pub start_ticks: u64,
    pub cpu_ticks: u64,
    pub threads: u32,
    pub rss_pages: u64,
}

/// What normally stays the same while a process runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Details {
    pub uid: u32,
    pub exe: String,
    pub args: Vec<String>,
    pub cgroup: String,
    /// Network namespace, for example `net:[4026531840]`; empty when unreadable.
    pub netns: String,
    pub files_limit: Option<u64>,
}

pub fn pids() -> io::Result<Vec<u32>> {
    Ok(fs::read_dir("/proc")?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect())
}

fn file(pid: u32, name: &str) -> Option<Vec<u8>> {
    fs::read(format!("/proc/{pid}/{name}")).ok()
}

/// One read for the small files needed every sample; much cheaper than reading
/// until the end, because the kernel hands them over in one piece.
fn small(pid: u32, name: &str) -> Option<String> {
    let mut buffer = [0; 4096];
    let n = fs::File::open(format!("/proc/{pid}/{name}"))
        .ok()?
        .read(&mut buffer)
        .ok()?;
    Some(String::from_utf8_lossy(&buffer[..n]).into_owned())
}

fn text(pid: u32, name: &str) -> Option<String> {
    file(pid, name).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn link(pid: u32, name: &str) -> String {
    fs::read_link(format!("/proc/{pid}/{name}"))
        .map(|l| l.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `None` when the process is gone.
pub fn stat(pid: u32) -> Option<Stat> {
    parse_stat(&small(pid, "stat")?)
}

/// `None` when the process is gone.
pub fn details(stat: &Stat) -> Option<Details> {
    let pid = stat.pid;
    let mut d = Details {
        uid: parse_uid(&text(pid, "status")?)?,
        cgroup: parse_cgroup(&text(pid, "cgroup")?),
        ..Default::default()
    };
    if !stat.kernel_thread {
        d.exe = link(pid, "exe");
        d.netns = link(pid, "ns/net");
        d.files_limit = small(pid, "limits").and_then(|t| parse_files_limit(&t));
        d.args = parse_args(&file(pid, "cmdline").unwrap_or_default());
    }
    Some(d)
}

/// `None` when we may not read it.
pub fn disk_io(pid: u32) -> Option<DiskIo> {
    parse_io(&small(pid, "io")?)
}

/// Memory pages shared with other processes.
pub fn shared_pages(pid: u32) -> u64 {
    small(pid, "statm")
        .and_then(|t| t.split_whitespace().nth(2)?.parse().ok())
        .unwrap_or(0)
}

fn parse_stat(text: &str) -> Option<Stat> {
    // comm may itself contain spaces and parentheses.
    let (open, close) = (text.find('(')?, text.rfind(')')?);
    let rest: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    // rest[0] is field 3 (state) of proc(5).
    let num = |field: usize| rest.get(field - 3)?.parse::<u64>().ok();
    Some(Stat {
        pid: text[..open].trim().parse().ok()?,
        comm: text.get(open + 1..close)?.to_owned(),
        state: rest.first()?.chars().next()?,
        ppid: num(4)? as u32,
        kernel_thread: num(9)? as u32 & PF_KTHREAD != 0,
        cpu_ticks: num(14)? + num(15)?,
        threads: num(20)? as u32,
        start_ticks: num(22)?,
        rss_pages: num(24)?,
    })
}

/// The effective user ID.
fn parse_uid(status: &str) -> Option<u32> {
    let line = status.lines().find_map(|l| l.strip_prefix("Uid:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn parse_cgroup(text: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .unwrap_or("/")
        .to_owned()
}

/// How many files the process may have open at the same time.
fn parse_files_limit(text: &str) -> Option<u64> {
    let line = text.lines().find_map(|l| l.strip_prefix("Max open files"))?;
    line.split_whitespace().next()?.parse().ok()
}

fn parse_args(raw: &[u8]) -> Vec<String> {
    let raw = raw.strip_suffix(b"\0").unwrap_or(raw);
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split(|b| *b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect()
}

fn parse_io(text: &str) -> Option<DiskIo> {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))?
            .trim()
            .parse()
            .ok()
    };
    Some(DiskIo {
        read: field("read_bytes:")?,
        written: field("write_bytes:")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_survives_parentheses_in_the_name() {
        let line = "42 (a) (b c) S 1 42 42 0 -1 4194560 1 2 3 4 100 50 7 8 20 0 5 0 9000 123456 321 0";
        let p = parse_stat(line).unwrap();
        assert_eq!((p.pid, p.comm.as_str(), p.state, p.ppid), (42, "a) (b c", 'S', 1));
        assert_eq!(
            (p.cpu_ticks, p.threads, p.start_ticks, p.rss_pages),
            (150, 5, 9000, 321)
        );
        assert!(!p.kernel_thread);
        assert!(parse_stat("garbage").is_none());
        assert!(parse_stat("42 (x) S 1").is_none());
    }

    #[test]
    fn small_files_parse() {
        assert_eq!(parse_uid("Name:\tx\nUid:\t1000\t0\t0\t0\n"), Some(0));
        assert_eq!(
            parse_cgroup("1:cpu:/x\n0::/system.slice/a.service\n"),
            "/system.slice/a.service"
        );
        assert_eq!(parse_args(b"a\0\0b\0"), ["a", "", "b"]);
        assert!(parse_args(b"").is_empty());
        let limits = "Limit Soft Limit Hard Limit Units\nMax open files   1024   524288   files\n";
        assert_eq!(parse_files_limit(limits), Some(1024));
        let io = "rchar: 9\nread_bytes: 5\nwrite_bytes: 7\ncancelled_write_bytes: 1\n";
        assert_eq!(parse_io(io), Some(DiskIo { read: 5, written: 7 }));
    }

    #[test]
    fn reads_this_process() {
        let me = std::process::id();
        assert!(pids().unwrap().contains(&me));
        let s = stat(me).unwrap();
        let d = details(&s).unwrap();
        assert_eq!(s.pid, me);
        assert!(!d.exe.is_empty() && !d.args.is_empty() && !d.netns.is_empty());
        assert!(disk_io(me).is_some());
        assert!(stat(u32::MAX).is_none());
    }
}
