<#
.SYNOPSIS
  Installs the latest farwire release (farwire.vst3 and farwire.clap) so your DAW can load them.

.DESCRIPTION
  From a source checkout it downloads the latest release from GitHub, checks its SHA-256,
  and installs it. A release has a version number and updates itself from the plugin window.

  With -Build, it builds farwire on this PC instead. A local build is a development version
  (vX.Y.Z-dev): it is never offered updates. The first build installs what is missing:
    - Microsoft C++ Build Tools (through winget; several GB, asks for permission)
    - Rust (through rustup, into your user folder)
  Then it builds the plugin and copies it to the standard plug-in folders:
    C:\Program Files\Common Files\VST3\farwire.vst3
    C:\Program Files\Common Files\CLAP\farwire.clap
  Copying there needs administrator permission; if you decline, it installs to your
  user plug-in folders instead (%LOCALAPPDATA%\Programs\Common\VST3 and \CLAP).
  It also puts farwire-relay.exe, farwire-session.exe and farwire-feature-server.exe in the "dist" folder.

  From a downloaded build (farwire.vst3 and farwire.clap next to this script), it skips the
  tools and the build and installs those.

.PARAMETER Build
  Build the plugin from this source checkout instead of installing the latest release.

.PARAMETER UserOnly
  Install into your user plug-in folders without asking for administrator permission.

.PARAMETER Uninstall
  Remove the installed plugin from both the system and user plug-in folders.

.EXAMPLE
  .\install-windows.ps1
  .\install-windows.ps1 -Build
  .\install-windows.ps1 -UserOnly
  .\install-windows.ps1 -Uninstall
#>
param([switch]$UserOnly, [switch]$Uninstall, [switch]$Build)

$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
# Always the 64-bit Common Files folder, even from a 32-bit PowerShell.
$CommonFiles = if ($env:CommonProgramW6432) { $env:CommonProgramW6432 } else { $env:CommonProgramFiles }
$SystemVst3 = Join-Path $CommonFiles 'VST3'
$SystemClap = Join-Path $CommonFiles 'CLAP'
$UserVst3 = Join-Path $env:LOCALAPPDATA 'Programs\Common\VST3'
$UserClap = Join-Path $env:LOCALAPPDATA 'Programs\Common\CLAP'
$Built = Join-Path $Root 'target\bundled'
# The release the plugin itself updates from.
$LatestUrl = 'https://github.com/mike-boodoo/farwire-windows/releases/latest/download/latest.txt'
$Platform = 'windows-x86_64'

function Step([string]$Message) { Write-Host ''; Write-Host "==> $Message" -ForegroundColor Cyan }
function Done([string]$Message) { Write-Host "    $Message" -ForegroundColor Green }
function Quote([string]$Path) { "'" + ($Path -replace "'", "''") + "'" }

function Test-Admin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    ([Security.Principal.WindowsPrincipal]$id).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# Runs a PowerShell command as administrator (one UAC prompt). Returns $true on success.
function Invoke-Elevated([string]$Command) {
    if (Test-Admin) {
        Invoke-Expression $Command
        return $true
    }
    try {
        $p = Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -PassThru `
            -ArgumentList @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', "`$ErrorActionPreference='Stop'; $Command")
        return ($p.ExitCode -eq 0)
    } catch {
        return $false
    }
}

function Copy-PluginsCommand([string]$Vst3Dir, [string]$ClapDir) {
    $v = Quote $Vst3Dir; $c = Quote $ClapDir
    $srcV = Quote (Join-Path $Built 'farwire.vst3'); $srcC = Quote (Join-Path $Built 'farwire.clap')
    "New-Item -ItemType Directory -Force -Path $v, $c | Out-Null; " +
    "if (Test-Path (Join-Path $v 'farwire.vst3')) { Remove-Item -Recurse -Force (Join-Path $v 'farwire.vst3') }; " +
    "Copy-Item -Recurse -Path $srcV -Destination $v; " +
    "Copy-Item -Force -Path $srcC -Destination $c"
}

