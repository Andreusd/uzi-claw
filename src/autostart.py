"""Cross-platform OS auto-start management for UziClaw (Windows Registry & Linux systemd)."""

from __future__ import annotations

from dataclasses import dataclass
import logging
import os
from pathlib import Path
import shutil
import subprocess
import sys
from typing import Optional

logger = logging.getLogger(__name__)

PROJECT_ROOT = Path(__file__).resolve().parent.parent

WINDOWS_RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
WINDOWS_STARTUP_APPROVED_KEY = (
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
)
WINDOWS_VALUE_NAME = "UziClaw"

LINUX_SERVICE_NAME = "uziclaw.service"
LINUX_ENABLED_STATES = frozenset(
    {"enabled", "enabled-runtime", "linked", "linked-runtime"}
)
LINUX_DISABLED_STATES = frozenset(
    {
        "disabled",
        "disabled-runtime",
        "masked",
        "masked-runtime",
        "static",
        "indirect",
        "generated",
    }
)
_SYSTEMD_UNAVAILABLE_MARKERS = (
    "failed to connect to bus",
    "system has not been booted with systemd",
    "transport endpoint is not connected",
    "could not connect to bus",
)
_UNIT_NOT_FOUND_DETAIL = "systemd unit not installed yet"


@dataclass(frozen=True)
class AutostartStatus:
    """Represents whether OS auto-start is supported and currently enabled."""

    supported: bool
    enabled: bool
    detail: str = ""


def get_autostart_label(platform_name: Optional[str] = None) -> str:
    """Return a clean platform-appropriate tray menu label (no underscores/emojis)."""
    plat = platform_name or sys.platform
    if plat == "win32":
        return "Start with Windows"
    if plat.startswith("linux"):
        return "Start with Linux"
    return "Start on Login"


# ---------------------------------------------------------------------------
# Windows backend (HKCU Run + StartupApproved\Run)
# ---------------------------------------------------------------------------


def _resolve_windows_pythonw(executable: Optional[str] = None) -> str:
    """Resolve pythonw.exe next to the active Python interpreter for windowless startup."""
    py_exe = Path(executable or sys.executable)
    candidate = py_exe.with_name("pythonw.exe")
    return str(candidate if candidate.exists() else py_exe)


def build_windows_startup_command(
    project_root: Optional[Path] = None,
    pythonw_exe: Optional[str] = None,
) -> str:
    """Build the quoted HKCU Run command string to launch UziClaw silently."""
    root = project_root or PROJECT_ROOT
    py = pythonw_exe or _resolve_windows_pythonw()
    main_script = root / "main.py"
    return f'"{py}" "{main_script}"'


def _is_windows_startup_approved(
    winreg_mod,
    value_name: str = WINDOWS_VALUE_NAME,
) -> bool:
    """Return False if Windows Task Manager / Settings disabled the Run entry."""
    try:
        with winreg_mod.OpenKey(
            winreg_mod.HKEY_CURRENT_USER,
            WINDOWS_STARTUP_APPROVED_KEY,
            0,
            winreg_mod.KEY_READ,
        ) as key:
            data, _ = winreg_mod.QueryValueEx(key, value_name)
    except FileNotFoundError:
        return True
    except OSError:
        return True

    if isinstance(data, (bytes, bytearray)) and len(data) >= 1:
        # Windows uses even lead bytes (0x02 / 0x06) for enabled and odd (0x03 / 0x07) for disabled.
        return (data[0] & 1) == 0
    return True


def _clear_windows_startup_approved(
    winreg_mod,
    value_name: str = WINDOWS_VALUE_NAME,
) -> None:
    """Remove any StartupApproved override so Windows treats the Run entry as enabled."""
    try:
        with winreg_mod.OpenKey(
            winreg_mod.HKEY_CURRENT_USER,
            WINDOWS_STARTUP_APPROVED_KEY,
            0,
            winreg_mod.KEY_SET_VALUE,
        ) as key:
            winreg_mod.DeleteValue(key, value_name)
    except FileNotFoundError:
        pass
    except OSError as e:
        logger.debug("Could not clear StartupApproved entry for %s: %s", value_name, e)


def _get_windows_autostart_status() -> AutostartStatus:
    try:
        import winreg
    except ImportError as e:
        return AutostartStatus(supported=False, enabled=False, detail=str(e))

    try:
        with winreg.OpenKey(
            winreg.HKEY_CURRENT_USER,
            WINDOWS_RUN_KEY,
            0,
            winreg.KEY_READ,
        ) as key:
            value, _ = winreg.QueryValueEx(key, WINDOWS_VALUE_NAME)
    except FileNotFoundError:
        return AutostartStatus(supported=True, enabled=False, detail="HKCU Run")
    except OSError as e:
        return AutostartStatus(supported=False, enabled=False, detail=str(e))

    if not isinstance(value, str) or not value.strip():
        return AutostartStatus(supported=True, enabled=False, detail="HKCU Run")

    if not _is_windows_startup_approved(winreg, WINDOWS_VALUE_NAME):
        return AutostartStatus(
            supported=True,
            enabled=False,
            detail="Disabled in Windows Startup Apps",
        )

    return AutostartStatus(supported=True, enabled=True, detail="HKCU Run")


