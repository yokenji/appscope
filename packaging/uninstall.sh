#!/bin/sh
# Removes AppScope. Keeps the saved history unless --purge is given.
set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "Run this with sudo: sudo $0 [--purge]" >&2
    exit 1
fi
systemctl disable --now appscoped.service 2>/dev/null || true
if [ -n "${SUDO_UID:-}" ]; then
    systemctl --user --machine="$SUDO_UID@.host" disable --now appscope-alerts.service 2>/dev/null || true
fi
rm -f /etc/systemd/user/appscope-alerts.service
rm -f /etc/systemd/system/appscoped.service /usr/local/bin/appscope /usr/local/bin/appscoped
rm -f /usr/local/share/doc/appscope/README.md /usr/local/lib/appscope/appscope-helper-x86_64
rmdir /usr/local/lib/appscope 2>/dev/null || true
rmdir /usr/local/share/doc/appscope 2>/dev/null || true
systemctl daemon-reload
if [ "${1:-}" = --purge ]; then
    rm -rf /var/lib/appscope
    echo "Removed, including the history."
else
    echo "Removed. The history is still in /var/lib/appscope (use --purge to delete it)."
fi
