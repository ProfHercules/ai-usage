#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

if ! command -v cargo >/dev/null; then
  echo "cargo not found. Install Rust from https://rustup.rs, then open a new terminal." >&2
  exit 1
fi
# shortcut: bundle-app.sh reads rsvg-convert from the Apple Silicon Homebrew path, so an Intel Mac needs that path changed there.
if [[ ! -x /opt/homebrew/bin/rsvg-convert ]]; then
  echo "rsvg-convert not found. Run: brew install librsvg" >&2
  exit 1
fi

cargo build --release --locked
./scripts/bundle-app.sh --install

echo "Open AI Usage from /Applications."
