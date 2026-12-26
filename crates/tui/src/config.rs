//! Remembers the chosen theme and the servers used before in `~/.config/appscope/config.toml`.

use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::remote::{Rights, Server};
use crate::theme::ThemeName;

const MAX_SERVERS: usize = 20;

pub fn path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    Some(dir.join("appscope/config.toml"))
}

fn table(path: &Path) -> toml::Table {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or_default()
}

pub fn load(path: &Path) -> ThemeName {
    let table = table(path);
    let key = table.get("theme").and_then(|v| v.as_str());
    ThemeName::ALL
        .into_iter()
        .find(|t| Some(t.key()) == key)
        .unwrap_or(ThemeName::ModernDark)
}

pub fn save(path: &Path, theme: ThemeName) -> io::Result<()> {
    let mut table = table(path);
    table.insert("theme".into(), theme.key().into());
    write(path, &table)
}

/// The servers used before, the latest first.
pub fn servers(path: &Path) -> Vec<Server> {
    let table = table(path);
    let list = table.get("servers").and_then(|v| v.as_array());
    list.into_iter()
        .flatten()
        .filter_map(|s| {
            let text = |name| s.get(name).and_then(|v| v.as_str()).unwrap_or_default();
            let port = s.get("port").and_then(|v| v.as_integer());
            let port = port.map_or_else(String::new, |p| p.to_string());
            let on = |name| s.get(name).and_then(|v| v.as_bool()).unwrap_or_default();
            let rights = Rights {
                sudo: on("sudo"),
                udp: on("udp"),
            };
            let server = Server::new(text("host"), &port, text("key")).ok()?;
            Some(Server { rights, ..server })
        })
        .collect()
}

pub fn remember(path: &Path, server: &Server) -> io::Result<()> {
    let mut list = servers(path);
    list.retain(|s| !s.same(server));
    list.insert(0, server.clone());
    list.truncate(MAX_SERVERS);
    let list = list.into_iter().map(|s| {
        let mut one = toml::Table::new();
        one.insert("host".into(), s.host.into());
        if let Some(port) = s.port {
            one.insert("port".into(), i64::from(port).into());
        }
        if let Some(key) = s.key {
            one.insert("key".into(), key.into());
        }
        for (name, on) in [("sudo", s.rights.sudo), ("udp", s.rights.udp)] {
            if on {
                one.insert(name.into(), true.into());
            }
        }
        toml::Value::Table(one)
    });
    let list = list.collect();
    let mut table = table(path);
    table.insert("servers".into(), toml::Value::Array(list));
    write(path, &table)
}

fn write(path: &Path, table: &toml::Table) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, table.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("appscope-config-{}", std::process::id()));
        let path = dir.join("a/config.toml");
        assert_eq!(load(&path), ThemeName::ModernDark);
        save(&path, ThemeName::Minimal).unwrap();
        assert_eq!(load(&path), ThemeName::Minimal);
        // Both live in the same file, and the latest server comes first.
        let web = Server::new("web", "", "").unwrap();
        let nas = Server::new("me@nas", "2222", "~/.ssh/nas").unwrap();
        // The same server with sudo replaces the one without.
        let root = Server {
            rights: Rights {
                sudo: true,
                udp: true,
            },
            ..web.clone()
        };
        for s in [&web, &nas, &root] {
            remember(&path, s).unwrap();
        }
        assert_eq!(servers(&path), [root, nas]);
        assert_eq!(load(&path), ThemeName::Minimal);
        fs::remove_dir_all(dir).unwrap();
    }
}
