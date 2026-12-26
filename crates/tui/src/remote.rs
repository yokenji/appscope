//! Watching a server over SSH. The normal `ssh` program makes the connection,
//! so keys, agents and jump hosts work as usual. Its questions are asked on our
//! screen; an answer such as a password is passed on and not kept.
//! Nothing is installed: a small helper is sent along, which deletes its own
//! file when it starts and ends with the connection.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{Context, Result, bail};
use appscope_common::protocol::READY;

use crate::ask::{Answer, Asker, Askpass, Event, Question};

const SEND: &str = "APPSCOPE-SEND ";
const ERROR: &str = "APPSCOPE-ERROR ";
/// The question of sudo, which has no end of line.
const PASSWORD: &str = "APPSCOPE-PASSWORD";
pub const NEEDS_PASSWORD: &str = "sudo needs your password";
/// How long ssh may take to end after it failed.
const ENDING: Duration = Duration::from_secs(15);
const CHANGED: &str = "IDENTIFICATION HAS CHANGED";
/// Part of what we say about that.
pub const NOT_THE_SAME: &str = "not the one it had before";
/// Servers may print a welcome text first, but not endlessly.
const MAX_WELCOME: usize = 256 << 10;

/// Runs on the server. On one line and without single quotes, exclamation marks
/// and backslashes, because any login shell must be able to pass it on to `sh`.
/// Some folders do not allow programs, so it tries a few.
const SCRIPT: &str = concat!(
    r#"h=appscope-helper; d=; "#,
    r#"clean() { [ -z "$d" ] || { rm -f "$d/$h"; rmdir "$d"; } 2>/dev/null; }; "#,
    r#"trap clean EXIT; trap "exit 1" HUP INT TERM PIPE; umask 077; "#,
    r#"[ "$(uname -s)" = Linux ] || { echo "APPSCOPE-ERROR this server does not run Linux"; exit 1; }; "#,
    r#"echo "APPSCOPE-SEND $(uname -m)"; read -r size root kernel || exit 1; "#,
    r#"for b in "$XDG_RUNTIME_DIR" /dev/shm /tmp /var/tmp "$HOME"; do "#,
    r#"[ -n "$b" ] && [ -d "$b" ] && [ -w "$b" ] || continue; "#,
    r#"n=$(mktemp -d "$b/appscope.XXXXXX" 2>/dev/null) || continue; "#,
    r#"if [ -z "$d" ]; then d=$n; head -c "$size" > "$d/$h"; "#,
    r#"else cp "$d/$h" "$n/$h"; clean; d=$n; fi; "#,
    r#"[ "$(wc -c < "$d/$h")" -eq "$size" ] || "#,
    r#"{ echo "APPSCOPE-ERROR the temporary helper did not arrive completely; is the disk full?"; exit 1; }; "#,
    r#"chmod 700 "$d/$h"; "$d/$h" --check 2>/dev/null || continue; "#,
    r#"[ "$root" = user ] || [ "$(id -u)" -eq 0 ] && exec "$d/$h" --serve "$d" $kernel; "#,
    r#"command -v sudo >/dev/null || { echo "APPSCOPE-ERROR this server has no sudo"; exit 1; }; "#,
    // Without anyone to ask, a wrong attempt must not be counted against the user.
    r#"[ "$root" = sudo ] || sudo -n true 2>/dev/null || { echo APPSCOPE-PASSWORD; exit 1; }; "#,
    // Not with exec: when sudo refuses, our file must still be removed.
    r#"sudo -S -p APPSCOPE-PASSWORD "$d/$h" --serve "$d" $kernel 2>&1; exit; "#,
    r#"done; echo "APPSCOPE-ERROR this server does not allow a temporary program to start"; exit 1"#,
);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Server {
    /// `name`, `user@name` or a name from the SSH config.
    pub host: String,
    pub port: Option<u16>,
    /// Only the path; `ssh` reads the key itself.
    pub key: Option<String>,
    pub rights: Rights,
}

/// What the helper may do on the server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rights {
    /// Run as root, to see the apps of every user.
    pub sudo: bool,
    /// Count UDP and follow files too, with small programs in the kernel. Only
    /// possible as root.
    pub udp: bool,
}

