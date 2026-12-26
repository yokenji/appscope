//! Checks the kernel counters against known traffic, then lists live traffic
//! per application and port. Needs root. Usage: appscope-probe [seconds]

use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{Context, Error, Result, ensure};
use appscope_collector::files::Tracing;
use appscope_collector::kernel::KernelCounters;
use appscope_collector::links::Links;
use appscope_collector::sampler::Sampler;
use appscope_common::protocol::{FileOps, FileUse};
use appscope_common::{App, Proto, Snapshot};
use appscope_daemon::files::FileTrace;
use appscope_daemon::kernel::Kernel;

const TCP_BYTES: usize = 8 << 20;
const DATAGRAM: usize = 1000;
const DATAGRAMS: usize = 2000;
const DISK_MIB: u64 = 32;

fn main() -> Result<()> {
    let seconds = match std::env::args().nth(1) {
        Some(s) => s.parse().context("seconds must be a number")?,
        None => 15,
    };
    let kernel = Kernel::attach()?;
    println!("Kernel hooks loaded.\n");

    let mut ok = true;
    for addr in ["127.0.0.1:0", "[::1]:0"] {
        let port = tcp(addr)?;
        ok &= check(
            &kernel,
            &format!("TCP {addr}"),
            Proto::Tcp,
            port,
            TCP_BYTES as u64,
        )?;
    }
    for (name, server, client, target, connect) in [
        ("UDP IPv4", "127.0.0.1:0", "127.0.0.1:0", "127.0.0.1", false),
        (
            "UDP IPv4 connected",
            "127.0.0.1:0",
            "127.0.0.1:0",
            "127.0.0.1",
            true,
        ),
        ("UDP IPv6", "[::1]:0", "[::1]:0", "::1", false),
        ("UDP IPv6 connected", "[::1]:0", "[::1]:0", "::1", true),
        (
            "UDP IPv4 via IPv6",
            "127.0.0.1:0",
            "[::]:0",
            "::ffff:127.0.0.1",
            false,
        ),
        (
            "UDP IPv4 via IPv6 connected",
            "127.0.0.1:0",
            "[::]:0",
            "::ffff:127.0.0.1",
            true,
        ),
    ] {
        let port = udp(server, client, target.parse()?, connect)?;
        ok &= check(&kernel, name, Proto::Udp, port, (DATAGRAM * DATAGRAMS) as u64)?;
    }
    if ok {
        println!("OK   Interface and delay of all connections above");
    }
    ok &= short_lived_write(&kernel)?;
    ok &= traced_files()?;

    println!("\nLive traffic for {seconds} seconds:");
    live(&kernel, Duration::from_secs(seconds));
    println!("Missed bytes (network, disk): {:?}", kernel.missed());
    ensure!(ok, "some counts were wrong");
    println!("ALL CHECKS PASSED");
    Ok(())
}

fn report(name: &str, want: u64, got: &[(&str, u64)]) -> bool {
    let ok = got.iter().all(|(_, n)| *n == want);
    let got: Vec<String> = got.iter().map(|(what, n)| format!("{what} {n}")).collect();
    println!(
        "{} {name}: expected {want}, {}",
        if ok { "OK  " } else { "FAIL" },
        got.join(", ")
    );
    ok
}

fn check(kernel: &Kernel, name: &str, proto: Proto, port: u16, want: u64) -> Result<bool> {
    let me = std::process::id();
    let links = Links::load();
    let (mut sent, mut received) = (0, 0);
    let (mut wrong, mut delay) = (Vec::new(), 0);
    for (k, f) in kernel.flows() {
        if k.pid == me && k.proto == proto {
            if [k.remote_port, k.local_port].contains(&port) {
                // The test talks to itself, so all of it goes through `lo`.
                let via = links.of_flow(&f, k.remote, true).map(|(name, _)| name);
                if via != Some("lo") {
                    wrong.push(format!("{} {}", via.unwrap_or("unknown"), f.ifindex));
                }
                delay = delay.max(f.rtt_us);
            }
            if k.remote_port == port {
                sent += f.total.sent;
            }
            if k.local_port == port {
                received += f.total.received;
            }
        }
    }
    let mut ok = report(name, want, &[("sent", sent), ("received", received)]);
    if !wrong.is_empty() {
        println!("FAIL {name}: expected interface lo, got {}", wrong.join(", "));
        ok = false;
    }
    if proto == Proto::Tcp && !(1..1_000_000).contains(&delay) {
        println!("FAIL {name}: impossible delay of {delay} µs");
        ok = false;
    }
    Ok(ok)
}

fn tcp(addr: &str) -> Result<u16> {
    let listener = TcpListener::bind(addr)?;
    let target = listener.local_addr()?;
    let sender = thread::spawn(move || TcpStream::connect(target)?.write_all(&vec![7; TCP_BYTES]));
    let mut data = Vec::new();
    listener.accept()?.0.read_to_end(&mut data)?;
    sender.join().expect("sender panicked")?;
    ensure!(data.len() == TCP_BYTES, "short TCP transfer");
    Ok(target.port())
}

fn udp(server: &str, client: &str, target: IpAddr, connect: bool) -> Result<u16> {
    let server = UdpSocket::bind(server)?;
    server.set_read_timeout(Some(Duration::from_secs(2)))?;
    let port = server.local_addr()?.port();
    let client = UdpSocket::bind(client)?;
    if connect {
        client.connect((target, port))?;
    }
    let (out, mut buf) = ([7; DATAGRAM], [0; DATAGRAM]);
    for _ in 0..DATAGRAMS {
        if connect {
            client.send(&out)?;
        } else {
            client.send_to(&out, (target, port))?;
        }
        // Peeking must not be counted as receiving.
        server.peek_from(&mut buf)?;
        ensure!(server.recv_from(&mut buf)?.0 == DATAGRAM, "short datagram");
    }
    Ok(port)
}

