# ScreenX Windows 10 & 11 Installer / Builder
# Builds the optimized native release binary and installs a Start Menu shortcut.

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$InstallDir = Join-Path $env:LOCALAPPDATA "ScreenX"

Write-Host "==> Building ScreenX (release)..." -ForegroundColor Cyan
Push-Location $RepoRoot
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "Cargo build failed" }
} finally {
    Pop-Location
}

$ExeSrc = Join-Path $RepoRoot "target\release\screenx.exe"
if (-not (Test-Path $ExeSrc)) {
    throw "Expected binary not found at $ExeSrc"
}

Write-Host "==> Installing to $InstallDir..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$ExeDst = Join-Path $InstallDir "screenx.exe"
Copy-Item -Force $ExeSrc $ExeDst

# Create Start Menu shortcut
$StartMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
$ShortcutPath = Join-Path $StartMenu "ScreenX.lnk"
$WScript = New-Object -ComObject WScript.Shell
$Shortcut = $WScript.CreateShortcut($ShortcutPath)
$Shortcut.TargetPath = $ExeDst
$Shortcut.WorkingDirectory = $InstallDir
$Shortcut.Description = "ScreenX - Native iOS Screen Mirroring for Windows"
$Shortcut.Save()

Write-Host "==> Checking optional system components..." -ForegroundColor Cyan
$usbmux = Get-Service -Name "Apple Mobile Device Service" -ErrorAction SilentlyContinue
if ($null -eq $usbmux) {
    Write-Host "  [Info] Apple Mobile Device Service not found. For USB mirroring, install 'Apple Devices' from Microsoft Store." -ForegroundColor Yellow
} else {
    Write-Host "  [OK] Apple Mobile Device Service detected ($($usbmux.Status))." -ForegroundColor Green
}

$ffmpeg = Get-Command ffmpeg -ErrorAction SilentlyContinue
if ($null -eq $ffmpeg) {
    Write-Host "  [Info] FFmpeg not found in PATH. AirPlay H.264 works out of the box; install FFmpeg (winget install Gyan.FFmpeg) for iOS 17+ CoreDevice HEVC USB 60fps." -ForegroundColor Yellow
} else {
    Write-Host "  [OK] FFmpeg detected at $($ffmpeg.Source)." -ForegroundColor Green
}

Write-Host "`nScreenX installed! Launch it from the Start Menu or run: $ExeDst" -ForegroundColor Green
