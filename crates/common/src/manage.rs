//! Stopping and restarting on a server.

use serde::{Deserialize, Serialize};

use crate::Unit;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub unit: Unit,
    /// Whose service it is, for `Unit::User`.
    pub uid: u32,
    pub restart: bool,
}

/// Whether a service carries connections or logins: without it, nobody may be
/// able to get into the server any more to start it again.
pub fn keeps_reachable(service: &str) -> bool {
    let name = service.strip_suffix(".service").unwrap_or(service);
    let name = name.split('@').next().unwrap_or(name);
    [
        "ssh",
        "sshd",
        "dropbear",
        "NetworkManager",
        "systemd-networkd",
        "networking",
        "network",
        "connman",
        "dhcpcd",
        "dhclient",
        "iwd",
        "wpa_supplicant",
        "tailscaled",
        "zerotier-one",
        "netbird",
        "cloudflared",
        "wg-quick",
        "openvpn",
        "openvpn-client",
        "openvpn-server",
        "strongswan",
        "strongswan-starter",
        "ipsec",
        "dbus",
        "dbus-broker",
        "systemd-logind",
        "user",
    ]
    .contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_way_in_open() {
        for name in [
            "ssh.service",
            "sshd@1-10.0.0.1:22.service",
            "wg-quick@wg0.service",
            "user@0.service",
        ] {
            assert!(keeps_reachable(name), "{name}");
        }
        for name in [
            "nginx.service",
            "postgresql@16-main.service",
            "sshguard.service",
            "docker.service",
        ] {
            assert!(!keeps_reachable(name), "{name}");
        }
    }
}