impl Rights {
    /// One step more, and after the last one back to the start.
    pub fn next(self, root: bool) -> Self {
        match (self.sudo || root, self.udp) {
            (false, _) => Self {
                sudo: true,
                udp: false,
            },
            (true, false) => Self { udp: true, ..self },
            (true, true) => Self::default(),
        }
    }
}

impl Server {
    pub fn new(host: &str, port: &str, key: &str) -> Result<Self> {
        let host = host.trim();
        // A leading dash would be an option for ssh.
        if host.is_empty() || host.starts_with('-') || host.contains(char::is_whitespace) {
            bail!("Give the server as name or user@name");
        }
        let port = match port.trim() {
            "" => None,
            p => match p.parse() {
                Ok(n) if n > 0 => Some(n),
                _ => bail!("The port must be a number from 1 to 65535"),
            },
        };
        let key = Some(key.trim()).filter(|k| !k.is_empty()).map(str::to_owned);
        Ok(Self {
            host: host.to_owned(),
            port,
            key,
            rights: Rights::default(),
        })
    }

    /// Whether at most the rights are different.
    pub fn same(&self, other: &Self) -> bool {
        (&self.host, self.port, &self.key) == (&other.host, other.port, &other.key)
    }

    pub fn as_root(&self) -> bool {
        self.rights.sudo || self.root_login()
    }

    /// Logs in as root, so sudo changes nothing.
    pub fn root_login(&self) -> bool {
        self.host.starts_with("root@")
    }

    /// Reads what `label` writes: a name with or without a port.
    pub fn typed(text: &str) -> Result<Self> {
        match text.trim().rsplit_once(':') {
            // More colons are an IPv6 address.
            Some((host, port)) if !host.contains(':') => {
                if port.is_empty() {
                    bail!("Give the port after the colon");
                }
                Self::new(host, port, "")
            }
            _ => Self::new(text, "", ""),
        }
    }

    /// `web-server`, or `web-server:2222` with a port of its own.
    pub fn label(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{p}", self.host),
            None => self.host.clone(),
        }
    }

    fn command(&self, ask: bool, alone: bool) -> Command {
        let mut c = Command::new("ssh");
        // Only this one program: no terminal, agent, windows or port forwarding.
        c.args(["-T", "-a", "-x", "-C"]);
        for option in [
            "ClearAllForwardings=yes",
            "RemoteCommand=none",
            "PermitLocalCommand=no",
            "ConnectTimeout=10",
            "ServerAliveInterval=5",
            "ServerAliveCountMax=3",
        ] {
            c.args(["-o", option]);
        }
        if !ask {
            c.args(["-o", "BatchMode=yes"]);
        }
        if alone {
            // Terminals of the user must not depend on the background program.
            c.args(["-o", "ControlMaster=no", "-o", "ControlPath=none"]);
        }
        if let Some(port) = self.port {
            c.args(["-p", &port.to_string()]);
        }
        if let Some(key) = &self.key {
            c.args(["-o", "IdentitiesOnly=yes", "-i", key]);
        }
        c.args(["--", &self.host, &format!("exec sh -c '{SCRIPT}'")]);
        c
    }
}

/// A running helper on a server.
pub struct Link {
    pub input: Box<dyn Read + Send>,
    pub output: Box<dyn Write + Send>,
    child: Option<Child>,
}

impl Drop for Link {
    fn drop(&mut self) {
        // Closing its input ends the helper and then ssh. It is never killed:
        // the user may share this connection with other windows.
        self.output = Box::new(io::sink());
        self.input = Box::new(io::empty());
        if let Some(mut child) = self.child.take() {
            thread::spawn(move || child.wait());
        }
    }
}

/// A connection that is being made in the background.
pub struct Connecting {
    pub server: Server,
    pub events: Receiver<Event>,
    pub done: Receiver<Result<Link>>,
    /// Where the answer to the current question goes.
    pub reply: Option<Sender<Answer>>,
    child: Running,
}

/// The ssh program until it is connected; `None` before and after.
type Running = Arc<Mutex<Option<Child>>>;

pub fn begin(server: Server) -> Connecting {
    let (events_tx, events) = channel();
    let (done_tx, done) = channel();
    let child = Running::default();
    let (to, running) = (server.clone(), child.clone());
    thread::spawn(move || {
        // Nobody listens any more after cancelling, and then the link ends too.
        let _ = done_tx.send(connect(&to, Some(&Asker(events_tx)), &running, false));
    });
    Connecting {
        server,
        events,
        done,
        reply: None,
        child,
    }
}

