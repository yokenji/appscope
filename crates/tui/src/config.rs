//! Remembers the chosen theme in `~/.config/appscope/config.toml`.

use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::theme::ThemeName;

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
        fs::remove_dir_all(dir).unwrap();
    }
}