# ---------------------------------------------------------------- uninstall
if ($Uninstall) {
    Step 'Removing farwire'
    foreach ($p in @((Join-Path $UserVst3 'farwire.vst3'), (Join-Path $UserClap 'farwire.clap'))) {
        if (Test-Path $p) { Remove-Item -Recurse -Force $p; Done "removed $p" }
    }
    $sys = @((Join-Path $SystemVst3 'farwire.vst3'), (Join-Path $SystemClap 'farwire.clap')) | Where-Object { Test-Path $_ }
    if ($sys) {
        $cmd = ($sys | ForEach-Object { "Remove-Item -Recurse -Force $(Quote $_)" }) -join '; '
        if (Invoke-Elevated $cmd) { $sys | ForEach-Object { Done "removed $_" } }
        else { Write-Warning "Couldn't remove $($sys -join ', ') without administrator permission." }
    }
    Write-Host ''
    Write-Host 'farwire is uninstalled. Your identity key stays in %APPDATA%\farwire.'
    exit 0
}

Write-Host 'farwire installer for Windows' -ForegroundColor White
Write-Host "Source: $Root"

$Dist = $null
if ((Test-Path (Join-Path $Root 'farwire.vst3')) -and (Test-Path (Join-Path $Root 'farwire.clap'))) {
    # ---------------------------------------------------------------- downloaded build
    $Built = $Root
    Step 'Using the plug-ins that came with this download'
    # A downloaded zip marks every file as coming from the internet; some DAWs refuse to load those.
    Get-ChildItem -Recurse -File -Path $Root | Unblock-File
    Done $Built
} elseif (-not $Build) {
    # ---------------------------------------------------------------- latest release
    Step 'Downloading the latest farwire release'
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $ProgressPreference = 'SilentlyContinue'
    try {
        $latest = (Invoke-WebRequest -Uri $LatestUrl -UseBasicParsing).Content
        if ($latest -is [byte[]]) { $latest = [Text.Encoding]::UTF8.GetString($latest) }
    } catch {
        throw "Couldn't reach $LatestUrl ($($_.Exception.Message)). Check your internet connection, or build from source with: `"Install farwire.cmd`" -Build"
    }
    $lines = $latest -split "`r?`n"
    $version = ($lines | Where-Object { $_ -match '^version ' } | Select-Object -First 1) -replace '^version\s+', ''
    $asset = $lines | Where-Object { $_ -match "^$Platform " } | Select-Object -First 1
    if (-not $version -or -not $asset) { throw "The latest release has no $Platform build. Build from source with: `"Install farwire.cmd`" -Build" }
    $null, $sha, $zipUrl = $asset -split '\s+', 3
    Done "v$version"
    $work = Join-Path $env:TEMP "farwire-install-$version-$PID"
    if (Test-Path $work) { Remove-Item -Recurse -Force $work }
    New-Item -ItemType Directory -Force -Path $work | Out-Null
    $zip = Join-Path $work 'farwire.zip'
    Invoke-WebRequest -Uri $zipUrl.Trim() -OutFile $zip -UseBasicParsing
    $got = (Get-FileHash -Algorithm SHA256 -Path $zip).Hash.ToLowerInvariant()
    if ($got -ne $sha.ToLowerInvariant()) { throw "The download doesn't match its checksum (got $got, expected $sha). Try again." }
    Done 'checksum matches'
    $Built = Join-Path $work 'release'
    Expand-Archive -Path $zip -DestinationPath $Built -Force
    Get-ChildItem -Recurse -File -Path $Built | Unblock-File
    if (-not (Test-Path (Join-Path $Built 'farwire.vst3')) -or -not (Test-Path (Join-Path $Built 'farwire.clap'))) {
        throw "The v$version download doesn't contain farwire.vst3 and farwire.clap."
    }
    $Dist = Join-Path $Root 'dist'
    New-Item -ItemType Directory -Force -Path $Dist | Out-Null
    Get-ChildItem -Path $Built -Filter 'farwire-*.exe' | Copy-Item -Force -Destination $Dist
    Done "unpacked: $Built"
} else {
    if (-not (Test-Path (Join-Path $Root 'Cargo.toml'))) {
        throw "No farwire.vst3 here and no source to build it from."
    }

    # ---------------------------------------------------------------- 1. C++ build tools
    function Test-MsvcTools {
        $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
        if (-not (Test-Path $vswhere)) { return $false }
        $found = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        return [bool]$found
    }

    Step 'Checking for Microsoft C++ Build Tools'
    if (Test-MsvcTools) {
        Done 'found'
    } else {
        if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
            throw ("winget isn't available, so the C++ Build Tools can't be installed automatically. " +
                "Install 'Build Tools for Visual Studio 2022' with the 'Desktop development with C++' workload from " +
                "https://visualstudio.microsoft.com/visual-cpp-build-tools/ and run this installer again.")
        }
        Write-Host '    Not found. Installing them with winget (a few GB; Windows will ask for permission)...'
        & winget install --id Microsoft.VisualStudio.2022.BuildTools -e --accept-source-agreements --accept-package-agreements `
            --override '--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended'
        if (-not (Test-MsvcTools)) {
            throw ("The C++ Build Tools still aren't there. Install 'Build Tools for Visual Studio 2022' with the " +
                "'Desktop development with C++' workload from https://visualstudio.microsoft.com/visual-cpp-build-tools/ " +
                "and run this installer again.")
        }
        Done 'installed'
    }

    # ---------------------------------------------------------------- 2. Rust
    Step 'Checking for Rust'
    $CargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    $env:Path = "$CargoBin;$env:Path"
    if (Get-Command cargo -ErrorAction SilentlyContinue) {
        Done (& cargo --version)
    } else {
        Write-Host '    Not found. Installing Rust with rustup (into your user folder)...'
        $init = Join-Path $env:TEMP 'rustup-init.exe'
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -Uri 'https://win.rustup.rs/x86_64' -OutFile $init -UseBasicParsing
        & $init -y --profile minimal --default-toolchain stable
        if ($LASTEXITCODE -ne 0) { throw 'Installing Rust failed. See the messages above.' }
        Done (& cargo --version)
    }

    # ---------------------------------------------------------------- 3. build
    Step 'Building farwire (the first build takes several minutes)'
    Push-Location $Root
    try {
        & cargo xtask bundle farwire-plugin --release
        if ($LASTEXITCODE -ne 0) { throw 'Building the plugin failed. See the messages above.' }
        & cargo build --release -p farwire --bin relay --bin session --bin feature-server
        if ($LASTEXITCODE -ne 0) { throw 'Building the relay failed. See the messages above.' }
    } finally {
        Pop-Location
    }
    if (-not (Test-Path (Join-Path $Built 'farwire.vst3')) -or -not (Test-Path (Join-Path $Built 'farwire.clap'))) {
        throw "The build finished but $Built doesn't contain farwire.vst3 and farwire.clap."
    }
    $Dist = Join-Path $Root 'dist'
    New-Item -ItemType Directory -Force -Path $Dist | Out-Null
    Copy-Item -Force (Join-Path $Root 'target\release\relay.exe') (Join-Path $Dist 'farwire-relay.exe')
    Copy-Item -Force (Join-Path $Root 'target\release\session.exe') (Join-Path $Dist 'farwire-session.exe')
    Copy-Item -Force (Join-Path $Root 'target\release\feature-server.exe') (Join-Path $Dist 'farwire-feature-server.exe')
    Done "built: $Built"
}

# ---------------------------------------------------------------- 4. install
Step 'Installing the plugin'
$installedTo = $null
if (-not $UserOnly) {
    Write-Host '    Copying to the system plug-in folders (Windows will ask for administrator permission)...'
    if (Invoke-Elevated (Copy-PluginsCommand $SystemVst3 $SystemClap)) {
        $installedTo = @((Join-Path $SystemVst3 'farwire.vst3'), (Join-Path $SystemClap 'farwire.clap'))
    } else {
        Write-Warning 'No administrator permission (or the copy failed). Installing to your user plug-in folders instead.'
    }
}
if (-not $installedTo) {
    Invoke-Expression (Copy-PluginsCommand $UserVst3 $UserClap)
    $installedTo = @((Join-Path $UserVst3 'farwire.vst3'), (Join-Path $UserClap 'farwire.clap'))
}
$installedTo | ForEach-Object { Done "installed $_" }

Write-Host ''
if ($version) { Write-Host "farwire v$version is installed." -ForegroundColor Green }
else { Write-Host 'farwire is installed.' -ForegroundColor Green }
if ($Build) { Write-Host '  This is a development build (its version ends in -dev): it is never offered updates.' -ForegroundColor Yellow }
Write-Host '  1. Open your DAW and rescan plug-ins (or restart it).'
Write-Host '  2. Add "farwire" as an effect on a track (VST3, or CLAP where your DAW supports it).'
Write-Host '  3. Open its window: start a session, or paste an invite link or code to join one.'
if ($Dist) { Write-Host "  The relay server and command-line tool are in $Dist" }
if ($installedTo[0] -like "$env:LOCALAPPDATA*") {
    Write-Host ''
    Write-Host '  Installed to your user plug-in folders. If your DAW does not find it, add this folder to its VST3 paths:'
    Write-Host "    $UserVst3"
}
