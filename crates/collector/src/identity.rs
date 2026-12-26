//! Decides which application a process belongs to.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use appscope_common::{AppId, AppKind, Unit as StopUnit};

/// Desktop IDs of terminals: what runs inside them is grouped by program.
const TERMINALS: &[&str] = &[
    "com.mitchellh.ghostty",
    "ghostty",
    "org.kde.konsole",
    "org.kde.yakuake",
    "org.gnome.Terminal",
    "org.gnome.Ptyxis",
    "Alacritty",
    "kitty",
    "org.wezfurlong.wezterm",
    "xterm",
];

const TERMINAL_PROGRAMS: &[&str] = &[
    "ghostty",
    "konsole",
    "yakuake",
    "gnome-terminal-server",
    "ptyxis",
    "alacritty",
    "kitty",
    "wezterm-gui",
    "xterm",
];

/// The facts about a process that decide its application.
#[derive(Debug, Clone, Copy, Default)]
pub struct Facts<'a> {
    pub cgroup: &'a str,
    /// Resolved executable; empty when unreadable or for kernel threads.
    pub exe: &'a str,
    pub comm: &'a str,
    pub args: &'a [String],
    pub kernel_thread: bool,
}

/// Names looked up outside `/proc`: `.desktop` files and running containers.
#[derive(Debug, Default)]
pub struct Names {
    desktop: HashMap<String, String>,
    /// Desktop app by the folder it is installed in, for helpers started outside its cgroup.
    folders: HashMap<String, String>,
    pub containers: HashMap<String, String>,
}

impl Names {
    /// Loads `.desktop` names; earlier directories win.
    pub fn load(dirs: &[PathBuf]) -> Self {
        let mut names = Self::default();
        for dir in dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for path in entries.flatten().map(|e| e.path()) {
                if path.extension().is_none_or(|e| e != "desktop") {
                    continue;
                }
                let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                let Some(name) = entry_value(&text, "Name=") else {
                    continue;
                };
                // Hidden entries are often mere link handlers with a misleading name.
                let hidden = entry_value(&text, "NoDisplay=") == Some("true");
                let exec = entry_value(&text, "Exec=").filter(|_| !hidden);
                if let Some(folder) = exec.and_then(install_folder) {
                    let owner = names.folders.entry(folder).or_insert_with(|| name.to_owned());
                    if owner != name {
                        // Several apps share it, so it says nothing about a helper.
                        owner.clear();
                    }
                }
                names
                    .desktop
                    .entry(id.to_owned())
                    .or_insert_with(|| name.to_owned());
            }
        }
        names.folders.retain(|_, name| !name.is_empty());
        names
    }

    pub fn add_desktop(&mut self, id: &str, name: &str) {
        self.desktop.insert(id.to_owned(), name.to_owned());
    }

    fn program(&self, p: &Facts, name: &str) -> AppId {
        match p
            .exe
            .rsplit_once('/')
            .and_then(|(folder, _)| self.folders.get(folder))
        {
            Some(desktop) => app(AppKind::Desktop, desktop),
            None => app(AppKind::Program, name),
        }
    }

    pub fn identify(&self, p: &Facts) -> AppId {
        if p.kernel_thread {
            return app(AppKind::Kernel, "Linux kernel");
        }
        match classify(p.cgroup) {
            Unit::Container(id) => {
                let short = &id[..id.len().min(12)];
                let name = self.containers.get(id).map_or(short, String::as_str);
                app(AppKind::Container, name)
            }
            Unit::Desktop(id) => {
                let program = program_name(p);
                let terminal = TERMINALS.contains(&id.as_str()) || id.starts_with("ghostty-surface");
                if terminal && !TERMINAL_PROGRAMS.contains(&program.as_str()) {
                    return self.program(p, &program);
                }
                let id = if id.starts_with("ghostty-surface") {
                    "com.mitchellh.ghostty"
                } else {
                    &id
                };
                app(AppKind::Desktop, self.desktop.get(id).map_or(id, String::as_str))
            }
            Unit::Service(name) => app(AppKind::Service, &name),
            Unit::Other => self.program(p, &program_name(p)),
        }
    }
}

fn app(kind: AppKind, id: &str) -> AppId {
    AppId {
        kind,
        id: id.to_owned(),
    }
}