def _set_windows_autostart(enabled: bool) -> tuple[bool, str]:
    try:
        import winreg
    except ImportError as e:
        return False, f"winreg unavailable: {e}"

    try:
        if enabled:
            cmd = build_windows_startup_command()
            with winreg.CreateKeyEx(
                winreg.HKEY_CURRENT_USER,
                WINDOWS_RUN_KEY,
                0,
                winreg.KEY_SET_VALUE,
            ) as key:
                winreg.SetValueEx(key, WINDOWS_VALUE_NAME, 0, winreg.REG_SZ, cmd)
            _clear_windows_startup_approved(winreg, WINDOWS_VALUE_NAME)
            return True, "Enabled UziClaw auto-start with Windows."

        try:
            with winreg.OpenKey(
                winreg.HKEY_CURRENT_USER,
                WINDOWS_RUN_KEY,
                0,
                winreg.KEY_SET_VALUE,
            ) as key:
                winreg.DeleteValue(key, WINDOWS_VALUE_NAME)
        except FileNotFoundError:
            pass
        _clear_windows_startup_approved(winreg, WINDOWS_VALUE_NAME)
        return True, "Disabled UziClaw auto-start with Windows."
    except OSError as e:
        return False, f"Windows Registry error: {e}"


# ---------------------------------------------------------------------------
# Linux backend (systemd --user)
# ---------------------------------------------------------------------------


def get_linux_unit_path() -> Path:
    """Return ~/.config/systemd/user/uziclaw.service (respecting XDG_CONFIG_HOME)."""
    xdg_config = os.environ.get("XDG_CONFIG_HOME", "").strip()
    base = Path(xdg_config) if xdg_config else (Path.home() / ".config")
    return base / "systemd" / "user" / LINUX_SERVICE_NAME


def _systemd_escape_path(path: Path | str) -> str:
    """Escape percent signs for systemd unit files and quote if whitespace is present."""
    raw = str(path).replace("%", "%%")
    if any(ch.isspace() for ch in raw):
        escaped = raw.replace("\\", "\\\\").replace('"', '\\"')
        return f'"{escaped}"'
    return raw


def render_linux_service_unit(
    project_root: Optional[Path] = None,
    python_exe: Optional[str] = None,
) -> str:
    """Render a systemd --user service unit matching this checkout and Python interpreter."""
    root = project_root or PROJECT_ROOT
    py = python_exe or sys.executable
    main_script = root / "main.py"

    working_dir = _systemd_escape_path(root)
    exec_start = f"{_systemd_escape_path(py)} {_systemd_escape_path(main_script)}"

    return (
        "[Unit]\n"
        "Description=UziClaw Telegram Agent Bridge\n"
        "After=network-online.target\n"
        "Wants=network-online.target\n"
        "\n"
        "[Service]\n"
        "Type=simple\n"
        f"WorkingDirectory={working_dir}\n"
        f"ExecStart={exec_start}\n"
        "Restart=always\n"
        "RestartSec=5s\n"
        "Environment=PYTHONUNBUFFERED=1\n"
        "Environment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin\n"
        "Environment=SSH_AUTH_SOCK=%t/gcr/ssh\n"
        "Environment=GIT_TERMINAL_PROMPT=0\n"
        "PassEnvironment=SSH_AUTH_SOCK\n"
        "\n"
        "[Install]\n"
        "WantedBy=default.target\n"
    )


def _run_systemctl_user(
    args: list[str],
    timeout: float = 2.0,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["systemctl", "--user", *args],
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )


def _is_systemd_unavailable_output(combined_lower: str) -> bool:
    return any(marker in combined_lower for marker in _SYSTEMD_UNAVAILABLE_MARKERS)


def _install_linux_service_unit(
    project_root: Optional[Path] = None,
    python_exe: Optional[str] = None,
) -> tuple[bool, str]:
    """Write ~/.config/systemd/user/uziclaw.service and run daemon-reload."""
    unit_path = get_linux_unit_path()
    try:
        unit_path.parent.mkdir(parents=True, exist_ok=True)
        unit_path.write_text(
            render_linux_service_unit(project_root=project_root, python_exe=python_exe),
            encoding="utf-8",
        )
    except OSError as e:
        return False, f"Failed to write {unit_path}: {e}"

    try:
        reload_res = _run_systemctl_user(["daemon-reload"], timeout=5.0)
    except FileNotFoundError:
        return False, "systemctl not found"
    except subprocess.TimeoutExpired:
        return False, "systemctl --user daemon-reload timed out"
    except OSError as e:
        return False, f"Failed to run systemctl daemon-reload: {e}"

    if reload_res.returncode != 0:
        err = (reload_res.stderr or reload_res.stdout or "").strip()
        return False, err or f"systemctl daemon-reload exited with code {reload_res.returncode}"

    logger.info("Installed systemd user unit at %s", unit_path)
    return True, f"Installed {unit_path}"


