#!/bin/sh
# Builds everything that install.sh needs. Run it without sudo.
set -eu

cd "$(dirname "$0")/.."
target=x86_64-unknown-linux-musl
if ! rustup target list --installed | grep -qx "$target"; then
    echo "The helper for servers needs one more part of Rust. First run:" >&2
    echo "  rustup target add $target" >&2
    exit 1
fi
cargo build --release
# One file that runs on any Linux server, whatever is installed there.
cargo build --profile helper --package appscope-helper --target "$target"
echo "Built. Install it with: sudo $PWD/packaging/install.sh"