/// What to stop instead of killing processes one by one.
pub fn unit(cgroup: &str, kind: AppKind) -> Option<StopUnit> {
    match (kind, classify(cgroup)) {
        (AppKind::Container, Unit::Container(id)) => Some(StopUnit::Container(id.to_owned())),
        (AppKind::Service, Unit::Service(_)) => {
            // systemctl wants the escaped name, exactly as in the cgroup path.
            let name = cgroup
                .rsplit('/')
                .find(|p| p.ends_with(".service") && !p.starts_with("user@"))?
                .to_owned();
            Some(if cgroup.starts_with("/user.slice/") {
                StopUnit::User(name)
            } else {
                StopUnit::System(name)
            })
        }
        _ => None,
    }
}

/// The unit under which the journal keeps the messages of a desktop app. Not
/// for a terminal, whose unit holds every program that runs in it.
pub fn desktop_unit(cgroup: &str) -> Option<String> {
    let Unit::Desktop(id) = classify(cgroup) else {
        return None;
    };
    if TERMINALS.contains(&id.as_str()) || id.starts_with("ghostty-surface") {
        return None;
    }
    let unit = |p: &&str| p.ends_with(".scope") || p.ends_with(".service");
    cgroup.rsplit('/').find(unit).map(str::to_owned)
}

/// How the desktop's menu starts an app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuEntry {
    pub id: String,
    pub file: PathBuf,
}

/// Finds the menu entry of a desktop app from its name and the cgroups it runs
/// in; earlier directories win. Not for terminals: a new one would not bring
/// back the programs that ran in it.
pub fn menu_entry(name: &str, cgroups: &[String], dirs: &[PathBuf]) -> Option<MenuEntry> {
    let ids: Vec<String> = cgroups
        .iter()
        .filter_map(|c| match classify(c) {
            Unit::Desktop(id) => Some(id),
            _ => None,
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut by_name = None;
    for dir in dirs {
        let mut files: Vec<PathBuf> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "desktop"))
            .collect();
        files.sort();
        for file in files {
            let Some(id) = file.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            // The user's own version of an entry replaces that of the system.
            if !seen.insert(id.clone()) || TERMINALS.contains(&id.as_str()) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let yes = |key| entry_value(&text, key) == Some("true");
            if yes("NoDisplay=")
                || yes("Hidden=")
                || yes("Terminal=")
                || entry_value(&text, "Exec=").is_none()
            {
                continue;
            }
            let entry = MenuEntry { id, file };
            if ids.contains(&entry.id) {
                return Some(entry);
            }
            if by_name.is_none() && entry_value(&text, "Name=") == Some(name) {
                by_name = Some(entry);
            }
        }
    }
    by_name
}

#[derive(Debug, PartialEq)]
enum Unit<'a> {
    Container(&'a str),
    Desktop(String),
    Service(String),
    Other,
}

fn classify(cgroup: &str) -> Unit<'_> {
    let parts: Vec<&str> = cgroup.split('/').collect();
    // systemd cgroup driver: docker-<id>.scope; cgroupfs driver: /docker/<id>.
    for (i, part) in parts.iter().enumerate() {
        let id = part
            .strip_prefix("docker-")
            .and_then(|s| s.strip_suffix(".scope"))
            .or_else(|| (i > 0 && parts[i - 1] == "docker").then_some(*part));
        if let Some(id) = id
            && id.len() == 64
            && id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Unit::Container(id);
        }
    }
    // The outermost app-* unit wins: apps such as Dolphin nest scopes inside it.
    if let Some(id) = parts.iter().find_map(|p| desktop_id(p)) {
        return Unit::Desktop(id);
    }
    parts
        .iter()
        .rev()
        .filter_map(|p| p.strip_suffix(".service"))
        .find(|s| !s.starts_with("user@"))
        .map_or(Unit::Other, |s| Unit::Service(unescape(s)))
}