def _get_linux_autostart_status(timeout: float = 2.0) -> AutostartStatus:
    if not shutil.which("systemctl"):
        return AutostartStatus(supported=False, enabled=False, detail="systemctl not found")

    try:
        res = _run_systemctl_user(["is-enabled", LINUX_SERVICE_NAME], timeout=timeout)
    except FileNotFoundError:
        return AutostartStatus(supported=False, enabled=False, detail="systemctl not found")
    except subprocess.TimeoutExpired:
        return AutostartStatus(supported=False, enabled=False, detail="systemctl timed out")
    except OSError as e:
        return AutostartStatus(supported=False, enabled=False, detail=str(e))

    stdout_lines = [line.strip().lower() for line in (res.stdout or "").splitlines() if line.strip()]
    state = stdout_lines[0] if stdout_lines else ""
    combined_lower = f"{res.stdout or ''}\n{res.stderr or ''}".lower()

    if _is_systemd_unavailable_output(combined_lower):
        err_line = (res.stderr or res.stdout or "systemd user bus unavailable").strip().splitlines()[0]
        return AutostartStatus(supported=False, enabled=False, detail=err_line)

    if state in LINUX_ENABLED_STATES:
        return AutostartStatus(supported=True, enabled=True, detail=f"systemd ({state})")

    if state in LINUX_DISABLED_STATES:
        return AutostartStatus(supported=True, enabled=False, detail=f"systemd ({state})")

    if (
        state == "not-found"
        or res.returncode == 4
        or "no such file or directory" in combined_lower
        or "does not exist" in combined_lower
    ):
        return AutostartStatus(supported=True, enabled=False, detail=_UNIT_NOT_FOUND_DETAIL)

    # Unknown output/error: keep tray resilient
    err_detail = state or (res.stderr or "").strip() or f"systemctl exit {res.returncode}"
    return AutostartStatus(supported=False, enabled=False, detail=err_detail)


def _set_linux_autostart(enabled: bool, timeout: float = 5.0) -> tuple[bool, str]:
    if not shutil.which("systemctl"):
        return False, "systemctl not found"

    if enabled:
        current = _get_linux_autostart_status(timeout=min(timeout, 2.0))
        if not current.supported:
            return False, current.detail or "systemd user service is not available"
        if current.detail == _UNIT_NOT_FOUND_DETAIL:
            ok, install_msg = _install_linux_service_unit()
            if not ok:
                return False, install_msg

        try:
            res = _run_systemctl_user(["enable", LINUX_SERVICE_NAME], timeout=timeout)
        except FileNotFoundError:
            return False, "systemctl not found"
        except subprocess.TimeoutExpired:
            return False, "systemctl --user enable timed out"
        except OSError as e:
            return False, str(e)

        if res.returncode != 0:
            err = (res.stderr or res.stdout or "").strip()
            return False, err or f"systemctl enable exited with code {res.returncode}"
        return True, "Enabled UziClaw auto-start with Linux."

    try:
        res = _run_systemctl_user(["disable", LINUX_SERVICE_NAME], timeout=timeout)
    except FileNotFoundError:
        return False, "systemctl not found"
    except subprocess.TimeoutExpired:
        return False, "systemctl --user disable timed out"
    except OSError as e:
        return False, str(e)

    if res.returncode != 0:
        combined_lower = f"{res.stdout or ''}\n{res.stderr or ''}".lower()
        if (
            res.returncode == 4
            or "no such file or directory" in combined_lower
            or "does not exist" in combined_lower
            or "not-found" in combined_lower
        ):
            return True, "UziClaw auto-start is already disabled."
        err = (res.stderr or res.stdout or "").strip()
        return False, err or f"systemctl disable exited with code {res.returncode}"

    return True, "Disabled UziClaw auto-start with Linux."


# ---------------------------------------------------------------------------
# Public cross-platform API
# ---------------------------------------------------------------------------


def get_autostart_status() -> AutostartStatus:
    """Inspect current OS auto-start support and state."""
    if sys.platform == "win32":
        return _get_windows_autostart_status()
    if sys.platform.startswith("linux"):
        return _get_linux_autostart_status()
    return AutostartStatus(supported=False, enabled=False, detail=f"Unsupported platform: {sys.platform}")


def is_autostart_supported() -> bool:
    """Return True if OS auto-start can be configured on this host."""
    return get_autostart_status().supported


def is_autostart_enabled() -> bool:
    """Return True if OS auto-start is currently enabled."""
    status = get_autostart_status()
    return status.supported and status.enabled


def set_autostart(enabled: bool) -> tuple[bool, str]:
    """Enable or disable OS auto-start without stopping the running process."""
    if sys.platform == "win32":
        return _set_windows_autostart(enabled)
    if sys.platform.startswith("linux"):
        return _set_linux_autostart(enabled)
    return False, f"Auto-start is not supported on platform '{sys.platform}'."
