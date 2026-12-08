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

icon="$HOME/.local/share/icons/hicolor/scalable/apps/ai-usage.svg"
install -Dm644 assets/app-icon.svg "$icon"
mkdir -p "$HOME/.local/share/applications"
cat > "$HOME/.local/share/applications/ai-usage.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=AI Usage
Comment=Local AI usage tracker
Exec="$HOME/.local/bin/ai-usage"
Icon=$icon
Terminal=false
Categories=Utility;
EOF

echo "Installed $HOME/.local/bin/ai-usage. Open AI Usage from the app launcher, or run: ai-usage"
