//! Looks up container names, networks and open ports through Docker's local socket.

use std::collections::HashMap;
use std::io::{Read, Write};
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
    let mut s = UnixStream::connect(SOCKET).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    // HTTP/1.0 keeps the answer free of chunked encoding.
    s.write_all(b"GET /containers/json HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .ok()?;
    let mut answer = String::new();
    s.take(16 << 20).read_to_string(&mut answer).ok()?;
    parse(&answer)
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
