"""Tests for cross-platform sleep prevention while UziClaw is actively working."""

import asyncio
import sys
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from src.sleep_inhibitor import (
    SleepInhibitor,
    _ES_CONTINUOUS,
    _ES_SYSTEM_REQUIRED,
    _POWER_REQUEST_EXECUTION_REQUIRED,
    _POWER_REQUEST_SYSTEM_REQUIRED,
)


class TestSleepInhibitor(unittest.TestCase):
    def test_refcounting_sync_and_nested(self):
        inh = SleepInhibitor(enabled=True, platform="test")
        acquire_calls = 0
        release_calls = 0

        def fake_acq():
            nonlocal acquire_calls
            acquire_calls += 1
            return True

        def fake_rel():
            nonlocal release_calls
            release_calls += 1

        inh._acquire_os_lock = fake_acq
        inh._release_os_lock = fake_rel

        self.assertEqual(inh.active_count, 0)
        self.assertFalse(inh.is_active)

        with inh.hold("job1"):
            self.assertEqual(inh.active_count, 1)
            self.assertTrue(inh.is_active)
            self.assertEqual(acquire_calls, 1)
            self.assertEqual(release_calls, 0)

            with inh.hold("job2"):
                self.assertEqual(inh.active_count, 2)
                self.assertTrue(inh.is_active)
                self.assertEqual(acquire_calls, 1)
                self.assertEqual(release_calls, 0)

            self.assertEqual(inh.active_count, 1)
            self.assertTrue(inh.is_active)
            self.assertEqual(release_calls, 0)

        self.assertEqual(inh.active_count, 0)
        self.assertFalse(inh.is_active)
        self.assertEqual(acquire_calls, 1)
        self.assertEqual(release_calls, 1)

        # Extra release is a safe no-op
        inh.release("extra")
        self.assertEqual(inh.active_count, 0)
        self.assertEqual(release_calls, 1)

    def test_async_context_and_exception_safety(self):
        inh = SleepInhibitor(enabled=True, platform="test")
        inh._acquire_os_lock = MagicMock(return_value=True)
        inh._release_os_lock = MagicMock()

        async def run_test():
            with self.assertRaises(RuntimeError):
                async with inh.hold("boom"):
                    self.assertEqual(inh.active_count, 1)
                    self.assertTrue(inh.is_active)
                    raise RuntimeError("task failed")

        asyncio.run(run_test())
        self.assertEqual(inh.active_count, 0)
        self.assertFalse(inh.is_active)
        inh._acquire_os_lock.assert_called_once()
        inh._release_os_lock.assert_called_once()

    def test_disabled_is_noop(self):
        inh = SleepInhibitor(enabled=False, platform="test")
        inh._acquire_os_lock = MagicMock(return_value=True)
        inh._release_os_lock = MagicMock()

        with inh.hold("disabled_job"):
            self.assertEqual(inh.active_count, 0)
            self.assertFalse(inh.is_active)

        inh._acquire_os_lock.assert_not_called()
        inh._release_os_lock.assert_not_called()

    def test_release_all_resets_nested_locks(self):
        inh = SleepInhibitor(enabled=True, platform="test")
        inh._acquire_os_lock = MagicMock(return_value=True)
        inh._release_os_lock = MagicMock()

        inh.acquire("a")
        inh.acquire("b")
        self.assertEqual(inh.active_count, 2)
        self.assertTrue(inh.is_active)

        inh.release_all()
        self.assertEqual(inh.active_count, 0)
        self.assertFalse(inh.is_active)
        inh._release_os_lock.assert_called_once()

    @unittest.skipUnless(sys.platform == "win32", "Windows-only live PowerCreateRequest check")
    def test_windows_live_power_request(self):
        inh = SleepInhibitor(enabled=True, reason="UziClaw unit test", platform="win32")
        with inh.hold("live_win"):
            self.assertTrue(inh.is_active)
            self.assertIsNotNone(inh._win_handle)
            self.assertIn(_POWER_REQUEST_SYSTEM_REQUIRED, inh._win_set_requests)
            self.assertIn(_POWER_REQUEST_EXECUTION_REQUIRED, inh._win_set_requests)
        self.assertFalse(inh.is_active)
        self.assertIsNone(inh._win_handle)
        self.assertEqual(inh._win_set_requests, [])

    def test_windows_fallback_to_set_thread_execution_state(self):
        inh = SleepInhibitor(enabled=True, platform="win32")

        fake_k32 = MagicMock()
        fake_k32.PowerCreateRequest.return_value = -1  # INVALID_HANDLE_VALUE
        fake_k32.SetThreadExecutionState.return_value = _ES_CONTINUOUS
        fake_windll = MagicMock()
        fake_windll.kernel32 = fake_k32

        with patch("src.sleep_inhibitor.ctypes.windll", fake_windll, create=True), \
             patch("src.sleep_inhibitor._build_windows_reason_context", return_value=MagicMock()), \
             patch("src.sleep_inhibitor.ctypes.byref", return_value=MagicMock()):
            with inh.hold("fallback"):
                self.assertTrue(inh.is_active)
                self.assertTrue(inh._win_used_stes)
                fake_k32.SetThreadExecutionState.assert_called_with(_ES_CONTINUOUS | _ES_SYSTEM_REQUIRED)

            self.assertFalse(inh.is_active)
            self.assertFalse(inh._win_used_stes)
            fake_k32.SetThreadExecutionState.assert_called_with(_ES_CONTINUOUS)

    def test_linux_systemd_inhibit_backend(self):
        inh = SleepInhibitor(enabled=True, reason="UziClaw test", platform="linux")
        fake_proc = MagicMock()
        fake_proc.stdin = MagicMock()
        fake_proc.poll.return_value = None

        with patch("src.sleep_inhibitor.shutil.which", side_effect=lambda x: f"/usr/bin/{x}"), \
             patch("src.sleep_inhibitor.subprocess.Popen", return_value=fake_proc) as mock_popen:
            with inh.hold("linux_job"):
                self.assertTrue(inh.is_active)
                mock_popen.assert_called_once()
                cmd = mock_popen.call_args[0][0]
                self.assertEqual(cmd[0], "/usr/bin/systemd-inhibit")
                self.assertIn("--what=idle:sleep", cmd)
                self.assertIn("--mode=block", cmd)
                self.assertEqual(cmd[-1], "/usr/bin/cat")

            self.assertFalse(inh.is_active)
            fake_proc.stdin.close.assert_called_once()
            fake_proc.wait.assert_called()

    def test_macos_caffeinate_backend(self):
        inh = SleepInhibitor(enabled=True, platform="darwin")
        fake_proc = MagicMock()
        fake_proc.stdin = None
        fake_proc.poll.return_value = None

        with patch("src.sleep_inhibitor.shutil.which", return_value="/usr/bin/caffeinate"), \
             patch("src.sleep_inhibitor.subprocess.Popen", return_value=fake_proc) as mock_popen:
            with inh.hold("mac_job"):
                self.assertTrue(inh.is_active)
                cmd = mock_popen.call_args[0][0]
                self.assertEqual(cmd[:3], ["/usr/bin/caffeinate", "-i", "-w"])

            self.assertFalse(inh.is_active)
            fake_proc.wait.assert_called()

    def test_antigravity_runner_holds_sleep_inhibitor(self):
        from src.antigravity_runner import AntigravityRunner

        runner = AntigravityRunner(bin_path="fake-agy")
        observed_active = []

        async def fake_exec(*args, **kwargs):
            from src.antigravity_runner import sleep_inhibitor
            observed_active.append(sleep_inhibitor.active_count)
            proc = MagicMock()
            proc.returncode = 0
            proc.stdout = MagicMock()
            proc.stderr = MagicMock()

            async def empty_readline():
                return b""

            proc.stdout.readline = empty_readline
            proc.stderr.readline = empty_readline

            async def fake_wait():
                return 0

            proc.wait = fake_wait
            return proc

        from src.antigravity_runner import sleep_inhibitor
        with patch("asyncio.create_subprocess_exec", side_effect=fake_exec):
            res = asyncio.run(runner.run("hello"))

        self.assertEqual(res["status"], "SUCCESS")
        self.assertEqual(observed_active, [1])
        self.assertEqual(sleep_inhibitor.active_count, 0)

    def test_terminal_runner_holds_sleep_inhibitor(self):
        from src.terminal_runner import TerminalRunner, sleep_inhibitor

        runner = TerminalRunner()
        observed_active = []

        async def fake_exec(*args, **kwargs):
            observed_active.append(sleep_inhibitor.active_count)
            proc = MagicMock()
            proc.returncode = 0

            async def fake_comm():
                return (b"ok\n", b"")

            proc.communicate = fake_comm
            return proc

        with patch("asyncio.create_subprocess_exec", side_effect=fake_exec):
            res = asyncio.run(runner.run("echo ok", str(PROJECT_ROOT)))

        self.assertEqual(res["status"], "SUCCESS")
        self.assertEqual(observed_active, [1])
        self.assertEqual(sleep_inhibitor.active_count, 0)


if __name__ == "__main__":
    unittest.main()
