//! Reads what fills the disks in the background, so that the live numbers go on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use appscope_collector::usage;
use appscope_common::usage::{Amount, Packed, Progress};

/// Enough to find what is large, and about one megabyte to send.
const MOST: usize = 20_000;

type State = Arc<Mutex<Progress<Packed>>>;

/// The disks that are being read. When the helper ends, so does this.
#[derive(Default)]
pub struct Readers(HashMap<String, State>);

impl Readers {
    /// Starts it the first time. What is ready is given once and not kept.
    pub fn ask(&mut self, mount: &str) -> Progress<Packed> {
        let state = self.0.entry(mount.to_owned()).or_insert_with(|| start(mount));
        let mut now = state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Progress::Reading(amount) = *now {
            return Progress::Reading(amount);
        }
        let done = std::mem::replace(&mut *now, Progress::Failed);
        drop(now);
        self.0.remove(mount);
        done
    }
}

fn start(mount: &str) -> State {
    let state: State = Arc::new(Mutex::new(Progress::Reading(Amount::default())));
    let (mount, out) = (mount.to_owned(), state.clone());
    thread::spawn(move || {
        let set = |p| *out.lock().unwrap_or_else(PoisonError::into_inner) = p;
        let found = usage::read(&mount, |amount| {
            set(Progress::Reading(amount));
            true
        });
        set(found.map_or(Progress::Failed, |f| Progress::Ready(Box::new(f.pack(MOST)))));
    });
    state
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn reads_in_the_background_and_answers_once() {
        let dir = std::env::temp_dir().join(format!("appscope-readers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("film"), vec![1; 3 << 20]).unwrap();
        let place = dir.to_str().unwrap();
        let mut readers = Readers::default();
        assert!(matches!(readers.ask(place), Progress::Reading(_)));
        let found = (0..200).find_map(|_| {
            thread::sleep(Duration::from_millis(20));
            match readers.ask(place) {
                Progress::Ready(p) => p.unpack(),
                _ => None,
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found.unwrap().root.children[0].name, "film");
        assert!(readers.0.is_empty());
        readers.ask("/not/there");
        thread::sleep(Duration::from_millis(200));
        assert_eq!(readers.ask("/not/there"), Progress::Failed);
    }
}
