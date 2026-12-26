//! Usage per app and port in SQLite: minutes for two days, hours for five weeks.

use std::path::Path;

use anyhow::Result;
use appscope_collector::sampler::Usage;
use appscope_common::protocol::{AppTotals, HistoryPoint, PortTotals};
use appscope_common::{AppId, AppKind, DiskIo, Proto, Scope, Traffic};
use rusqlite::{Connection, OptionalExtension, params};

const MINUTE: i64 = 60;
const HOUR: i64 = 3600;
const KEEP_MINUTES: i64 = 48 * HOUR;
const KEEP_HOURS: i64 = 35 * 24 * HOUR;

pub struct History {
    db: Connection,
}

impl History {
    pub fn open(path: &Path) -> Result<Self> {
        Self::with(Connection::open(path)?)
    }

    fn with(db: Connection) -> Result<Self> {
        db.pragma_update(None, "journal_mode", "WAL")?;
        // A power cut may cost the last minute, never the database.
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS app (
                 id INTEGER PRIMARY KEY, kind INTEGER NOT NULL, name TEXT NOT NULL,
                 UNIQUE (kind, name)) STRICT;
             CREATE TABLE IF NOT EXISTS app_use (
                 step INTEGER, time INTEGER, app INTEGER, cpu_secs REAL NOT NULL,
                 read INTEGER NOT NULL, written INTEGER NOT NULL,
                 PRIMARY KEY (step, time, app)) STRICT, WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS port_use (
                 step INTEGER, time INTEGER, app INTEGER, proto INTEGER, port INTEGER, scope INTEGER,
                 sent INTEGER NOT NULL, received INTEGER NOT NULL,
                 PRIMARY KEY (step, time, app, proto, port, scope)) STRICT, WITHOUT ROWID;",
        )?;
        Ok(Self { db })
    }

    pub fn add(&mut self, now: i64, usage: &Usage) -> Result<()> {
        let tx = self.db.transaction()?;
        {
            let mut find = tx.prepare_cached("SELECT id FROM app WHERE kind = ?1 AND name = ?2")?;
            let mut insert = tx.prepare_cached("INSERT INTO app (kind, name) VALUES (?1, ?2)")?;
            let mut app_id = |a: &AppId| -> rusqlite::Result<i64> {
                let key = params![kind_code(a.kind), a.id];
                match find.query_row(key, |r| r.get(0)).optional()? {
                    Some(id) => Ok(id),
                    None => insert.insert(key),
                }
            };
            let mut app_use = tx.prepare_cached(
                "INSERT INTO app_use VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO UPDATE SET
                 cpu_secs = cpu_secs + excluded.cpu_secs, read = read + excluded.read,
                 written = written + excluded.written",
            )?;
            let mut port_use = tx.prepare_cached(
                "INSERT INTO port_use VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT DO UPDATE SET
                 sent = sent + excluded.sent, received = received + excluded.received",
            )?;
            let apps: std::collections::HashSet<&AppId> =
                usage.cpu_secs.keys().chain(usage.disk.keys()).collect();
            for app in apps {
                let cpu = usage.cpu_secs.get(app).copied().unwrap_or(0.0);
                let disk = usage.disk.get(app).copied().unwrap_or_default();
                if cpu == 0.0 && disk.total() == 0 {
                    continue;
                }
                let id = app_id(app)?;
                for step in [MINUTE, HOUR] {
                    app_use.execute(params![
                        step,
                        floor(now, step),
                        id,
                        cpu,
                        disk.read as i64,
                        disk.written as i64
                    ])?;
                }
            }
            for ((app, proto, port, scope), t) in &usage.net {
                let id = app_id(app)?;
                for step in [MINUTE, HOUR] {
                    port_use.execute(params![
                        step,
                        floor(now, step),
                        id,
                        proto_code(*proto),
                        port,
                        scope_code(*scope),
                        t.sent as i64,
                        t.received as i64
                    ])?;
                }
            }
        }
        for table in ["app_use", "port_use"] {
            for (step, keep) in [(MINUTE, KEEP_MINUTES), (HOUR, KEEP_HOURS)] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE step = ?1 AND time < ?2"),
                    [step, now - keep],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Everything used since a moment, biggest network users first.
    pub fn totals(&self, now: i64, since: i64) -> Result<Vec<AppTotals>> {
        let step = step(now, since);
        let since = floor(since, step);
        let mut out = std::collections::HashMap::<(i64, String), AppTotals>::new();
        let blank = |kind: i64, name: &str| AppTotals {
            app: AppId {
                kind: kind_from(kind),
                id: name.to_owned(),
            },
            cpu_secs: 0.0,
            disk: DiskIo::default(),
            net: Traffic::default(),
            ports: Vec::new(),
        };
        let mut q = self.db.prepare_cached(
            "SELECT kind, name, SUM(cpu_secs), SUM(read), SUM(written) FROM app_use
             JOIN app ON app.id = app_use.app WHERE step = ?1 AND time >= ?2 GROUP BY app.id",
        )?;
        let mut rows = q.query([step, since])?;
        while let Some(r) = rows.next()? {
            let (kind, name): (i64, String) = (r.get(0)?, r.get(1)?);
            let mut t = blank(kind, &name);
            t.cpu_secs = r.get(2)?;
            t.disk = DiskIo {
                read: count(r, 3)?,
                written: count(r, 4)?,
            };
            out.insert((kind, name), t);
        }
        let mut q = self.db.prepare_cached(
            "SELECT kind, name, proto, port, scope, SUM(sent), SUM(received) FROM port_use
             JOIN app ON app.id = port_use.app WHERE step = ?1 AND time >= ?2
             GROUP BY app.id, proto, port, scope ORDER BY SUM(sent) + SUM(received) DESC",
        )?;
        let mut rows = q.query([step, since])?;
        while let Some(r) = rows.next()? {
            let (kind, name): (i64, String) = (r.get(0)?, r.get(1)?);
            let total = Traffic {
                sent: count(r, 5)?,
                received: count(r, 6)?,
            };
            let t = out
                .entry((kind, name.clone()))
                .or_insert_with(|| blank(kind, &name));
            t.net += total;
            t.ports.push(PortTotals {
                proto: if r.get::<_, i64>(2)? == 0 {
                    Proto::Tcp
                } else {
                    Proto::Udp
                },
                port: r.get(3)?,
                scope: scope_from(r.get(4)?),
                total,
            });
        }
        let mut out: Vec<_> = out.into_values().collect();
        out.sort_by_key(|t| std::cmp::Reverse(t.net.total()));
        Ok(out)
    }

    /// Returns the step in seconds and one point per step, including empty ones.
    pub fn app(&self, now: i64, app: &AppId, since: i64, points: u32) -> Result<(i64, Vec<HistoryPoint>)> {
        let base = step(now, since);
        let wanted = (now - since).max(1) / i64::from(points.clamp(1, 2000));
        let step = (wanted + base - 1).div_euclid(base).max(1) * base;
        let since = floor(since, step);
        let mut out: Vec<HistoryPoint> = (since..=now)
            .step_by(step as usize)
            .map(|time| HistoryPoint {
                time,
                ..Default::default()
            })
            .collect();
        let slot = |time: i64| ((time - since) / step) as usize;
        let key = params![base, since, kind_code(app.kind), app.id];
        let mut q = self.db.prepare_cached(
            "SELECT time, cpu_secs, read, written FROM app_use JOIN app ON app.id = app_use.app
             WHERE step = ?1 AND time >= ?2 AND kind = ?3 AND name = ?4",
        )?;
        let mut rows = q.query(key)?;
        while let Some(r) = rows.next()? {
            if let Some(p) = out.get_mut(slot(r.get(0)?)) {
                p.cpu_secs += r.get::<_, f64>(1)?;
                p.disk += DiskIo {
                    read: count(r, 2)?,
                    written: count(r, 3)?,
                };
            }
        }
        let mut q = self.db.prepare_cached(
            "SELECT time, sent, received FROM port_use JOIN app ON app.id = port_use.app
             WHERE step = ?1 AND time >= ?2 AND kind = ?3 AND name = ?4",
        )?;
        let mut rows = q.query(key)?;
        while let Some(r) = rows.next()? {
            if let Some(p) = out.get_mut(slot(r.get(0)?)) {
                p.net += Traffic {
                    sent: count(r, 1)?,
                    received: count(r, 2)?,
                };
            }
        }
        Ok((step, out))
    }
}

fn floor(time: i64, step: i64) -> i64 {
    time.div_euclid(step) * step
}

/// Minutes while they are kept, otherwise hours.
fn step(now: i64, since: i64) -> i64 {
    if since >= now - KEEP_MINUTES { MINUTE } else { HOUR }
}

fn count(row: &rusqlite::Row, column: usize) -> rusqlite::Result<u64> {
    Ok(row.get::<_, i64>(column)?.max(0) as u64)
}

// These numbers are stored on disk: never change their meaning.

fn kind_code(kind: AppKind) -> i64 {
    match kind {
        AppKind::Container => 0,
        AppKind::Service => 1,
        AppKind::Desktop => 2,
        AppKind::Program => 3,
        AppKind::Kernel => 4,
    }
}

fn kind_from(code: i64) -> AppKind {
    match code {
        0 => AppKind::Container,
        1 => AppKind::Service,
        2 => AppKind::Desktop,
        4 => AppKind::Kernel,
        _ => AppKind::Program,
    }
}

fn proto_code(proto: Proto) -> i64 {
    match proto {
        Proto::Tcp => 0,
        Proto::Udp => 1,
    }
}

fn scope_code(scope: Scope) -> i64 {
    match scope {
        Scope::Internet => 0,
        Scope::Lan => 1,
        Scope::Local => 2,
    }
}

fn scope_from(code: i64) -> Scope {
    match code {
        0 => Scope::Internet,
        1 => Scope::Lan,
        _ => Scope::Local,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(app: &AppId) -> Usage {
        let mut u = Usage::default();
        u.cpu_secs.insert(app.clone(), 1.5);
        u.disk.insert(
            app.clone(),
            DiskIo {
                read: 10,
                written: 20,
            },
        );
        let key = (app.clone(), Proto::Udp, 443, Scope::Internet);
        u.net.insert(key, Traffic { sent: 3, received: 4 });
        u
    }

    #[test]
    fn adds_up_and_forgets() {
        let app = AppId {
            kind: AppKind::Desktop,
            id: "Slack".into(),
        };
        let mut h = History::with(Connection::open_in_memory().unwrap()).unwrap();
        let start = 1_800_000_000; // a whole hour
        h.add(start, &usage(&app)).unwrap();
        h.add(start + 30, &usage(&app)).unwrap();
        h.add(start + 90, &usage(&app)).unwrap();

        let t = &h.totals(start + 100, start).unwrap()[0];
        assert_eq!(
            (&t.app, t.cpu_secs, t.disk.written, t.net.total()),
            (&app, 4.5, 60, 21)
        );
        assert_eq!(
            (t.ports.len(), t.ports[0].port, t.ports[0].proto),
            (1, 443, Proto::Udp)
        );
        assert_eq!(h.totals(start + 100, start + 60).unwrap()[0].net.total(), 7);

        let (step, points) = h.app(start + 100, &app, start, 100).unwrap();
        assert_eq!((step, points.len()), (60, 2));
        assert_eq!((points[0].net.sent, points[1].net.sent), (6, 3));

        // Three days later only the hourly sums are left.
        let later = start + 3 * 24 * HOUR;
        h.add(later, &Usage::default()).unwrap();
        assert_eq!(h.totals(later, start).unwrap()[0].disk.read, 30);
        let minutes: i64 =
            h.db.query_row("SELECT COUNT(*) FROM app_use WHERE step = 60", [], |r| r.get(0))
                .unwrap();
        assert_eq!(minutes, 0);
        h.add(start + KEEP_HOURS + HOUR, &Usage::default()).unwrap();
        assert!(h.totals(later, start).unwrap().is_empty());
    }
}
