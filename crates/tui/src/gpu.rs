//! GPU use per process. Intel reports it in `/proc`; NVIDIA through its library.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use nvml_wrapper::Nvml;
use nvml_wrapper::enums::device::UsedGpuMemory;

const FIND_EVERY: Duration = Duration::from_secs(20);
const NVIDIA_EVERY: Duration = Duration::from_secs(5);
/// Asking keeps the chip awake, so leave an idle one alone long enough to sleep.
const NVIDIA_IDLE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Gpu {
    pub name: String,
    pub asleep: bool,
    /// 0 to 100.
    pub busy: f32,
    /// Used and total bytes, where the chip has its own memory.
    pub memory: Option<(u64, u64)>,
    pub processes: HashMap<u32, GpuUse>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GpuUse {
    pub busy: f32,
    pub memory: u64,
}

#[derive(Default)]
pub struct GpuReader {
    /// fdinfo files of processes that have a GPU device open.
    clients: Vec<(u32, PathBuf)>,
    found_at: Option<Instant>,
    /// Busy nanoseconds by (process, client, engine).
    engines: HashMap<(u32, u64, String), u64>,
    read_at: Option<Instant>,
    nvidia: Option<Gpu>,
    nvidia_next: Option<Instant>,
}

impl GpuReader {
    pub fn read(&mut self) -> Vec<Gpu> {
        let now = Instant::now();
        let mut out = Vec::new();
        out.extend(self.intel(now));
        out.extend(self.nvidia(now));
        out
    }

    fn intel(&mut self, now: Instant) -> Option<Gpu> {
        if !drivers().any(|(d, _)| d == "i915" || d == "xe") {
            return None;
        }
        if self.found_at.is_none_or(|t| now - t > FIND_EVERY) {
            self.found_at = Some(now);
            self.clients = find_clients();
        }
        let nanos = self.read_at.map(|t| (now - t).as_nanos() as f64);
        self.read_at = Some(now);
        let mut gpu = Gpu {
            name: "Intel".into(),
            ..Default::default()
        };
        let mut engines = HashMap::new();
        let mut totals: HashMap<String, f32> = HashMap::new();
        let mut seen = HashSet::new();
        for (pid, path) in &self.clients {
            let Some(info) = fs::read_to_string(path).ok().and_then(|t| parse_fdinfo(&t)) else {
                continue;
            };
            // Copies of the same file descriptor report the same client.
            if !seen.insert((*pid, info.client)) {
                continue;
            }
            let used = gpu.processes.entry(*pid).or_default();
            used.memory += info.memory;
            for (engine, ns) in info.engines {
                let key = (*pid, info.client, engine.clone());
                if let (Some(nanos), Some(old)) = (nanos, self.engines.get(&key)) {
                    let busy = (ns.saturating_sub(*old) as f64 * 100.0 / nanos.max(1.0)) as f32;
                    used.busy = used.busy.max(busy.min(100.0));
                    *totals.entry(engine).or_default() += busy;
                }
                engines.insert(key, ns);
            }
        }
        self.engines = engines;
        // The busiest engine, as other tools show it.
        gpu.busy = totals.values().fold(0.0f32, |a, b| a.max(*b)).min(100.0);
        Some(gpu)
    }

    fn nvidia(&mut self, now: Instant) -> Option<Gpu> {
        let (_, device) = drivers().find(|(d, _)| d == "nvidia")?;
        let status = fs::read_to_string(device.join("power/runtime_status")).unwrap_or_default();
        if status.trim() != "active" {
            self.nvidia = None;
            self.nvidia_next = None;
            return Some(Gpu {
                name: "NVIDIA".into(),
                asleep: true,
                ..Default::default()
            });
        }
        if self.nvidia_next.is_none_or(|t| now >= t) {
            // The library is closed again after each reading, for the same reason.
            self.nvidia = read_nvidia();
            let idle = self
                .nvidia
                .as_ref()
                .is_none_or(|g| g.busy == 0.0 && g.processes.is_empty());
            self.nvidia_next = Some(now + if idle { NVIDIA_IDLE } else { NVIDIA_EVERY });
        }
        self.nvidia.clone()
    }
}

/// Driver name and device folder of every graphics card.
fn drivers() -> impl Iterator<Item = (String, PathBuf)> {
    fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let number = name.strip_prefix("card")?;
            if !number.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let device = e.path().join("device");
            let driver = fs::read_link(device.join("driver")).ok()?;
            Some((driver.file_name()?.to_str()?.to_owned(), device))
        })
}

fn find_clients() -> Vec<(u32, PathBuf)> {
    let mut out = Vec::new();
    for pid in appscope_collector::process::pids().unwrap_or_default() {
        for fd in fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if fs::read_link(fd.path()).is_ok_and(|l| l.starts_with("/dev/dri/")) {
                out.push((
                    pid,
                    PathBuf::from(format!("/proc/{pid}/fdinfo")).join(fd.file_name()),
                ));
            }
        }
    }
    out
}

#[derive(Debug, PartialEq)]
struct FdInfo {
    client: u64,
    memory: u64,
    engines: Vec<(String, u64)>,
}

fn parse_fdinfo(text: &str) -> Option<FdInfo> {
    let mut info = FdInfo {
        client: 0,
        memory: 0,
        engines: Vec::new(),
    };
    let mut client = None;
    for (key, value) in text.lines().filter_map(|l| l.split_once(':')) {
        let mut value = value.split_whitespace();
        let Some(Ok(n)) = value.next().map(str::parse::<u64>) else {
            continue;
        };
        let unit = value.next();
        if key == "drm-client-id" {
            client = Some(n);
        } else if key.starts_with("drm-resident-") {
            info.memory += match unit {
                Some("KiB") => n << 10,
                Some("MiB") => n << 20,
                _ => n,
            };
        } else if let Some(engine) = key.strip_prefix("drm-engine-")
            && unit == Some("ns")
        {
            info.engines.push((engine.to_owned(), n));
        }
    }
    info.client = client?;
    Some(info)
}

fn read_nvidia() -> Option<Gpu> {
    let nvml = Nvml::init().ok()?;
    let device = nvml.device_by_index(0).ok()?;
    let mut gpu = Gpu {
        name: device.name().unwrap_or_else(|_| "NVIDIA".into()),
        busy: device.utilization_rates().map_or(0.0, |u| u.gpu as f32),
        memory: device.memory_info().ok().map(|m| (m.used, m.total)),
        ..Default::default()
    };
    let graphics = device.running_graphics_processes().unwrap_or_default();
    let compute = device.running_compute_processes().unwrap_or_default();
    for p in graphics.into_iter().chain(compute) {
        let used = gpu.processes.entry(p.pid).or_default();
        if let UsedGpuMemory::Used(bytes) = p.used_gpu_memory {
            used.memory = used.memory.max(bytes);
        }
    }
    for s in device.process_utilization_stats(None).unwrap_or_default() {
        let used = gpu.processes.entry(s.pid).or_default();
        used.busy = used.busy.max(s.sm_util as f32);
    }
    Some(gpu)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_intel_fdinfo() {
        let text = "pos:\t0\ndrm-driver:\ti915\ndrm-client-id:\t52\ndrm-resident-system0:\t2 KiB\n\
                    drm-resident-stolen-system0:\t0\ndrm-engine-render:\t500 ns\ndrm-engine-capacity-video:\t2\n";
        let info = parse_fdinfo(text).unwrap();
        assert_eq!((info.client, info.memory), (52, 2048));
        assert_eq!(info.engines, [("render".to_owned(), 500)]);
        assert!(parse_fdinfo("pos: 0\n").is_none());
    }
}
