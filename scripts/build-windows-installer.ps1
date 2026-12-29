# Builds the Carbonis Windows installer (MSI) from a clean checkout.
#
# Run on Windows (PowerShell 5.1 or later):
#
#   ./scripts/build-windows-installer.ps1
#
# Prerequisites:
#   * Rust with the MSVC toolchain (rustup, Visual Studio Build Tools with
#     the "Desktop development with C++" workload).
#   * .NET SDK 8 or newer (only used to install/run the WiX toolset).
#
# The script builds the release client with a statically linked C runtime so
# the installed app starts on machines without the Visual C++ redistributable,
# then compiles packaging/windows/carbonis.wxs with WiX into
# target/installer/Carbonis-<version>-<arch>.msi. It installs the WiX v6
# toolset and its UI extension (wizard dialogs) with the .NET SDK when they
# are missing; WiX v7 is avoided because it requires accepting the Open
# Source Maintenance Fee EULA before it will run.
#
# The installer is per-user (no admin rights needed), adds a Start menu
# entry and is removable via Settings > Apps. The server address is chosen in
# the app on the sign-in screen; nothing is baked into the package.
#
# Code signing is not part of this script (no certificate has been provided);
# sign the MSI afterwards with signtool if a certificate becomes available.

[CmdletBinding()]
param(
    # Rust target triple to build for.
    [string]$Target = "x86_64-pc-windows-msvc"
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$StagingDir = Join-Path $RepoRoot "target\installer\staging"
$OutputDir = Join-Path $RepoRoot "target\installer"

function Fail([string]$Message) {
    Write-Error $Message
    exit 1
}

# --- Version from the workspace manifest -----------------------------------
$ManifestPath = Join-Path $RepoRoot "Cargo.toml"
if (-not (Test-Path $ManifestPath)) { Fail "Cargo.toml not found at $RepoRoot" }
$Match = Select-String -Path $ManifestPath -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $Match) { Fail "No version found in $ManifestPath" }
$Version = $Match.Matches[0].Groups[1].Value
# MSI versions need four numeric parts; pad a Cargo version like 0.1.0.
$Parts = $Version.Split(".")
while ($Parts.Count -lt 4) { $Parts += "0" }
$MsiVersion = $Parts -join "."

# --- Build the client -------------------------------------------------------
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Fail "cargo not found. Install Rust from https://rustup.rs (MSVC toolchain on Windows)."
}

# Static C runtime so the app runs without the VC++ redistributable installed.
if ($Target -like "*-msvc") {
    $env:RUSTFLAGS = "-C target-feature=+crt-static"
}

Push-Location $RepoRoot
try {
    Write-Host "==> Building carbonis-client (release, $Target)"
    cargo build --release -p carbonis-client --target $Target
    if ($LASTEXITCODE -ne 0) { Fail "cargo build failed with exit code $LASTEXITCODE" }
}
finally {
    Pop-Location
}

$ExePath = Join-Path $RepoRoot "target\$Target\release\carbonis-client.exe"
if (-not (Test-Path $ExePath)) { Fail "Built client not found at $ExePath" }

# --- Make sure the WiX toolset is available ---------------------------------
# WiX v7 requires accepting the Open Source Maintenance Fee EULA before it
# will run, so pin the last major version that does not (v6).
$Wix = Get-Command wix -ErrorAction SilentlyContinue
$WixVersion = $null
if ($Wix) {
    $WixVersion = (& wix --version | Select-Object -First 1)
}
if (-not $Wix -or -not $WixVersion -or $WixVersion.Split(".")[0] -ne "6") {
    if ($Wix) {
        Write-Host "==> Replacing the WiX toolset ($WixVersion) with the pinned v6"
        dotnet tool uninstall --global wix
        if ($LASTEXITCODE -ne 0) { Fail "Could not uninstall the existing 'wix' tool. Remove it manually and re-run." }
    }
    if (-not (Get-Command dotnet -ErrorAction SilentlyContinue)) {
        Fail "The 'wix' tool is missing and so is 'dotnet'. Install the .NET SDK 8+ from https://dotnet.microsoft.com/download, then re-run."
    }
    Write-Host "==> Installing the WiX toolset v6 (dotnet tool install --global wix)"
    dotnet tool install --global wix --version "[6.0.0,7.0.0)"
    if ($LASTEXITCODE -ne 0) { Fail "dotnet tool install wix failed with exit code $LASTEXITCODE" }
    # Make the freshly installed global tool visible in this session.
    $env:PATH = "$env:USERPROFILE\.dotnet\tools;$env:PATH"
    $Wix = Get-Command wix -ErrorAction SilentlyContinue
    if (-not $Wix) { Fail "The 'wix' tool is still not on PATH after installation." }
    $WixVersion = (& wix --version | Select-Object -First 1)
    if (-not $WixVersion) { Fail "Could not read the version of the installed 'wix' tool." }
}

# The UI extension (wizard dialogs) ships as a separate package and must
# match the toolset major version.
$WixVersion = ($WixVersion -split "\+")[0]
$WixExtVersion = ($WixVersion -split "\.")[0..2] -join "."
Write-Host "==> Ensuring the WiX UI extension $WixExtVersion is in the cache"
wix extension add -g "WixToolset.UI.wixext/$WixExtVersion"
if ($LASTEXITCODE -ne 0) { Fail "wix extension add failed with exit code $LASTEXITCODE" }

# --- Stage the payload -------------------------------------------------------
New-Item -ItemType Directory -Force -Path $StagingDir | Out-Null
New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
Copy-Item $ExePath (Join-Path $StagingDir "carbonis-client.exe") -Force
Copy-Item (Join-Path $RepoRoot "packaging\windows\app.ico") (Join-Path $StagingDir "app.ico") -Force

# --- Build the MSI -----------------------------------------------------------
$Arch = switch -Wildcard ($Target) {
    "x86_64*"  { "x64" }
    "aarch64*" { "arm64" }
    "i686*"    { "x86" }
    default    { $Target }
}
$MsiPath = Join-Path $OutputDir "Carbonis-$Version-$Arch.msi"
$WxsPath = Join-Path $RepoRoot "packaging\windows\carbonis.wxs"

Write-Host "==> Building $MsiPath"
wix build $WxsPath `
    -ext WixToolset.UI.wixext `
    -d SourceDir=$StagingDir `
    -d ProductVersion=$MsiVersion `
    -o $MsiPath
if ($LASTEXITCODE -ne 0) { Fail "wix build failed with exit code $LASTEXITCODE" }

Write-Host ""
Write-Host "Installer ready: $MsiPath"
Write-Host "Install it by double-clicking (per-user, no admin rights needed)."
Write-Host "The server address is set in the app on the sign-in screen."