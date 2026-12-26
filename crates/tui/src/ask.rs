//! Lets ssh ask its questions on our screen. For each question ssh starts the
//! program named in `SSH_ASKPASS`: this same program, which hands the question
//! to the running one over a private socket and prints the answer for ssh.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use zeroize::Zeroizing;

/// Tells the program that ssh starts where to ask.
pub const SOCKET: &str = "APPSCOPE_ASK";
/// How ssh says that it only wants a yes, or only wants to tell something.
const HINT: &str = "SSH_ASKPASS_PROMPT";
const MAX: u64 = 16 << 10;

/// Wiped from memory when dropped.
pub type Answer = Zeroizing<String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub text: String,
    /// Otherwise it is a password, or something else to keep off the screen.
    pub yes_or_no: bool,
    /// Asked by sudo on the server, and not by ssh.
    pub sudo: bool,
}

impl Question {
    fn new(text: &str, hint: &str) -> Self {
        Self {
            text: text.trim().to_owned(),
            yes_or_no: hint == "confirm" || text.contains("(yes/no"),
            sudo: false,
        }
    }
}

pub enum Event {
    /// Dropping the sender without an answer cancels.
    Ask(Question, Sender<Answer>),
    /// What ssh tells while it is connecting.
    Said(String),
}

/// Who answers questions while connecting.
#[derive(Clone)]
pub struct Asker(pub Sender<Event>);

impl Asker {
    pub fn ask(&self, question: Question) -> Option<Answer> {
        let (reply, answer) = channel();
        self.0.send(Event::Ask(question, reply)).ok()?;
        answer.recv().ok()
    }
}

/// Answers ssh for as long as it exists.
pub struct Askpass {
    dir: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Askpass {
    pub fn new(asker: Asker) -> Result<Self> {
        let dir = private_dir().context("Cannot make a folder for the questions of ssh")?;
        let stop = Arc::new(AtomicBool::new(false));
        let me = Self {
            dir,
            stop: stop.clone(),
        };
        let listener = UnixListener::bind(me.socket())?;
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                // An error means that ssh no longer waits for the answer.
                let _ = serve(stream, &asker);
            }
        });
        Ok(me)
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("ask")
    }

    pub fn prepare(&self, ssh: &mut Command) {
        // Also right after an update replaced the file of this program.
        ssh.env("SSH_ASKPASS", format!("/proc/{}/exe", std::process::id()));
        ssh.env("SSH_ASKPASS_REQUIRE", "force");
        ssh.env(SOCKET, self.socket());
    }
}

impl Drop for Askpass {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes the thread, so that it sees that it must stop.
        let _ = UnixStream::connect(self.socket());
        let _ = fs::remove_file(self.socket());
        let _ = fs::remove_dir(&self.dir);
    }
}

/// Nobody else can open what is in it.
fn private_dir() -> io::Result<PathBuf> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let base = base.filter(|b| b.is_dir()).unwrap_or_else(std::env::temp_dir);
    loop {
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("appscope-ask-{}-{n}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            // Left by an earlier program with the same number.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 1000 => {}
            Err(e) => return Err(e),
        }
    }
}

fn serve(mut stream: UnixStream, asker: &Asker) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut text = String::new();
    (&mut stream).take(MAX).read_to_string(&mut text)?;
    let (hint, text) = text.split_once('\n').unwrap_or_default();
    if hint == "none" {
        // Such as: touch your security key.
        let _ = asker.0.send(Event::Said(text.trim().to_owned()));
        return Ok(());
    }
    if let Some(answer) = asker.ask(Question::new(text, hint)) {
        stream.write_all(answer.as_bytes())?;
        stream.write_all(b"\n")?;
    }
    Ok(())
}

/// Runs instead of the normal program when ssh has a question.
pub fn for_ssh(socket: &OsStr, text: &str) -> ExitCode {
    let hint = std::env::var(HINT).unwrap_or_default();
    match hand_over(socket, &hint, text) {
        Ok(answer) if hint == "none" || answer.ends_with('\n') => {
            let no = hint == "confirm" && answer.trim() != "yes";
            let written = io::stdout().write_all(answer.as_bytes()).is_ok();
            ExitCode::from(u8::from(no || !written))
        }
        // Cancelled, or the program that should ask has gone.
        _ => ExitCode::FAILURE,
    }
}

fn hand_over(socket: &OsStr, hint: &str, text: &str) -> io::Result<Answer> {
    let mut stream = UnixStream::connect(socket)?;
    write!(stream, "{hint}\n{text}")?;
    stream.shutdown(Shutdown::Write)?;
    // Large enough to never grow, because that would leave copies behind.
    let mut answer = Zeroizing::new(String::with_capacity(MAX as usize));
    stream.take(MAX).read_to_string(&mut answer)?;
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_travels_to_the_screen_and_back() {
        let (events, screen) = channel();
        let askpass = Askpass::new(Asker(events)).unwrap();
        let dir = askpass.dir.clone();
        let socket = askpass.socket();
        let ask = |hint: &'static str, text: &'static str| {
            let socket = socket.clone();
            thread::spawn(move || hand_over(socket.as_os_str(), hint, text).unwrap().to_string())
        };
        let wait = Duration::from_secs(5);

        let answer = ask("", "me@web's password: ");
        let Event::Ask(question, reply) = screen.recv_timeout(wait).unwrap() else {
            panic!("not a question");
        };
        assert_eq!(
            (question.text.as_str(), question.yes_or_no),
            ("me@web's password:", false)
        );
        reply.send(Zeroizing::new("ge heim".into())).unwrap();
        assert_eq!(answer.join().unwrap(), "ge heim\n");

        // Dropping the question gives ssh nothing.
        let answer = ask("", "Continue (yes/no/[fingerprint])? ");
        let Event::Ask(question, reply) = screen.recv_timeout(wait).unwrap() else {
            panic!("not a question");
        };
        assert!(question.yes_or_no);
        drop(reply);
        assert_eq!(answer.join().unwrap(), "");

        let answer = ask("none", "Touch your key");
        assert!(matches!(screen.recv_timeout(wait).unwrap(), Event::Said(t) if t == "Touch your key"));
        assert_eq!(answer.join().unwrap(), "");
        drop(askpass);
        assert!(!dir.exists());
    }
}
