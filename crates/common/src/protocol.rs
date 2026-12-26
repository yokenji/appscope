//! Messages between the UI and the root service: a little-endian `u32` length
//! followed by a postcard message. The client asks, the service answers.

use std::io::{self, Read, Write};
use std::net::IpAddr;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::logs::{LogSource, LogTarget, LogUpdate, OpenLog};
use crate::manage::Order;
use crate::usage::{Packed, Progress};
use crate::{AppId, DiskIo, Proto, Scope, Snapshot, Traffic};

pub const SOCKET: &str = "/run/appscope/appscope.sock";
/// Increase on every change to the messages or shared types.
pub const VERSION: u32 = 10;
/// The line after which the helper on a server speaks this protocol.
pub const READY: &str = "APPSCOPE-READY";
const MAX_MESSAGE: u32 = 64 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    /// Must be first on a connection.
    Hello {
        version: u32,
    },
    Snapshot,
    /// The last snapshot, without measuring more often because of it.
    Latest,
    /// Totals per app and port since a Unix time in seconds.
    History {
        since: i64,
    },
    /// One app over time, in at most `points` steps.
    AppHistory {
        app: AppId,
        since: i64,
        points: u32,
    },
    /// Files the app is using now; the first answers are empty while tracing starts.
    Files {
        app: AppId,
    },
    /// The names of the users of a server.
    Users,
    /// The names of the log files that these processes have open.
    OpenLogs {
        pids: Vec<u32>,
    },
    /// The logs of an app on a server.
    FindLogs(LogTarget),
    /// What is new in a log on a server; another `round` starts it again.
    ReadLog {
        source: LogSource,
        round: u32,
    },
    /// Stop or restart something on a server. Only started here, because it can
    /// take minutes.
    Manage(Order),
    /// Whether that is done.
    Managed,
    /// The names that apps recently looked up for these addresses.
    Names(Vec<IpAddr>),
    /// What fills the disk of a server that is mounted here. The first time
    /// starts it; the answer that is ready comes once.
    Usage(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    Hello {
        version: u32,
    },
    Snapshot(Box<Snapshot>),
    History(Vec<AppTotals>),
    AppHistory {
        step_secs: i64,
        points: Vec<HistoryPoint>,
    },
    Files(Vec<FileUse>),
    Error(String),
    /// The names, and as which user the helper runs.
    Users(Vec<(u32, String)>, u32),
    OpenLogs(Vec<OpenLog>),
    Logs(Vec<LogSource>),
    Log(LogUpdate),
    /// `None` while it is still busy.
    Managed(Option<Result<(), String>>),
    /// Only the addresses with a known name.
    Names(Vec<(IpAddr, Vec<String>)>),
    Usage(Progress<Packed>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppTotals {
    pub app: AppId,
    pub cpu_secs: f64,
    pub disk: DiskIo,
    pub net: Traffic,
    pub ports: Vec<PortTotals>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortTotals {
    pub proto: Proto,
    pub port: u16,
    pub scope: Scope,
    pub total: Traffic,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct HistoryPoint {
    pub time: i64,
    pub cpu_secs: f64,
    pub disk: DiskIo,
    pub net: Traffic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileUse {
    pub path: String,
    pub pid: u32,
    /// Since tracing started.
    pub ops: FileOps,
}

/// What happened to a file: bytes, and how often it was opened, read and written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOps {
    pub io: DiskIo,
    pub opens: u64,
    pub reads: u64,
    pub writes: u64,
}

impl FileOps {
    fn map(self, f: impl Fn(u64) -> u64) -> Self {
        Self {
            io: DiskIo {
                read: f(self.io.read),
                written: f(self.io.written),
            },
            opens: f(self.opens),
            reads: f(self.reads),
            writes: f(self.writes),
        }
    }

    pub fn since(self, earlier: Self) -> Self {
        Self {
            io: self.io.since(earlier.io),
            opens: self.opens.saturating_sub(earlier.opens),
            reads: self.reads.saturating_sub(earlier.reads),
            writes: self.writes.saturating_sub(earlier.writes),
        }
    }

    /// Rounds up, so that rare activity does not look like none.
    pub fn per_second(self, millis: u64) -> Self {
        self.map(|n| (n * 1000).div_ceil(millis.max(1)))
    }
}

impl std::ops::AddAssign for FileOps {
    fn add_assign(&mut self, o: Self) {
        self.io += o.io;
        self.opens += o.opens;
        self.reads += o.reads;
        self.writes += o.writes;
    }
}

pub fn write<T: Serialize>(out: &mut impl Write, message: &T) -> io::Result<()> {
    write_raw(out, &encode(message)?)
}

pub fn encode<T: Serialize>(message: &T) -> io::Result<Vec<u8>> {
    postcard::to_stdvec(message).map_err(io::Error::other)
}

pub fn write_raw(out: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len()).map_err(io::Error::other)?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(body)?;
    out.flush()
}

/// `limit` protects the service from oversized requests.
pub fn read<T: DeserializeOwned>(input: &mut impl Read, limit: Option<u32>) -> io::Result<T> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len);
    if len > limit.unwrap_or(MAX_MESSAGE) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
    }
    let mut body = vec![0; len as usize];
    input.read_exact(&mut body)?;
    postcard::from_bytes(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_and_oversized_ones_are_refused() {
        let message = Response::Snapshot(Box::default());
        let mut wire = Vec::new();
        write(&mut wire, &message).unwrap();
        assert_eq!(read::<Response>(&mut wire.as_slice(), None).unwrap(), message);
        assert!(read::<Response>(&mut wire.as_slice(), Some(4)).is_err());
        assert!(read::<Response>(&mut &wire[..wire.len() - 1], None).is_err());
    }
}
