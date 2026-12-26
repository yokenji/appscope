//! Where the messages of an app are, and the messages themselves.

use serde::{Deserialize, Serialize};

use crate::{AppId, Unit};

/// The app whose logs to look for, as last seen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogTarget {
    pub app: AppId,
    pub unit: Option<Unit>,
    pub uid: u32,
    /// Empty when it is not running.
    pub pids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogSource {
    /// A system service in the Linux journal.
    Service(String),
    /// Units of one user in the journal: a service, or the scopes of a desktop app.
    UserUnits(Vec<String>, u32),
    /// These processes in the journal.
    Processes(Vec<u32>),
    Kernel,
    /// The ID or name of a container.
    Docker(String),
    File(String),
}

/// A file that a process has open for writing. The path can lead to another
/// file for us, for example when the process runs in a container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenLog {
    pub path: String,
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Level {
    #[default]
    Normal,
    Warning,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    /// Unix time in microseconds; files only have it in their text.
    pub time: Option<i64>,
    pub level: Level,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogState {
    #[default]
    Reading,
    Live,
    /// Nothing more will come, and why.
    Ended(String),
}

/// What is new since the last question.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogUpdate {
    /// These lines are the start of the log, not a continuation.
    pub fresh: bool,
    pub lines: Vec<LogLine>,
    /// Lines that came too fast to keep.
    pub skipped: u64,
    pub state: LogState,
    /// Linux keeps messages of other users from us.
    pub limited: bool,
}
