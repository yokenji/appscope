//! Remembers the theme, the servers and the limits for alerts in
//! `~/.config/appscope/config.toml`.

use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::alerts::{Limits, Rule};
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

/// Whether to show names instead of addresses.
pub fn names(path: &Path) -> bool {
    table(path)
        .get("names")
        .and_then(|v| v.as_bool())
        .unwrap_or_default()
}

pub fn save_names(path: &Path, on: bool) -> io::Result<()> {
    let mut table = table(path);
    table.insert("names".into(), on.into());
    write(path, &table)
}

/// The servers used before, the latest first.
pub fn servers(path: &Path) -> Vec<Server> {
    servers_in(&table(path), "servers")
}

/// The servers on the page that compares them.
pub fn page(path: &Path) -> Vec<Server> {
    servers_in(&table(path), "page")
}

fn servers_in(table: &toml::Table, name: &str) -> Vec<Server> {
    let list = table.get(name).and_then(|v| v.as_array());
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
    save_list(path, "servers", list)
}

pub fn save_page(path: &Path, servers: Vec<Server>) -> io::Result<()> {
    save_list(path, "page", servers)
}

fn save_list(path: &Path, name: &str, list: Vec<Server>) -> io::Result<()> {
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
    table.insert(name.into(), toml::Value::Array(list));
    write(path, &table)
}

pub fn limits(path: &Path) -> Option<Limits> {
    watched(path).map(|(limits, _)| limits)
}

/// The limits, and the servers on the page. `None` when the file cannot be
/// read, for example because it is being written.
pub fn watched(path: &Path) -> Option<(Limits, Vec<Server>)> {
    let text = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(Default::default()),
        text => text.ok().filter(|t| !t.is_empty())?,
    };
    let table: toml::Table = text.parse().ok()?;
    Some((limits_in(&table), servers_in(&table, "page")))
}

fn limits_in(table: &toml::Table) -> Limits {
    let mut out = Limits::default();
    let Some(alerts) = table.get("alerts") else {
        return out;
    };
    out.servers = alerts
        .get("servers")
        .and_then(|v| v.as_bool())
        .unwrap_or_default();
    for rule in Rule::ALL {
        if let Some(limit) = alerts.get(rule.key()).and_then(|v| v.as_integer()) {
            out.set(rule, limit.clamp(0, 100_000) as u32);
        }
    }
    let ignore = alerts.get("ignore").and_then(|v| v.as_array());
    out.ignore = ignore
        .into_iter()
        .flatten()
        .filter_map(|v| Some(v.as_str()?.to_owned()))
        .collect();
    out
}

pub fn save_limits(path: &Path, limits: &Limits) -> io::Result<()> {
    let mut alerts = toml::Table::new();
    for rule in Rule::ALL {
        alerts.insert(rule.key().into(), i64::from(limits.get(rule)).into());
    }
    if limits.servers {
        alerts.insert("servers".into(), true.into());
    }
    if !limits.ignore.is_empty() {
        alerts.insert("ignore".into(), limits.ignore.clone().into());
    }
    let mut table = table(path);
    table.insert("alerts".into(), alerts.into());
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
    fn remembers_names_next_to_the_rest() {
        let dir = std::env::temp_dir().join(format!("appscope-names-{}", std::process::id()));
        let path = dir.join("config.toml");
        assert!(!names(&path));
        save(&path, ThemeName::Minimal).unwrap();
        save_names(&path, true).unwrap();
        assert!(names(&path) && load(&path) == ThemeName::Minimal);
        save_names(&path, false).unwrap();
        assert!(!names(&path));
        fs::remove_dir_all(dir).unwrap();
    }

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
        assert_eq!(servers(&path), [root.clone(), nas.clone()]);
        // The page keeps its own order, also when a server is used again.
        assert_eq!(page(&path), []);
        save_page(&path, vec![nas.clone(), root.clone()]).unwrap();
        remember(&path, &web).unwrap();
        remember(&path, &root).unwrap();
        assert_eq!(
            (page(&path), servers(&path)),
            (vec![nas.clone(), root.clone()], vec![root, nas])
        );
        assert_eq!(load(&path), ThemeName::Minimal);
        assert_eq!(limits(&path), Some(Limits::default()));
        let mut mine = Limits::default();
        mine.set(Rule::Disk, 0);
        mine.set(Rule::Internet, 7);
        mine.switch_app("shop <1>");
        mine.servers = true;
        mine.set(Rule::ServerAway, 15);
        save_limits(&path, &mine).unwrap();
        assert_eq!(limits(&path), Some(mine));
        assert_eq!((load(&path), servers(&path).len()), (ThemeName::Minimal, 2));
        fs::write(&path, "").unwrap();
        assert_eq!(limits(&path), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
