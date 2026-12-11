@echo off
echo Stopping UziClaw Telegram Bridge...
powershell -NoProfile -Command "$root = '%~dp0'.TrimEnd('\'); $main = Join-Path $root 'main.py'; $pidFile = Join-Path $root 'data\uziclaw.pid'; $pids = @(); if (Test-Path $pidFile) { $raw = (Get-Content $pidFile -ErrorAction SilentlyContinue | Select-Object -First 1); if ($raw -match '^\d+$') { $pids += [int]$raw } }; Get-CimInstance Win32_Process | Where-Object { ($_.Name -match '^pythonw?\.exe$') -and (($_.CommandLine -like ('*' + $main + '*')) -or ($pids -contains $_.ProcessId)) } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }; Remove-Item $pidFile -Force -ErrorAction SilentlyContinue"
echo Done.
