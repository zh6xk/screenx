<#
.SYNOPSIS
    Builds the ScreenX Windows Setup Installer (ScreenX-Setup-<version>-x64.exe) using Inno Setup 6.

.DESCRIPTION
    Locates Inno Setup 6 (ISCC.exe), validates target\release\screenx.exe exists,
    compiles installer\ScreenX.iss into dist\ScreenX-Setup-<version>-x64.exe,
    and outputs its path, size, and SHA-256 checksum.

.PARAMETER BuildRelease
    If specified, runs `cargo build --release` (and builds `vcam_dll` if present) before compiling the installer.

.PARAMETER Version
    Optional version override (defaults to the version declared in Cargo.toml).

.PARAMETER BinDir
    Optional directory containing screenx.exe (defaults to target\release).
#>
[CmdletBinding()]
param(
    [switch]$BuildRelease,
    [string]$Version = "",
    [string]$BinDir = "",
    [string]$FfmpegSha256 = "0F376F96FB38554CCEFB1B2AE9C7C6A7B351F0E60A372B38262C320E8392C5D0",
    [switch]$SkipFfmpegDownload,
    [string]$FfmpegCliSha256 = "B9BBBB3ACECE000CBEEC994F856649354E52C773807841E78908374B24D658FD",
    [switch]$SkipFfmpegCliDownload
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$CargoToml = Join-Path $RepoRoot "Cargo.toml"
$IssPath = Join-Path $RepoRoot "installer\ScreenX.iss"
$DistDir = Join-Path $RepoRoot "dist"

function Find-Iscc {
    # 1. Check PATH
    $cmd = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
    if ($null -ne $cmd -and (Test-Path $cmd.Source)) {
        return $cmd.Source
    }

    # 2. Check standard per-user and machine-wide Inno Setup 6 install locations
    $candidates = @(
        (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe"),
        (Join-Path ${env:ProgramFiles(x86)} "Inno Setup 6\ISCC.exe"),
        (Join-Path $env:ProgramFiles "Inno Setup 6\ISCC.exe")
    )
    foreach ($path in $candidates) {
        if (-not [string]::IsNullOrWhiteSpace($path) -and (Test-Path $path)) {
            return $path
        }
    }

    # 3. Check Uninstall registry keys for custom install paths
    $regPaths = @(
        "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 6_is1",
        "HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 6_is1",
        "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 6_is1"
    )
    foreach ($reg in $regPaths) {
        if (Test-Path $reg) {
            $loc = (Get-ItemProperty -Path $reg -ErrorAction SilentlyContinue).InstallLocation
            if (-not [string]::IsNullOrWhiteSpace($loc)) {
                $candidate = Join-Path $loc "ISCC.exe"
                if (Test-Path $candidate) {
                    return $candidate
                }
            }
        }
    }

    return $null
}

function Get-CargoVersion {
    param([string]$Path)
    if (-not (Test-Path $Path)) {
        throw "Cargo.toml not found at $Path"
    }
    $content = Get-Content -Path $Path -Raw
    if ($content -match '(?ms)^\[package\].*?^version\s*=\s*"([^"]+)"') {
        return $Matches[1]
    }
    throw "Could not parse package version from $Path"
}

# Resolve version
if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = Get-CargoVersion -Path $CargoToml
}

# Resolve binary directory
if ([string]::IsNullOrWhiteSpace($BinDir)) {
    $BinDir = Join-Path $RepoRoot "target\release"
} else {
    $BinDir = (Resolve-Path $BinDir).Path
}

# Optional release build step
if ($BuildRelease) {
    Write-Host "==> Building ScreenX release binary (v$Version)..." -ForegroundColor Cyan
    Push-Location $RepoRoot
    try {
        cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }

        $vcamManifest = Join-Path $RepoRoot "vcam_dll\Cargo.toml"
        if (Test-Path $vcamManifest) {
            Write-Host "==> Building optional ScreenX Virtual Camera DLL..." -ForegroundColor Cyan
            cargo build --release --manifest-path $vcamManifest
            if ($LASTEXITCODE -ne 0) {
                throw "vcam_dll release build failed with exit code $LASTEXITCODE"
            }
            $builtVcam = Join-Path $RepoRoot "vcam_dll\target\release\screenx_vcam.dll"
            if (Test-Path $builtVcam) {
                Copy-Item -Force $builtVcam (Join-Path $BinDir "screenx_vcam.dll")
            }
        }
    } finally {
        Pop-Location
    }
}

# Locate ISCC.exe
$IsccPath = Find-Iscc
if ($null -eq $IsccPath) {
    throw "Inno Setup 6 (ISCC.exe) not found. Install it with: winget install --id JRSoftware.InnoSetup -e"
}
Write-Host "==> Using Inno Setup compiler: $IsccPath" -ForegroundColor Cyan

# Validate release binary & script
if (-not (Test-Path $IssPath)) {
    throw "Inno Setup script not found at $IssPath"
}

