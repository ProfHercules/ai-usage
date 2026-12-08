# ai-usage

AI Usage is a desktop app that shows how many tokens your local AI coding tools used and what those tokens cost. The app is written in Rust with [Rune](https://github.com/anomalyco/rune). Its usage scanner is ported from the usage meter of [T3 Code](https://github.com/pingdotgg/t3code).

The app reads the logs that those tools already write on your computer. It reads no keychain and no OAuth token, and it starts no other programs. Its only network request downloads the LiteLLM price list.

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

- **Seven tools.** AI Usage reads the usage that Claude Code, Codex, Antigravity, OpenCode, Grok Build, Pi, and Muse Code record on your computer.
- **Cost and tokens.** The main window shows a total, a trend chart, and a breakdown by model, project, or time. You can switch between cost and tokens.
- **Time ranges.** Select `24h`, `7d`, `30d`, `90d`, `6m`, `1y`, `All`, or a custom range of dates. The chart changes its resolution between hour, day, week, and month to fit the range.
- **Filters.** Filter by one or more projects, and hide providers. The app groups a session under the Git repository that contains the session's folder, so a worktree counts toward its repository.
- **Charts.** Show the trend as lines or bars, stacked or unstacked, per period or cumulative.
- **Prices.** The app downloads the LiteLLM price list and keeps the copy for 6 hours. Without a network, the app uses built-in prices. You can set a custom price or an alias for a model.
- **Fast scans.** The app caches the records that it parsed, so a later scan reads only the files that changed. Results appear while a scan runs.
- **Saved state.** The app restores the window position, the filters, and the settings when you open it again.
- **macOS menu bar.** A menu bar item shows a live readout. A left-click opens a popover with a summary and a chart. A right-click opens a menu. The app refreshes in the background every 30 seconds by default. When you close the main window, the app stays in the menu bar.

### Where the app reads usage

All paths are under your home directory. An environment variable replaces the default location.

| Tool | Default location | Environment variable |
| --- | --- | --- |
| Claude Code | `~/.claude/projects` | `CLAUDE_CONFIG_DIR` |
| Codex | `~/.codex/sessions` and `~/.codex/archived_sessions` | `CODEX_HOME` |
| Antigravity | `~/.gemini/antigravity`, `~/.gemini/antigravity-cli`, `~/.gemini/antigravity-ide`, `~/.gemini/antigravity-backup`, and `~/.config/antigravity` | `ANTIGRAVITY_DATA_DIR` |
| OpenCode | `~/.local/share/opencode` | `OPENCODE_DATA_DIR` |
| Grok Build | `~/.grok/sessions` | `GROK_HOME` |
| Pi | `~/.pi/agent/sessions` | `PI_CODING_AGENT_SESSION_DIR` or `PI_CODING_AGENT_DIR` |
| Muse Code | `~/.local/share/muse/sessions` | `MUSE_HOME` |

The app also reads the Codex data and the Antigravity data that T3 Code keeps under `~/.t3`.

### Settings

To open the Settings window, press `Cmd+,` on macOS or `Ctrl+,` on Windows and Ubuntu.

| Section | Settings |
| --- | --- |
| Appearance | The theme (System, Dark, or Light) and the window scale (90%, 100%, 115%, or 125%). |
| Charts | The chart style (Line or Bar) and the series layout (Unstacked or Stacked). |
| Menu bar | The auto-refresh interval (Off, 15s, 30s, 1m, or 5m), the menu bar readout (Match filters, Today's cost, Today's tokens, or Icon only), and **Hide Dock icon**. |
| Pricing | Custom model prices and aliases. |

### Files that the app writes

The app writes only to `~/.ai-usage`. The `AI_USAGE_DATA_DIR` environment variable moves that folder.

| File | Contents |
| --- | --- |
| `settings.json` | Your settings, filters, and window position. |
| `usage-cache.db` | The parsed usage records. |
| `usage-model-rates.json` | The downloaded price list. |

### Keyboard shortcuts

On Windows and Ubuntu, press `Ctrl` where this table says `Cmd`.

| Key | Action |
| --- | --- |
| `C` | Show cost. |
| `T` | Show tokens. |
| `1` to `7` | Select `24h`, `7d`, `30d`, `90d`, `All`, `6m`, or `1y`. |
| `R` or `Cmd+R` | Scan the logs again. |
| `Cmd+=` and `Cmd+-` | Zoom in or out by 10%, between 85% and 160%. |
| `Cmd+0` | Reset the zoom to 100%. |
| `Cmd+,` | Open the Settings window. |
| `Cmd+W` | On macOS, hide the window to the menu bar. |
| `Cmd+Q` | Quit AI Usage. |
| `Esc` | Close the open menu, popover, or dialog. |

## Run from the clone

These commands are for work on the code. To install the app, use the build script for your platform.

```bash
# Run with your own logs.
cargo run --release

# On macOS, start in the menu bar without a window.
./target/release/ai-usage --tray
```

On macOS, `scripts/bundle-app.sh` makes `target/release/AI Usage.app` from the release binary. The script builds the binary only if `target/release/ai-usage` does not exist, so run `cargo build --release` first. The script has two flags:

- `--install` copies the app to `/Applications` and ad-hoc signs it.
- `--restart` quits the app if it is open, then opens it again after the script finishes.

### Demo scenes

A demo scene shows made-up data, so you can check the UI without your own logs. Add `--snap` with a file name to render one frame to a PNG file and exit.

```bash
./target/release/ai-usage --scene demo
./target/release/ai-usage --scene demo-cost --snap cost.png
./target/release/ai-usage --window popover --scene demo
./target/release/ai-usage --window settings --scene demo-settings
```

To list every scene name, run `grep -rhoE '"demo[a-z0-9-]*"' src/ui | sort -u`. Each window accepts only some of the names.

## License

AI Usage has the MIT License. See [LICENSE](LICENSE).

Parts of the usage scanner, the pricing rules, the provider icons, and the UI design are ported from [T3 Code](https://github.com/pingdotgg/t3code), which has the MIT License and the notice `Copyright (c) 2026 T3 Tools Inc.` The UI uses [Rune](https://github.com/anomalyco/rune), which also has the MIT License.
