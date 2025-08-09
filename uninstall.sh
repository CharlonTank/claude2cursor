#!/bin/bash
set -euo pipefail

BIN=/usr/local/bin/claude2cursor
if [ -f "$BIN" ]; then
  rm -f "$BIN"
  echo "Removed $BIN"
else
  echo "$BIN not found"
fi
