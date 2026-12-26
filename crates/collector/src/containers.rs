//! Looks up container names, networks and open ports through Docker's local socket.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::IpAddr;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use appscope_common::Proto;

/// What Docker knows about the running containers.
#[derive(Debug, Default)]
pub struct Found {
    /// Name by full container ID.
    pub names: HashMap<String, String>,
    /// Network name by the interface it has on the PC.
    pub networks: HashMap<String, String>,
    pub published: HashMap<String, Vec<Published>>,
}

/// A port of a container that can be reached through the PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub proto: Proto,
    pub inside: u16,
    pub outside: u16,
    pub address: IpAddr,
}

const SOCKET: &str = "/run/docker.sock";

/// `None` when Docker cannot be asked.
pub fn look() -> Option<Found> {
    let mut answer = String::new();
    ask("/containers/json")
        .ok()?
        .take(16 << 20)
        .read_to_string(&mut answer)
        .ok()?;
    parse(&answer)
}

fn ask(path: &str) -> io::Result<UnixStream> {
    send("GET", path)
}

fn send(method: &str, path: &str) -> io::Result<UnixStream> {
    let mut s = UnixStream::connect(SOCKET)?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    s.set_write_timeout(Some(Duration::from_secs(2)))?;
    // HTTP/1.0 keeps the answer free of chunked encoding.
    write!(
        s,
        "{method} {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
    )?;
    Ok(s)
}

/// An ID becomes part of the address, so it may hold nothing special.
fn check(id: &str) -> io::Result<()> {
    let fine = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    if id.is_empty() || id.starts_with('.') || !id.bytes().all(fine) {
        return Err(io::Error::other("the container has an unknown name"));
    }
    Ok(())
}

fn why(e: io::Error) -> io::Error {
    match e.kind() {
        io::ErrorKind::PermissionDenied => io::Error::other("you are not allowed to ask Docker"),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            io::Error::other("Docker is not running")
        }
        _ => e,
    }
}

/// Asks Docker to `stop` or `restart` a container, and waits for that.
pub fn manage(id: &str, verb: &str) -> io::Result<()> {
    check(id)?;
    let stream = send("POST", &format!("/containers/{id}/{verb}")).map_err(why)?;
    // It gets time to close, as long as its owner chose.
    stream.set_read_timeout(None)?;
    open(stream).map(drop)
}

/// Whether a container ended with an error, or keeps doing so.
pub fn failed(id: &str) -> bool {
    let state = || -> io::Result<serde_json::Value> {
        check(id)?;
        let mut text = String::new();
        open(ask(&format!("/containers/{id}/json"))?)?
            .take(16 << 20)
            .read_to_string(&mut text)?;
        serde_json::from_str(&text).map_err(io::Error::other)
    };
    // One that removes itself is gone by now.
    state().is_ok_and(|c| {
        let s = &c["State"];
        s["Restarting"] == true || (s["Running"] == false && s["ExitCode"] != 0)
    })
}

/// Follows the log of a container, from its last lines on. Also tells whether
/// the container has a terminal, because then the log comes in another form.
pub fn logs(id: &str, last: usize) -> io::Result<(bool, BufReader<UnixStream>)> {
    check(id)?;
    let mut about = open(ask(&format!("/containers/{id}/json")).map_err(why)?)?;
    let mut text = String::new();
    about.by_ref().take(16 << 20).read_to_string(&mut text)?;
    let about: serde_json::Value = serde_json::from_str(&text).map_err(io::Error::other)?;
    let path = format!("/containers/{id}/logs?follow=1&stdout=1&stderr=1&timestamps=1&tail={last}");
    let stream = open(ask(&path).map_err(why)?)?;
    // A quiet container can take any time for its next line.
    stream.get_ref().set_read_timeout(None)?;
    Ok((about["Config"]["Tty"].as_bool() == Some(true), stream))
}

/// What Docker's things take on the disk.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DiskUse {
    pub images: u64,
    pub containers: u64,
    /// Name and size.
    pub volumes: Vec<(String, u64)>,
    pub build_cache: u64,
}

fn get(path: &str, wait: Duration) -> io::Result<serde_json::Value> {
    let stream = ask(path)?;
    stream.set_read_timeout(Some(wait))?;
    let mut text = String::new();
    open(stream)?.take(64 << 20).read_to_string(&mut text)?;
    serde_json::from_str(&text).map_err(io::Error::other)
}

/// The folder where Docker keeps everything.
pub fn folder() -> Option<String> {
    let info = get("/info", Duration::from_secs(5)).ok()?;
    info["DockerRootDir"].as_str().map(str::to_owned)
}

/// Docker reads its folders for this, so it can take a while.
pub fn disk_use() -> Option<DiskUse> {
    get("/system/df", Duration::from_secs(120))
        .ok()
        .map(|v| parse_disk_use(&v))
}

