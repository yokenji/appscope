//! Types shared by the collector, the root service and the terminal UI.

pub mod logs;
pub mod manage;
pub mod protocol;
pub mod usage;

use std::net::IpAddr;
use std::ops::AddAssign;

use serde::{Deserialize, Serialize};

/// How an application was recognised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AppKind {
    Container,
    Service,
    Desktop,
    Program,
    Kernel,
}

/// Stable identity of an application; also the key used in the history.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AppId {
    pub kind: AppKind,
    pub id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Proto {
    Tcp,
    Udp,
}

/// Where the other end of a connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Scope {
    Internet,
    Lan,
    Local,
}

/// Network payload in bytes, or bytes per second where a rate is meant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Traffic {
    pub sent: u64,
    pub received: u64,
}

/// Disk bytes, or bytes per second where a rate is meant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskIo {
    pub read: u64,
    pub written: u64,
}

impl Traffic {
    pub fn total(self) -> u64 {
        self.sent + self.received
    }

    pub fn since(self, earlier: Self) -> Self {
        Self {
            sent: self.sent.saturating_sub(earlier.sent),
            received: self.received.saturating_sub(earlier.received),
        }
    }
}

impl DiskIo {
    pub fn total(self) -> u64 {
        self.read + self.written
    }

    pub fn since(self, earlier: Self) -> Self {
        Self {
            read: self.read.saturating_sub(earlier.read),
            written: self.written.saturating_sub(earlier.written),
        }
    }
}

impl AddAssign for Traffic {
    fn add_assign(&mut self, o: Self) {
        self.sent += o.sent;
        self.received += o.received;
    }
}

impl AddAssign for DiskIo {
    fn add_assign(&mut self, o: Self) {
        self.read += o.read;
        self.written += o.written;
    }
}

/// One moment of the whole PC. All traffic and disk numbers are per second.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Increases with every sample.
    pub seq: u64,
    pub system: System,
    pub apps: Vec<App>,
    /// Bytes the kernel could not attribute since the service started.
    pub missed_net: u64,
    pub missed_disk: u64,
    pub udp: UdpCount,
}

/// Whether the traffic per app includes UDP.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UdpCount {
    #[default]
    No,
    Yes,
    /// Asked for, but not possible, and why.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct App {
    pub id: AppId,
    /// Percent of the whole PC, 0 to 100.
    pub cpu: f32,
    /// Private memory of all processes plus the largest shared part, in bytes.
    pub memory: u64,
    pub disk: DiskIo,
    /// False when disk numbers of some processes could not be read.
    pub disk_known: bool,
    pub net: Traffic,
    /// False when nobody counts the traffic of some of its processes.
    pub net_known: bool,
    pub processes: Vec<Proc>,
    pub ports: Vec<Port>,
    pub connections: Vec<Connection>,
    /// The network interfaces its recent traffic used, the busiest first.
    pub links: Vec<Link>,
    /// Container ID or systemd unit, needed to stop the app properly.
    pub unit: Option<Unit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unit {
    Container(String),
    System(String),
    User(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    /// With the PID this identifies a process even when PIDs are reused.
    pub start_ticks: u64,
    pub uid: u32,
    pub name: String,
    pub command: String,
    pub exe: String,
    pub state: char,
    pub threads: u32,
    pub cpu: f32,
    pub memory: u64,
    pub disk: DiskIo,
    /// `None` when unknown; counted every ten seconds.
    pub open_files: Option<u32>,
    pub files_limit: Option<u64>,
}

/// What sort of network an interface leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkKind {
    Wifi,
    Ethernet,
    Vpn,
    Docker,
    /// Traffic that never leaves the PC.
    ThisPc,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// The interface, or the name of a Docker network.
    pub name: String,
    pub kind: LinkKind,
    pub rate: Traffic,
}

/// Who can connect to an open port. A firewall may still block it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Reach {
    ThisPc,
    /// Only containers on the same Docker network, and this PC.
    Docker,
    Network,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Port {
    pub proto: Proto,
    pub port: u16,
    /// The app offers this port, rather than connecting to it elsewhere.
    pub listening: bool,
    pub scope: Option<Scope>,
    pub rate: Traffic,
    pub reach: Option<Reach>,
    /// The port on the PC that Docker connects to this one.
    pub published: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub pid: u32,
    pub proto: Proto,
    pub local_port: u16,
    pub remote: IpAddr,
    pub remote_port: u16,
    pub rate: Traffic,
    pub via: Option<String>,
    /// Time to the other end and back; 0 when unknown.
    pub rtt_us: u32,
    /// Packets that had to be sent again.
    pub resent: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct System {
    pub uptime_secs: u64,
    pub load: [f32; 3],
    /// Percent of the whole PC, 0 to 100.
    pub cpu: f32,
    pub cores: Vec<f32>,
    /// Percent of the last ten seconds in which work had to wait for
    /// CPU, memory and disk.
    pub pressure: [f32; 3],
    pub mem_total: u64,
    pub mem_used: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    /// Physical network interfaces together, including packet headers.
    pub net: Traffic,
    pub interfaces: Vec<Interface>,
    pub disk: DiskIo,
    pub disks: Vec<Disk>,
    pub filesystems: Vec<Filesystem>,
    pub temperatures: Vec<(String, f32)>,
    pub battery: Option<Battery>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interface {
    pub name: String,
    pub physical: bool,
    pub kind: LinkKind,
    pub rate: Traffic,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Disk {
    pub name: String,
    pub rate: DiskIo,
    /// Share of the time the disk was busy, 0 to 100.
    pub busy: f32,
    /// Average milliseconds for one request; 0 without requests.
    pub wait_ms: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filesystem {
    pub mount: String,
    pub kind: String,
    pub total: u64,
    pub used: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Battery {
    pub percent: u8,
    pub status: String,
}