impl Drop for Connecting {
    /// Cancels, unless it is connected already.
    fn drop(&mut self) {
        if let Some(child) = &mut *self.child.lock().expect("a thread panicked") {
            let _ = child.kill();
        }
    }
}

/// Connects without asking anything.
pub fn reconnect(server: &Server) -> Result<Link> {
    connect(server, None, &Running::default(), false)
}

/// The same, without sharing the connection with other programs.
pub fn reconnect_alone(server: &Server) -> Result<Link> {
    connect(server, None, &Running::default(), true)
}

fn connect(server: &Server, asker: Option<&Asker>, running: &Running, alone: bool) -> Result<Link> {
    let askpass = asker.map(|a| Askpass::new(a.clone())).transpose()?;
    let mut command = server.command(asker.is_some(), alone);
    if let Some(askpass) = &askpass {
        askpass.prepare(&mut command);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Cannot start ssh; is it installed?")?;
    let last = listen(child.stderr.take().expect("piped"), asker.cloned());
    let mut output = child.stdin.take().expect("piped");
    let mut input = BufReader::new(child.stdout.take().expect("piped"));
    *running.lock().expect("a thread panicked") = Some(child);
    let Err(error) = start(&mut input, &mut output, server, asker) else {
        return Ok(Link {
            input: Box::new(input),
            output: Box::new(output),
            child: running.lock().expect("a thread panicked").take(),
        });
    };
    // ssh ends by itself now, and then its last words say why.
    drop((input, output));
    let ended = wait_for_end(running);
    thread::sleep(Duration::from_millis(100));
    let last = last.lock().expect("a thread panicked").clone();
    if ended.is_some_and(|s| s.code() == Some(255)) && !last.is_empty() {
        bail!("{}", explain(&last));
    }
    Err(error)
}

/// Says more where ssh is short about something that matters.
fn explain(last: &str) -> &str {
    if last.contains(CHANGED) {
        changed_key()
    } else {
        last
    }
}

pub fn changed_key() -> &'static str {
    "The key of this server is not the one it had before, so its verification failed. \
     Was the server installed again? Then remove the old key with ssh-keygen -R and the \
     name of the server. If not, someone may be listening in: do not connect."
}

/// Does not hold on to the program meanwhile, so that it can be cancelled.
fn wait_for_end(running: &Running) -> Option<ExitStatus> {
    let start = Instant::now();
    while start.elapsed() < ENDING {
        if let Some(status) = running
            .lock()
            .expect("a thread panicked")
            .as_mut()?
            .try_wait()
            .ok()?
        {
            return Some(status);
        }
        thread::sleep(Duration::from_millis(20));
    }
    None
}

/// Passes on what ssh says, and keeps the last line.
fn listen(stderr: impl Read + Send + 'static, asker: Option<Asker>) -> Arc<Mutex<String>> {
    let last: Arc<Mutex<String>> = Arc::default();
    let keep = last.clone();
    thread::spawn(move || {
        for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
            // Nothing from a server may control the terminal.
            let line = clean(&String::from_utf8_lossy(&line));
            // Advice about the encryption of old servers starts with stars.
            if line.is_empty() || line.starts_with("**") {
                continue;
            }
            if let Some(asker) = &asker {
                // Fails once we are connected.
                let _ = asker.0.send(Event::Said(line.clone()));
            }
            let mut keep = keep.lock().expect("a thread panicked");
            // Too important to be replaced by what ssh says after it.
            if !keep.contains(CHANGED) {
                *keep = line;
            }
        }
    });
    last
}

pub fn clean(text: &str) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    text.trim().chars().take(300).collect()
}

