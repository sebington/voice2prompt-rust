#!/bin/bash
# voice2prompt — launcher
set -e

cd "$(dirname "$0")"

BIN="target/release/v2p"

# Build if missing or older than the sources
if [ ! -f "$BIN" ] || [ -n "$(find src Cargo.toml Cargo.lock -newer "$BIN" -print -quit)" ]; then
    command -v cargo >/dev/null || . "$HOME/.cargo/env" 2>/dev/null || true
    if command -v cargo >/dev/null; then
        echo "Building…"
        cargo build --release
    elif [ -f "$BIN" ]; then
        echo "Warning: sources are newer than $BIN, but cargo is not installed - running the old build." >&2
    else
        echo "Error: $BIN is missing and cargo is not installed. See README.md, Requirements." >&2
        exit 1
    fi
fi

# The executable bit can get lost when the folder is copied
[ -x "$BIN" ] || chmod +x "$BIN"

# Stop stale instances, wherever they were started from. A root listener
# (sudo mode) can't be signalled from here, so ask it to quit over UDP.
pkill -u "$(id -u)" -x v2p || true
for _ in $(seq 20); do
    pgrep -x v2p >/dev/null || break
    { printf QUIT > /dev/udp/127.0.0.1/5006; } 2>/dev/null || true
    sleep 0.1
done

exec "$BIN" run "$@"
