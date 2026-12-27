<#
.SYNOPSIS
    Fast incremental build, staged install, and zero-race graceful reload for UziClaw on Windows.
.DESCRIPTION
    Mirrors scripts/redeploy.sh with full parity for Windows:
      1. Runs unit tests (`cargo test --bin uziclaw --quiet`) unless -NoTest is passed.
      2. Builds `uziclaw.exe` and `uziclaww.exe` using `--profile fast` (or `--release` with -Release).
      3. Stages binaries to `%LOCALAPPDATA%\UziClaw\uziclaw.exe.new` and `uziclaww.exe.new`.
      4. Spawns a detached hidden PowerShell helper that:
         a) Triggers graceful drain via `uziclaw.exe reload` (`%APPDATA%\uziclaw\.reload_requested`),
            waiting for active Telegram turns and UziMesh jobs to finish before exiting.
         b) Waits up to 600s (polling every 500ms) for the old `uziclaw.exe` PID(s) to exit cleanly.
         c) Moves `uziclaw.exe.new` -> `uziclaw.exe` and `uziclaww.exe.new` -> `uziclaww.exe`
            with a retry loop in case an AV scanner or file handle lingers briefly.
         d) Launches `%LOCALAPPDATA%\UziClaw\uziclaww.exe`.
.EXAMPLE
    .\scripts\redeploy.ps1
.EXAMPLE
    .\scripts\redeploy.ps1 -NoTest
.EXAMPLE
    .\scripts\redeploy.ps1 -Release
#>
[CmdletBinding()]
param(
    [switch]$NoTest,
    [switch]$Release
)

$ErrorActionPreference = "Stop"

$ProjectDir = Split-Path -Parent $PSScriptRoot
$InstallDir = Join-Path $env:LOCALAPPDATA "UziClaw"
$BinDest = Join-Path $InstallDir "uziclaw.exe"
$LauncherDest = Join-Path $InstallDir "uziclaww.exe"
$BinNew = "$BinDest.new"
$LauncherNew = "$LauncherDest.new"
$LogDir = Join-Path $env:APPDATA "uziclaw"
$RedeployLog = Join-Path $LogDir "redeploy.log"

# Ensure Cargo is on PATH if installed in default rustup location
$CargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if ((Test-Path $CargoBin) -and ($env:PATH -notlike "*$CargoBin*")) {
    $env:PATH = "$CargoBin;$env:PATH"
}

$Profile = if ($Release) { "release" } else { "fast" }

Push-Location $ProjectDir
try {
    if (-not $NoTest) {
        Write-Host "==> Running unit tests..." -ForegroundColor Cyan
        cargo test --bin uziclaw --quiet
        if ($LASTEXITCODE -ne 0) {
            throw "cargo test --bin uziclaw failed with exit code $LASTEXITCODE"
        }
    }

    Write-Host "==> Building uziclaw and uziclaww (profile=$Profile)..." -ForegroundColor Cyan
    if ($Release) {
        cargo build --release --bin uziclaw --bin uziclaww
    } else {
        cargo build --profile fast --bin uziclaw --bin uziclaww
    }
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build (profile=$Profile) failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
}

$TargetDir = Join-Path $ProjectDir "target\$Profile"
$BinSrc = Join-Path $TargetDir "uziclaw.exe"
$LauncherSrc = Join-Path $TargetDir "uziclaww.exe"

if (-not (Test-Path $BinSrc)) {
    throw "Built binary not found: $BinSrc"
}
if (-not (Test-Path $LauncherSrc)) {
    throw "Built launcher not found: $LauncherSrc"
}

Write-Host "==> Staging binaries to $InstallDir (*.exe.new)..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
New-Item -ItemType Directory -Force -Path $LogDir | Out-Null

# One-time migration of legacy repo-local runtime files into %APPDATA%\uziclaw
if ((-not (Test-Path (Join-Path $LogDir ".env"))) -and (Test-Path (Join-Path $ProjectDir ".env"))) {
    Write-Host "==> Migrating runtime config/data into $LogDir..." -ForegroundColor Cyan
    Copy-Item -Path (Join-Path $ProjectDir ".env") -Destination (Join-Path $LogDir ".env")
    foreach ($f in @("authorized_users.txt", "mesh_peers.json")) {
        $srcFile = Join-Path $ProjectDir $f
        $dstFile = Join-Path $LogDir $f
        if ((Test-Path $srcFile) -and (-not (Test-Path $dstFile))) {
            Copy-Item -Path $srcFile -Destination $dstFile
        }
    }
    foreach ($d in @("data", "media")) {
        $srcDir = Join-Path $ProjectDir $d
        $dstDir = Join-Path $LogDir $d
        if ((Test-Path $srcDir) -and (-not (Test-Path $dstDir))) {
            Copy-Item -Recurse -Path $srcDir -Destination $dstDir
        }
    }
}

Copy-Item -Force $BinSrc $BinNew
Copy-Item -Force $LauncherSrc $LauncherNew

# Capture existing uziclaw.exe PIDs before spawning the detached helper
$OldPids = @(Get-Process -Name "uziclaw" -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)
$OldPidsLiteral = if ($OldPids.Count -gt 0) { "@($($OldPids -join ','))" } else { "@()" }

