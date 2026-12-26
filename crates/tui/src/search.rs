//! Matches what the user types against an app.

use appscope_common::{App, AppId, AppKind};

/// How well an app matches; higher is better, `None` is no match.
/// Every word must match something.
pub fn score(query: &str, id: &AppId, app: Option<&App>, user: impl Fn(u32) -> String) -> Option<u32> {
    let query = query.to_lowercase();
    query
        .split_whitespace()
        .map(|w| word(w, id, app, &user))
        .try_fold(0, |sum, s| Some(sum + s?))
}

fn word(word: &str, id: &AppId, app: Option<&App>, user: &impl Fn(u32) -> String) -> Option<u32> {
    if let Some(port) = word.strip_prefix(':') {
        let ports = &app?.ports;
        // While typing `:44`, already show everything it could become.
        return ports
            .iter()
            .any(|p| p.port.to_string() == port)
            .then_some(100)
            .or_else(|| {
                ports
                    .iter()
                    .any(|p| p.port.to_string().starts_with(port))
                    .then_some(50)
            });
    }
    let name = id.id.to_lowercase();
    if name
        .split([' ', '-', '_', '.'])
        .any(|part| part.starts_with(word))
        || name.starts_with(word)
    {
        return Some(100);
    }
    if name.contains(word) {
        return Some(80);
    }
    if let Some(app) = app {
        if app.processes.iter().any(|p| p.pid.to_string() == word) {
            return Some(90);
        }
        if app
            .processes
            .iter()
            .any(|p| user(p.uid) == word || p.name.to_lowercase().contains(word))
        {
            return Some(60);
        }
        if app
            .processes
            .iter()
            .any(|p| p.command.to_lowercase().contains(word))
        {
            return Some(40);
        }
    }
    let kind = match id.kind {
        AppKind::Container => "docker container",
        AppKind::Service => "service",
        _ => "",
    };
    if word.len() >= 3 && kind.split(' ').any(|k| k.starts_with(word)) {
        return Some(30);
    }
    // Last resort: the letters in the right order, so "gchr" finds Google Chrome.
    let mut letters = name.chars();
    (word.len() >= 2 && word.chars().all(|c| letters.any(|n| n == c))).then_some(10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    #[test]
    fn finds_apps_in_every_supported_way() {
        let snap = demo::snapshot(0);
        let user = |uid| {
            if uid == 1000 {
                "alice".to_owned()
            } else {
                "root".to_owned()
            }
        };
        let find = |q: &str| -> Vec<&str> {
            let hits = snap
                .apps
                .iter()
                .filter(|a| score(q, &a.id, Some(a), user).is_some());
            hits.map(|a| a.id.id.as_str()).collect()
        };
        assert_eq!(find("chrome"), ["Google Chrome"]);
        assert_eq!(find("gchr"), ["Google Chrome"]);
        assert_eq!(find(":5432"), ["shop-postgres-1"]);
        assert_eq!(find("4100"), ["Google Chrome"]);
        assert_eq!(find("/opt/google"), ["Google Chrome"]);
        assert_eq!(find("docker post"), ["shop-postgres-1"]);
        assert!(find("alice").contains(&"Google Chrome"));
        assert!(find("zzz").is_empty());
        assert_eq!(find("").len(), snap.apps.len());
    }
}