/// Sends the helper and waits until it runs.
fn start(
    input: &mut impl BufRead,
    output: &mut impl Write,
    server: &Server,
    asker: Option<&Asker>,
) -> Result<()> {
    let arch = match wait_for(input, SEND)? {
        Heard::Mark(arch) => arch,
        Heard::Password => bail!("The server did not answer as expected"),
    };
    let helper = helper(&arch)?;
    let root = match (server.rights.sudo, asker) {
        (false, _) => "user",
        (true, Some(_)) => "sudo",
        (true, None) => "sudo-without-asking",
    };
    let kernel = if server.rights.udp { "kernel" } else { "" };
    writeln!(output, "{} {root} {kernel}", helper.len())?;
    output.write_all(&helper)?;
    output.flush()?;
    let mut asked = false;
    while let Heard::Password = wait_for(input, READY)? {
        let Some(asker) = asker else {
            bail!("{NEEDS_PASSWORD}");
        };
        if asked {
            let again = "That password is not right, try again.".to_owned();
            let _ = asker.0.send(Event::Said(again));
        }
        asked = true;
        let question = Question {
            text: format!("Password for sudo on {}:", server.label()),
            yes_or_no: false,
            sudo: true,
        };
        let password = asker.ask(question).context("Cancelled")?;
        output.write_all(password.as_bytes())?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Heard {
    /// The text that followed the mark.
    Mark(String),
    Password,
}

/// Skips the welcome text until `mark`, or a question for the password.
fn wait_for(input: &mut impl BufRead, mark: &str) -> Result<Heard> {
    let mut line = Vec::new();
    let mut last = String::new();
    for byte in input.bytes().take(MAX_WELCOME) {
        let byte = byte?;
        if byte != b'\n' {
            line.push(byte);
            if line.ends_with(PASSWORD.as_bytes()) {
                return Ok(Heard::Password);
            }
            continue;
        }
        let text = String::from_utf8_lossy(&line).into_owned();
        line.clear();
        // The rest of a question can stand before it on the same line.
        if let Some((_, rest)) = text.split_once(mark) {
            return Ok(Heard::Mark(clean(rest)));
        }
        if let Some((_, why)) = text.split_once(ERROR) {
            bail!("Not possible: {}", clean(why));
        }
        if !clean(&text).is_empty() {
            last = clean(&text);
        }
    }
    // Once the helper was sent, only sudo still has something to say.
    if mark == READY && !last.is_empty() {
        bail!("Not possible: {last}");
    }
    bail!("The server closed the connection before AppScope could start")
}

/// The program for a server with this kind of processor.
fn helper(arch: &str) -> Result<Vec<u8>> {
    if arch != "x86_64" {
        bail!("Servers with a processor of type {arch} are not supported yet");
    }
    let me = std::env::current_exe()?;
    let dir = me.parent().unwrap_or(Path::new("/"));
    let places = [
        "../lib/appscope/appscope-helper-x86_64",
        // Not installed, but just built.
        "../x86_64-unknown-linux-musl/helper/appscope-helper",
    ];
    places
        .iter()
        .find_map(|p| fs::read(dir.join(p)).ok())
        .context("The helper for servers is missing; run packaging/build.sh and install.sh again")
}

/// Whether trying again by itself is useless, and could get the user locked out.
pub fn refused(error: &str) -> bool {
    [
        NEEDS_PASSWORD,
        "Permission denied",
        "verification failed",
        "authentication failures",
    ]
    .iter()
    .any(|e| error.contains(e))
}

/// Whether the same will happen again, until the user changes something.
pub fn hopeless(error: &str) -> bool {
    [
        "Not possible",
        "not supported",
        "helper for servers is missing",
        "Cannot start ssh",
        "another version",
    ]
    .iter()
    .any(|e| error.contains(e))
}

/// The servers named in the user's SSH config.
pub fn from_ssh_config() -> Vec<String> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let dir = PathBuf::from(home).join(".ssh");
    let mut out = Vec::new();
    read_hosts(&dir, &dir.join("config"), 0, &mut out);
    out
}

fn read_hosts(dir: &Path, file: &Path, depth: u32, out: &mut Vec<String>) {
    for line in fs::read_to_string(file).unwrap_or_default().lines() {
        let mut words = line
            .split(|c: char| c.is_whitespace() || c == '=')
            .filter(|w| !w.is_empty());
        let key = words.next().unwrap_or_default().to_ascii_lowercase();
        let words = words
            .map(|w| w.trim_matches('"'))
            .take_while(|w| !w.starts_with('#'));
        if key == "host" {
            for name in words.filter(|w| !w.contains(['*', '?', '!']) && !w.starts_with('-')) {
                if !out.iter().any(|h| h == name) {
                    out.push(name.to_owned());
                }
            }
        } else if key == "include" && depth < 4 {
            for name in words {
                let path = match name.strip_prefix("~/") {
                    Some(rest) => dir.parent().unwrap_or(dir).join(rest),
                    None => dir.join(name), // an absolute path stays as it is
                };
                for file in expand(&path) {
                    read_hosts(dir, &file, depth + 1, out);
                }
            }
        }
    }
}

/// Supports one `*` in the file name, as in `config.d/*`.
fn expand(path: &Path) -> Vec<PathBuf> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let (Some((before, after)), Some(dir)) = (name.split_once('*'), path.parent()) else {
        return vec![path.to_owned()];
    };
    let matches = |p: &PathBuf| {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        name.len() >= before.len() + after.len() && name.starts_with(before) && name.ends_with(after)
    };
    let files = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut files: Vec<PathBuf> = files.map(|e| e.path()).filter(matches).collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_script_survives_any_login_shell() {
        assert!(!SCRIPT.contains(['\'', '!', '\\', '\n']));
        let ok = Command::new("sh").args(["-n", "-c", SCRIPT]).status().unwrap();
        assert!(ok.success());
    }

    #[test]
    fn servers_are_checked_before_ssh_sees_them() {
        let s = Server::new(" me@web ", "2222", "~/.ssh/work").unwrap();
        assert_eq!(
            (s.label().as_str(), s.key.as_deref()),
            ("me@web:2222", Some("~/.ssh/work"))
        );
        assert_eq!(Server::typed("me@web:2222").unwrap().port, Some(2222));
        assert_eq!(Server::typed("web").unwrap(), Server::new("web", "", "").unwrap());
        assert_eq!(Server::typed("fe80::1").unwrap().host, "fe80::1");
        assert!(Server::typed("web:").is_err() && Server::typed("-x").is_err());
        for (host, port) in [
            ("", ""),
            ("-oProxyCommand=x", ""),
            ("a b", ""),
            ("web", "0"),
            ("web", "x"),
        ] {
            assert!(Server::new(host, port, "").is_err(), "{host} {port}");
        }
    }

    #[test]
    fn a_welcome_text_is_skipped_and_errors_are_told() {
        let hear = |text: &str, mark| wait_for(&mut text.as_bytes(), mark);
        let mark = |text: &str| Heard::Mark(text.into());
        assert_eq!(
            hear("Welcome!\nAPPSCOPE-SEND x86_64\n", SEND).unwrap(),
            mark("x86_64")
        );
        let error = |text, mark| hear(text, mark).unwrap_err().to_string();
        assert_eq!(
            error("APPSCOPE-ERROR no \u{1b}[31mroom\n", SEND),
            "Not possible: no [31mroom"
        );
        assert!(error("Welcome!\n", SEND).contains("closed the connection"));
        // The question of sudo stands on a line without an end, in other text.
        let mut text = "[sudo: APPSCOPE-PASSWORD] Password: APPSCOPE-READY\n".as_bytes();
        assert_eq!(wait_for(&mut text, READY).unwrap(), Heard::Password);
        assert_eq!(wait_for(&mut text, READY).unwrap(), mark(""));
        let no = "me is not in the sudoers file.";
        assert_eq!(error(&format!("{no}\n"), READY), format!("Not possible: {no}"));
        assert!(refused(NEEDS_PASSWORD));
        assert!(refused(explain(
            "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!"
        )));
    }

    #[test]
    fn names_come_from_the_config_and_the_files_it_includes() {
        let dir = std::env::temp_dir().join(format!("appscope-ssh-{}", std::process::id()));
        fs::create_dir_all(dir.join("config.d")).unwrap();
        let write = |name: &str, text: &str| fs::write(dir.join(name), text).unwrap();
        write(
            "config",
            "Include config.d/*.conf\nHost web db # two\n  HostName 1.2.3.4\nHost *.lan !x\nhost=\"nas\"\n",
        );
        write("config.d/a.conf", "Host work web\n");
        write("config.d/b.txt", "Host no\n");
        let mut hosts = Vec::new();
        read_hosts(&dir, &dir.join("config"), 0, &mut hosts);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(hosts, ["work", "web", "db", "nas"]);
    }
}
