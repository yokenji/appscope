//! What the eBPF program reports, so the sampler can also run without it.

use std::net::IpAddr;

use appscope_common::{DiskIo, Proto, Traffic, UdpCount};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FlowKey {
    pub cgroup: u64,
    pub pid: u32,
    pub local_port: u16,
    pub remote_port: u16,
    pub remote: IpAddr,
    pub proto: Proto,
}

/// Totals since the flow was first seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    pub total: Traffic,
    pub comm: String,
    /// Our own address, unspecified when the socket has none.
    pub local: IpAddr,
    /// Interface number in the namespace of the process; 0 when unknown.
    pub ifindex: u32,
    pub rtt_us: u32,
    pub resent: u32,
}

/// Lifetime disk totals of the threads of a process that have exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exited {
    pub total: DiskIo,
    pub cgroup: u64,
    pub comm: String,
}

pub trait KernelCounters {
    fn flows(&self) -> Vec<(FlowKey, Flow)>;
    fn exited(&self) -> Vec<(u32, Exited)>;
    /// Removes a flow and returns its final counts.
    fn remove_flow(&self, key: &FlowKey) -> Option<Flow>;
    fn remove_exited(&self, pid: u32);
    /// Whether it counts the traffic of processes of this user.
    fn counts(&self, _uid: u32) -> bool {
        true
    }
    fn udp(&self) -> UdpCount {
        UdpCount::Yes
    }
    /// Bytes that could not be attributed: (network, disk).
    fn missed(&self) -> (u64, u64);
}
