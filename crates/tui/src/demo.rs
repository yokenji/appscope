//! Made-up data for tests and `appscope --demo`.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use appscope_common::logs::{Level, LogLine, LogSource, LogState, LogUpdate};
use appscope_common::protocol::{AppTotals, FileOps, FileUse, HistoryPoint, PortTotals};
use appscope_common::usage::{Amount, Found, Node};
use appscope_common::*;

use crate::fleet::{Health, State};
use crate::remote::Server;
use crate::space::Item;
use crate::usage::Usage;

fn app(kind: AppKind, id: &str, pid: u32, count: u32, cpu: f32, mem_mb: u64) -> App {
    let processes = (0..count)
        .map(|i| Proc {
            pid: pid + i,
            ppid: match i {
                0 => 1,
                1..=3 => pid,
                _ => pid + 1 + i % 3,
            },
            start_ticks: 1000 + u64::from(i),
            uid: if kind == AppKind::Desktop { 1000 } else { 0 },
            name: id.split(' ').next_back().unwrap_or(id).to_lowercase(),
            command: format!("/opt/{id}/bin{}", if i == 0 { "" } else { " --type=renderer" }),
            exe: format!("/opt/{id}/bin"),
            state: 'S',
            threads: 8,
            cpu: cpu / count as f32,
            memory: (mem_mb << 20) / u64::from(count),
            disk: DiskIo::default(),
            open_files: Some(120 + i),
            files_limit: Some(1024),
        })
        .collect();
    App {
        id: AppId { kind, id: id.into() },
        cpu,
        memory: mem_mb << 20,
        disk: DiskIo::default(),
        disk_known: true,
        net_known: true,
        net: Traffic::default(),
        processes,
        ports: Vec::new(),
        connections: Vec::new(),
        links: Vec::new(),
        unit: match kind {
            AppKind::Container => Some(Unit::Container("ab".repeat(32))),
            AppKind::Service => Some(Unit::System(format!("{id}.service"))),
            _ => None,
        },
    }
}

fn port(app: &mut App, port: u16, listening: bool, scope: Scope, sent: u64, received: u64) {
    let rate = Traffic { sent, received };
    app.net += rate;
    app.ports.push(Port {
        proto: Proto::Tcp,
        port,
        listening,
        scope: Some(scope),
        rate,
        reach: listening.then_some(if scope == Scope::Local {
            Reach::ThisPc
        } else {
            Reach::Network
        }),
        published: (port == 5432).then_some(5433),
    });
    let (name, kind) = match scope {
        Scope::Internet => ("wlan0", LinkKind::Wifi),
        Scope::Lan => ("shop_default", LinkKind::Docker),
        Scope::Local => ("lo", LinkKind::ThisPc),
    };
    app.links.push(Link {
        name: name.into(),
        kind,
        rate,
    });
    app.connections.push(Connection {
        pid: app.processes[0].pid,
        proto: Proto::Tcp,
        local_port: if listening { port } else { 50412 },
        remote: if scope == Scope::Internet {
            [203, 0, 113, 7].into()
        } else {
            [172, 18, 0, 5].into()
        },
        remote_port: if listening { 41000 } else { port },
        rate,
        via: Some(name.into()),
        rtt_us: 14_000,
        resent: 2,
    });
}

pub fn usage() -> Usage {
    let gib = |n: f64| (n * f64::from(1 << 30)) as u64;
    let file = |name: &str, n: f64| Node {
        name: name.into(),
        bytes: gib(n),
        files: 1,
        ..Node::default()
    };
    let folder = |name: &str, small: f64, children: Vec<Node>| Node {
        name: name.into(),
        bytes: gib(small) + children.iter().map(|c| c.bytes).sum::<u64>(),
        files: 1200 + children.iter().map(|c| c.files).sum::<u64>(),
        folder: true,
        children,
        small: Amount {
            files: 1200,
            bytes: gib(small),
        },
    };
    let downloads = vec![file("old-backup.zip", 21.5), file("film.mkv", 4.2)];
    let alice = vec![
        folder("Downloads", 0.1, downloads),
        folder("Pictures", 6.4, vec![]),
        file("notes.db", 0.3),
    ];
    let var = vec![folder("log", 0.2, vec![file("syslog.1", 1.1)])];
    let root = vec![
        folder("home", 0.0, vec![folder("alice", 0.9, alice)]),
        folder("usr", 14.2, vec![]),
        folder("var", 3.1, var),
    ];
    let volumes = vec![file("shop_database", 18.4), file("old_test", 2.2)];
    let docker = vec![file("Images", 9.7), folder("Volumes", 0.0, volumes)];
    Usage::new(Found {
        root: folder("/", 0.1, root),
        closed: vec![
            "/root".into(),
            "/var/lib/docker".into(),
            "/var/lib/private".into(),
        ],
        docker: Some(folder("Docker", 0.0, docker)),
        used: 91 << 30,
        least: 1 << 20,
    })
}

