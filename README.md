# ai-usage

Standalone, native GPU-rendered local AI usage tracker (**Cost & Tokens**) built in Rust with [Rune](https://github.com/anomalyco/rune), ported from [T3 Code](https://github.com/pingdotgg/t3code)'s usage meter.

100% passive local log/database scanning — no OAuth/keychain reads, no CLI subprocess spawning, and no subscription Limits polling.

## Install

AI Usage has no downloads. You build it from this repository, so you can read the code before it runs. The first build takes a few minutes.

The menu bar tray and popover are macOS only. On Windows and Ubuntu, AI Usage runs as a regular window.

### Let your agent install it

Paste this prompt into a coding agent, such as Claude Code or Codex, on the computer where you want AI Usage:

```text
Install AI Usage from https://github.com/ProfHercules/ai-usage for my user account.

1. Clone the repository into my home directory. Do not build or run anything from it yet.
2. Read AGENTS.md in the clone. Follow its "Install AI Usage for a user" section.
3. Review the code as that section says. Tell me what you found, then stop and wait for my answer.
4. After I say that I am happy, install the prerequisites, run the build script for my operating system, and check that the app starts.
5. Tell me where the app is, how to open it, and how to update it.
```

The agent reviews the code and asks you before it builds or installs anything.

### Install it yourself

#### Windows

Run all commands in PowerShell.

1. If `git --version` does not work, install Git. Then open a new PowerShell window.

	```powershell
	winget install --id Git.Git -e
	```

2. Download `rustup-init.exe` from <https://rustup.rs> and run it. If the installer says that the Visual Studio C++ Build Tools are missing, accept the option that installs them. That download is several GB. At the menu, select the default installation.
3. Open a new PowerShell window, so that it finds `cargo`. Then clone the repository and run the build script:

	```powershell
	git clone https://github.com/ProfHercules/ai-usage.git "$env:USERPROFILE\ai-usage"
	cd "$env:USERPROFILE\ai-usage"
	powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1
	```

The script installs `ai-usage.exe` to `%LOCALAPPDATA%\Programs\AI Usage` and adds **AI Usage** to the Start menu. To keep the app close, right-click **AI Usage** in the Start menu and pin it to Start or to the taskbar.

If you skipped the Build Tools in step 2, the build fails with a linker error. Install them with this command, which asks for administrator rights:

```powershell
winget install Microsoft.VisualStudio.2022.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
```

#### Ubuntu

1. Install Git, curl, and Rust. Then open a new terminal, so that it finds `cargo`.

	```bash
	sudo apt-get install -y git curl
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
	```

2. Clone the repository and run the build script:

	```bash
	git clone https://github.com/ProfHercules/ai-usage.git ~/ai-usage
	cd ~/ai-usage
	./scripts/build-ubuntu.sh
	```

The script installs the build packages with `sudo apt-get`. It installs the binary to `~/.local/bin/ai-usage` and adds **AI Usage** to the app launcher. If the launcher does not show **AI Usage**, log out and log in again.

#### macOS

The build script expects Homebrew at `/opt/homebrew`, which is the Homebrew location on Apple Silicon.

1. Install the Xcode Command Line Tools, [Homebrew](https://brew.sh), `librsvg`, and Rust. Then open a new terminal, so that it finds `cargo`.

	```bash
	xcode-select --install
	/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
	brew install librsvg
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
	```

2. Clone the repository and run the build script:

	```bash
	git clone https://github.com/ProfHercules/ai-usage.git ~/ai-usage
	cd ~/ai-usage
	./scripts/build-macos.sh
	```

The script installs `AI Usage.app` to `/Applications` and ad-hoc signs it. `librsvg` renders the app icon. Open **AI Usage** from Launchpad or Spotlight. To keep the app in the Dock, right-click its Dock icon, then select **Options** and **Keep in Dock**.

## Update

1. Close AI Usage.
2. In the clone, download the new commits and read them:

	```bash
	git fetch
	git log -p HEAD..origin/main
	```

3. Apply the new commits:

	```bash
	git pull --ff-only
	```

4. Run the build script for your platform again.

The script replaces the installed app. Your settings and the usage cache in `~/.ai-usage` stay.

## Uninstall

Delete the files that the build script installed:

- **Windows.** `%LOCALAPPDATA%\Programs\AI Usage` and `%APPDATA%\Microsoft\Windows\Start Menu\Programs\AI Usage.lnk`.
- **Ubuntu.** `~/.local/bin/ai-usage`, `~/.local/share/applications/ai-usage.desktop`, and `~/.local/share/icons/hicolor/scalable/apps/ai-usage.svg`.
- **macOS.** `/Applications/AI Usage.app`.

Then delete the clone. To remove your settings and the usage cache too, delete `~/.ai-usage`.

## Features

- **Native macOS Menu Bar Tray & Apple HIG Frosted Glass Popover**:
  - Lives in the macOS Menu Bar with a monochrome template icon and live tabular-digit readout (`Match app filters` by default so the menu bar mirrors the active hero number, or `Today's spend`, `Today's tokens`, or `Icon only`).
  - **Left-click** expands a frosted glass **Usage Summary Popover** (`NSGlassEffectView` on macOS 26+ / behind-window vibrancy on macOS 15 with concentric continuous corners, automatic Light/Dark & Increase Contrast adaptation, and WCAG AA/AAA verified contrast) anchored directly underneath the menu bar icon (without opening or activating the full desktop app): shows active window + Today totals, interactive multi-provider smooth trend graph with hover tooltip, quick `Cost`/`Tokens`, Time Range (`24h`/`7d`/`30d`/`90d`/`All`), and `Daily`/`Cumulative` switches, proportional provider breakdown, a `⋯` menu, and a **Show Full App (`⌘O`)** action.
  - **Right-click** (or Control-click) opens a native macOS menu with filtered Today & active-window totals, top providers, **Show Full App**, **Auto-Refresh**, quick Metric / Time Range / Menu Bar Display switchers, and **Menu Bar Only (Hide Dock Icon)** mode.
  - **Smart Background Refresh**: keeps the top bar and popover continuously up to date via a persistent, low-overhead background scanner (`Every 30s` by default; configurable to `Off`, `15s`, `30s`, `1m`, or `5m`). Reuses the warm in-memory SQLite checkpoint index so idle ticks do near-zero work, automatically rolls over hourly/midnight boundaries, and incrementally refreshes on popover open.
  - Closing the full window (`⌘W` or red close button) hides to the Menu Bar while background refresh stays active; `⌘Q` or **Quit AI Usage** exits cleanly.
  - Launch quietly into the Menu Bar with `--tray` (or `--menu-bar`).
- **Persistent Window & UI State**:
  - Automatically restores your window position, size, and maximized state across launches (safely clamped onto connected displays if a monitor was disconnected).
  - Persists theme, UI zoom scale, metric (`Cost`/`Tokens`), chart mode (**Periodic** / **Cumulative**), time window (including custom date bounds), breakdown tab (`Model`/`Project`/`Time`), multi-selected projects, hidden providers, custom model prices/aliases, Auto-Refresh cadence, and Menu Bar preferences in `~/.ai-usage/settings.json`.
- **Passive Local Scanning** across 7 local AI coding tool stores:
  - **Claude Code** (`~/.claude/projects/**/*.jsonl[.zst]` or `$CLAUDE_CONFIG_DIR`)
  - **Codex** (`~/.codex/{sessions,archived_sessions}/**/*.jsonl[.zst]` or `$CODEX_HOME`)
  - **Antigravity** (`~/.gemini/antigravity*`, `~/.config/antigravity`, `~/.t3/userdata/providers/antigravity/*/antigravity-acp` SQLite `*.db` zero-copy protobuf metadata or `$ANTIGRAVITY_DATA_DIR`)
  - **OpenCode** (`~/.local/share/opencode/opencode*.db` + legacy `storage/message/**/*.json` or `$OPENCODE_DATA_DIR`)
  - **Grok Build** (`~/.grok/sessions/**/updates.jsonl` or `$GROK_HOME`)
  - **Pi** (`~/.pi/agent/sessions/**/*.jsonl` or `$PI_CODING_AGENT_SESSION_DIR` / `$PI_CODING_AGENT_DIR`)
  - **Muse Code** (`~/.local/share/muse/sessions/**/session.jsonl` or `$MUSE_HOME`)
- **Fast Multi-Core & Incremental Streaming**:
  - Persists parsed file/DB checkpoints in a SQLite WAL cache (`~/.ai-usage/usage-cache.db`, schema v3) with unlimited default retention (`retention_days: null`).
  - Hydrates cached records immediately at startup, then runs a multi-core `std::thread::scope` worker pool newest-first while streaming live incremental snapshots (`~150ms` cadence) and showing a `2px` header progress/shimmer bar during scans and window rebuilds.
- **Extended & Custom Time Ranges**:
  - Preset ranges: `24h`, `7d`, `30d`, `90d`, `6m`, `1y`, `All`, and `Custom` (`YYYY-MM-DD` start/end dialog with quick presets: *This month*, *Last month*, *YTD*, *Last 6m*, *Last year*, *All time*).
  - Automatically adapts trend chart and breakdown resolution between **Hour**, **Day**, **Week**, and **Month**.
- **Multi-Select Project Filtering**:
  - Extracts workspace/cwd paths across all 7 providers, disambiguates duplicate folder names (`parent/name`), and groups records into `Breakdown → Project`.
  - Filter by one or multiple related repositories using the searchable **Project Picker** popover (checkboxes, live search, `Select N` bulk include, `Only` solo button, and quick `×` clear) or by clicking rows in the **Project** breakdown table.
- **Live UI Scaling & Custom App Icon**:
  - Launches at `1320×920` (or your last saved geometry) with `115%` default scale (`ui_scale: 1.15`) and supports live scaling (`85%`–`160%`) via `Cmd+=` / `Cmd+-` / `Cmd+0` or the Appearance menu (`100%`, `115%`, `125%`, `140%`).
  - Registers a custom Iris Dark squircle Dock icon at startup via `rune::set_app_icon` and includes `./scripts/bundle-app.sh` to package and install `AI Usage.app`.
- **Accurate Cost & Cache Pricing**:
  - Fetches and caches LiteLLM's `model_prices_and_context_window.json` locally for 24h (`~/.ai-usage/usage-model-rates.json`) with built-in offline fallback rates.
  - Handles context-window tiers (`_above_Xk_tokens`), speed tiers (`standard`, `fast`, `ultrafast`), 5m vs 1h cache writes, and cache savings calculations.
  - Supports persistent **custom per-million USD overrides** and **model aliases** (`Local → Custom model prices…`, saved in `~/.ai-usage/settings.json`).

## Running

```bash
# Launch with your real local AI logs
cargo run --release

# Or run the built binary directly
./target/release/ai-usage

# Start quietly in the macOS Menu Bar without opening a window
./target/release/ai-usage --tray

# Build a standalone macOS .app bundle with AppIcon.icns
./scripts/bundle-app.sh
open "target/release/AI Usage.app"

# Build, install to /Applications/AI Usage.app, and ad-hoc codesign
./scripts/bundle-app.sh --install

# Install and restart/reopen AI Usage.app cleanly
./scripts/bundle-app.sh --install --restart
```

### Keyboard Shortcuts

- `C` — Switch to **Cost** view
- `T` — Switch to **Tokens** view
- `1`–`7` — Switch time preset (`24h` / `7d` / `30d` / `90d` / `6m` / `1y` / `All`)
- `Cmd+=` / `Cmd+-` / `Cmd+0` — Zoom UI in / out / reset (`115%`)
- `R` or `Cmd+R` — Rescan local logs
- `Cmd+W` — Hide window to Menu Bar
- `Cmd+Q` — Quit AI Usage
- `Esc` — Close open menu, popover, or dialog

### Demo Scenes (Headless Snapshots / Preview)

```bash
./target/release/ai-usage --scene demo
./target/release/ai-usage --scene demo-cost
./target/release/ai-usage --scene demo-projects
./target/release/ai-usage --scene demo-project-filtered
./target/release/ai-usage --scene demo-project-picker
./target/release/ai-usage --scene demo-rebuilding
./target/release/ai-usage --scene demo-custom-range
./target/release/ai-usage --scene demo-scanning
./target/release/ai-usage --scene demo-6m
./target/release/ai-usage --scene demo-model
./target/release/ai-usage --scene demo-light

# Menu Bar Popover Demo Scenes
./target/release/ai-usage --window popover --scene demo-cost
./target/release/ai-usage --window popover --scene demo-hover
./target/release/ai-usage --window popover --scene demo-24h
./target/release/ai-usage --window popover --scene demo-menu
./target/release/ai-usage --window popover --scene demo-light
./target/release/ai-usage --window popover --scene demo-contrast
./target/release/ai-usage --window popover --scene demo-light-contrast
```

## License & Attribution

MIT License — see [LICENSE](LICENSE).

Portions of the local usage scanning logic, pricing heuristics, provider icons, and UI design are ported from [T3 Code](https://github.com/pingdotgg/t3code) (`Copyright (c) 2026 T3 Tools Inc.`, MIT). UI built with [Rune](https://github.com/anomalyco/rune) (`MIT`).