function ConvertTo-PsSingleQuoted([string]$Value) {
    return "'" + ($Value -replace "'", "''") + "'"
}

$HelperScript = @"
`$ErrorActionPreference = 'Stop'
`$binDest      = $(ConvertTo-PsSingleQuoted $BinDest)
`$launcherDest = $(ConvertTo-PsSingleQuoted $LauncherDest)
`$binNew       = $(ConvertTo-PsSingleQuoted $BinNew)
`$launcherNew  = $(ConvertTo-PsSingleQuoted $LauncherNew)
`$logFile      = $(ConvertTo-PsSingleQuoted $RedeployLog)
`$oldPids      = $OldPidsLiteral

function Write-Log([string]`$msg) {
    `$ts = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
    Add-Content -Path `$logFile -Value "[`$ts] `$msg" -ErrorAction SilentlyContinue
}

function Move-WithRetry([string]`$src, [string]`$dst, [int]`$maxAttempts = 30, [int]`$delayMs = 500) {
    for (`$i = 1; `$i -le `$maxAttempts; `$i++) {
        try {
            Move-Item -Force -Path `$src -Destination `$dst -ErrorAction Stop
            return
        } catch {
            if (`$i -eq `$maxAttempts) {
                throw "Failed to move `$src -> `$dst after `$maxAttempts attempts: `$_"
            }
            Start-Sleep -Milliseconds `$delayMs
        }
    }
}

try {
    Write-Log "Redeploy helper started (old PIDs: `$(`$oldPids -join ', '))."

    if (`$oldPids.Count -gt 0) {
        `$reloadBin = if (Test-Path `$binDest) { `$binDest } else { `$binNew }
        Write-Log "Triggering graceful reload via `$reloadBin reload..."
        & `$reloadBin reload 2>&1 | ForEach-Object { Write-Log "reload: `$_" }

        `$deadline = (Get-Date).AddSeconds(600)
        while ((Get-Date) -lt `$deadline) {
            `$alive = @()
            foreach (`$p in `$oldPids) {
                if (Get-Process -Id `$p -ErrorAction SilentlyContinue) {
                    `$alive += `$p
                }
            }
            if (`$alive.Count -eq 0) {
                Write-Log "Old uziclaw.exe process(es) exited cleanly."
                break
            }
            Start-Sleep -Milliseconds 500
        }

        `$stillAlive = @()
        foreach (`$p in `$oldPids) {
            if (Get-Process -Id `$p -ErrorAction SilentlyContinue) {
                `$stillAlive += `$p
            }
        }
        if (`$stillAlive.Count -gt 0) {
            Write-Log "Timed out after 600s waiting for PID(s): `$(`$stillAlive -join ', '). Aborting swap."
            exit 1
        }
    } else {
        Write-Log "No running uziclaw.exe detected; proceeding directly to swap and launch."
    }

    Write-Log "Swapping staged binaries into place..."
    Move-WithRetry -src `$binNew -dst `$binDest
    Move-WithRetry -src `$launcherNew -dst `$launcherDest

    Write-Log "Launching `$launcherDest..."
    Start-Process -FilePath `$launcherDest
    Write-Log "Redeploy completed successfully."
} catch {
    Write-Log "ERROR: `$_"
    exit 1
}
"@

$EncodedHelper = [Convert]::ToBase64String([System.Text.Encoding]::Unicode.GetBytes($HelperScript))
$HelperArgs = @("-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", $EncodedHelper)
$HelperCmdLine = "powershell.exe " + ($HelperArgs -join " ")

Write-Host "==> Spawning detached graceful reload & swap helper..." -ForegroundColor Cyan
# Prefer WMI/CIM Win32_Process.Create so the helper runs outside any caller Job Object
# (e.g., agent command runners with KILL_ON_JOB_CLOSE) while staying in Session 1 / WinSta0\Default.
$HelperPid = $null
try {
    $Startup = New-CimInstance -ClassName Win32_ProcessStartup -Property @{ ShowWindow = [uint16]0 } -ClientOnly
    $CreateRes = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
        CommandLine               = $HelperCmdLine
        ProcessStartupInformation = $Startup
    }
    if ($CreateRes.ReturnValue -eq 0 -and $CreateRes.ProcessId) {
        $HelperPid = $CreateRes.ProcessId
    } else {
        throw "Win32_Process.Create returned code $($CreateRes.ReturnValue)"
    }
} catch {
    Write-Warning "CIM detached launch unavailable ($_); falling back to Start-Process -WindowStyle Hidden."
    $Proc = Start-Process -FilePath "powershell.exe" -WindowStyle Hidden -PassThru -ArgumentList $HelperArgs
    $HelperPid = $Proc.Id
}

if ($OldPids.Count -gt 0) {
    Write-Host "==> Graceful reload scheduled for uziclaw.exe PID(s): $($OldPids -join ', ') (helper PID: $HelperPid)." -ForegroundColor Green
    Write-Host "    Active Telegram turns and UziMesh jobs will finish before swap and relaunch." -ForegroundColor Gray
} else {
    Write-Host "==> Swap and launch scheduled (no prior uziclaw.exe running; helper PID: $HelperPid)." -ForegroundColor Green
}
Write-Host "    Helper log: $RedeployLog" -ForegroundColor Gray
