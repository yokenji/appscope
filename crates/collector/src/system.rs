//! Reads PC-wide numbers from `/proc` and `/sys`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::links::Links;
use appscope_common::{Battery, Disk, DiskIo, Filesystem, Interface, System, Traffic};

/// `/proc/diskstats` counts in these units whatever the disk uses.
const SECTOR: u64 = 512;
/// Battery and temperature chips take milliseconds to answer and change slowly.
const SLOW_EVERY: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct SystemReader {
    cpu: Vec<Ticks>,
    net: HashMap<String, Traffic>,
    disks: HashMap<String, DiskTotals>,
    slow: Option<(Instant, Slow)>,
    /// How busy the busiest disk was, about the last 10 seconds.
    disk_busy: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ticks {
    idle: u64,
    total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskTotals {
    io: DiskIo,
    busy_ms: u64,
    requests: u64,
    /// Of all requests together.
    wait_ms: u64,
}

type Slow = (Vec<Filesystem>, Vec<(String, f32)>, Option<Battery>);

impl SystemReader {
    /// `millis` is the time since the previous call.
    pub fn read(&mut self, millis: u64, links: &Links) -> System {
        let mut s = System::default();
        let text = |p: &str| fs::read_to_string(p).unwrap_or_default();

        let cpu = parse_cpu(&text("/proc/stat"));
        let busy: Vec<f32> = cpu
            .iter()
            .enumerate()
            .map(|(i, now)| self.cpu.get(i).map_or(0.0, |old| busy_percent(*old, *now)))
            .collect();
        self.cpu = cpu;
        for (i, name) in ["cpu", "memory", "io"].into_iter().enumerate() {
            s.pressure[i] = parse_pressure(&text(&format!("/proc/pressure/{name}"))).unwrap_or(0.0);
        }
        if let Some((all, cores)) = busy.split_first() {
            s.cpu = *all;
            s.cores = cores.to_vec();
        }

        let mem = text("/proc/meminfo");
        let kb = |name: &str| meminfo(&mem, name) * 1024;
        s.mem_total = kb("MemTotal:");
        s.mem_used = s.mem_total.saturating_sub(kb("MemAvailable:"));
        s.swap_total = kb("SwapTotal:");
        s.swap_used = s.swap_total.saturating_sub(kb("SwapFree:"));

        for (i, n) in text("/proc/loadavg").split_whitespace().take(3).enumerate() {
            s.load[i] = n.parse().unwrap_or(0.0);
        }
        s.uptime_secs = text("/proc/uptime")
            .split('.')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);

        for (name, total) in parse_net(&text("/proc/net/dev")) {
            let rate = self.net.get(&name).map_or_else(Traffic::default, |old| {
                let d = total.since(*old);
                Traffic {
                    sent: per_second(d.sent, millis),
                    received: per_second(d.received, millis),
                }
            });
            let physical = Path::new("/sys/class/net").join(&name).join("device").exists();
            self.net.insert(name.clone(), total);
            let kind = links.kind(&name);
            s.interfaces.push(Interface {
                name,
                physical,
                kind,
                rate,
            });
        }

        // A system in a container, such as LXC, has no card of its own.
        if !s.interfaces.iter().any(|i| i.physical) {
            for i in &mut s.interfaces {
                i.physical = !["lo", "docker", "br-", "veth"]
                    .iter()
                    .any(|p| i.name.starts_with(p));
            }
        }
        for i in s.interfaces.iter().filter(|i| i.physical) {
            s.net += i.rate;
        }

        for (name, now) in parse_disks(&text("/proc/diskstats")) {
            // Only real disks: partitions and loop devices would count twice.
            if !Path::new("/sys/block").join(&name).join("device").exists() {
                continue;
            }
            // Nothing to compare with the first time.
            let old = self.disks.insert(name.clone(), now).unwrap_or(now);
            let d = now.io.since(old.io);
            let rate = DiskIo {
                read: per_second(d.read, millis),
                written: per_second(d.written, millis),
            };
            let busy = now.busy_ms.saturating_sub(old.busy_ms) as f32 * 100.0 / millis.max(1) as f32;
            let requests = now.requests.saturating_sub(old.requests);
            s.disk += rate;
            s.disks.push(Disk {
                name,
                rate,
                busy: busy.min(100.0),
                wait_ms: now.wait_ms.saturating_sub(old.wait_ms) as f32 / requests.max(1) as f32,
            });
        }

        let busiest = s.disks.iter().map(|d| d.busy).fold(0.0, f32::max);
        s.pressure[2] = disk_wait(s.pressure[2], &mut self.disk_busy, busiest, millis);

        if self
            .slow
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= SLOW_EVERY)
        {
            let found = (filesystems(&text("/proc/self/mounts")), temperatures(), battery());
            self.slow = Some((Instant::now(), found));
        }
        if let Some((_, slow)) = &self.slow {
            (s.filesystems, s.temperatures, s.battery) = slow.clone();
        }
        s
    }
}