$ExePath = Join-Path $BinDir "screenx.exe"
if (-not (Test-Path $ExePath)) {
    throw "Release binary not found at $ExePath. Run 'cargo build --release' first or pass -BuildRelease."
}

# Copy prebuilt screenx_vcam.dll into BinDir if present in vcam_dll\target\release
$VcamInBin = Join-Path $BinDir "screenx_vcam.dll"
$VcamBuilt = Join-Path $RepoRoot "vcam_dll\target\release\screenx_vcam.dll"
if (-not (Test-Path $VcamInBin) -and (Test-Path $VcamBuilt)) {
    Copy-Item -Force $VcamBuilt $VcamInBin
}

$exeSizeMB = [math]::Round((Get-Item $ExePath).Length / 1MB, 2)
Write-Host "==> Packaging screenx.exe ($exeSizeMB MB) from $BinDir" -ForegroundColor Cyan
if (Test-Path $VcamInBin) {
    Write-Host "    + screenx_vcam.dll detected and will be bundled." -ForegroundColor DarkGray
} else {
    Write-Host "    (screenx_vcam.dll not present in $BinDir; skipped cleanly)" -ForegroundColor DarkGray
}

# Ensure official LGPL v3 FFmpeg 7.1.5 shared decoder DLLs are staged for standalone zero-delay installs
$FfmpegLgplDir = Join-Path $RepoRoot "third_party\ffmpeg-lgpl"
$NeededDlls = @("avcodec-61.dll", "avutil-59.dll", "swresample-5.dll")
$MissingDll = $NeededDlls | Where-Object { -not (Test-Path (Join-Path $FfmpegLgplDir $_)) }
if ($MissingDll -and -not $SkipFfmpegDownload) {
    Write-Host "==> Downloading official BtbN FFmpeg 7.1.5 LGPL v3 shared DLLs..." -ForegroundColor Cyan
    $ffUrl = "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-07-31-14-10/ffmpeg-n7.1.5-12-g1fdbca85aa-win64-lgpl-shared-7.1.zip"
    $ffExpectedSha = $FfmpegSha256.ToUpperInvariant()
    $tmpZip = Join-Path $env:TEMP "screenx-ffmpeg-7.1.5-lgpl.zip"
    $tmpExt = Join-Path $env:TEMP "screenx-ffmpeg-7.1.5-lgpl-ext"
    Invoke-WebRequest -Uri $ffUrl -OutFile $tmpZip -UseBasicParsing
    $actualSha = (Get-FileHash -Path $tmpZip -Algorithm SHA256).Hash
    if ($actualSha -ne $ffExpectedSha) {
        throw "FFmpeg LGPL archive SHA-256 mismatch! Expected $ffExpectedSha, got $actualSha"
    }
    if (Test-Path $tmpExt) { Remove-Item -Recurse -Force $tmpExt }
    Expand-Archive -Path $tmpZip -DestinationPath $tmpExt -Force
    $innerRoot = (Get-ChildItem $tmpExt -Directory | Select-Object -First 1).FullName
    New-Item -ItemType Directory -Force -Path $FfmpegLgplDir | Out-Null
    foreach ($dll in $NeededDlls) {
        Copy-Item -Force (Join-Path $innerRoot "bin\$dll") (Join-Path $FfmpegLgplDir $dll)
    }
    Copy-Item -Force (Join-Path $innerRoot "LICENSE.txt") (Join-Path $FfmpegLgplDir "FFMPEG-LICENSE.txt")
    Remove-Item -Recurse -Force $tmpExt -ErrorAction SilentlyContinue
    Remove-Item -Force $tmpZip -ErrorAction SilentlyContinue
    Write-Host "    + Official LGPL v3 avcodec-61 / avutil-59 / swresample-5 staged." -ForegroundColor DarkGray
} elseif ($MissingDll -and $SkipFfmpegDownload) {
    Write-Warning "Skipping FFmpeg LGPL download (-SkipFfmpegDownload). Missing DLLs: $($MissingDll -join ', ')"
}

