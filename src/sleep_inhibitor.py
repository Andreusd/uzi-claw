"""Cross-platform sleep prevention while UziClaw is actively executing tasks.

Uses reference counting so concurrent tasks (chat turns, scheduled jobs,
UziMesh remote jobs, and terminal commands) share a single OS wake-lock that is
acquired on the first active task and released as soon as all tasks finish.

Platform backends:
- Windows: PowerCreateRequest / PowerSetRequest (SystemRequired + ExecutionRequired
  for Modern Standby S0 compatibility), with fallback to SetThreadExecutionState.
- Linux: systemd-inhibit (--what=idle:sleep --mode=block) guarding a pipe-fed
  helper process so the lock releases cleanly on exit or crash.
- macOS: caffeinate -i -w <pid>.
"""

from __future__ import annotations

import atexit
import ctypes
import logging
import os
import shutil
import subprocess
import sys
import threading
from typing import Any, Optional

from .config import PREVENT_SLEEP_WHILE_BUSY

logger = logging.getLogger(__name__)

# Win32 constants
_POWER_REQUEST_CONTEXT_VERSION = 0
_POWER_REQUEST_CONTEXT_SIMPLE_STRING = 0x00000001
_POWER_REQUEST_SYSTEM_REQUIRED = 1
_POWER_REQUEST_EXECUTION_REQUIRED = 3

_ES_CONTINUOUS = 0x80000000
_ES_SYSTEM_REQUIRED = 0x00000001


class _HoldContext:
    """Context manager supporting both `with` and `async with`."""

    def __init__(self, inhibitor: "SleepInhibitor", reason: str) -> None:
        self._inhibitor = inhibitor
        self._reason = reason
        self._acquired = False

    def __enter__(self) -> "_HoldContext":
        self._acquired = self._inhibitor.acquire(self._reason)
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        if self._acquired:
            self._acquired = False
            self._inhibitor.release(self._reason)

    async def __aenter__(self) -> "_HoldContext":
        return self.__enter__()

    async def __aexit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self.__exit__(exc_type, exc_val, exc_tb)


def _build_windows_reason_context(reason_text: str) -> Any:
    """Build an ABI-exact Win32 REASON_CONTEXT structure for PowerCreateRequest."""
    from ctypes import wintypes

    class _DetailedReason(ctypes.Structure):
        _fields_ = [
            ("LocalizedReasonModule", wintypes.HMODULE),
            ("LocalizedReasonId", wintypes.ULONG),
            ("ReasonStringCount", wintypes.ULONG),
            ("ReasonStrings", ctypes.POINTER(wintypes.LPWSTR)),
        ]

    class _ReasonUnion(ctypes.Union):
        _fields_ = [
            ("Detailed", _DetailedReason),
            ("SimpleReasonString", wintypes.LPWSTR),
        ]

    class _REASON_CONTEXT(ctypes.Structure):
        _fields_ = [
            ("Version", wintypes.ULONG),
            ("Flags", wintypes.DWORD),
            ("Reason", _ReasonUnion),
        ]

    ctx = _REASON_CONTEXT()
    ctx.Version = _POWER_REQUEST_CONTEXT_VERSION
    ctx.Flags = _POWER_REQUEST_CONTEXT_SIMPLE_STRING
    ctx.Reason.SimpleReasonString = reason_text
    return ctx


def _is_invalid_handle(handle: Any) -> bool:
    if not handle:
        return True
    try:
        val = int(handle)
    except (TypeError, ValueError):
        return True
    return val in (0, -1, 0xFFFFFFFF, 0xFFFFFFFFFFFFFFFF)


