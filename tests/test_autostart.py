"""Unit tests for cross-platform OS auto-start management (Windows Registry & Linux systemd)."""

import os
import subprocess
import tempfile
import types
import unittest
from pathlib import Path, PurePosixPath
from unittest.mock import patch

from src import autostart


class _FakeRegKey:
    def __init__(self, store: dict, path: str):
        self.store = store
        self.path = path

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        return False


def _make_fake_winreg(initial: dict[str, dict[str, tuple[object, int]]] | None = None):
    """Create an in-memory winreg double so Windows registry logic is tested safely on any OS."""
    store: dict[str, dict[str, tuple[object, int]]] = {
        k: dict(v) for k, v in (initial or {}).items()
    }
    mod = types.SimpleNamespace(
        HKEY_CURRENT_USER=object(),
        KEY_READ=1,
        KEY_SET_VALUE=2,
        REG_SZ=1,
        REG_BINARY=3,
        _store=store,
    )

    def OpenKey(root, subkey, reserved=0, access=1):
        if subkey not in store:
            raise FileNotFoundError(subkey)
        return _FakeRegKey(store, subkey)

    def CreateKeyEx(root, subkey, reserved=0, access=2):
        store.setdefault(subkey, {})
        return _FakeRegKey(store, subkey)

    def QueryValueEx(key, name):
        values = store.get(key.path, {})
        if name not in values:
            raise FileNotFoundError(name)
        return values[name]

    def SetValueEx(key, name, reserved, reg_type, value):
        store.setdefault(key.path, {})[name] = (value, reg_type)

    def DeleteValue(key, name):
        values = store.get(key.path, {})
        if name not in values:
            raise FileNotFoundError(name)
        del values[name]

    mod.OpenKey = OpenKey
    mod.CreateKeyEx = CreateKeyEx
    mod.QueryValueEx = QueryValueEx
    mod.SetValueEx = SetValueEx
    mod.DeleteValue = DeleteValue
    return mod


class TestAutostartCommon(unittest.TestCase):
    def test_labels_by_platform(self):
        self.assertEqual(autostart.get_autostart_label("win32"), "Start with Windows")
        self.assertEqual(autostart.get_autostart_label("linux"), "Start with Linux")
        self.assertEqual(autostart.get_autostart_label("darwin"), "Start on Login")

    def test_unsupported_platform_fallback(self):
        with patch.object(autostart.sys, "platform", "darwin"):
            status = autostart.get_autostart_status()
            self.assertFalse(status.supported)
            self.assertFalse(status.enabled)
            ok, msg = autostart.set_autostart(True)
            self.assertFalse(ok)
            self.assertIn("not supported", msg.lower())


