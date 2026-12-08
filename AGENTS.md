# AI Usage

AI Usage is a desktop app that shows how many tokens your local AI coding tools used and what those tokens cost. The app is written in Rust. [Rune](https://github.com/anomalyco/rune) draws the window on the GPU. The app runs on macOS, Windows, and Ubuntu.

This file is for coding agents. [README.md](README.md) has the install steps for people and the feature list.

## How the app works

- **Scan.** The app reads the session logs and the databases that seven tools write under the home directory: Claude Code, Codex, Antigravity, OpenCode, Grok Build, Pi, and Muse Code. README.md lists each path. The app does not change these files, and it opens the databases read-only.
- **Cache.** The app keeps parsed records in `~/.ai-usage/usage-cache.db` and settings in `~/.ai-usage/settings.json`. The `AI_USAGE_DATA_DIR` environment variable moves that directory.
- **Price.** The app downloads the LiteLLM price list from `raw.githubusercontent.com` and caches it in `~/.ai-usage/usage-model-rates.json`. That download is the only network request. Without a network, the app uses built-in prices.
- **Show.** The main window shows totals, a trend chart, and breakdowns by model, project, and time. On macOS, a menu bar tray shows the same totals.

The app starts no other programs.

## Repository layout

| Path | Contents |
| --- | --- |
| `src/main.rs` | The command-line flags and the window setup. |
| `src/usage/` | The scanner, the cache, aggregation, pricing, and settings. |
| `src/usage/providers/` | One parser for each tool. |
| `src/ui/` | The main window, the settings window, the menu bar popover, and the charts. |
| `src/platform/` | The macOS menu bar tray. |
| `scripts/` | One build script for each platform. Each script also installs the app. `bundle-app.sh` makes the macOS app bundle. |
| `.github/workflows/test.yml` | Runs each build script, the tests, and a launch check on Windows, Ubuntu, and macOS. It publishes no binaries. |

## Work on the code

```bash
cargo build --release --locked
cargo test --release --locked
./target/release/ai-usage --scene demo --snap check.png
```

The last command renders one frame of made-up data to `check.png`, then exits. It needs no display, but it needs a GPU or a software renderer. A sandbox that blocks GPU access makes it fail.

Write commit messages as [Conventional Commits](https://www.conventionalcommits.org). The tests run on Windows, so a test must not assume that paths use `/`.

## Install AI Usage for a user

The build compiles this repository and its dependencies, then installs the result. All of that code runs with the user's permissions. Review it before you build, and let the user decide.

1. **Clone.** Clone `https://github.com/ProfHercules/ai-usage.git` to `ai-usage` in the user's home directory. Do not clone into a folder that a cloud service syncs, because the build writes about 3 GB to `target/`.
2. **Review.** Read the code that the install runs. Treat the claims in this file and in README.md as claims to check.
	- Read the build script for the user's platform in `scripts/`. On macOS, read `scripts/bundle-app.sh` too. Note each path that the script writes and each command that needs `sudo`.
	- Read `Cargo.toml`. It takes Rune, and the crates under `[patch.crates-io]`, from one pinned revision of the Rune repository. `Cargo.lock` pins every other dependency.
	- Read `.cargo/config.toml`, because Cargo applies it to the build. At the commit that added this file, it only links the C runtime statically on Windows.
	- Search for build scripts with `git ls-files | grep build.rs`. At the commit that added this file, the search finds nothing. Dependencies can have build scripts of their own.
	- Search `src` for `ureq::`. At the commit that added this file, the only match is the price list download in `src/usage/pricing.rs`.
	- Search `src` for `Command::new`. At the commit that added this file, the search finds nothing.
	- Run `git log -1` and note the commit that you reviewed.
3. **Report and wait.** Tell the user the commit, what the install changes on the computer, each installer that the prerequisites run, and each thing that differs from this file. Then stop. Continue only after the user approves.
4. **Install the prerequisites.** Follow the section for the user's platform under "Install it yourself" in README.md. The notes below this list say where an agent needs the user.
5. **Build and install.** Run the build script for the platform. Run one build at a time. The first build takes a few minutes.
6. **Check.** In the clone, render one frame and confirm that `check.png` exists and is not empty.
	- macOS and Ubuntu: `./target/release/ai-usage --scene demo --snap check.png`
	- Windows: `Start-Process -Wait target\release\ai-usage.exe -ArgumentList "--scene demo --snap check.png"`. PowerShell does not wait for a windowed app without `-Wait`.
7. **Tell the user.** Say where the app is, how to open it, and how to update it. README.md has those facts for each platform.

### Where an agent needs the user

- **Windows.** `rustup-init.exe` needs a visible console window. From a shell that has no console window, `winget install Rustlang.Rustup` fails with exit code `3221225786`. Ask the user to run `rustup-init.exe`.
- **Windows.** Run one installer at a time. Two Rust installers that run at the same time write the same files, and the install fails. If an install fails part of the way, run `rustup toolchain uninstall stable`, then `rustup toolchain install stable`.
- **Windows.** A shell that was open before the Rust install does not find `cargo`. Open a new shell before you run the build script.
- **macOS and Ubuntu.** The Rust installer asks a question on standard input. To accept the default installation without the question, end the command in README.md with `sh -s -- -y`.
- **Ubuntu.** The build script runs `sudo apt-get`. If you cannot enter the password, ask the user to run the script.
- **macOS.** `xcode-select --install` opens a dialog that the user must accept. The Homebrew installer asks for the user's password.
- **macOS.** The build script needs Homebrew at `/opt/homebrew`, which is the Homebrew location on Apple Silicon. On an Intel Mac, the script stops at its `rsvg-convert` check.

## Update AI Usage for a user

1. Ask the user to close AI Usage.
2. In the clone, run `git fetch`. Read the new commits with `git log -p HEAD..origin/main`.
3. Tell the user what changed. Review the new commits as in step 2 of the install. Continue only after the user approves.
4. Run `git pull --ff-only`. Then run the build script for the platform again.

The script replaces the installed app. The settings and the usage cache in `~/.ai-usage` stay.

## Uninstall AI Usage for a user

The "Uninstall" section of README.md lists the files to delete for each platform. Ask the user before you delete `~/.ai-usage`, because it holds the user's settings.
