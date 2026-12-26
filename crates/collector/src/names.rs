//! The names behind addresses, as the apps themselves asked for them. That is
//! better than looking up an address, which gives the name of a machine in some
//! data centre. `systemd-resolved` remembers them for a few minutes, and only
//! tells root, because they show what everybody on the computer looked up. So
//! only the names of the addresses that were asked for go any further.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::Value;

const SOCKET: &str = "/run/systemd/resolve/io.systemd.Resolve.Monitor";
const ASK: &[u8] = b"{\"method\":\"io.systemd.Resolve.Monitor.DumpCache\",\"parameters\":{}}\0";
const PATIENCE: Duration = Duration::from_secs(2);
const MAX_ANSWER: u64 = 32 << 20;
/// One address can belong to many sites.
const MAX_NAMES: usize = 20;

// The numbers of DNS record types.
const A: u64 = 1;
const CNAME: u64 = 5;
const AAAA: u64 = 28;

/// Nothing for addresses without a known name, or when there is no such list.
pub fn recent(addresses: &[IpAddr]) -> Vec<(IpAddr, Vec<String>)> {
    let Some(answer) = read() else {
        return Vec::new();
    };
    find(&answer, addresses)
}

fn read() -> Option<Value> {
    let mut stream = UnixStream::connect(SOCKET).ok()?;
    stream.set_read_timeout(Some(PATIENCE)).ok()?;
    stream.set_write_timeout(Some(PATIENCE)).ok()?;
    stream.write_all(ASK).ok()?;
    let mut text = Vec::new();
    BufReader::new(stream.take(MAX_ANSWER))
        .read_until(0, &mut text)
        .ok()?;
    serde_json::from_slice(text.strip_suffix(&[0])?).ok()
}

fn find(answer: &Value, addresses: &[IpAddr]) -> Vec<(IpAddr, Vec<String>)> {
    let mut owners: HashMap<IpAddr, BTreeSet<&str>> = HashMap::new();
    // From a name to the ones that point to it.
    let mut aliases: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let scopes = answer["parameters"]["dump"].as_array().into_iter().flatten();
    let entries = scopes.filter_map(|s| s["cache"].as_array()).flatten();
    let records = entries.filter_map(|e| e["rrs"].as_array()).flatten();
    for record in records.map(|r| &r["rr"]) {
        let Some(name) = record["key"]["name"].as_str() else {
            continue;
        };
        match record["key"]["type"].as_u64() {
            Some(A | AAAA) => {
                if let Some(address) = address(&record["address"]) {
                    owners.entry(address).or_default().insert(name);
                }
            }
            Some(CNAME) => {
                if let Some(to) = record["name"].as_str() {
                    aliases.entry(to).or_default().insert(name);
                }
            }
            _ => {}
        }
    }
    let known = |a: &IpAddr| {
        let mut names = BTreeSet::new();
        let mut seen = HashSet::new();
        let mut open: Vec<&str> = owners.get(a)?.iter().copied().collect();
        while let Some(name) = open.pop() {
            if !seen.insert(name) {
                continue;
            }
            match aliases.get(name) {
                // The app asked for the first name of the chain.
                Some(earlier) => open.extend(earlier),
                None => {
                    names.insert(name.trim_end_matches('.').to_owned());
                }
            }
        }
        names.retain(|n| !n.is_empty() && !n.contains(char::is_control));
        let names: Vec<String> = names.into_iter().take(MAX_NAMES).collect();
        (!names.is_empty()).then_some((*a, names))
    };
    addresses.iter().filter_map(known).collect()
}

fn address(bytes: &Value) -> Option<IpAddr> {
    let bytes: Option<Vec<u8>> = bytes
        .as_array()?
        .iter()
        .map(|b| u8::try_from(b.as_u64()?).ok())
        .collect();
    let bytes = bytes?;
    if let Ok(four) = <[u8; 4]>::try_from(bytes.as_slice()) {
        return Some(Ipv4Addr::from(four).into());
    }
    let sixteen = <[u8; 16]>::try_from(bytes.as_slice()).ok()?;
    Some(Ipv6Addr::from(sixteen).into())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn follows_a_name_back_to_what_was_asked() {
        let rr = |name: &str, kind: u64, more: Value| {
            let mut rr = json!({"key": {"class": 1, "type": kind, "name": name}});
            rr.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            json!({"key": rr["key"], "rrs": [{"rr": rr, "raw": ""}], "until": 1})
        };
        let ip = |a: [u8; 4]| json!({"address": a});
        let to = |n: &str| json!({"name": n});
        let answer = json!({"parameters": {"dump": [
            {"protocol": "dns", "cache": [
                rr("github.com", A, ip([140, 82, 121, 4])),
                rr("d1.cdn.example", A, ip([3, 120, 45, 17])),
                rr("edge.example", CNAME, to("d1.cdn.example")),
                rr("chat.example", CNAME, to("edge.example")),
                rr("shop.example", CNAME, to("edge.example")),
                // Going round in circles must end.
                rr("a.example", CNAME, to("b.example")),
                rr("b.example", CNAME, to("a.example")),
                rr("a.example", A, ip([9, 9, 9, 9])),
                {"key": {"type": 1, "name": "gone.example"}, "type": "nxdomain", "until": 1},
            ]},
            {"protocol": "mdns", "cache": [
                rr("printer.local", AAAA, json!({"address": [0xfe, 0x80, 0,0,0,0,0,0,0,0,0,0,0,0,0,1]})),
            ]},
        ]}});
        let ask: Vec<IpAddr> = ["140.82.121.4", "3.120.45.17", "9.9.9.9", "fe80::1", "1.2.3.4"]
            .map(|a| a.parse().unwrap())
            .into();
        let found: Vec<(String, String)> = find(&answer, &ask)
            .into_iter()
            .map(|(a, n)| (a.to_string(), n.join(" ")))
            .collect();
        let text: Vec<(&str, &str)> = found.iter().map(|(a, n)| (a.as_str(), n.as_str())).collect();
        assert_eq!(
            text,
            [
                ("140.82.121.4", "github.com"),
                ("3.120.45.17", "chat.example shop.example"),
                ("fe80::1", "printer.local"),
            ]
        );
        assert!(find(&json!({"error": "no"}), &ask).is_empty());
    }
}