class TestWindowsAutostart(unittest.TestCase):
    def test_windows_enable_disable_and_startup_approved(self):
        fake_winreg = _make_fake_winreg(
            {
                autostart.WINDOWS_RUN_KEY: {},
                autostart.WINDOWS_STARTUP_APPROVED_KEY: {
                    autostart.WINDOWS_VALUE_NAME: (b"\x03" + b"\x00" * 11, 3),
                },
            }
        )

        with patch.object(autostart.sys, "platform", "win32"), \
             patch.dict("sys.modules", {"winreg": fake_winreg}), \
             patch.object(
                 autostart,
                 "build_windows_startup_command",
                 return_value='"C:\\Python\\pythonw.exe" "C:\\Uzi-Claw\\main.py"',
             ):
            # Initially absent from Run key
            status = autostart.get_autostart_status()
            self.assertTrue(status.supported)
            self.assertFalse(status.enabled)

            # Enable writes Run key and clears disabled StartupApproved override
            ok, _ = autostart.set_autostart(True)
            self.assertTrue(ok)
            self.assertEqual(
                fake_winreg._store[autostart.WINDOWS_RUN_KEY][autostart.WINDOWS_VALUE_NAME][0],
                '"C:\\Python\\pythonw.exe" "C:\\Uzi-Claw\\main.py"',
            )
            self.assertNotIn(
                autostart.WINDOWS_VALUE_NAME,
                fake_winreg._store[autostart.WINDOWS_STARTUP_APPROVED_KEY],
            )
            self.assertTrue(autostart.is_autostart_enabled())

            # Simulate Task Manager disabling UziClaw via StartupApproved (0x03)
            fake_winreg._store[autostart.WINDOWS_STARTUP_APPROVED_KEY][autostart.WINDOWS_VALUE_NAME] = (
                b"\x03" + b"\x00" * 11,
                3,
            )
            status_disapproved = autostart.get_autostart_status()
            self.assertTrue(status_disapproved.supported)
            self.assertFalse(status_disapproved.enabled)
            self.assertIn("Disabled", status_disapproved.detail)

            # Simulate Windows StartupApproved enabled byte (0x02)
            fake_winreg._store[autostart.WINDOWS_STARTUP_APPROVED_KEY][autostart.WINDOWS_VALUE_NAME] = (
                b"\x02" + b"\x00" * 11,
                3,
            )
            self.assertTrue(autostart.is_autostart_enabled())

            # Disable deletes both Run and StartupApproved entries
            ok, _ = autostart.set_autostart(False)
            self.assertTrue(ok)
            self.assertNotIn(
                autostart.WINDOWS_VALUE_NAME,
                fake_winreg._store[autostart.WINDOWS_RUN_KEY],
            )
            self.assertNotIn(
                autostart.WINDOWS_VALUE_NAME,
                fake_winreg._store[autostart.WINDOWS_STARTUP_APPROVED_KEY],
            )
            self.assertFalse(autostart.is_autostart_enabled())

            # Disabling again when already absent succeeds cleanly
            ok, _ = autostart.set_autostart(False)
            self.assertTrue(ok)

    def test_windows_registry_error_returns_failure(self):
        fake_winreg = _make_fake_winreg()

        def _boom(*args, **kwargs):
            raise OSError("Access denied")

        fake_winreg.CreateKeyEx = _boom

        with patch.object(autostart.sys, "platform", "win32"), \
             patch.dict("sys.modules", {"winreg": fake_winreg}):
            ok, msg = autostart.set_autostart(True)
            self.assertFalse(ok)
            self.assertIn("Access denied", msg)


