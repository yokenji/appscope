//! Reads processes from `/proc` and groups them into applications.

pub mod containers;
pub mod files;
pub mod identity;
pub mod kernel;
pub mod links;
pub mod logs;
pub mod manage;
pub mod names;
pub mod ports;
pub mod process;
pub mod records;
pub mod sampler;
pub mod sockets;
pub mod system;
pub mod usage;

/// The names of the user IDs in `/etc/passwd`.
pub fn users() -> Vec<(u32, String)> {
    let text = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let name = f.next()?;
            Some((f.nth(1)?.parse().ok()?, name.to_owned()))
        })
        .collect()
}
