//! Which column each table is sorted by.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::net::IpAddr;

/// Every table that can be sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum List {
    Apps,
    DiskUse,
    AppPorts,
    Ports,
    Connections,
    TopProcesses,
    Processes,
    Files,
    Space,
    /// What fills the disks.
    Usage,
    Interfaces,
    /// The interfaces one app uses.
    Links,
    Disks,
    FileSystems,
    /// The page with several servers.
    Servers,
    /// Always in the order of time.
    Logs,
}

impl List {
    pub fn label(self) -> &'static str {
        match self {
            Self::Apps => "Apps",
            Self::DiskUse => "Disk use",
            Self::AppPorts => "Apps by port",
            Self::Ports => "Ports",
            Self::Connections => "Connections",
            Self::TopProcesses | Self::Processes => "Processes",
            Self::Files => "Files",
            Self::Space => "Space",
            Self::Usage => "Folders",
            Self::Interfaces | Self::Links => "Interfaces",
            Self::Disks => "Disks",
            Self::FileSystems => "Disk space",
            Self::Servers => "Servers",
            Self::Logs => "Logs",
        }
    }

    pub fn default(self) -> Col {
        match self {
            Self::Apps | Self::TopProcesses => Col::Cpu,
            Self::DiskUse => Col::Written,
            Self::AppPorts
            | Self::Ports
            | Self::Connections
            | Self::Interfaces
            | Self::Links
            | Self::Files => Col::Total,
            Self::Processes => Col::Started,
            Self::Space | Self::Usage => Col::Size,
            Self::Disks => Col::Busy,
            Self::FileSystems => Col::Used,
            // The lines stay where they are while the numbers change.
            Self::Servers => Col::Name,
            Self::Logs => Col::Started,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Col {
    Name,
    Cpu,
    Memory,
    Down,
    Up,
    Read,
    Written,
    /// Both directions together; has no column of its own.
    Total,
    /// The order in which processes started; has no column of its own.
    Started,
    Port,
    OwnPort,
    Where,
    Gpu,
    Pid,
    User,
    ReadNow,
    WrittenNow,
    Opened,
    Ops,
    What,
    Size,
    Match,
    Busy,
    Used,
    Free,
    Via,
    Kind,
    Delay,
    Resent,
    State,
    OpenFiles,
    Files,
    Busiest,
}

impl Col {
    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Cpu => "CPU",
            Self::Memory => "memory",
            Self::Down => "download",
            Self::Up => "upload",
            Self::Read => "read",
            Self::Written => "written",
            Self::Total => "both directions together",
            Self::Started => "start order",
            Self::Port => "port",
            Self::OwnPort => "own port",
            Self::Where => "where",
            Self::Gpu => "GPU",
            Self::Pid => "PID",
            Self::User => "user",
            Self::ReadNow => "read per second",
            Self::WrittenNow => "written per second",
            Self::Opened => "times opened",
            Self::Ops => "operations per second",
            Self::What => "what",
            Self::Size => "size",
            Self::Match => "how it was found",
            Self::Busy => "busy",
            Self::Used => "used",
            Self::Free => "free",
            Self::Via => "interface",
            Self::Kind => "type",
            Self::Delay => "delay",
            Self::Resent => "sent again",
            Self::State => "state",
            Self::OpenFiles => "open files",
            Self::Files => "number of files",
            Self::Busiest => "busiest app",
        }
    }

    /// Text and identifiers start low, amounts start high.
    fn low_first(self) -> bool {
        matches!(
            self,
            Self::Name
                | Self::Started
                | Self::Port
                | Self::OwnPort
                | Self::Where
                | Self::Pid
                | Self::User
                | Self::What
                | Self::Match
                | Self::Via
                | Self::Kind
                | Self::State
                | Self::Busiest
        )
    }
}

/// What a row has in the chosen column.
pub enum Value {
    Number(f64),
    Text(String),
    Address(IpAddr),
    /// Not known, which is not the same as zero: always last.
    Unknown,
}

impl From<u64> for Value {
    fn from(n: u64) -> Self {
        Self::Number(n as f64)
    }
}

impl From<f32> for Value {
    fn from(n: f32) -> Self {
        Self::Number(n.into())
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::Text(s.to_lowercase())
    }
}

#[derive(Default)]
pub struct Sorting(HashMap<List, (Col, bool)>);

impl Sorting {
    /// The column, and whether its usual order is reversed.
    pub fn of(&self, list: List) -> (Col, bool) {
        self.0.get(&list).copied().unwrap_or((list.default(), false))
    }

    /// Choosing the same column again turns the order around.
    pub fn choose(&mut self, list: List, col: Col) {
        let (now, reversed) = self.of(list);
        self.0.insert(list, (col, now == col && !reversed));
    }

    /// The arrow behind the title of the chosen column.
    pub fn mark(&self, list: List, col: Col) -> &'static str {
        match self.of(list) {
            (now, reversed) if now == col => {
                if col.low_first() != reversed {
                    "▴"
                } else {
                    "▾"
                }
            }
            _ => "",
        }
    }

    pub fn compare(&self, list: List, a: &Value, b: &Value) -> Ordering {
        let (col, reversed) = self.of(list);
        let order = match (a, b) {
            (Value::Unknown, Value::Unknown) => return Ordering::Equal,
            (Value::Unknown, _) => return Ordering::Greater,
            (_, Value::Unknown) => return Ordering::Less,
            (Value::Number(a), Value::Number(b)) => a.total_cmp(b),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            (Value::Address(a), Value::Address(b)) => a.cmp(b),
            _ => Ordering::Equal,
        };
        if col.low_first() != reversed {
            order
        } else {
            order.reverse()
        }
    }

    /// Rows that are equal keep the order they had.
    pub fn sort<T>(&self, list: List, rows: &mut [T], value: impl Fn(Col, &T) -> Value) {
        let col = self.of(list).0;
        rows.sort_by(|a, b| self.compare(list, &value(col, a), &value(col, b)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_start_high_text_starts_low_and_unknown_stays_last() {
        let mut s = Sorting::default();
        let mut rows = vec![("b", Some(1)), ("C", None), ("a", Some(3)), ("d", Some(1))];
        let value = |col, r: &(&str, Option<u64>)| match col {
            Col::Name => r.0.into(),
            _ => r.1.map_or(Value::Unknown, Value::from),
        };
        let mut order = |s: &Sorting| {
            s.sort(List::Apps, &mut rows, value);
            rows.iter().map(|r| r.0).collect::<String>()
        };
        assert_eq!((order(&s).as_str(), s.mark(List::Apps, Col::Cpu)), ("abdC", "▾"));
        s.choose(List::Apps, Col::Cpu);
        assert_eq!((order(&s).as_str(), s.mark(List::Apps, Col::Cpu)), ("bdaC", "▴"));
        s.choose(List::Apps, Col::Name);
        assert_eq!((order(&s).as_str(), s.mark(List::Apps, Col::Name)), ("abCd", "▴"));
        assert_eq!(s.of(List::Processes), (Col::Started, false));
    }
}
