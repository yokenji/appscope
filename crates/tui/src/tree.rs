//! Which process started which, for the processes of one app.

use std::collections::{HashMap, HashSet};

use appscope_common::{App, AppId, DiskIo, Proc};

use crate::sort::{Col, List, Sorting, Value};

/// PID and start time: a PID alone may be reused.
pub type ProcKey = (u32, u64);

#[derive(Debug, Clone)]
pub struct ProcRow {
    pub app: AppId,
    pub proc: Proc,
    /// Lines that connect it to its parent.
    pub guide: String,
    pub depth: usize,
    /// For a process that started others: whether they are shown.
    pub open: Option<bool>,
    /// Processes in this branch, itself included.
    pub count: usize,
    /// Its own use, or that of the whole branch when closed.
    pub cpu: f32,
    pub memory: u64,
    pub disk: DiskIo,
}

pub fn state_name(state: char) -> &'static str {
    match state {
        'R' => "running",
        'S' => "sleeping",
        'D' => "disk wait",
        'Z' => "zombie",
        'T' | 't' => "stopped",
        'I' => "idle",
        _ => "ending",
    }
}

pub fn key(p: &Proc) -> ProcKey {
    (p.pid, p.start_ticks)
}

pub struct Tree<'a> {
    all: HashMap<u32, (&'a AppId, &'a Proc)>,
    children: HashMap<u32, Vec<u32>>,
}

impl<'a> Tree<'a> {
    pub fn new(apps: &'a [App]) -> Self {
        let all: HashMap<_, _> = apps
            .iter()
            .flat_map(|a| a.processes.iter().map(|p| (p.pid, (&a.id, p))))
            .collect();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (pid, (_, p)) in &all {
            // A parent that started later is another process with a reused PID.
            if all
                .get(&p.ppid)
                .is_some_and(|(_, up)| up.pid != *pid && up.start_ticks <= p.start_ticks)
            {
                children.entry(p.ppid).or_default().push(*pid);
            }
        }
        // Oldest first, so that lines stay where they are.
        for list in children.values_mut() {
            list.sort_by_key(|pid| (all[pid].1.start_ticks, *pid));
        }
        Self { all, children }
    }

    /// The processes that led to this one, the first one first.
    pub fn callers(&self, pid: u32) -> Vec<&'a Proc> {
        let mut out: Vec<&Proc> = Vec::new();
        let mut at = pid;
        while let Some((_, p)) = self.all.get(&at)
            && self.children.get(&p.ppid).is_some_and(|c| c.contains(&at))
            && out.iter().all(|seen| seen.pid != p.ppid)
        {
            at = p.ppid;
            out.push(self.all[&at].1);
        }
        out.reverse();
        out
    }

    pub fn rows(
        &self,
        app: &App,
        toggled: &HashMap<ProcKey, bool>,
        sorting: &Sorting,
        user: &dyn Fn(u32) -> String,
    ) -> Vec<ProcRow> {
        // Processes of other apps that lead to one of this app are kept open.
        let mut on_the_way = HashSet::new();
        let mut roots: Vec<u32> = Vec::new();
        for p in &app.processes {
            let callers = self.callers(p.pid);
            match callers.iter().position(|c| *self.all[&c.pid].0 == app.id) {
                Some(first) => on_the_way.extend(callers[first..].iter().map(|c| c.pid)),
                None => roots.push(p.pid),
            }
        }
        roots.sort_by_key(|pid| (self.all[pid].1.start_ticks, *pid));
        let look = Look {
            app,
            on_the_way,
            toggled,
            sorting,
            user,
        };
        self.sort(&mut roots, &look);
        let mut out = Vec::new();
        for pid in roots {
            self.add(pid, &look, "", None, 0, &mut out);
        }
        out
    }

    /// Only processes next to each other change places. Amounts count for the
    /// whole branch, so that a quiet parent does not hide a busy child.
    fn sort(&self, pids: &mut [u32], look: &Look) {
        look.sorting.sort(List::Processes, pids, |col, pid| {
            let p = self.all[pid].1;
            match col {
                Col::Name => p.name.as_str().into(),
                Col::Pid => u64::from(p.pid).into(),
                Col::User => (look.user)(p.uid).as_str().into(),
                Col::Cpu => self.branch(*pid).1.into(),
                Col::Memory => self.branch(*pid).2.into(),
                Col::ReadNow => self.branch(*pid).3.read.into(),
                Col::WrittenNow => self.branch(*pid).3.written.into(),
                Col::State => state_name(p.state).into(),
                Col::OpenFiles => p.open_files.map_or(Value::Unknown, |n| u64::from(n).into()),
                _ => Value::from(p.start_ticks),
            }
        });
    }

    fn branch(&self, pid: u32) -> (usize, f32, u64, DiskIo) {
        let p = self.all[&pid].1;
        let mut sum = (1, p.cpu, p.memory, p.disk);
        for child in self.children.get(&pid).into_iter().flatten() {
            let (n, cpu, memory, disk) = self.branch(*child);
            sum.0 += n;
            sum.1 += cpu;
            sum.2 += memory;
            sum.3 += disk;
        }
        sum
    }

    fn add(
        &self,
        pid: u32,
        look: &Look,
        indent: &str,
        last: Option<bool>,
        depth: usize,
        out: &mut Vec<ProcRow>,
    ) {
        let (id, p) = self.all[&pid];
        let (corner, below) = match last {
            None => ("", ""),
            Some(true) => ("└─", "  "),
            Some(false) => ("├─", "│ "),
        };
        let children = self.children.get(&pid);
        // What another app started from here on is only shown when asked for.
        let start = *id == look.app.id || look.on_the_way.contains(&pid);
        let open = children.map(|_| look.toggled.get(&key(p)).copied().unwrap_or(start));
        let (count, cpu, memory, disk) = self.branch(pid);
        let closed = open == Some(false);
        out.push(ProcRow {
            app: id.clone(),
            proc: p.clone(),
            guide: format!("{indent}{corner}"),
            depth,
            open,
            count,
            cpu: if closed { cpu } else { p.cpu },
            memory: if closed { memory } else { p.memory },
            disk: if closed { disk } else { p.disk },
        });
        if open == Some(true) {
            let mut children = children.expect("open only with children").clone();
            self.sort(&mut children, look);
            for (i, child) in children.iter().enumerate() {
                let last = Some(i + 1 == children.len());
                self.add(*child, look, &format!("{indent}{below}"), last, depth + 1, out);
            }
        }
    }
}

