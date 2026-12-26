//! How much disk space an app takes: its package plus its own folders.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use appscope_common::{App, AppKind, Unit};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub what: &'static str,
    pub place: String,
    pub bytes: u64,
    /// Matched by name only, so it may belong to something else.
    pub guess: bool,
}

/// May take a while on big folders; returns early when `cancel` is set.
pub fn measure(app: &App, home: &Path, cancel: &AtomicBool) -> Vec<Item> {
    let mut out = match &app.unit {
        Some(Unit::Container(id)) => container(id, cancel),
        _ if app.id.kind == AppKind::Kernel => Vec::new(),
        _ => {
            let exe = app
                .processes
                .iter()
                .map(|p| p.exe.as_str())
                .find(|e| !e.is_empty())
                .unwrap_or("");
            let mut items: Vec<Item> = package(exe).into_iter().collect();
            items.extend(folders(app, exe, home, cancel));
            items
        }
    };
    out.sort_by_key(|i| std::cmp::Reverse(i.bytes));
    out
}

pub fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn package(exe: &str) -> Option<Item> {
    let item = |what, place: &str, bytes| Item {
        what,
        place: place.to_owned(),
        bytes,
        guess: false,
    };
    if let Some(name) = exe.strip_prefix("/snap/").and_then(|r| r.split('/').next()) {
        let prefix = format!("{name}_");
        let bytes = fs::read_dir("/var/lib/snapd/snaps")
            .ok()?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .filter_map(|e| Some(e.metadata().ok()?.len()))
            .sum();
        return Some(item("Snap package", name, bytes));
    }
    // Packages may know the file by its place before /bin and /usr/bin merged.
    let old = exe.strip_prefix("/usr").unwrap_or(exe);
    let owner = [exe, old]
        .into_iter()
        .filter(|p| p.starts_with('/'))
        .find_map(|p| run("dpkg-query", &["-S", p]));
    let owner = owner?;
    let name = owner
        .lines()
        .next()?
        .split([',', ' '])
        .next()?
        .trim_end_matches(':');
    let size = run("dpkg-query", &["-W", "-f=${Installed-Size}", name])?;
    Some(item("Package", name, size.trim().parse::<u64>().ok()? * 1024))
}

fn container(id: &str, cancel: &AtomicBool) -> Vec<Item> {
    let mut out = Vec::new();
    let Some(info) = run("docker", &["inspect", "--size", "--", id])
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .map(|v| v[0].clone())
    else {
        return out;
    };
    let layer = info["SizeRw"].as_u64().unwrap_or(0);
    let all = info["SizeRootFs"].as_u64().unwrap_or(0);
    let image = info["Config"]["Image"].as_str().unwrap_or("image");
    let known = |what, place: String, bytes| Item {
        what,
        place,
        bytes,
        guess: false,
    };
    out.push(known("Image", image.to_owned(), all.saturating_sub(layer)));
    out.push(known("Container's own changes", String::new(), layer));
    let mounts = info["Mounts"].as_array().cloned().unwrap_or_default();
    // Volumes belong to root, but Docker can tell their size.
    let volumes = if mounts.iter().any(|m| m["Type"] == "volume") {
        run(
            "docker",
            &[
                "system",
                "df",
                "-v",
                "--format",
                "{{range .Volumes}}{{.Name}}\t{{.Size}}\n{{end}}",
            ],
        )
        .unwrap_or_default()
    } else {
        String::new()
    };
    for m in mounts {
        if m["Type"] == "volume" {
            let name = m["Name"].as_str().unwrap_or_default();
            let size = volumes
                .lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix('\t'));
            out.push(known(
                "Volume",
                name.to_owned(),
                size.and_then(docker_size).unwrap_or(0),
            ));
        } else if let Some(source) = m["Source"].as_str() {
            let path = Path::new(source);
            // Mounting all of / or /home does not make it the container's data.
            let shared =
                path.components().count() <= 3 || source.starts_with("/run") || source.starts_with("/dev");
            if !shared && path.exists() {
                out.push(known(
                    "Folder from this PC",
                    source.to_owned(),
                    size_of(path, cancel),
                ));
            }
        }
    }
    out
}

