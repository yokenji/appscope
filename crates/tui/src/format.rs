//! Short, fixed-width friendly texts for numbers.

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 999.5 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 99.95 {
        format!("{value:.0}{}", UNITS[unit])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

/// Like `bytes`, but quiet when nothing happens.
pub fn rate(n: u64) -> String {
    if n == 0 { "·".into() } else { bytes(n) }
}

pub fn percent(p: f64) -> String {
    if p >= 99.95 {
        "100%".into()
    } else {
        format!("{p:.1}%")
    }
}

pub fn duration(secs: u64) -> String {
    let (d, h, m, s) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) => format!("{m}m {s:02}s"),
        (0, _, _) => format!("{h}h {m:02}m"),
        _ => format!("{d}d {h}h"),
    }
}

/// Well-known names, because `443` says little to most people.
pub fn port_name(port: u16) -> &'static str {
    match port {
        22 => "ssh",
        25 | 465 | 587 => "mail",
        53 => "dns",
        67 | 68 => "dhcp",
        80 => "http",
        123 => "ntp",
        143 | 993 => "imap",
        443 => "https",
        445 => "smb",
        631 => "ipp",
        853 => "dns-tls",
        1883 => "mqtt",
        1900 => "ssdp",
        3306 => "mysql",
        3478 => "stun",
        5353 => "mdns",
        5432 => "postgres",
        6379 => "redis",
        8080 => "http-alt",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_stay_short() {
        for (n, want) in [
            (0, "0B"),
            (999, "999B"),
            (1000, "1.0K"),
            (4_400_000_000, "4.1G"),
            (1 << 40, "1.0T"),
        ] {
            assert_eq!(bytes(n), want);
        }
        assert!((0..60).all(|i| bytes(1 << i).len() <= 5 && bytes((1 << i) - 1).len() <= 5));
        assert_eq!(percent(99.99), "100%");
        assert_eq!(
            [duration(59), duration(3661), duration(90_000)],
            ["59s", "1h 01m", "1d 1h"]
        );
    }
}