pub fn per_second(bytes: u64, millis: u64) -> u64 {
    (u128::from(bytes) * 1000 / u128::from(millis.max(1))) as u64
}

/// "some avg10" of a pressure file: at least one task had to wait.
fn parse_pressure(text: &str) -> Option<f32> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    line.split_whitespace()
        .find_map(|w| w.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// Linux also counts idle programs that use io_uring as waiting for the disk.
/// Nobody can wait for a disk longer than it had work, so that is the limit.
fn disk_wait(pressure: f32, average: &mut f32, busy: f32, millis: u64) -> f32 {
    *average += (busy - *average) * (millis as f32 / 10_000.0).min(1.0);
    pressure.min(*average)
}

/// The PC and then each core.
fn parse_cpu(text: &str) -> Vec<Ticks> {
    text.lines()
        .take_while(|l| l.starts_with("cpu"))
        .map(|l| {
            // Guest time is already part of user time, so stop after steal.
            let n: Vec<u64> = l
                .split_whitespace()
                .skip(1)
                .take(8)
                .map(|n| n.parse().unwrap_or(0))
                .collect();
            Ticks {
                idle: n.get(3).unwrap_or(&0) + n.get(4).unwrap_or(&0),
                total: n.iter().sum(),
            }
        })
        .collect()
}

fn busy_percent(old: Ticks, now: Ticks) -> f32 {
    let total = now.total.saturating_sub(old.total);
    if total == 0 {
        return 0.0;
    }
    // Idle time can step back slightly on some kernels.
    let idle = now.idle.saturating_sub(old.idle).min(total);
    (total - idle) as f32 * 100.0 / total as f32
}

fn meminfo(text: &str, name: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(name))
        .and_then(|l| l.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

fn parse_net(text: &str) -> Vec<(String, Traffic)> {
    text.lines()
        .filter_map(|l| {
            let (name, rest) = l.split_once(':')?;
            let n: Vec<u64> = rest.split_whitespace().filter_map(|n| n.parse().ok()).collect();
            let total = Traffic {
                received: *n.first()?,
                sent: *n.get(8)?,
            };
            Some((name.trim().to_owned(), total))
        })
        .collect()
}

fn parse_disks(text: &str) -> Vec<(String, DiskTotals)> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let num = |i: usize| f.get(i)?.parse::<u64>().ok();
            let totals = DiskTotals {
                io: DiskIo {
                    read: num(5)? * SECTOR,
                    written: num(9)? * SECTOR,
                },
                busy_ms: num(12)?,
                requests: num(3)? + num(7)?,
                wait_ms: num(6)? + num(10)?,
            };
            Some((f.get(2)?.to_string(), totals))
        })
        .collect()
}

