#!/bin/sh
# Installs AppScope and starts its service. Run it with sudo from your own
# account, after build.sh. Safe to run again to update.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
bin="$root/target/release"
helper="$root/target/x86_64-unknown-linux-musl/helper/appscope-helper"

if [ "$(id -u)" -ne 0 ]; then
    echo "Run this with sudo: sudo $0" >&2
    exit 1
fi
uid=${SUDO_UID:-}
case $uid in
'' | 0 | *[!0-9]*)
    echo "Use sudo from your own account, so the service knows who may use it." >&2
    exit 1
    ;;
esac
for f in "$bin/appscope" "$bin/appscoped" "$helper"; do
    if [ ! -x "$f" ]; then
        echo "$f is missing. First run, without sudo: $root/packaging/build.sh" >&2
        exit 1
    fi
done

install -m 0755 "$bin/appscope" /usr/local/bin/appscope
install -m 0755 "$bin/appscoped" /usr/local/bin/appscoped
# Not for this PC: appscope sends it along to a server.
install -D -m 0644 "$helper" /usr/local/lib/appscope/appscope-helper-x86_64
install -D -m 0644 "$root/README.md" /usr/local/share/doc/appscope/README.md
unit=$(mktemp)
trap 'rm -f "$unit"' EXIT
sed "s/@UID@/$uid/" "$root/packaging/appscoped.service" >"$unit"
install -m 0644 "$unit" /etc/systemd/system/appscoped.service

# Off until it is turned on in appscope.
install -D -m 0644 "$root/packaging/appscope-alerts.service" /etc/systemd/user/appscope-alerts.service

systemctl daemon-reload
systemctl --user --machine="$uid@.host" daemon-reload 2>/dev/null || true
# Only when alerts are on: continue with the new version.
systemctl --user --machine="$uid@.host" try-restart appscope-alerts.service 2>/dev/null || true
systemctl enable --quiet appscoped.service
systemctl restart appscoped.service
sleep 2
if ! systemctl is-active --quiet appscoped.service; then
    echo "The service did not start. Its messages:" >&2
    journalctl -u appscoped.service -n 20 --no-pager >&2
    exit 1
fi
echo "Installed. Start it with: appscope"
