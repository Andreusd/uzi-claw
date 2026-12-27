<#
.SYNOPSIS
    Builds and installs UziClaw on Windows.
.DESCRIPTION
    Builds the release binaries (`uziclaw.exe` CLI/daemon and `uziclaww.exe` silent background
    launcher), installs them to `%LOCALAPPDATA%\UziClaw`, adds the directory to the user PATH,
    optionally registers login autostart in HKCU\...\Run using `uziclaww.exe` (no console flash),
    optionally adds Windows Firewall rules for the HTTPS Web UI (TCP 8005) and UziMesh
    (TCP 8765 / UDP 8766) on 192.168.0.0/24, and prints detected harnesses and Web UI PIN.
#>
[CmdletBinding()]
param(
    [switch]$Autostart,
    [switch]$AddFirewallRule,
    [switch]$StartNow,
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$ProjectDir = Split-Path -Parent $PSScriptRoot
$InstallDir = Join-Path $env:LOCALAPPDATA "UziClaw"
$BinDest = Join-Path $InstallDir "uziclaw.exe"
$LauncherDest = Join-Path $InstallDir "uziclaww.exe"

# Ensure Cargo is on PATH if installed in default rustup location
$CargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if ((Test-Path $CargoBin) -and ($env:PATH -notlike "*$CargoBin*")) {
    $env:PATH = "$CargoBin;$env:PATH"
}

if (-not $SkipBuild) {
    Write-Host "==> Building UziClaw (Rust release)..." -ForegroundColor Cyan
    Push-Location $ProjectDir
    try {
        cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

# Stop any running Rust uziclaw.exe cleanly before overwriting the binary
$existing = Get-Process -Name "uziclaw" -ErrorAction SilentlyContinue
if ($existing) {
    Write-Host "==> Stopping running UziClaw process..." -ForegroundColor Yellow
    $existing | Stop-Process -Force
    Start-Sleep -Milliseconds 400
}

Write-Host "==> Installing binaries to $InstallDir..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item -Force (Join-Path $ProjectDir "target\release\uziclaw.exe") $BinDest
Copy-Item -Force (Join-Path $ProjectDir "target\release\uziclaww.exe") $LauncherDest

# One-time migration of legacy repo-local runtime files into %APPDATA%\uziclaw
$ConfigDir = Join-Path $env:APPDATA "uziclaw"
New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
if ((-not (Test-Path (Join-Path $ConfigDir ".env"))) -and (Test-Path (Join-Path $ProjectDir ".env"))) {
    Write-Host "==> Migrating runtime config/data into $ConfigDir..." -ForegroundColor Cyan
    Copy-Item -Path (Join-Path $ProjectDir ".env") -Destination (Join-Path $ConfigDir ".env")
    foreach ($f in @("authorized_users.txt", "mesh_peers.json")) {
        $srcFile = Join-Path $ProjectDir $f
        $dstFile = Join-Path $ConfigDir $f
        if ((Test-Path $srcFile) -and (-not (Test-Path $dstFile))) {
            Copy-Item -Path $srcFile -Destination $dstFile
        }
    }
    foreach ($d in @("data", "media")) {
        $srcDir = Join-Path $ProjectDir $d
        $dstDir = Join-Path $ConfigDir $d
        if ((Test-Path $srcDir) -and (-not (Test-Path $dstDir))) {
            Copy-Item -Recurse -Path $srcDir -Destination $dstDir
        }
    }
}

# Add install directory to user PATH if missing
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ([string]::IsNullOrWhiteSpace($UserPath)) {
    [Environment]::SetEnvironmentVariable("Path", $InstallDir, "User")
    Write-Host "    Added $InstallDir to user PATH." -ForegroundColor Gray
} elseif ($UserPath -notlike "*$InstallDir*") {
    [Environment]::SetEnvironmentVariable("Path", "$UserPath;$InstallDir", "User")
    Write-Host "    Added $InstallDir to user PATH (open a new terminal to use `uziclaw` directly)." -ForegroundColor Gray
}

if ($Autostart) {
    Write-Host "==> Enabling Start on Login (HKCU Run -> uziclaww.exe, hidden console)..." -ForegroundColor Cyan
    $RunKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
    Set-ItemProperty -Path $RunKey -Name "UziClaw" -Value "`"$LauncherDest`""
}

if ($AddFirewallRule) {
    Write-Host "==> Ensuring Windows Firewall inbound rules (192.168.0.0/24)..." -ForegroundColor Cyan
    $rules = @(
        @{ Name = "UziClaw Web UI (TCP 8005)"; Protocol = "TCP"; Port = 8005 },
        @{ Name = "UziClaw UziMesh (TCP 8765)"; Protocol = "TCP"; Port = 8765 },
        @{ Name = "UziClaw UziMesh Discovery (UDP 8766)"; Protocol = "UDP"; Port = 8766 }
    )
    foreach ($r in $rules) {
        try {
            $existingRule = Get-NetFirewallRule -DisplayName $r.Name -ErrorAction SilentlyContinue
            if (-not $existingRule) {
                New-NetFirewallRule `
                    -DisplayName $r.Name `
                    -Direction Inbound `
                    -Protocol $r.Protocol `
                    -LocalPort $r.Port `
                    -RemoteAddress "192.168.0.0/24" `
                    -Profile Private `
                    -Action Allow | Out-Null
                Write-Host "    Created firewall rule: $($r.Name)" -ForegroundColor Green
            } else {
                Write-Host "    Firewall rule already exists: $($r.Name)" -ForegroundColor Gray
            }
        } catch {
            Write-Warning "Could not create firewall rule '$($r.Name)' (run PowerShell as Administrator to apply): $_"
        }
    }
}

Write-Host ""
Write-Host "==> Detected harnesses:" -ForegroundColor Cyan
& $BinDest harnesses | Out-Host

Write-Host "==> Web UI PIN:" -ForegroundColor Cyan
& $BinDest pin | Out-Host

if ($StartNow) {
    Write-Host ""
    Write-Host "==> Starting UziClaw silently in background via uziclaww.exe..." -ForegroundColor Cyan
    Start-Process -FilePath $LauncherDest
}