pub fn names() -> Vec<(IpAddr, Vec<String>)> {
    let names = vec!["files.example.com".into(), "example.com".into()];
    vec![([203, 0, 113, 7].into(), names)]
}

pub fn snapshot(step: u64) -> Snapshot {
    let wave = |period: f64| (step as f64 / period).sin() * 0.5 + 0.5;
    let mut chrome = app(
        AppKind::Desktop,
        "Google Chrome",
        4100,
        5,
        4.0 + 14.0 * wave(7.0) as f32,
        4200,
    );
    port(
        &mut chrome,
        443,
        false,
        Scope::Internet,
        120_000,
        (400_000.0 + 1_800_000.0 * wave(9.0)) as u64,
    );
    chrome.disk = DiskIo {
        read: 0,
        written: 2_000_000,
    };
    let mut db = app(AppKind::Container, "shop-postgres-1", 5200, 3, 1.2, 210);
    port(&mut db, 5432, true, Scope::Lan, 9_000, 4_000);
    db.disk = DiskIo {
        read: 0,
        written: 80_000,
    };
    let mut dns = app(AppKind::Service, "systemd-resolved", 900, 1, 0.1, 24);
    port(&mut dns, 53, true, Scope::Local, 900, 700);
    let apps = vec![
        db,
        dns,
        chrome,
        app(AppKind::Desktop, "Slack", 6000, 4, 3.6, 1200),
        app(
            AppKind::Program,
            "llama-server",
            7000,
            1,
            79.0 - 60.0 * wave(5.0) as f32,
            6100,
        ),
        app(AppKind::Kernel, "Linux kernel", 2, 4, 0.2, 0),
    ];
    let cpu = apps.iter().map(|a| a.cpu).sum::<f32>().min(100.0);
    Snapshot {
        seq: step + 1,
        system: System {
            uptime_secs: 93_600,
            load: [2.1, 1.9, 1.7],
            cpu,
            cores: (0..8)
                .map(|i| (cpu + (i as f32 * 7.0 - 20.0)).clamp(0.0, 100.0))
                .collect(),
            pressure: [2.5, 0.0, 4.1],
            mem_total: 62 << 30,
            mem_used: 34 << 30,
            swap_total: 64 << 30,
            swap_used: 2 << 30,
            net: Traffic {
                sent: 140_000,
                received: (500_000.0 + 1_900_000.0 * wave(9.0)) as u64,
            },
            interfaces: vec![Interface {
                name: "wlan0".into(),
                physical: true,
                kind: LinkKind::Wifi,
                rate: Traffic {
                    sent: 140_000,
                    received: 2_100_000,
                },
            }],
            disk: DiskIo {
                read: 1_000_000,
                written: (12_000_000.0 * wave(4.0)) as u64,
            },
            disks: vec![Disk {
                name: "nvme0n1".into(),
                rate: DiskIo {
                    read: 1_000_000,
                    written: 12_000_000,
                },
                busy: 14.0,
                wait_ms: 0.4,
            }],
            filesystems: vec![Filesystem {
                mount: "/".into(),
                kind: "ext4".into(),
                total: 100 << 30,
                used: 91 << 30,
            }],
            temperatures: vec![("CPU".into(), 61.0), ("SSD".into(), 44.0)],
            battery: Some(Battery {
                percent: 87,
                status: "Discharging".into(),
            }),
        },
        apps,
        missed_net: 0,
        missed_disk: 0,
        udp: UdpCount::Yes,
    }
}

pub fn fleet() -> Vec<(Server, State)> {
    let one = |name: &str, state| (Server::new(name, "", "").expect("a good name"), state);
    let up = |cpu, memory, disk: (&str, f64), down, up, app: &str| {
        State::Connected(Health {
            cpu,
            memory,
            disk: Some((disk.0.into(), disk.1)),
            net: Traffic {
                received: down,
                sent: up,
            },
            busiest: Some(AppId {
                kind: AppKind::Service,
                id: app.into(),
            }),
            ..Default::default()
        })
    };
    vec![
        one(
            "web-1",
            up(61.2, 0.38, ("/", 0.41), 8_800_000, 23_000_000, "nginx"),
        ),
        one(
            "database",
            up(
                12.4,
                0.88,
                ("/srv/data", 0.93),
                1_200_000,
                3_100_000,
                "postgresql",
            ),
        ),
        one("alice@backup", State::Asks("needs you to log in")),
        one(
            "old-server",
            State::Failed {
                why: "ssh: connect to host old-server port 22: No route to host".into(),
                retry: Some(Instant::now() + Duration::from_millis(30_900)),
            },
        ),
    ]
}

