"""Unit tests for the system tray indicator component."""

import sys
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

from src.tray import (
    HAS_DBUS,
    HAS_PYSTRAY,
    ICONS_DIR,
    WindowsTrayManager,
    start_tray_in_background,
    stop_tray,
)
from src.session_manager import SessionManager, SessionState


class TestTrayComponent(unittest.TestCase):
    """Test system tray applet functions and graceful fallback."""

    def test_icons_exist(self):
        """Verify generated tray icons exist in icons directory."""
        icons_path = Path(ICONS_DIR)
        self.assertTrue(icons_path.exists(), "icons directory should exist")
        self.assertTrue((icons_path / "uziclaw.png").exists(), "uziclaw.png missing")
        self.assertTrue((icons_path / "uziclaw-active.png").exists(), "uziclaw-active.png missing")

    def test_headless_fallback(self):
        """Verify start_tray_in_background falls back gracefully and cleans up cleanly."""
        mock_sm = MagicMock(spec=SessionManager)
        try:
            app = start_tray_in_background(session_manager=mock_sm)
            # In headless or test environment, app is None (Linux headless) or a valid tray controller
            self.assertTrue(app is None or hasattr(app, "run") or hasattr(app, "stop"))
        finally:
            stop_tray()

    def test_windows_tray_menu_and_actions(self):
        """Verify Windows tray menu removes folder-opening items and supports restart, logs, mesh, and controls."""
        sm = SessionManager()
        sess = sm.get_session(12345)
        sess.autopilot = True

        tray = WindowsTrayManager(session_manager=sm)
        self.assertEqual(tray.get_activity_status(), (False, "Online (Idle)"))
        self.assertTrue(tray._is_autopilot_enabled())

        # Toggle autopilot updates active sessions
        tray.toggle_autopilot()
        self.assertFalse(sess.autopilot)
        self.assertFalse(tray._is_autopilot_enabled())

        # Reset session clears conversation_id
        sess.conversation_id = "conv-abc"
        tray.reset_current_session()
        self.assertIsNone(sess.conversation_id)

        # Restart stops tray, spawns detached delayed restart, and triggers main shutdown
        with patch.object(tray, "stop") as mock_stop, \
             patch("src.tray.spawn_windows_delayed_restart") as mock_spawn, \
             patch.object(tray, "_request_main_shutdown") as mock_shutdown:
            tray.restart_app()
            mock_stop.assert_called_once()
            mock_spawn.assert_called_once_with(delay_seconds=2.0)
            mock_shutdown.assert_called_once()

        # Verify menu items on Windows (when pystray is available)
        if sys.platform == "win32" and HAS_PYSTRAY:
            menu = tray._build_menu()
            labels = [str(item.text) for item in menu.items if getattr(item, "text", None)]
            joined = "\n".join(labels)
            self.assertIn("Restart UziClaw", joined)
            self.assertIn("Stop UziClaw", joined)
            self.assertIn("View Live Logs", joined)
            self.assertIn("Edit Configuration (.env)", joined)
            self.assertIn("Start with Windows", joined)
            self.assertIn("Start Fresh Conversation", joined)
            self.assertIn("Autopilot", joined)
            self.assertLess(
                labels.index("Edit Configuration (.env)"),
                labels.index("Start with Windows"),
            )
            self.assertLess(
                labels.index("Start with Windows"),
                labels.index("Restart UziClaw"),
            )
            self.assertNotIn("Open Working Folder", joined)
            self.assertNotIn("Open Project Folder", joined)
            self.assertNotIn("Open Antigravity Brain", joined)
            # Top status/header items should be enabled (clickable), not grayed out
            non_sep = [item for item in menu.items if getattr(item, "text", None)]
            self.assertTrue(all(item.enabled for item in non_sep))

    def test_windows_colored_menu_icons_and_hbitmap(self):
        """Verify all menu icon kinds render cleanly in color RGBA and convert to Win32 HBITMAPs."""
        from src.tray import _render_menu_icon, _pil_image_to_hbitmap

        kinds = (
            "crab",
            "status_idle",
            "status_active",
            "mesh_online",
            "mesh_offline",
            "mesh_peers",
            "interrupt",
            "fresh",
            "logs",
            "config",
            "autostart_on",
            "autostart_off",
            "restart",
            "quit",
        )
        for kind in kinds:
            img = _render_menu_icon(kind, size=24)
            if img is not None:
                self.assertEqual(img.size, (24, 24))
                self.assertEqual(img.mode, "RGBA")
                # Ensure icon has visible non-transparent pixels
                alpha = img.getchannel("A")
                self.assertGreater(alpha.getextrema()[1], 0, f"Icon {kind} should not be empty")
                if sys.platform == "win32":
                    hbmp = _pil_image_to_hbitmap(img)
                    self.assertIsNotNone(hbmp, f"Failed to create HBITMAP for {kind}")
                    import ctypes
                    ctypes.windll.gdi32.DeleteObject(ctypes.c_void_p(hbmp))

    def test_windows_terminal_launcher_uses_encoded_command(self):
        """Verify wt.exe invocations use -EncodedCommand so ';' is never split as a wt subcommand."""
        import base64
        from src.tray import _launch_windows_terminal_command

        with patch("src.tray.shutil.which", return_value="C:\\Windows\\wt.exe"), \
             patch("src.tray.subprocess.Popen") as mock_popen:
            _launch_windows_terminal_command("Write-Host 'hi'; Get-Content 'bot.log' -Wait", title="UziClaw Logs")
            mock_popen.assert_called_once()
            argv = mock_popen.call_args[0][0]
            self.assertIn("-EncodedCommand", argv)
            self.assertFalse(any(";" in arg for arg in argv))
            enc_idx = argv.index("-EncodedCommand") + 1
            decoded = base64.b64decode(argv[enc_idx]).decode("utf-16le")
            self.assertIn("Get-Content 'bot.log' -Wait", decoded)

    def test_windows_tray_caches_hbitmaps_and_skips_cross_thread_menu_rebuild(self):
        """Verify Windows tray caches HBITMAPs per icon kind and does not rebuild menus in trigger_update()."""
        tray = WindowsTrayManager()
        mock_icon = MagicMock()
        tray._icon = mock_icon
        tray._is_running = True
        tray._idle_image = "idle_img"
        tray._active_image = "active_img"
        tray._last_active = False
        tray._last_title = "UziClaw: Online (Idle)"

        tray.trigger_update()
        mock_icon.update_menu.assert_not_called()

        if sys.platform == "win32" and HAS_PYSTRAY:
            from src.tray import _ColoredWindowsIcon, generate_tray_icon
            icon = _ColoredWindowsIcon("test", icon=generate_tray_icon(32))
            try:
                h1 = icon._get_cached_hbitmap("logs")
                h2 = icon._get_cached_hbitmap("logs")
                self.assertIsNotNone(h1)
                self.assertEqual(h1, h2, "Expected cached HBITMAP handle to be reused")
            finally:
                icon._free_item_hbitmaps()
                self.assertEqual(len(icon._hbitmap_cache), 0)

    def test_tray_main_loop_coroutine_scheduling(self):
        """Verify _schedule_coro_on_main_loop runs coroutines safely from background threads."""
        import asyncio
        import threading
        from src.tray import set_tray_event_loop, _schedule_coro_on_main_loop

        async def _scenario():
            loop = asyncio.get_running_loop()
            done = asyncio.Event()
            set_tray_event_loop(loop)

            async def _mark():
                done.set()

            scheduled = []
            def _worker():
                scheduled.append(_schedule_coro_on_main_loop(_mark()))

            t = threading.Thread(target=_worker)
            t.start()
            t.join(timeout=2.0)
            self.assertEqual(scheduled, [True])
            await asyncio.wait_for(done.wait(), timeout=2.0)
            set_tray_event_loop(None)

        asyncio.run(_scenario())

    def test_windows_tray_toggle_autostart_silent_on_success_notifies_on_error(self):
        """Verify autostart toggle updates silently on success and notifies only on error."""
        tray = WindowsTrayManager()
        mock_icon = MagicMock()
        tray._icon = mock_icon
        tray._is_running = True

        with patch("src.tray.is_autostart_enabled", return_value=False), \
             patch("src.tray.set_autostart", return_value=(True, "Enabled")) as mock_set:
            tray.toggle_autostart()
            mock_set.assert_called_once_with(True)
            mock_icon.notify.assert_not_called()

        with patch("src.tray.is_autostart_enabled", return_value=True), \
             patch("src.tray.set_autostart", return_value=(False, "Registry write failed")) as mock_set:
            tray.toggle_autostart()
            mock_set.assert_called_once_with(False)
            mock_icon.notify.assert_called_once_with(
                "Registry write failed",
                "UziClaw Auto-Start Failed",
            )


if __name__ == "__main__":
    unittest.main()