fn short_lived_write(kernel: &Kernel) -> Result<bool> {
    let dir = PathBuf::from(format!("/var/tmp/appscope-probe-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let child = Command::new("dd")
        .args(["if=/dev/zero", "bs=1M", "oflag=direct"])
        .arg(format!("count={DISK_MIB}"))
        .arg(format!("of={}", dir.join("data").display()))
        .stderr(Stdio::null())
        .spawn();
    let result = child.and_then(|mut c| Ok((c.id(), c.wait()?)));
    fs::remove_dir_all(&dir)?;
    let (pid, status) = result?;
    ensure!(status.success(), "dd failed");
    let exited = kernel.exited().into_iter().find(|(p, _)| *p == pid);
    let written = exited.map_or(0, |(_, e)| e.total.written);
    Ok(report(
        "Disk write by an exited process",
        DISK_MIB << 20,
        &[("written", written)],
    ))
}

fn traced_files() -> Result<bool> {
    let me = std::process::id();
    let snapshot = Sampler::new(Vec::new()).sample(None).0;
    let mine = |a: &&App| a.processes.iter().any(|p| p.pid == me);
    let app = snapshot
        .apps
        .iter()
        .find(mine)
        .context("this program is not listed")?;
    let other = snapshot.apps.iter().find(|a| !mine(a)).context("no other app")?;
    let mut trace = Tracing::<FileTrace>::default();
    let mut ok = true;
    // The second round is what happens when the user picks another app.
    for (round, size) in [("", 3_000_000), (" after switching", 1_000_000)] {
        let start = Instant::now();
        ok &= read(&mut trace, app, &snapshot)?.is_empty();
        let ready = start.elapsed();
        let (ops, copy) = traced_write(&mut trace, app, &snapshot, size)?;
        let bytes = [("written", ops.io.written), ("read twice", ops.io.read / 2)];
        ok &= report(&format!("File tracing{round}"), size as u64, &bytes);
        ok &= report(
            &format!("Copied by Linux{round}"),
            size as u64,
            &[("written", copy.io.written)],
        );
        // Once to write, once to read and once to copy.
        ok &= report(&format!("File opens{round}"), 3, &[("opened", ops.opens)]);
        println!("     getting ready took {ready:.1?}");
        // Nothing of ours may be counted for another app.
        let (ops, _) = traced_write(&mut trace, other, &snapshot, 1000)?;
        ok &= report("Files of another app", 0, &[("written", ops.io.written)]);
    }
    // Again, to prove that detaching and attaching works.
    drop(trace);
    ok &= read(&mut Tracing::default(), app, &snapshot).is_ok();
    Ok(ok)
}

fn read(trace: &mut Tracing<FileTrace>, app: &App, snapshot: &Snapshot) -> Result<Vec<FileUse>> {
    trace.read(&app.id, snapshot, usize::MAX).map_err(Error::msg)
}

/// Writes, reads and copies a file while `app` is followed, and returns what was
/// counted for that file and for the copy.
fn traced_write(
    trace: &mut Tracing<FileTrace>,
    app: &App,
    snapshot: &Snapshot,
    size: usize,
) -> Result<(FileOps, FileOps)> {
    let me = std::process::id();
    let dir = PathBuf::from(format!("/var/tmp/appscope-probe-{me}"));
    let (path, copy) = (dir.join("traced file.bin"), dir.join("copy.bin"));
    read(trace, app, snapshot)?;
    fs::create_dir(&dir)?;
    let io = fs::write(&path, vec![1; size]).and_then(|()| fs::read(&path));
    let io = io.and_then(|_| fs::copy(&path, &copy));
    fs::remove_dir_all(&dir)?;
    io?;
    let files = read(trace, app, snapshot)?;
    let used = |path: &Path| {
        let one = files.iter().find(|f| Path::new(&f.path) == path);
        one.map(|f| f.ops).unwrap_or_default()
    };
    Ok((used(&path), used(&copy)))
}

fn live(kernel: &Kernel, time: Duration) {
    let mut sampler = Sampler::new(vec!["/usr/share/applications".into()]);
    sampler.sample(Some(kernel));
    thread::sleep(time);
    let (snapshot, usage) = sampler.sample(Some(kernel));
    let mut rows: Vec<_> = usage.net.into_iter().collect();
    rows.sort_by_key(|(_, t)| std::cmp::Reverse(t.total()));
    println!(
        "{:<40} {:<5} {:>5} {:<9} {:>12} {:>12}",
        "APP", "PROTO", "PORT", "WHERE", "SENT", "RECEIVED"
    );
    for ((app, proto, port, scope), t) in rows.iter().take(25) {
        println!(
            "{:<40} {:<5} {port:>5} {:<9} {:>12} {:>12}",
            format!("{:?} {}", app.kind, app.id),
            format!("{proto:?}"),
            format!("{scope:?}"),
            t.sent,
            t.received
        );
    }
    println!("\nInterfaces per app:");
    for app in snapshot.apps.iter().filter(|a| !a.links.is_empty()) {
        let links: Vec<String> = app
            .links
            .iter()
            .map(|l| format!("{} ({:?})", l.name, l.kind))
            .collect();
        println!(
            "{:<40} {}",
            format!("{:?} {}", app.id.kind, app.id.id),
            links.join(", ")
        );
    }
    println!();
}