fn filesystems(mounts: &str) -> Vec<Filesystem> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in mounts.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let &[device, mount, kind, ..] = f.as_slice() else {
            continue;
        };
        // Local disks only: a network mount that hangs would freeze us.
        let local = device.starts_with("/dev/") && !device.starts_with("/dev/loop");
        if !local || kind.starts_with("fuse") || !seen.insert(device.to_owned()) {
            continue;
        }
        let mount = mount.replace("\\040", " ");
        if let Ok(v) = rustix::fs::statvfs(&mount) {
            out.push(Filesystem {
                mount,
                kind: kind.to_owned(),
                total: v.f_blocks * v.f_frsize,
                used: v.f_blocks.saturating_sub(v.f_bfree) * v.f_frsize,
            });
        }
    }
    out
}

fn sys(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

/// The hottest sensor of each chip we can name.
fn temperatures() -> Vec<(String, f32)> {
    let mut out = Vec::new();
    for dir in fs::read_dir("/sys/class/hwmon").into_iter().flatten().flatten() {
        let dir = dir.path();
        let label = match sys(&dir.join("name")).as_deref() {
            Some("coretemp" | "k10temp" | "zenpower") => "CPU",
            Some("nvme") => "SSD",
            Some(n) if n.starts_with("iwlwifi") => "Wi-Fi",
            Some("amdgpu") => "GPU",
            _ => continue,
        };
        let hottest = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let n = e.file_name();
                let n = n.to_string_lossy();
                n.starts_with("temp") && n.ends_with("_input")
            })
            .filter_map(|e| sys(&e.path())?.parse::<f32>().ok())
            .fold(f32::NEG_INFINITY, f32::max);
        if hottest.is_finite() {
            out.push((label.to_owned(), hottest / 1000.0));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn battery() -> Option<Battery> {
    fs::read_dir("/sys/class/power_supply")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("BAT"))
        })
        .find_map(|p| {
            Some(Battery {
                percent: sys(&p.join("capacity"))?.parse().ok()?,
                status: sys(&p.join("status"))?,
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_files() {
        let cpu = parse_cpu("cpu  10 0 10 70 10 0 0 0 5 0\ncpu0 1 1 1 1 1 1 1 1 1 1\nintr 5\n");
        let ticks = |idle, total| Ticks { idle, total };
        assert_eq!(cpu, [ticks(80, 100), ticks(2, 8)]);
        let pressure = "some avg10=1.50 avg60=0.2 avg300=0 total=5\nfull avg10=0.1 avg60=0\n";
        assert_eq!(parse_pressure(pressure), Some(1.5));
        assert_eq!(busy_percent(ticks(80, 100), ticks(130, 200)), 50.0);
        // Idle for a disk that has no work is not waiting for it.
        assert_eq!(disk_wait(90.0, &mut 0.0, 0.4, 10_000), 0.4);
        assert_eq!(disk_wait(20.0, &mut 100.0, 100.0, 1000), 20.0);
        assert_eq!(disk_wait(100.0, &mut 0.0, 100.0, 1000), 10.0);
        assert_eq!(busy_percent(ticks(80, 100), ticks(80, 100)), 0.0);
        assert_eq!(meminfo("MemTotal:   100 kB\nMemFree: 5 kB\n", "MemFree:"), 5);
        let net = parse_net("Inter-|\n face |\n eth0: 100 1 0 0 0 0 0 0 200 2 0 0 0 0 0 0\n");
        assert_eq!(
            net,
            [(
                "eth0".into(),
                Traffic {
                    sent: 200,
                    received: 100
                }
            )]
        );
        let disk = parse_disks(" 259 0 nvme0n1 9 9 2 9 9 9 4 9 0 77 9 0\n");
        let totals = DiskTotals {
            io: DiskIo {
                read: 1024,
                written: 2048,
            },
            busy_ms: 77,
            requests: 18,
            wait_ms: 18,
        };
        assert_eq!(disk, [("nvme0n1".into(), totals)]);
        assert_eq!(per_second(500, 250), 2000);
    }
}