/// `app-<id>-<pid>.scope`, `app-<id>@<instance>.service` or `app-<id>.service`.
fn desktop_id(unit: &str) -> Option<String> {
    let rest = unit.strip_prefix("app-")?;
    let id = if let Some(scope) = rest.strip_suffix(".scope") {
        match scope.rsplit_once('-') {
            Some((id, pid)) if pid.bytes().all(|b| b.is_ascii_digit()) => id,
            _ => scope,
        }
    } else {
        let service = rest.strip_suffix(".service")?;
        service.split_once('@').map_or(service, |(id, _)| id)
    };
    Some(unescape(id))
}

/// Makes a name fit for a systemd unit; the opposite of `unescape`.
pub fn escape(s: &str) -> String {
    let mut out = String::new();
    for (i, b) in s.bytes().enumerate() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b':' || (b == b'.' && i > 0) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

/// Undoes systemd's `\xNN` escaping in unit names.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"\\x")
            && let Some(hex) = s.get(i + 2..i + 4)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A value from the main section of a `.desktop` file.
fn entry_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .map(str::trim)
        .skip_while(|l| *l != "[Desktop Entry]")
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .find_map(|l| l.strip_prefix(key))
}

/// The folder an `Exec=` line really leads to, unless many programs share it.
fn install_folder(exec: &str) -> Option<String> {
    // Web apps start the browser with an ID; the folder is the browser's.
    if exec.contains("--app-id") || exec.contains("--app=") {
        return None;
    }
    let command = exec.split_whitespace().next()?.trim_matches('"');
    let path = fs::canonicalize(Path::new("/usr/bin").join(command)).ok()?;
    let folder = path.parent()?;
    let shared = folder
        .iter()
        .any(|part| part == "bin" || part == "sbin" || part == "libexec");
    (!shared && folder.components().count() > 3).then(|| folder.to_str().map(str::to_owned))?
}

fn base(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
}

fn program_name(p: &Facts) -> String {
    let exe = p.exe.strip_suffix(" (deleted)").unwrap_or(p.exe);
    let mut program = if exe.is_empty() { p.comm } else { base(exe) };
    // Some tools install as .../versions/2.1.358; use the name they were started with.
    if is_version(program) {
        program = p.args.first().map_or(p.comm, |a| base(a));
        if is_version(program) {
            program = p.comm;
        }
    }
    script_name(program, p.args).unwrap_or_else(|| program.to_owned())
}