pub fn totals() -> Vec<AppTotals> {
    let one = |kind, id: &str, port, gb: u64| {
        let total = Traffic {
            sent: gb << 26,
            received: gb << 30,
        };
        AppTotals {
            app: AppId { kind, id: id.into() },
            cpu_secs: 600.0,
            disk: DiskIo {
                read: gb << 29,
                written: gb << 30,
            },
            net: total,
            ports: vec![PortTotals {
                proto: Proto::Tcp,
                port,
                scope: Scope::Internet,
                total,
            }],
        }
    };
    vec![
        one(AppKind::Desktop, "Google Chrome", 443, 3),
        one(AppKind::Program, "backup.py", 22, 2),
        one(AppKind::Container, "shop-postgres-1", 5432, 1),
    ]
}

pub fn space() -> Vec<Item> {
    let one = |what, place: &str, bytes, guess| Item {
        what,
        place: place.into(),
        bytes,
        guess,
    };
    vec![
        one("Settings", "/home/alice/.config/google-chrome", 4 << 30, true),
        one("Cache", "/home/alice/.cache/google-chrome", 2 << 30, true),
        one("Package", "google-chrome-stable", 459 << 20, false),
    ]
}

pub fn log_sources() -> Vec<LogSource> {
    vec![
        LogSource::File("/home/alice/shop/logs/shop.log".into()),
        LogSource::File("/home/alice/shop/logs/access.log".into()),
        LogSource::Processes(vec![1]),
    ]
}

/// Messages up to `now`, in microseconds since 1970.
pub fn log(now: i64) -> LogUpdate {
    let texts = [
        (Level::Normal, "server started, listening on 127.0.0.1:8080"),
        (Level::Normal, "connected to the database shop"),
        (Level::Normal, "GET /products 200 in 12 ms"),
        (
            Level::Warning,
            "the answer of the payment service took 4.2 seconds",
        ),
        (Level::Normal, "GET /basket 200 in 8 ms"),
        (Level::Error, "cannot save the order: the disk is full"),
        (Level::Normal, "GET /products 200 in 11 ms"),
    ];
    let line = |i: usize| LogLine {
        time: Some(now - (60 - i as i64) * 2_300_000),
        level: texts[i % 7].0,
        text: texts[i % 7].1.into(),
    };
    LogUpdate {
        fresh: true,
        lines: (0..60).map(line).collect(),
        state: LogState::Live,
        ..Default::default()
    }
}

pub fn files(step: u64) -> Vec<FileUse> {
    let one = |path: &str, read: u64, written: u64, opens| FileUse {
        path: path.into(),
        pid: 4100,
        ops: FileOps {
            io: DiskIo {
                read: read * (step + 1),
                written: written * (step + 1),
            },
            opens,
            reads: read.div_ceil(4096) * (step + 1),
            writes: written.div_ceil(4096) * (step + 1),
        },
    };
    let cache = "/home/alice/.cache/google-chrome/Default";
    let config = "/home/alice/.config/google-chrome/Default";
    let mut out = vec![
        one(&format!("{cache}/Cache/data_3"), 1_200_000, 8_000_000, 1),
        one(&format!("{cache}/Cache/index"), 0, 90_000, 1),
        one(&format!("{config}/History"), 30_000, 400_000, 3),
        one(&format!("{config}/Cookies"), 9_000, 20_000, 2),
        one("/usr/share/fonts/truetype/ubuntu/Ubuntu.ttf", 0, 0, 1),
        one("/etc/hosts", 200, 0, 4),
    ];
    out.extend((0..20).map(|i| one(&format!("{cache}/Code Cache/js/{i:04x}"), 0, 5_000, 1)));
    out
}

pub fn history() -> (i64, Vec<HistoryPoint>) {
    let point = |i: i64| HistoryPoint {
        time: 1_800_000_000 + i * 600,
        cpu_secs: 60.0 + 50.0 * (i as f64 / 9.0).sin(),
        disk: DiskIo {
            read: 1 << 20,
            written: (i as u64 % 13) << 20,
        },
        net: Traffic {
            sent: 1 << 20,
            received: (i as u64 % 17) << 22,
        },
    };
    (600, (0..120).map(point).collect())
}
