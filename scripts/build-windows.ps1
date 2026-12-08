$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Error "cargo not found. Install Rust from https://rustup.rs, then open a new terminal."
}

cargo build --release --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$installDir = Join-Path $env:LOCALAPPDATA "Programs\AI Usage"
New-Item -ItemType Directory -Force $installDir | Out-Null
Copy-Item "target\release\ai-usage.exe" $installDir -Force

$startMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
$shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut((Join-Path $startMenu "AI Usage.lnk"))
$shortcut.TargetPath = Join-Path $installDir "ai-usage.exe"
$shortcut.Save()

Write-Host "Installed $installDir\ai-usage.exe. Start AI Usage from the Start menu."