/// Docker prints decimal units such as `48.5MB`.
pub fn docker_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text.find(|c: char| c.is_ascii_alphabetic())?;
    let factor = match &text[split..] {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    Some((text[..split].parse::<f64>().ok()? * factor) as u64)
}

fn normal(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Names the app's folders could have. Interpreters and shells are left out:
/// a folder called `node` says nothing about one script.
fn candidates(app: &App, exe: &str) -> HashSet<String> {
    const GENERIC: &[&str] = &[
        "node", "java", "electron", "sh", "bash", "dash", "zsh", "fish", "bun", "deno",
    ];
    let exe_name = Path::new(exe)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    [app.id.id.clone(), exe_name]
        .iter()
        .filter(|n| !GENERIC.contains(&n.as_str()) && !n.starts_with("python"))
        .map(|n| normal(n))
        .filter(|n| n.len() >= 3)
        .collect()
}

fn folders(app: &App, exe: &str, home: &Path, cancel: &AtomicBool) -> Vec<Item> {
    let names = candidates(app, exe);
    let mut out = Vec::new();
    for (what, dir, hidden) in [
        ("Settings", home.join(".config"), false),
        ("Cache", home.join(".cache"), false),
        ("Data", home.join(".local/share"), false),
        ("Snap data", home.join("snap"), false),
        ("Flatpak data", home.join(".var/app"), false),
        ("Data", home.to_owned(), true),
    ] {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            // Directly in the home folder only hidden folders belong to apps.
            if hidden != name.starts_with('.') || !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            // Flatpak folders look like org.videolan.VLC.
            let last = name.rsplit('.').next().unwrap_or(&name);
            if names.contains(&normal(&name)) || names.contains(&normal(last)) {
                let bytes = size_of(&e.path(), cancel);
                out.push(Item {
                    what,
                    place: e.path().display().to_string(),
                    bytes,
                    guess: true,
                });
            }
        }
    }
    out
}

/// Space really taken on this file system, like `du -x`.
fn size_of(path: &Path, cancel: &AtomicBool) -> u64 {
    let Ok(root) = fs::symlink_metadata(path) else {
        return 0;
    };
    let mut total = root.blocks() * 512;
    let mut links = HashSet::new();
    let mut todo: Vec<PathBuf> = if root.is_dir() {
        vec![path.to_owned()]
    } else {
        Vec::new()
    };
    while let Some(dir) = todo.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(meta) = e.metadata() else {
                continue;
            };
            if meta.dev() != root.dev() || (meta.nlink() > 1 && !meta.is_dir() && !links.insert(meta.ino())) {
                continue;
            }
            total += meta.blocks() * 512;
            if meta.is_dir() {
                todo.push(e.path());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    #[test]
    fn finds_folders_by_name_and_agrees_with_du() {
        let home = std::env::temp_dir().join(format!("appscope-space-{}", std::process::id()));
        for dir in [
            ".config/google-chrome/a",
            ".cache/google-chrome",
            ".config/other",
            "Google Chrome",
        ] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let file = home.join(".config/google-chrome/a/data");
        fs::write(&file, vec![1; 300_000]).unwrap();
        fs::hard_link(&file, home.join(".config/google-chrome/copy")).unwrap();
        let snap = demo::snapshot(0);
        let chrome = snap.apps.iter().find(|a| a.id.id == "Google Chrome").unwrap();
        let items = measure(chrome, &home, &AtomicBool::new(false));
        let du = run(
            "du",
            &["-sx", "-B1", home.join(".config/google-chrome").to_str().unwrap()],
        )
        .unwrap();
        fs::remove_dir_all(&home).unwrap();
        let found: Vec<&str> = items.iter().map(|i| i.what).collect();
        assert_eq!(found, ["Settings", "Cache"]);
        assert!(items.iter().all(|i| i.guess));
        assert_eq!(du.split_whitespace().next().unwrap(), items[0].bytes.to_string());
    }

    #[test]
    fn docker_sizes() {
        assert_eq!(docker_size("48.5MB"), Some(48_500_000));
        assert_eq!(docker_size("0B"), Some(0));
        assert_eq!(docker_size("N/A"), None);
    }
}
