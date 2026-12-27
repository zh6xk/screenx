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

# Bundle runtime dependencies alongside screenx.exe when present (matching Inno Setup layout)
$VcamBuilt = Join-Path $RepoRoot "vcam_dll\target\release\screenx_vcam.dll"
if (Test-Path $VcamBuilt) {
    Copy-Item -Force $VcamBuilt (Join-Path $InstallDir "screenx_vcam.dll")
}
$LibusbDll = Join-Path $RepoRoot "assets\libusb0\amd64\libusb0.dll"
if (Test-Path $LibusbDll) {
    Copy-Item -Force $LibusbDll (Join-Path $InstallDir "libusb0.dll")
}
$FfmpegLgplDir = Join-Path $RepoRoot "third_party\ffmpeg-lgpl"
foreach ($name in @("avutil-59.dll", "swresample-5.dll", "avcodec-61.dll", "FFMPEG-LICENSE.txt")) {
    $src = Join-Path $FfmpegLgplDir $name
    if (Test-Path $src) { Copy-Item -Force $src (Join-Path $InstallDir $name) }
}
$FfmpegCliDir = Join-Path $RepoRoot "third_party\ffmpeg-cli"
if (Test-Path (Join-Path $FfmpegCliDir "ffmpeg.exe")) {
    $BinSubDir = Join-Path $InstallDir "bin"
    New-Item -ItemType Directory -Force -Path $BinSubDir | Out-Null
    foreach ($name in @("ffmpeg.exe", "FFMPEG-CLI-LICENSE.txt", "FFMPEG-CLI-README.txt")) {
        $src = Join-Path $FfmpegCliDir $name
        if (Test-Path $src) { Copy-Item -Force $src (Join-Path $BinSubDir $name) }
    }
}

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

$bundledFfmpeg = Join-Path $InstallDir "bin\ffmpeg.exe"
$ffmpeg = Get-Command ffmpeg -ErrorAction SilentlyContinue
if (Test-Path $bundledFfmpeg) {
    Write-Host "  [OK] Bundled FFmpeg CLI detected at $bundledFfmpeg." -ForegroundColor Green
} elseif ($null -eq $ffmpeg) {
    Write-Host "  [Info] FFmpeg CLI not found. Recording & Instant Replay require ffmpeg.exe (run scripts\build-installer.ps1 to stage it, or install via 'winget install Gyan.FFmpeg.Essentials')." -ForegroundColor Yellow
} else {
    Write-Host "  [OK] FFmpeg detected at $($ffmpeg.Source)." -ForegroundColor Green
}

Write-Host "`nScreenX installed! Launch it from the Start Menu or run: $ExeDst" -ForegroundColor Green