class TestLinuxAutostart(unittest.TestCase):
    def _completed(self, returncode=0, stdout="", stderr=""):
        return subprocess.CompletedProcess(
            args=["systemctl", "--user"],
            returncode=returncode,
            stdout=stdout,
            stderr=stderr,
        )

    def test_linux_status_parsing_states(self):
        cases = [
            (0, "enabled\n", "", True, True),
            (0, "enabled-runtime\n", "", True, True),
            (0, "linked\n", "", True, True),
            (1, "disabled\n", "", True, False),
            (0, "static\n", "", True, False),
            (0, "indirect\n", "", True, False),
            (1, "masked\n", "", True, False),
            (4, "not-found\n", "", True, False),
            (1, "", "Failed to connect to bus: No medium found\n", False, False),
            (1, "", "System has not been booted with systemd as init system\n", False, False),
        ]
        for rc, out, err, exp_supported, exp_enabled in cases:
            with self.subTest(rc=rc, out=out.strip(), err=err.strip()):
                with patch.object(autostart.sys, "platform", "linux"), \
                     patch.object(autostart.shutil, "which", return_value="/usr/bin/systemctl"), \
                     patch.object(autostart, "_run_systemctl_user", return_value=self._completed(rc, out, err)):
                    status = autostart.get_autostart_status()
                    self.assertEqual(status.supported, exp_supported)
                    self.assertEqual(status.enabled, exp_enabled)

    def test_linux_missing_systemctl_or_timeout(self):
        with patch.object(autostart.sys, "platform", "linux"), \
             patch.object(autostart.shutil, "which", return_value=None):
            status = autostart.get_autostart_status()
            self.assertFalse(status.supported)
            self.assertFalse(status.enabled)

        with patch.object(autostart.sys, "platform", "linux"), \
             patch.object(autostart.shutil, "which", return_value="/usr/bin/systemctl"), \
             patch.object(
                 autostart,
                 "_run_systemctl_user",
                 side_effect=subprocess.TimeoutExpired(cmd="systemctl", timeout=2.0),
             ):
            status = autostart.get_autostart_status()
            self.assertFalse(status.supported)
            self.assertFalse(status.enabled)

    def test_linux_enable_auto_installs_missing_unit_without_now_flag(self):
        calls: list[list[str]] = []

        def fake_run(args, timeout=2.0):
            calls.append(list(args))
            if args[0] == "is-enabled":
                return self._completed(4, "not-found\n", "")
            return self._completed(0, "", "")

        with tempfile.TemporaryDirectory() as tmpdir:
            with patch.object(autostart.sys, "platform", "linux"), \
                 patch.dict(os.environ, {"XDG_CONFIG_HOME": tmpdir}), \
                 patch.object(autostart.shutil, "which", return_value="/usr/bin/systemctl"), \
                 patch.object(autostart, "_run_systemctl_user", side_effect=fake_run):
                ok, msg = autostart.set_autostart(True)
                self.assertTrue(ok, msg)

                unit_file = Path(tmpdir) / "systemd" / "user" / autostart.LINUX_SERVICE_NAME
                self.assertTrue(unit_file.exists(), "Expected uziclaw.service to be auto-installed")
                content = unit_file.read_text(encoding="utf-8")
                self.assertIn("WantedBy=default.target", content)
                self.assertIn("main.py", content)

                self.assertEqual(
                    calls,
                    [
                        ["is-enabled", "uziclaw.service"],
                        ["daemon-reload"],
                        ["enable", "uziclaw.service"],
                    ],
                )
                for argv in calls:
                    self.assertNotIn("--now", argv)

    def test_linux_enable_existing_unit_skips_install(self):
        calls: list[list[str]] = []

        def fake_run(args, timeout=2.0):
            calls.append(list(args))
            if args[0] == "is-enabled":
                return self._completed(1, "disabled\n", "")
            return self._completed(0, "", "")

        with patch.object(autostart.sys, "platform", "linux"), \
             patch.object(autostart.shutil, "which", return_value="/usr/bin/systemctl"), \
             patch.object(autostart, "_install_linux_service_unit") as mock_install, \
             patch.object(autostart, "_run_systemctl_user", side_effect=fake_run):
            ok, _ = autostart.set_autostart(True)
            self.assertTrue(ok)
            mock_install.assert_not_called()
            self.assertEqual(
                calls,
                [
                    ["is-enabled", "uziclaw.service"],
                    ["enable", "uziclaw.service"],
                ],
            )

    def test_linux_disable_never_passes_now_flag(self):
        calls: list[list[str]] = []

        def fake_run(args, timeout=2.0):
            calls.append(list(args))
            return self._completed(0, "", "")

        with patch.object(autostart.sys, "platform", "linux"), \
             patch.object(autostart.shutil, "which", return_value="/usr/bin/systemctl"), \
             patch.object(autostart, "_run_systemctl_user", side_effect=fake_run):
            ok, _ = autostart.set_autostart(False)
            self.assertTrue(ok)
            self.assertEqual(calls, [["disable", "uziclaw.service"]])
            self.assertNotIn("--now", calls[0])

    def test_render_linux_service_unit_escapes_spaces_and_percent(self):
        rendered = autostart.render_linux_service_unit(
            project_root=PurePosixPath("/home/user/My Projects/Uzi%Claw"),
            python_exe="/home/user/My Projects/.venv/bin/python3",
        )
        self.assertIn('WorkingDirectory="/home/user/My Projects/Uzi%%Claw"', rendered)
        self.assertIn(
            'ExecStart="/home/user/My Projects/.venv/bin/python3" "/home/user/My Projects/Uzi%%Claw/main.py"',
            rendered,
        )


if __name__ == "__main__":
    unittest.main()
