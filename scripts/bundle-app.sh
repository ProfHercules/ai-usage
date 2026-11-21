#!/usr/bin/env bash
set -euo pipefail

INSTALL=0
RESTART=0
for arg in "$@"; do
  case "$arg" in
    --install)
      INSTALL=1
      ;;
    --restart|--reopen)
      RESTART=1
      ;;
    -h|--help)
      echo "Usage: $0 [--install] [--restart|--reopen]"
      echo "  --install            Install AI Usage.app into /Applications and ad-hoc codesign it"
      echo "  --restart, --reopen  Quit the running app (if open) before replacing it and reopen after"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      echo "Usage: $0 [--install] [--restart|--reopen]" >&2
      exit 1
      ;;
  esac
done

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="AI Usage"
BUNDLE_DIR="$ROOT_DIR/target/release/${APP_NAME}.app"
CONTENTS_DIR="$BUNDLE_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"
TMP_PNG="$ROOT_DIR/target/AppIcon-512.png"
SVG_PATH="$ROOT_DIR/assets/app-icon.svg"
BIN_PATH="$ROOT_DIR/target/release/ai-usage"

find_running_pids() {
  local target_bin="$1"
  local pid args
  while read -r pid args; do
    if [[ "$args" == "$target_bin" || "$args" == "$target_bin "* ]]; then
      echo "$pid"
    fi
  done < <(ps -axo pid=,args=)
}

detect_tray_flag() {
  local target_bin="$1"
  local pid args
  while read -r pid args; do
    if [[ "$args" == "$target_bin "* ]]; then
      case " $args " in
        *" --tray "*|*" --menu-bar "*)
          return 0
          ;;
      esac
    fi
  done < <(ps -axo pid=,args=)
  return 1
}

stop_running_app() {
  local target_app="$1"
  local target_bin="${target_app}/Contents/MacOS/ai-usage"
  local pids
  pids="$(find_running_pids "$target_bin")"
  if [[ -z "$pids" ]]; then
    return 0
  fi

  echo "Stopping running ${APP_NAME}..."
  osascript -e "tell application \"${target_app}\" to quit" >/dev/null 2>&1 || true

  local i
  for ((i = 0; i < 30; i++)); do
    pids="$(find_running_pids "$target_bin")"
    if [[ -z "$pids" ]]; then
      return 0
    fi
    sleep 0.1
  done

  while read -r pid; do
    [[ -n "$pid" ]] && kill -TERM "$pid" 2>/dev/null || true
  done <<< "$pids"

  for ((i = 0; i < 20; i++)); do
    pids="$(find_running_pids "$target_bin")"
    if [[ -z "$pids" ]]; then
      return 0
    fi
    sleep 0.1
  done

  while read -r pid; do
    [[ -n "$pid" ]] && kill -KILL "$pid" 2>/dev/null || true
  done <<< "$pids"
  sleep 0.2
}

if [[ ! -f "$BIN_PATH" ]]; then
  echo "Building release binary..."
  (cd "$ROOT_DIR" && cargo build --release --offline)
fi

TARGET_APP="$BUNDLE_DIR"
if [[ "$INSTALL" -eq 1 ]]; then
  TARGET_APP="/Applications/${APP_NAME}.app"
fi

RELAUNCH_TRAY=0
if [[ "$RESTART" -eq 1 ]]; then
  if detect_tray_flag "${TARGET_APP}/Contents/MacOS/ai-usage"; then
    RELAUNCH_TRAY=1
  fi
  stop_running_app "$TARGET_APP"
fi

rm -rf "$BUNDLE_DIR" "$TMP_PNG"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"

cp "$BIN_PATH" "$MACOS_DIR/ai-usage"
chmod +x "$MACOS_DIR/ai-usage"

/opt/homebrew/bin/rsvg-convert -w 512 -h 512 "$SVG_PATH" -o "$TMP_PNG"
/usr/bin/sips -s format icns "$TMP_PNG" --out "$RESOURCES_DIR/AppIcon.icns" >/dev/null
rm -f "$TMP_PNG"

cat > "$CONTENTS_DIR/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>ai-usage</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>com.local.ai-usage</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>AI Usage</string>
    <key>CFBundleDisplayName</key>
    <string>AI Usage</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.2.0</string>
    <key>CFBundleVersion</key>
    <string>2</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
PLIST

echo "Created bundle: $BUNDLE_DIR"

if [[ "$INSTALL" -eq 1 ]]; then
  INSTALL_DIR="/Applications/${APP_NAME}.app"
  echo "Installing to $INSTALL_DIR..."
  rm -rf "$INSTALL_DIR"
  cp -R "$BUNDLE_DIR" "$INSTALL_DIR"
  codesign --force --deep --sign - "$INSTALL_DIR"
  echo "Installed and ad-hoc signed: $INSTALL_DIR"
fi

if [[ "$RESTART" -eq 1 ]]; then
  echo "Opening $TARGET_APP..."
  if [[ "$RELAUNCH_TRAY" -eq 1 ]]; then
    open "$TARGET_APP" --args --tray
  else
    open "$TARGET_APP"
  fi
fi