fn is_version(name: &str) -> bool {
    name.contains('.') && name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// The script, module or jar an interpreter is running.
fn script_name(program: &str, args: &[String]) -> Option<String> {
    let java = program == "java";
    let python = program.starts_with("python");
    if !java && !python && !matches!(program, "node" | "nodejs" | "bun" | "deno") {
        return None;
    }
    let mut rest = args.iter().skip(1).map(String::as_str);
    while let Some(arg) = rest.next() {
        match arg {
            "-jar" if java => return rest.next().map(|j| base(j).to_owned()),
            "-m" if python => return rest.next().map(str::to_owned),
            // Inline code: there is no script to name.
            "-c" if python => return None,
            "-e" | "--eval" | "-p" | "--print" if !java && !python => return None,
            // Options followed by a separate value.
            "-cp" | "-classpath" | "--class-path" | "-p" | "--module-path" if java => {
                rest.next();
            }
            "-X" | "-W" if python => {
                rest.next();
            }
            "-r" | "--require" | "--import" if !java && !python => {
                rest.next();
            }
            _ if arg.starts_with('-') || arg.is_empty() => {}
            // A main class such as org.example.Main has no path to strip.
            _ => return Some(base(arg).to_owned()),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPS: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/";

    fn names() -> Names {
        let mut n = Names::default();
        n.add_desktop("com.google.Chrome", "Google Chrome");
        n.add_desktop("google-chrome", "Google Chrome");
        n.add_desktop("slack", "Slack");
        n.add_desktop("com.mitchellh.ghostty", "Ghostty");
        n.add_desktop("org.kde.dolphin", "Dolphin");
        n
    }

    fn id(cgroup: &str, exe: &str, args: &[&str]) -> AppId {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        names().identify(&Facts {
            cgroup,
            exe,
            comm: "comm",
            args: &args,
            kernel_thread: false,
        })
    }

    #[test]
    fn chrome_cgroups_merge_into_one_app() {
        for unit in [
            "app-com.google.Chrome-15608.scope",
            r"app-google\x2dchrome@9336427d3f4a4417ad8ca84566a15aef.service",
        ] {
            let got = id(&format!("{APPS}{unit}"), "/opt/google/chrome/chrome", &[]);
            assert_eq!(got, app(AppKind::Desktop, "Google Chrome"));
        }
    }

    #[test]
    fn helpers_left_in_a_terminal_join_their_app() {
        let mut n = names();
        n.folders
            .insert("/opt/google/chrome".into(), "Google Chrome".into());
        let cgroup = format!("{APPS}app-ghostty-surface-transient-31836.scope");
        let helper = Facts {
            cgroup: &cgroup,
            exe: "/opt/google/chrome/chrome_crashpad_handler",
            ..Default::default()
        };
        assert_eq!(n.identify(&helper), app(AppKind::Desktop, "Google Chrome"));
        assert_eq!(install_folder("/usr/bin/env foo"), None);
        assert_eq!(install_folder("/usr/bin/env --app-id=x"), None);
    }

    #[test]
    fn only_visible_menu_entries_claim_a_folder() {
        let root = std::env::temp_dir().join(format!("appscope-names-{}", std::process::id()));
        let program = root.join("tool/run");
        fs::create_dir_all(root.join("tool")).unwrap();
        fs::write(&program, "").unwrap();
        let entry = |extra: &str| format!("[Desktop Entry]\nName=Tool\nExec={}\n{extra}", program.display());
        let file = root.join("tool.desktop");
        fs::write(&file, entry("NoDisplay=true\n")).unwrap();
        let hidden = Names::load(std::slice::from_ref(&root));
        fs::write(&file, entry("")).unwrap();
        let visible = Names::load(std::slice::from_ref(&root));
        fs::remove_dir_all(&root).unwrap();
        assert!(hidden.folders.is_empty() && hidden.desktop.contains_key("tool"));
        assert_eq!(visible.folders.values().collect::<Vec<_>>(), ["Tool"]);
    }

    #[test]
    fn slack_scope_and_autostart_merge() {
        for unit in ["app-slack-15489.scope", "app-slack@autostart.service"] {
            let got = id(&format!("{APPS}{unit}"), "/usr/lib/slack/slack", &[]);
            assert_eq!(got, app(AppKind::Desktop, "Slack"));
        }
    }

    #[test]
    fn terminal_tabs_group_by_program() {
        let tab = format!("{APPS}app-ghostty-surface-transient-31836.scope");
        assert_eq!(id(&tab, "/usr/bin/btop", &[]), app(AppKind::Program, "btop"));
        assert_eq!(
            id(
                &tab,
                "/usr/bin/python3.14",
                &["python3", "-u", "/srv/iptv/scan.py"]
            ),
            app(AppKind::Program, "scan.py")
        );
        let main = format!("{APPS}app-com.mitchellh.ghostty.service");
        assert_eq!(
            id(&main, "/usr/bin/ghostty", &[]),
            app(AppKind::Desktop, "Ghostty")
        );
    }

    #[test]
    fn nested_scopes_stay_with_their_app() {
        let cg = format!("{APPS}app-org.kde.dolphin-15610.scope/tab(15961).scope");
        assert_eq!(id(&cg, "/usr/bin/zsh", &[]), app(AppKind::Desktop, "Dolphin"));
    }

    #[test]
    fn services_use_the_unit_name() {
        for (cg, want) in [
            ("/system.slice/system-cups.slice/cups.service", "cups"),
            ("/system.slice/systemd-udevd.service/udev", "systemd-udevd"),
            (
                "/user.slice/user-1000.slice/user@1000.service/session.slice/pipewire.service",
                "pipewire",
            ),
        ] {
            assert_eq!(id(cg, "/x", &[]), app(AppKind::Service, want));
        }
    }

    #[test]
    fn units_to_stop() {
        let user = "/user.slice/user-1000.slice/user@1000.service/session.slice/pipewire.service";
        assert_eq!(
            unit(user, AppKind::Service),
            Some(StopUnit::User("pipewire.service".into()))
        );
        assert_eq!(
            unit("/system.slice/cups.service", AppKind::Service),
            Some(StopUnit::System("cups.service".into()))
        );
        assert_eq!(unit("/system.slice/cups.service", AppKind::Program), None);
    }

    #[test]
    fn user_manager_and_sessions_fall_back_to_the_program() {
        for cg in [
            "/user.slice/user-1000.slice/session-3.scope",
            "/user.slice/user-1000.slice/user@1000.service/init.scope",
        ] {
            assert_eq!(
                id(cg, "/usr/bin/foo (deleted)", &[]),
                app(AppKind::Program, "foo")
            );
        }
    }

    #[test]
    fn containers_use_their_name_or_short_id() {
        let cid = "ab".repeat(32);
        let mut n = names();
        let cg = format!("/system.slice/docker-{cid}.scope");
        let facts = Facts {
            cgroup: &cg,
            ..Default::default()
        };
        assert_eq!(n.identify(&facts), app(AppKind::Container, &cid[..12]));
        n.containers.insert(cid, "shop-postgres-1".into());
        assert_eq!(n.identify(&facts), app(AppKind::Container, "shop-postgres-1"));
    }

    #[test]
    fn interpreters_show_what_they_run() {
        for (exe, args, want) in [
            (
                "/usr/bin/java",
                vec!["java", "-Xmx1g", "-jar", "/srv/app.jar"],
                "app.jar",
            ),
            (
                "/usr/bin/java",
                vec!["java", "-cp", "a:b", "org.example.Main"],
                "org.example.Main",
            ),
            (
                "/usr/bin/python3",
                vec!["python3", "-m", "http.server"],
                "http.server",
            ),
            ("/usr/bin/python3", vec!["python3", "-c", "print(1)"], "python3"),
            (
                "/usr/bin/node",
                vec!["node", "--require", "x.js", "server.js"],
                "server.js",
            ),
            ("/usr/bin/node", vec!["node"], "node"),
        ] {
            assert_eq!(id("/", exe, &args).id, want, "{args:?}");
        }
    }

    #[test]
    fn version_named_executables_use_the_command_name() {
        let exe = "/home/u/.local/share/claude/versions/2.1.358";
        assert_eq!(id("/", exe, &["claude", "--resume"]).id, "claude");
        assert_eq!(id("/", exe, &[exe]).id, "comm");
    }

    #[test]
    fn the_menu_entry_of_an_app_is_found() {
        let root = std::env::temp_dir().join(format!("appscope-menu-{}", std::process::id()));
        let dirs = [root.join("mine"), root.join("system")];
        let write = |dir: usize, id: &str, text: &str| {
            fs::create_dir_all(&dirs[dir]).unwrap();
            let text = format!("[Desktop Entry]\nExec=x\n{text}\n");
            fs::write(dirs[dir].join(format!("{id}.desktop")), text).unwrap();
        };
        write(1, "com.web.Browser", "Name=Browser\nNoDisplay=true");
        write(1, "web-browser", "Name=Browser");
        write(1, "notes", "Name=Notes");
        write(0, "notes", "Name=My notes");
        write(1, "top", "Name=Top\nTerminal=true");
        write(1, "kitty", "Name=kitty");
        let find = |name: &str, unit: &str| {
            let cgroup = format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{unit}");
            menu_entry(name, &[cgroup], &dirs).map(|e| e.file)
        };
        // The entry it was started with is hidden, but another has the same name.
        let browser = find("Browser", "app-com.web.Browser@1.service");
        assert_eq!(browser, Some(dirs[1].join("web-browser.desktop")));
        let notes = find("Notes", "app-notes-12.scope");
        assert_eq!(notes, Some(dirs[0].join("notes.desktop")));
        assert_eq!(find("Top", "app-top-1.scope"), None);
        assert_eq!(find("kitty", "app-kitty-1.scope"), None);
        assert_eq!(find("Other", "app-other-1.scope"), None);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(escape("web-browser"), "web\\x2dbrowser");
        assert_eq!(unescape(&escape(".a b-é_1.c")), ".a b-é_1.c");
    }

    #[test]
    fn desktop_name_ignores_action_sections() {
        let text = "[Desktop Action new]\nName=New Window\n[Desktop Entry]\nName[nl]=Bestanden\nName=Files\n";
        assert_eq!(entry_value(text, "Name="), Some("Files"));
        assert_eq!(entry_value("[Desktop Entry]\n[Other]\nName=x", "Name="), None);
    }
}
