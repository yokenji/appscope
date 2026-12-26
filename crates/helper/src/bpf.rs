//! What every program that we run in the kernel of a server needs.

use std::path::Path;

use rustix::process::{Resource, Rlimit, setrlimit};

const TYPES: &str = "/sys/kernel/btf/vmlinux";

pub type Error = Box<dyn std::error::Error>;

/// Turns why it did not load into something for the user.
pub fn explain<T>(load: impl FnOnce() -> Result<T, Error>) -> Result<T, String> {
    if !rustix::process::geteuid().is_root() {
        return Err("that needs sudo".into());
    }
    if !Path::new(TYPES).exists() {
        return Err("its Linux is too old, or made without BTF".into());
    }
    // Some small kernels for virtual machines leave this out.
    if !Path::new("/proc/kallsyms").exists() {
        return Err("its Linux is made without kallsyms".into());
    }
    load().map_err(|e| {
        let system = rustix::system::uname();
        let release = system.release().to_string_lossy();
        // Some distributions add new things to an old version, so try first.
        if version(&release).is_some_and(|v| v < (5, 5)) {
            return format!("that needs Linux 5.5 or newer, and it has {release}");
        }
        let mut text = e.to_string();
        let mut cause = e.source();
        while let Some(c) = cause {
            text = format!("{text}: {c}");
            cause = c.source();
        }
        // The kernel may add pages of explanation.
        let line = text.lines().next().unwrap_or_default();
        format!(
            "Linux refused it ({})",
            line.chars().take(200).collect::<String>()
        )
    })
}

/// Makes room for the tables that such a program shares with us.
pub fn allow_tables() {
    // Before Linux 5.11 the tables count as locked memory. When this fails,
    // making the tables fails too, and that is reported.
    let _ = setrlimit(
        Resource::Memlock,
        Rlimit {
            current: None,
            maximum: None,
        },
    );
}

/// `5.15.0-208-generic` is version 5.15.
fn version(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_version_of_linux() {
        assert_eq!(version("5.15.0-208-generic"), Some((5, 15)));
        assert_eq!(version("6.1-rc3"), Some((6, 1)));
        assert_eq!(version("unknown"), None);
    }
}
