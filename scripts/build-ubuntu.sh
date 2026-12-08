#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

if ! command -v cargo >/dev/null; then
  echo "cargo not found. Install Rust from https://rustup.rs, then open a new terminal." >&2
  exit 1
fi

sudo apt-get update
sudo apt-get install -y build-essential pkg-config libxkbcommon-dev libwayland-dev libvulkan1 mesa-vulkan-drivers

cargo build --release --locked
install -Dm755 target/release/ai-usage "$HOME/.local/bin/ai-usage"

echo "Installed $HOME/.local/bin/ai-usage. Run: ai-usage"