/// How the user wants to see the tree.
struct Look<'a> {
    app: &'a App,
    /// Processes of other apps that lead to one of this app.
    on_the_way: HashSet<u32>,
    toggled: &'a HashMap<ProcKey, bool>,
    sorting: &'a Sorting,
    user: &'a dyn Fn(u32) -> String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    /// `(pid, parent, start)` for each process.
    fn app(name: &str, processes: &[(u32, u32, u64)]) -> App {
        let mut app = demo::snapshot(0).apps[0].clone();
        app.id.id = name.into();
        let one = app.processes[0].clone();
        app.processes = processes
            .iter()
            .map(|&(pid, ppid, start_ticks)| Proc {
                pid,
                ppid,
                start_ticks,
                cpu: 1.0,
                ..one.clone()
            })
            .collect();
        app
    }

    fn shown(rows: &[ProcRow]) -> Vec<String> {
        rows.iter()
            .map(|r| format!("{}{}", r.guide, r.proc.pid))
            .collect()
    }

    fn user(uid: u32) -> String {
        uid.to_string()
    }

    #[test]
    fn sorting_keeps_children_below_their_parent() {
        let mut apps = [app("a", &[(10, 1, 1), (11, 10, 2), (12, 10, 3), (13, 12, 4)])];
        for (p, cpu) in apps[0].processes.iter_mut().zip([0.0, 5.0, 0.0, 9.0]) {
            p.cpu = cpu;
        }
        let mut sorting = Sorting::default();
        let order = |s: &Sorting| shown(&Tree::new(&apps).rows(&apps[0], &HashMap::new(), s, &user));
        assert_eq!(order(&sorting), ["10", "├─11", "└─12", "  └─13"]);
        // 12 does nothing itself, but its branch is the busiest.
        sorting.choose(List::Processes, Col::Cpu);
        assert_eq!(order(&sorting), ["10", "├─12", "│ └─13", "└─11"]);
    }

    #[test]
    fn follows_calls_through_other_apps() {
        let apps = [
            app("init", &[(1, 0, 0)]),
            app("script", &[(10, 1, 5), (12, 10, 7), (14, 11, 9)]),
            app("shell", &[(11, 10, 6), (13, 12, 8), (15, 13, 9)]),
        ];
        let tree = Tree::new(&apps);
        let rows = tree.rows(&apps[1], &HashMap::new(), &Sorting::default(), &user);
        // 11 leads back to the script and is open; 13 does not and is closed.
        assert_eq!(shown(&rows), ["10", "├─11", "│ └─14", "└─12", "  └─13"]);
        assert_eq!((rows[4].open, rows[4].count, rows[4].cpu), (Some(false), 2, 2.0));
        let callers: Vec<u32> = tree.callers(14).iter().map(|p| p.pid).collect();
        assert_eq!(callers, [1, 10, 11]);
        let closed = tree.rows(
            &apps[1],
            &HashMap::from([((10, 5), false)]),
            &Sorting::default(),
            &user,
        );
        assert_eq!((shown(&closed), closed[0].count), (vec!["10".to_owned()], 6));
    }

    #[test]
    fn a_reused_pid_is_not_a_parent() {
        let apps = [app("a", &[(20, 30, 5), (30, 20, 9), (40, 50, 5), (50, 1, 9)])];
        let rows = Tree::new(&apps).rows(&apps[0], &HashMap::new(), &Sorting::default(), &user);
        assert_eq!(shown(&rows), ["20", "└─30", "40", "50"]);
    }
}