class SleepInhibitor:
    """Thread-safe, reference-counted OS sleep inhibitor."""

    def __init__(
        self,
        enabled: bool = True,
        reason: str = "UziClaw active task",
        platform: Optional[str] = None,
    ) -> None:
        self._enabled = bool(enabled)
        self._default_reason = reason
        self._platform = platform if platform is not None else sys.platform
        self._lock = threading.Lock()
        self._ref_count = 0
        self._os_lock_active = False

        # Windows backend state
        self._win_handle: Any = None
        self._win_set_requests: list[int] = []
        self._win_used_stes: bool = False

        # POSIX (Linux/macOS) subprocess backend state
        self._proc: Optional[subprocess.Popen[Any]] = None

    @property
    def enabled(self) -> bool:
        return self._enabled

    @property
    def active_count(self) -> int:
        with self._lock:
            return self._ref_count

    @property
    def is_active(self) -> bool:
        with self._lock:
            return self._os_lock_active

    def hold(self, reason: str = "task") -> _HoldContext:
        """Return a sync/async context manager that inhibits sleep while held."""
        return _HoldContext(self, reason)

    def acquire(self, reason: str = "task") -> bool:
        """Increment ref-count and engage the OS wake-lock on 0 -> 1."""
        if not self._enabled:
            return False

        with self._lock:
            self._ref_count += 1
            if self._ref_count == 1:
                self._os_lock_active = self._acquire_os_lock()
                if self._os_lock_active:
                    logger.info("Sleep prevention engaged (%s)", reason)
                else:
                    logger.debug("Sleep prevention could not be engaged (%s)", reason)
            else:
                logger.debug("Sleep prevention refcount incremented to %d (%s)", self._ref_count, reason)
            return True

    def release(self, reason: str = "task") -> None:
        """Decrement ref-count and release the OS wake-lock on 1 -> 0."""
        with self._lock:
            if self._ref_count <= 0:
                return
            self._ref_count -= 1
            if self._ref_count == 0:
                was_active = self._os_lock_active
                self._release_os_lock()
                self._os_lock_active = False
                if was_active:
                    logger.info("Sleep prevention released (%s)", reason)
            else:
                logger.debug("Sleep prevention refcount decremented to %d (%s)", self._ref_count, reason)

    def release_all(self) -> None:
        """Force-release any active OS wake-lock and reset reference count."""
        with self._lock:
            was_active = self._os_lock_active
            self._ref_count = 0
            self._release_os_lock()
            self._os_lock_active = False
            if was_active:
                logger.info("Sleep prevention force-released")

    # ------------------------------------------------------------------
    # Platform-specific backends (must be called while holding self._lock)
    # ------------------------------------------------------------------

    def _acquire_os_lock(self) -> bool:
        try:
            if self._platform == "win32":
                return self._acquire_windows()
            if self._platform.startswith("linux"):
                return self._acquire_linux()
            if self._platform == "darwin":
                return self._acquire_macos()
        except Exception as e:
            logger.warning("Failed to engage OS sleep prevention: %s", e)
        return False

    def _release_os_lock(self) -> None:
        try:
            if self._platform == "win32":
                self._release_windows()
            elif self._platform.startswith("linux") or self._platform == "darwin":
                self._release_subprocess()
        except Exception as e:
            logger.warning("Failed to release OS sleep prevention: %s", e)

    def _acquire_windows(self) -> bool:
        from ctypes import wintypes

        kernel32 = getattr(ctypes, "windll", None)
        if kernel32 is None:
            return False
        k32 = kernel32.kernel32

        # Primary: PowerCreateRequest (handle-based, thread-agnostic, Modern Standby S0 aware)
        try:
            ctx = _build_windows_reason_context(self._default_reason)
            k32.PowerCreateRequest.argtypes = [ctypes.c_void_p]
            k32.PowerCreateRequest.restype = wintypes.HANDLE
            k32.PowerSetRequest.argtypes = [wintypes.HANDLE, ctypes.c_int]
            k32.PowerSetRequest.restype = wintypes.BOOL
            k32.PowerClearRequest.argtypes = [wintypes.HANDLE, ctypes.c_int]
            k32.PowerClearRequest.restype = wintypes.BOOL
            k32.CloseHandle.argtypes = [wintypes.HANDLE]
            k32.CloseHandle.restype = wintypes.BOOL

            handle = k32.PowerCreateRequest(ctypes.byref(ctx))
            if not _is_invalid_handle(handle):
                set_reqs: list[int] = []
                for req_type in (_POWER_REQUEST_SYSTEM_REQUIRED, _POWER_REQUEST_EXECUTION_REQUIRED):
                    if k32.PowerSetRequest(handle, req_type):
                        set_reqs.append(req_type)
                if set_reqs:
                    self._win_handle = handle
                    self._win_set_requests = set_reqs
                    self._win_used_stes = False
                    return True
                k32.CloseHandle(handle)
        except Exception as e:
            logger.debug("PowerCreateRequest unavailable, falling back to SetThreadExecutionState: %s", e)

        # Fallback: SetThreadExecutionState
        try:
            k32.SetThreadExecutionState.argtypes = [wintypes.DWORD]
            k32.SetThreadExecutionState.restype = wintypes.DWORD
            res = k32.SetThreadExecutionState(_ES_CONTINUOUS | _ES_SYSTEM_REQUIRED)
            if res:
                self._win_used_stes = True
                return True
        except Exception as e:
            logger.debug("SetThreadExecutionState failed: %s", e)

        return False

    def _release_windows(self) -> None:
        kernel32 = getattr(ctypes, "windll", None)
        k32 = kernel32.kernel32 if kernel32 is not None else None

        if self._win_handle is not None and k32 is not None:
            handle = self._win_handle
            reqs = list(self._win_set_requests)
            self._win_handle = None
            self._win_set_requests = []
            for req_type in reqs:
                try:
                    k32.PowerClearRequest(handle, req_type)
                except Exception:
                    pass
            try:
                k32.CloseHandle(handle)
            except Exception:
                pass

        if self._win_used_stes and k32 is not None:
            self._win_used_stes = False
            try:
                k32.SetThreadExecutionState(_ES_CONTINUOUS)
            except Exception:
                pass

    def _acquire_linux(self) -> bool:
        inhibit_bin = shutil.which("systemd-inhibit")
        if not inhibit_bin:
            logger.debug("systemd-inhibit not found; skipping Linux sleep prevention.")
            return False

        # Use a stdin-blocking child so if UziClaw dies/crashes, EOF releases the lock automatically
        cat_bin = shutil.which("cat")
        hold_cmd = [cat_bin] if cat_bin else [sys.executable, "-c", "import sys; sys.stdin.read()"]

        cmd = [
            inhibit_bin,
            "--what=idle:sleep",
            "--who=UziClaw",
            f"--why={self._default_reason}",
            "--mode=block",
            *hold_cmd,
        ]
        try:
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
            self._proc = proc
            return True
        except Exception as e:
            logger.debug("Failed to launch systemd-inhibit: %s", e)
            return False

    def _acquire_macos(self) -> bool:
        caffeinate_bin = shutil.which("caffeinate")
        if not caffeinate_bin:
            logger.debug("caffeinate not found; skipping macOS sleep prevention.")
            return False

        cmd = [caffeinate_bin, "-i", "-w", str(os.getpid())]
        try:
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
            self._proc = proc
            return True
        except Exception as e:
            logger.debug("Failed to launch caffeinate: %s", e)
            return False

    def _release_subprocess(self) -> None:
        proc = self._proc
        self._proc = None
        if proc is None:
            return

        if proc.stdin is not None:
            try:
                proc.stdin.close()
            except Exception:
                pass

        if proc.poll() is None:
            try:
                proc.wait(timeout=1.0)
            except subprocess.TimeoutExpired:
                try:
                    proc.terminate()
                    proc.wait(timeout=1.0)
                except Exception:
                    try:
                        proc.kill()
                        proc.wait(timeout=1.0)
                    except Exception:
                        pass


sleep_inhibitor = SleepInhibitor(enabled=PREVENT_SLEEP_WHILE_BUSY)
atexit.register(sleep_inhibitor.release_all)
