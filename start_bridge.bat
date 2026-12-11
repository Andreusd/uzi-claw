@echo off
cd /d "%~dp0"

:: Terminate any existing UziClaw instance (by PID file or exact main.py path)
powershell -NoProfile -Command "$root = '%~dp0'.TrimEnd('\'); $main = Join-Path $root 'main.py'; $pidFile = Join-Path $root 'data\uziclaw.pid'; $pids = @(); if (Test-Path $pidFile) { $raw = (Get-Content $pidFile -ErrorAction SilentlyContinue | Select-Object -First 1); if ($raw -match '^\d+$') { $pids += [int]$raw } }; Get-CimInstance Win32_Process | Where-Object { ($_.Name -match '^pythonw?\.exe$') -and (($_.CommandLine -like ('*' + $main + '*')) -or ($pids -contains $_.ProcessId)) } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }" >nul 2>&1

:: Small delay to ensure Telegram network socket clean close
timeout /t 1 /nobreak >nul 2>&1

:: Launch pythonw in background with full main.py path (no CMD window)
start "" pythonw "%~dp0main.py"

exit /b 0