# Ensure standalone static FFmpeg 9.1 essentials CLI (GPLv3, separate subprocess for MP4 recording & Instant Replay)
# is staged in third_party\ffmpeg-cli\ and installed into {app}\bin\ (isolated from LGPL v3 mirroring DLLs).
$FfmpegCliDir = Join-Path $RepoRoot "third_party\ffmpeg-cli"
$FfmpegCliFiles = @("ffmpeg.exe", "FFMPEG-CLI-LICENSE.txt", "FFMPEG-CLI-README.txt")
$MissingCli = $FfmpegCliFiles | Where-Object { -not (Test-Path (Join-Path $FfmpegCliDir $_)) }
if ($MissingCli -and -not $SkipFfmpegCliDownload) {
    Write-Host "==> Downloading official Gyan.dev FFmpeg 9.1 essentials CLI (GPLv3)..." -ForegroundColor Cyan
    $cliUrl = "https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-essentials_build.zip"
    $cliExpectedSha = $FfmpegCliSha256.ToUpperInvariant()
    $tmpCliZip = Join-Path $env:TEMP "screenx-ffmpeg-9.1-essentials.zip"
    $tmpCliExt = Join-Path $env:TEMP "screenx-ffmpeg-9.1-essentials-ext"
    $prevProgress = $ProgressPreference
    $ProgressPreference = "SilentlyContinue"
    try {
        $curlCmd = Get-Command "curl.exe" -ErrorAction SilentlyContinue
        if ($null -ne $curlCmd) {
            & $curlCmd.Source -fsSL --retry 3 -o $tmpCliZip $cliUrl
            if ($LASTEXITCODE -ne 0) {
                throw "curl.exe failed downloading FFmpeg CLI archive (exit code $LASTEXITCODE)"
            }
        } else {
            Invoke-WebRequest -Uri $cliUrl -OutFile $tmpCliZip -UseBasicParsing
        }
    } finally {
        $ProgressPreference = $prevProgress
    }
    $cliActualSha = (Get-FileHash -Path $tmpCliZip -Algorithm SHA256).Hash
    if ($cliActualSha -ne $cliExpectedSha) {
        throw "FFmpeg CLI archive SHA-256 mismatch! Expected $cliExpectedSha, got $cliActualSha"
    }
    if (Test-Path $tmpCliExt) { Remove-Item -Recurse -Force $tmpCliExt }
    Expand-Archive -Path $tmpCliZip -DestinationPath $tmpCliExt -Force
    $cliInnerRoot = (Get-ChildItem $tmpCliExt -Directory | Select-Object -First 1).FullName
    New-Item -ItemType Directory -Force -Path $FfmpegCliDir | Out-Null
    Copy-Item -Force (Join-Path $cliInnerRoot "bin\ffmpeg.exe") (Join-Path $FfmpegCliDir "ffmpeg.exe")
    $licSrc = @("LICENSE", "LICENSE.txt") | ForEach-Object { Join-Path $cliInnerRoot $_ } | Where-Object { Test-Path $_ } | Select-Object -First 1
    if ($null -eq $licSrc) { throw "LICENSE file not found inside FFmpeg CLI archive." }
    Copy-Item -Force $licSrc (Join-Path $FfmpegCliDir "FFMPEG-CLI-LICENSE.txt")
    $readmeSrc = @("README.txt", "README.md") | ForEach-Object { Join-Path $cliInnerRoot $_ } | Where-Object { Test-Path $_ } | Select-Object -First 1
    if ($null -eq $readmeSrc) { throw "README file not found inside FFmpeg CLI archive." }
    Copy-Item -Force $readmeSrc (Join-Path $FfmpegCliDir "FFMPEG-CLI-README.txt")
    Remove-Item -Recurse -Force $tmpCliExt -ErrorAction SilentlyContinue
    Remove-Item -Force $tmpCliZip -ErrorAction SilentlyContinue
    Write-Host "    + Official static FFmpeg 9.1 essentials CLI (GPLv3) staged in third_party\ffmpeg-cli\." -ForegroundColor DarkGray
} elseif ($MissingCli -and $SkipFfmpegCliDownload) {
    Write-Warning "Skipping FFmpeg CLI download (-SkipFfmpegCliDownload). Missing files: $($MissingCli -join ', ')"
}

# Ensure dist/ exists
New-Item -ItemType Directory -Force -Path $DistDir | Out-Null

# Compile installer with ISCC.exe
Write-Host "==> Compiling installer\ScreenX.iss (v$Version)..." -ForegroundColor Cyan
& $IsccPath "/DMyAppVersion=$Version" "/DBinDir=$BinDir" $IssPath
if ($LASTEXITCODE -ne 0) {
    throw "ISCC.exe failed with exit code $LASTEXITCODE"
}

# Verify output & compute SHA-256 checksum
$InstallerName = "ScreenX-Setup-$Version-x64.exe"
$InstallerPath = Join-Path $DistDir $InstallerName
if (-not (Test-Path $InstallerPath)) {
    throw "Expected installer output not found at $InstallerPath"
}

$item = Get-Item $InstallerPath
$hash = (Get-FileHash -Path $InstallerPath -Algorithm SHA256).Hash.ToLowerInvariant()
$shaFile = "$InstallerPath.sha256"
"$hash  $InstallerName" | Set-Content -Path $shaFile -Encoding Ascii

Write-Host ""
Write-Host "==> Installer built successfully!" -ForegroundColor Green
Write-Host ("    File    : {0}" -f $item.FullName)
Write-Host ("    Size    : {0:N2} MB ({1:N0} bytes)" -f ($item.Length / 1MB), $item.Length)
Write-Host ("    SHA-256 : {0}" -f $hash)
Write-Host ("    Checksum: {0}" -f $shaFile)
