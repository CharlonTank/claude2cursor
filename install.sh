#!/bin/bash
set -euo pipefail

# Build the project in release mode
cargo build --release

# Install to /usr/local/bin (typical on macOS/Linux)
BIN=claude2cursor
SRC=target/release/$BIN
DST=/usr/local/bin/$BIN

cp "$SRC" "$DST"
chmod +x "$DST"

echo "$BIN has been installed to $DST"
"$DST" --version || true