fn parse_disk_use(v: &serde_json::Value) -> DiskUse {
    // Newer versions of Docker also have it in another form.
    let list = |old: &str, new: &str| {
        let list = v[old].as_array().or_else(|| v[new]["Items"].as_array());
        list.cloned().unwrap_or_default()
    };
    let sum = |list: Vec<serde_json::Value>, size: &str| list.iter().filter_map(|i| i[size].as_u64()).sum();
    let images = v["LayersSize"].as_u64();
    DiskUse {
        images: images
            .or_else(|| v["ImageUsage"]["TotalSize"].as_u64())
            .unwrap_or_default(),
        containers: sum(list("Containers", "ContainerUsage"), "SizeRw"),
        volumes: list("Volumes", "VolumeUsage")
            .iter()
            // -1 when Docker does not know it.
            .filter_map(|i| Some((i["Name"].as_str()?.to_owned(), i["UsageData"]["Size"].as_u64()?)))
            .filter(|(_, n)| *n > 0)
            .collect(),
        build_cache: sum(list("BuildCache", "BuildCacheUsage"), "Size"),
    }
}

/// Skips the head of an answer, or returns what Docker has against it.
fn open(stream: UnixStream) -> io::Result<BufReader<UnixStream>> {
    let mut input = BufReader::new(stream);
    let mut line = String::new();
    input.by_ref().take(8192).read_line(&mut line)?;
    // 304: it was stopped already.
    let good = matches!(line.split_whitespace().nth(1), Some("200" | "204" | "304"));
    while line.trim_end() != "" {
        line.clear();
        input.by_ref().take(8192).read_line(&mut line)?;
    }
    if good {
        return Ok(input);
    }
    let mut body = String::new();
    input.take(8192).read_to_string(&mut body)?;
    let said: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let said = said["message"].as_str().unwrap_or("Docker does not give it");
    Err(io::Error::other(said.to_owned()))
}

fn parse(answer: &str) -> Option<Found> {
    let (head, body) = answer.split_once("\r\n\r\n")?;
    if head.split_whitespace().nth(1)? != "200" {
        return None;
    }
    let list: serde_json::Value = serde_json::from_str(body).ok()?;
    let mut out = Found::default();
    for c in list.as_array()? {
        let (Some(id), Some(name)) = (c["Id"].as_str(), c["Names"][0].as_str()) else {
            continue;
        };
        out.names
            .insert(id.to_owned(), name.trim_start_matches('/').to_owned());
        let ports = c["Ports"].as_array().into_iter().flatten();
        out.published
            .insert(id.to_owned(), ports.filter_map(published).collect());
        for (name, n) in c["NetworkSettings"]["Networks"].as_object().into_iter().flatten() {
            if let Some(id) = n["NetworkID"].as_str().and_then(|id| id.get(..12)) {
                out.networks.insert(format!("br-{id}"), name.clone());
            }
        }
    }
    Some(out)
}

fn published(p: &serde_json::Value) -> Option<Published> {
    let port = |name: &str| p[name].as_u64()?.try_into().ok();
    Some(Published {
        proto: match p["Type"].as_str()? {
            "tcp" => Proto::Tcp,
            "udp" => Proto::Udp,
            _ => return None,
        },
        inside: port("PrivatePort")?,
        outside: port("PublicPort")?,
        address: p["IP"].as_str()?.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_docker_takes_on_the_disk() {
        let old = serde_json::json!({
            "LayersSize": 800,
            "Containers": [{"SizeRw": 5}, {"SizeRootFs": 9}],
            "Volumes": [
                {"Name": "shop", "UsageData": {"Size": 70}},
                {"Name": "unknown", "UsageData": {"Size": -1}},
                {"Name": "none", "UsageData": null}
            ],
            "BuildCache": [{"Size": 3}, {"Size": 4}]
        });
        let expected = DiskUse {
            images: 800,
            containers: 5,
            volumes: vec![("shop".into(), 70)],
            build_cache: 7,
        };
        assert_eq!(parse_disk_use(&old), expected);
        let new = serde_json::json!({
            "ImageUsage": {"TotalSize": 800},
            "ContainerUsage": {"Items": old["Containers"]},
            "VolumeUsage": {"Items": old["Volumes"]},
            "BuildCacheUsage": {"Items": old["BuildCache"]}
        });
        assert_eq!(parse_disk_use(&new), expected);
        assert_eq!(parse_disk_use(&serde_json::Value::Null), DiskUse::default());
    }

    #[test]
    fn parses_names_and_rejects_errors() {
        let body = r#"[{"Id":"ab","Names":["/db-1"],
            "Ports":[{"PrivatePort":5432,"Type":"tcp"},
                {"IP":"127.0.0.1","PrivatePort":5432,"PublicPort":5433,"Type":"tcp"}],
            "NetworkSettings":{"Networks":{"shop_default":{"NetworkID":"0123456789abcdef"}}}}]"#;
        let found = parse(&format!("HTTP/1.0 200 OK\r\nA: b\r\n\r\n{body}")).unwrap();
        assert_eq!(found.names["ab"], "db-1");
        assert_eq!(found.networks["br-0123456789ab"], "shop_default");
        let port = &found.published["ab"];
        assert_eq!((port.len(), port[0].inside, port[0].outside), (1, 5432, 5433));
        assert!(parse("HTTP/1.0 500 Oops\r\n\r\n[]").is_none());
    }
}
