"""Native Linux system tray indicator (StatusNotifierItem + DBusMenu) for UziClaw."""

import base64
import os
import shutil
import sys
import time
import logging
import threading
import subprocess
from pathlib import Path
from typing import Optional, Callable, Any

from .autostart import (
    get_autostart_label,
    get_autostart_status,
    is_autostart_enabled,
    is_autostart_supported,
    set_autostart,
)

logger = logging.getLogger(__name__)

PROJECT_ROOT = Path(__file__).resolve().parent.parent
ICONS_DIR = str(PROJECT_ROOT / "icons")
ENV_FILE = PROJECT_ROOT / ".env"

# Ensure D-Bus and GLib are available on Linux
HAS_DBUS = False
try:
    import dbus
    import dbus.service
    import dbus.mainloop.glib
    from gi.repository import GLib
    HAS_DBUS = True
except ImportError as e:
    if sys.platform != "win32":
        logger.warning("D-Bus or GLib not available in environment: %s. System tray will be disabled.", e)

# Ensure pystray and Pillow are available on Windows
HAS_PYSTRAY = False
pystray = None
if sys.platform == "win32":
    try:
        import pystray
        HAS_PYSTRAY = True
    except Exception as e:
        logger.debug("pystray not available on Windows: %s", e)
        pystray = None

try:
    from PIL import Image, ImageDraw
except Exception:
    Image = None
    ImageDraw = None


if HAS_DBUS:
    class StatusNotifierItem(dbus.service.Object):
        """Implements org.kde.StatusNotifierItem D-Bus interface."""

        def __init__(self, bus: dbus.Bus, object_path: str, menu_path: str):
            super().__init__(bus, object_path)
            self.menu_path = menu_path
            self.icon_name = "uziclaw"
            self.title = "UziClaw: Online"
            self.status = "Active"

        @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
        def Get(self, interface: str, prop: str):
            if prop == "Category":
                return "ApplicationStatus"
            elif prop == "Id":
                return "uziclaw"
            elif prop == "Title":
                return self.title
            elif prop == "Status":
                return self.status
            elif prop == "IconName":
                return self.icon_name
            elif prop == "IconThemePath":
                return ICONS_DIR
            elif prop == "Menu":
                return dbus.ObjectPath(self.menu_path)
            elif prop == "ItemIsMenu":
                return False
            return ""

        @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="s", out_signature="a{sv}")
        def GetAll(self, interface: str):
            return {
                "Category": "ApplicationStatus",
                "Id": "uziclaw",
                "Title": self.title,
                "Status": self.status,
                "IconName": self.icon_name,
                "IconThemePath": ICONS_DIR,
                "Menu": dbus.ObjectPath(self.menu_path),
                "ItemIsMenu": False,
            }

        @dbus.service.signal("org.kde.StatusNotifierItem")
        def NewIcon(self):
            pass

        @dbus.service.signal("org.kde.StatusNotifierItem")
        def NewStatus(self, status: str):
            pass

        @dbus.service.signal("org.kde.StatusNotifierItem")
        def NewTitle(self):
            pass

        @dbus.service.method("org.kde.StatusNotifierItem", in_signature="ii", out_signature="")
        def Activate(self, x: int = 0, y: int = 0):
            # Left click: open logs terminal
            open_terminal_logs()

        @dbus.service.method("org.kde.StatusNotifierItem", in_signature="ii", out_signature="")
        def SecondaryActivate(self, x: int = 0, y: int = 0):
            pass

        @dbus.service.method("org.kde.StatusNotifierItem", in_signature="is", out_signature="")
        def Scroll(self, delta: int, orientation: str):
            pass

        def update_icon(self, icon_name: str, title: str):
            changed = False
            if self.icon_name != icon_name:
                self.icon_name = icon_name
                self.NewIcon()
                changed = True
            if self.title != title:
                self.title = title
                self.NewTitle()
                changed = True
            return changed


    class DBusMenu(dbus.service.Object):
        """Implements com.canonical.dbusmenu D-Bus interface for top-panel dropdown."""

        # Fixed, non-overlapping item IDs so optional status/action rows never
        # shift IDs or cause GNOME AppIndicator to reuse a separator widget for a button.
        ID_HEADER = 1
        ID_STATUS = 2
        ID_CHAT = 3
        ID_DIR = 4
        ID_AUTOPILOT = 5
        ID_SEP_TOP = 6
        ID_INTERRUPT = 7
        ID_RESET = 8
        ID_SEP_ACTIONS = 9
        ID_VIEW_LOGS = 10
        ID_EDIT_CONFIG = 11
        ID_RESTART = 12
        ID_STOP = 13
        ID_AUTOSTART = 14

        def __init__(self, bus: dbus.Bus, object_path: str, app: "TelegramBridgeTrayApp"):
            super().__init__(bus, object_path)
            self.app = app
            self.revision = 1
            self.callbacks: dict[int, Callable[[], None]] = {
                self.ID_INTERRUPT: self.app.interrupt_current_task,
                self.ID_RESET: self.app.reset_current_session,
                self.ID_VIEW_LOGS: open_terminal_logs,
                self.ID_EDIT_CONFIG: open_config_file,
                self.ID_AUTOSTART: self.app.toggle_autostart,
                self.ID_RESTART: self.app.restart_service,
                self.ID_STOP: self.app.stop_service,
            }

        def _make_item_props(self, label: str, enabled: bool = True) -> dbus.Dictionary:
            return dbus.Dictionary({
                "type": dbus.String("standard", variant_level=1),
                "label": dbus.String(label, variant_level=1),
                "enabled": dbus.Boolean(enabled, variant_level=1),
                "visible": dbus.Boolean(True, variant_level=1),
            }, signature="sv")

        def _make_check_item_props(self, label: str, checked: bool, enabled: bool = True) -> dbus.Dictionary:
            return dbus.Dictionary({
                "type": dbus.String("standard", variant_level=1),
                "label": dbus.String(label, variant_level=1),
                "enabled": dbus.Boolean(enabled, variant_level=1),
                "visible": dbus.Boolean(True, variant_level=1),
                "toggle-type": dbus.String("checkmark", variant_level=1),
                "toggle-state": dbus.Int32(1 if checked else 0, variant_level=1),
            }, signature="sv")

        def _make_separator_props(self) -> dbus.Dictionary:
            return dbus.Dictionary({
                "type": dbus.String("separator", variant_level=1),
                "label": dbus.String("", variant_level=1),
                "visible": dbus.Boolean(True, variant_level=1),
            }, signature="sv")

        def _build_menu_items(self) -> list[tuple[int, dbus.Dictionary]]:
            items: list[tuple[int, dbus.Dictionary]] = []

            # 1. Header (Title)
            items.append((
                self.ID_HEADER,
                self._make_item_props("🦀 UziClaw - Remote Agent Access", enabled=False),
            ))

            # 2. Status details
            is_running, run_desc, session_info = self.app.get_activity_status()
            status_bullet = "⚡" if is_running else "🟢"
            status_text = f"{status_bullet} Status: {run_desc}"
            items.append((
                self.ID_STATUS,
                self._make_item_props(f"    {status_text}", enabled=False),
            ))

            if session_info:
                if session_info.get("cid"):
                    cid_preview = session_info["cid"][:8] + "..." if len(session_info["cid"]) > 10 else session_info["cid"]
                    items.append((
                        self.ID_CHAT,
                        self._make_item_props(f"    💬 Chat: {cid_preview}", enabled=False),
                    ))

                if session_info.get("cwd"):
                    cwd_name = Path(session_info["cwd"]).name or session_info["cwd"]
                    items.append((
                        self.ID_DIR,
                        self._make_item_props(f"    📁 Dir: {cwd_name}", enabled=False),
                    ))

                if "autopilot" in session_info:
                    ap_text = "Enabled (auto-run)" if session_info["autopilot"] else "Disabled (ask)"
                    items.append((
                        self.ID_AUTOPILOT,
                        self._make_item_props(f"    🤖 Autopilot: {ap_text}", enabled=False),
                    ))

            # Separator
            items.append((self.ID_SEP_TOP, self._make_separator_props()))

            # 3. Actions
            if is_running:
                items.append((
                    self.ID_INTERRUPT,
                    self._make_item_props("🛑 Interrupt Running Task", enabled=True),
                ))

            items.append((
                self.ID_RESET,
                self._make_item_props("🆕 Start Fresh Conversation", enabled=True),
            ))
            items.append((self.ID_SEP_ACTIONS, self._make_separator_props()))
            items.append((
                self.ID_VIEW_LOGS,
                self._make_item_props("📋 View Live Logs (Terminal)", enabled=True),
            ))
            items.append((
                self.ID_EDIT_CONFIG,
                self._make_item_props("⚙️ Edit Configuration (.env)", enabled=True),
            ))
            if self.app.is_autostart_supported():
                items.append((
                    self.ID_AUTOSTART,
                    self._make_check_item_props(
                        f"🚀 {get_autostart_label()}",
                        checked=self.app.is_autostart_enabled(),
                        enabled=not self.app.is_autostart_busy(),
                    ),
                ))
            items.append((
                self.ID_RESTART,
                self._make_item_props("🔄 Restart Service", enabled=True),
            ))
            items.append((
                self.ID_STOP,
                self._make_item_props("⏹️ Stop Service", enabled=True),
            ))

            return items

        @dbus.service.method("com.canonical.dbusmenu", in_signature="iias", out_signature="u(ia{sv}av)")
        def GetLayout(self, parent_id: int, recursion_depth: int, property_names: list):
            empty_children = dbus.Array([], signature="v")
            menu_items = self._build_menu_items()

            if int(parent_id) != 0:
                items_by_id = dict(menu_items)
                props = items_by_id.get(int(parent_id), dbus.Dictionary({}, signature="sv"))
                return (dbus.UInt32(self.revision), (dbus.Int32(parent_id), props, empty_children))

            children = [
                (dbus.Int32(item_id), props, empty_children)
                for item_id, props in menu_items
            ]
            root_props = dbus.Dictionary({
                "children-display": dbus.String("submenu", variant_level=1),
            }, signature="sv")
            root = (dbus.Int32(0), root_props, dbus.Array(children, signature="(ia{sv}av)"))
            return (dbus.UInt32(self.revision), root)

        @dbus.service.method("com.canonical.dbusmenu", in_signature="aias", out_signature="a(ia{sv})")
        def GetGroupProperties(self, ids: list, property_names: list):
            items_by_id = dict(self._build_menu_items())
            wanted_props = set(str(p) for p in property_names) if property_names else None
            result = []
            for raw_id in ids:
                item_id = int(raw_id)
                props = items_by_id.get(item_id)
                if props is None:
                    continue
                if wanted_props is not None:
                    filtered = dbus.Dictionary(
                        {k: v for k, v in props.items() if str(k) in wanted_props},
                        signature="sv",
                    )
                else:
                    filtered = props
                result.append((dbus.Int32(item_id), filtered))
            return dbus.Array(result, signature="(ia{sv})")

        @dbus.service.method("com.canonical.dbusmenu", in_signature="is", out_signature="v")
        def GetProperty(self, id: int, name: str):
            items_by_id = dict(self._build_menu_items())
            props = items_by_id.get(int(id))
            if props and str(name) in props:
                return props[str(name)]
            return dbus.String("")

        @dbus.service.method("com.canonical.dbusmenu", in_signature="i", out_signature="b")
        def AboutToShow(self, id: int):
            if int(id) == 0 and self.app.refresh_autostart_if_stale():
                self.revision += 1
                return dbus.Boolean(True)
            return dbus.Boolean(False)

        @dbus.service.method("com.canonical.dbusmenu", in_signature="isvu", out_signature="")
        def Event(self, id: int, event_id: str, data: str, timestamp: int):
            if event_id == "clicked":
                cb = self.callbacks.get(int(id))
                if cb:
                    cb()

        @dbus.service.signal("com.canonical.dbusmenu", signature="ui")
        def LayoutUpdated(self, revision: int, parent: int):
            pass

        def notify_update(self):
            self.revision += 1
            self.LayoutUpdated(self.revision, 0)


    class TelegramBridgeTrayApp:
        """Controller for the D-Bus system tray indicator with adaptive polling and screensaver awareness."""

        def __init__(self, session_manager=None):
            self.session_manager = session_manager
            dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
            self.bus = dbus.SessionBus()

            self.menu = DBusMenu(self.bus, "/MenuBar", self)
            self.sni = StatusNotifierItem(self.bus, "/StatusNotifierItem", "/MenuBar")

            pid = os.getpid()
            self.bus_name = dbus.service.BusName(
                f"org.kde.StatusNotifierItem-{pid}-1",
                self.bus,
            )

            self.is_registered = False
            self._last_register_attempt = 0.0
            self._timer_id = None
            self._is_screen_locked = False
            self._screensaver_signal_connected = False
            self._last_menu_state = None
            self._autostart_supported = False
            self._autostart_enabled = False
            self._autostart_busy = False
            self._last_autostart_check = 0.0

            self._refresh_autostart_sync()
            self._setup_screensaver_listener()
            self.register_tray()
            self.refresh_state()

            # Schedule adaptive polling
            self._schedule_next(immediate=False)

        def _setup_screensaver_listener(self):
            """Listen to screensaver signals to sleep while screen is locked and wake immediately on unlock."""
            try:
                connected = False
                for iface in ("org.gnome.ScreenSaver", "org.freedesktop.ScreenSaver"):
                    try:
                        self.bus.add_signal_receiver(
                            self._on_screensaver_active_changed,
                            signal_name="ActiveChanged",
                            dbus_interface=iface,
                        )
                        connected = True
                    except Exception:
                        pass
                self._screensaver_signal_connected = connected
                self._is_screen_locked = self._check_screen_locked()
            except Exception as e:
                logger.debug("Could not setup screensaver listener: %s", e)

        def _check_screen_locked(self) -> bool:
            """Check if the screen is currently locked/asleep."""
            for iface in ("org.gnome.ScreenSaver", "org.freedesktop.ScreenSaver"):
                try:
                    obj = self.bus.get_object(iface, f"/{iface.replace('.', '/')}")
                    return bool(obj.GetActive(dbus_interface=iface))
                except Exception:
                    continue
            return False

        def _on_screensaver_active_changed(self, active: bool):
            """D-Bus callback when screen lock state toggles."""
            self._is_screen_locked = bool(active)
            logger.debug("Screensaver ActiveChanged: %s", self._is_screen_locked)
            if not self._is_screen_locked:
                self.refresh_state()
            self._schedule_next(immediate=False)

        def trigger_update(self):
            """Thread-safe trigger to refresh state immediately from external worker threads."""
            try:
                GLib.idle_add(self._on_triggered_update)
            except Exception:
                pass

        def _on_triggered_update(self):
            self.refresh_state()
            self._schedule_next(immediate=False)
            return False

        def _schedule_next(self, immediate: bool = False):
            """Schedule next check with adaptive interval."""
            if self._timer_id is not None:
                try:
                    GLib.source_remove(self._timer_id)
                except Exception:
                    pass
                self._timer_id = None

            if immediate:
                self._timer_id = GLib.idle_add(self._on_timer_tick)
                return

            if self._screensaver_signal_connected:
                locked = self._is_screen_locked
            else:
                locked = self._is_screen_locked or self._check_screen_locked()
                self._is_screen_locked = locked

            if locked:
                interval = 30  # Screen is locked/off: poll very lazily
            else:
                is_running, _, _ = self.get_activity_status()
                interval = 2 if is_running else 10  # 2s if task running, 10s if idle

            self._timer_id = GLib.timeout_add_seconds(interval, self._on_timer_tick)

        def _on_timer_tick(self):
            self.periodic_check()
            self._schedule_next(immediate=False)
            return False

        def register_tray(self):
            self._last_register_attempt = time.time()
            bus_service_name = self.bus_name.get_name()
            for watcher_name in ["org.kde.StatusNotifierWatcher", "org.ayatana.StatusNotifierWatcher"]:
                try:
                    watcher = self.bus.get_object(watcher_name, "/StatusNotifierWatcher")
                    # Pass canonical service name (org.kde.StatusNotifierItem-{pid}-1)
                    # to ensure the AppIndicator extension matches the busAnalyzer ID
                    # and avoids creating duplicate tray icons.
                    watcher.RegisterStatusNotifierItem(bus_service_name, dbus_interface=watcher_name)
                    self.is_registered = True
                    logger.info("Registered UziClaw tray with %s as %s", watcher_name, bus_service_name)
                    return
                except Exception as e:
                    logger.debug("Could not register with %s: %s", watcher_name, e)
            self.is_registered = False
            logger.debug("Could not register with StatusNotifierWatcher (will retry or rely on bus scanner).")

        def _get_mesh_service(self):
            try:
                from .mesh_server import mesh_service
                return mesh_service
            except Exception:
                return None

        def get_activity_status(self) -> tuple[bool, str, dict]:
            """Return (is_running, description, session_details)."""
            sessions = getattr(self.session_manager, "_sessions", {}) if self.session_manager else {}
            for session in sessions.values():
                if session.terminal_runner and session.terminal_runner.is_running:
                    return True, "Running Shell Command", {
                        "cid": session.conversation_id or "Shell",
                        "cwd": session.cwd,
                        "autopilot": session.autopilot,
                    }
                if session.runner and session.runner.is_running:
                    return True, "Processing Agent Turn...", {
                        "cid": session.conversation_id or "New Turn",
                        "cwd": session.cwd,
                        "autopilot": session.autopilot,
                    }
                for bg in getattr(session, "background_runners", ()):
                    if bg and bg.is_running:
                        return True, "Processing Agent Turn...", {
                            "cid": session.conversation_id or "Background Turn",
                            "cwd": session.cwd,
                            "autopilot": session.autopilot,
                        }

            mesh = self._get_mesh_service()
            if mesh and getattr(mesh, "is_running", False):
                active_jobs = mesh.get_active_jobs()
                if active_jobs:
                    return True, f"Running Mesh Job ({len(active_jobs)})", {}

            if not self.session_manager:
                return False, "Online (Standby)", {}

            # If sessions exist, return last active info
            if sessions:
                last_session = list(sessions.values())[-1]
                return False, "Online (Idle)", {
                    "cid": last_session.conversation_id,
                    "cwd": last_session.cwd,
                    "autopilot": last_session.autopilot,
                }

            return False, "Online (Idle)", {}

        def refresh_state(self):
            is_running, desc, session_info = self.get_activity_status()
            if is_running:
                icon = "uziclaw-active"
                title = f"UziClaw: {desc}"
            else:
                icon = "uziclaw"
                title = "UziClaw: Online"

            icon_changed = self.sni.update_icon(icon, title)
            session_key = (
                (
                    session_info.get("cid"),
                    session_info.get("cwd"),
                    session_info.get("autopilot"),
                    "autopilot" in session_info,
                )
                if session_info
                else None
            )
            menu_state = (
                is_running,
                desc,
                session_key,
                self._autostart_supported,
                self._autostart_enabled,
                self._autostart_busy,
            )
            if icon_changed or menu_state != self._last_menu_state:
                self._last_menu_state = menu_state
                self.menu.notify_update()

        def periodic_check(self):
            now = time.time()
            if not self.is_registered and (now - self._last_register_attempt > 60.0):
                self.register_tray()

            if not self._is_screen_locked:
                self.refresh_state()
            return True

        def interrupt_current_task(self):
            """Interrupt active runner, terminal, background, or mesh tasks safely on the main asyncio loop."""
            logger.info("Tray clicked: Interrupt current task")
            if self.session_manager:
                sessions = getattr(self.session_manager, "_sessions", {})
                for session in sessions.values():
                    runners = [
                        getattr(session, "terminal_runner", None),
                        getattr(session, "runner", None),
                        *list(getattr(session, "background_runners", ())),
                    ]
                    for runner in runners:
                        if runner and getattr(runner, "is_running", False):
                            if not _schedule_coro_on_main_loop(runner.interrupt()):
                                logger.warning("Main asyncio loop unavailable to interrupt runner from Linux tray.")

            mesh = self._get_mesh_service()
            if mesh and getattr(mesh, "is_running", False):
                for job in mesh.get_active_jobs():
                    _schedule_coro_on_main_loop(mesh.cancel_job(job.job_id))

            self.refresh_state()

        def reset_current_session(self):
            """Reset conversation for active sessions."""
            logger.info("Tray clicked: Reset current session")
            if not self.session_manager:
                return
            sessions = getattr(self.session_manager, "_sessions", {})
            for session in sessions.values():
                session.reset_conversation()
            self.refresh_state()

        def is_autostart_supported(self) -> bool:
            return self._autostart_supported

        def is_autostart_enabled(self) -> bool:
            return self._autostart_supported and self._autostart_enabled

        def is_autostart_busy(self) -> bool:
            return self._autostart_busy

        def _refresh_autostart_sync(self) -> bool:
            status = get_autostart_status()
            self._last_autostart_check = time.monotonic()
            changed = (
                status.supported != self._autostart_supported
                or status.enabled != self._autostart_enabled
            )
            self._autostart_supported = status.supported
            self._autostart_enabled = status.enabled
            return changed

        def refresh_autostart_if_stale(self, min_interval: float = 2.0) -> bool:
            if self._autostart_busy:
                return False
            if (time.monotonic() - self._last_autostart_check) < min_interval:
                return False
            return self._refresh_autostart_sync()

        def _notify_error(self, title: str, message: str) -> None:
            try:
                notif_obj = self.bus.get_object(
                    "org.freedesktop.Notifications",
                    "/org/freedesktop/Notifications",
                )
                iface = dbus.Interface(notif_obj, "org.freedesktop.Notifications")
                iface.Notify(
                    "UziClaw",
                    dbus.UInt32(0),
                    "dialog-error",
                    title,
                    message,
                    dbus.Array([], signature="s"),
                    dbus.Dictionary({}, signature="sv"),
                    dbus.Int32(5000),
                )
                return
            except Exception as e:
                logger.debug("D-Bus notification failed, trying notify-send: %s", e)

            notify_bin = shutil.which("notify-send")
            if notify_bin:
                try:
                    subprocess.Popen([notify_bin, "-u", "normal", title, message])
                except Exception as e:
                    logger.debug("notify-send failed: %s", e)

        def _finish_autostart_toggle(self, ok: bool, msg: str, status: Any) -> bool:
            self._autostart_busy = False
            self._autostart_supported = status.supported
            self._autostart_enabled = status.enabled
            self._last_autostart_check = time.monotonic()
            if ok:
                logger.info("%s", msg)
            else:
                logger.error("Failed to toggle Linux auto-start: %s", msg)
                self._notify_error("UziClaw Auto-Start Failed", msg)
            self.menu.notify_update()
            return False

        def toggle_autostart(self) -> None:
            if self._autostart_busy:
                return
            target = not self.is_autostart_enabled()
            logger.info("Tray clicked: Toggle Start with Linux -> %s", target)
            self._autostart_busy = True
            self.menu.notify_update()

            def _worker():
                ok, msg = set_autostart(target)
                status = get_autostart_status()
                try:
                    GLib.idle_add(self._finish_autostart_toggle, ok, msg, status)
                except Exception:
                    self._finish_autostart_toggle(ok, msg, status)

            threading.Thread(
                target=_worker,
                name="UziClawLinuxAutostart",
                daemon=True,
            ).start()

        def restart_service(self):
            logger.info("Tray clicked: Restarting uziclaw.service")
            subprocess.Popen(["systemctl", "--user", "restart", "uziclaw.service"])

        def stop_service(self):
            logger.info("Tray clicked: Stopping uziclaw.service")
            subprocess.Popen(["systemctl", "--user", "stop", "uziclaw.service"])

        def stop(self):
            if self._timer_id is not None:
                try:
                    GLib.source_remove(self._timer_id)
                except Exception:
                    pass
                self._timer_id = None
            if hasattr(self, "loop") and self.loop and self.loop.is_running():
                try:
                    self.loop.quit()
                except Exception:
                    pass

        def run(self):
            self.loop = GLib.MainLoop()
            self.loop.run()


def open_terminal_logs():
    """Launch terminal emulator following journalctl logs."""
    cmd = ["journalctl", "--user", "-u", "uziclaw.service", "-f"]
    # Check preferred terminals
    for term in ["ptyxis", "gnome-terminal", "xterm"]:
        if subprocess.run(["which", term], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0:
            if term == "ptyxis":
                subprocess.Popen([term, "--"] + cmd)
            elif term == "gnome-terminal":
                subprocess.Popen([term, "--"] + cmd)
            else:
                subprocess.Popen([term, "-e", " ".join(cmd)])
            return
    # Fallback to direct background execution
    subprocess.Popen(cmd)


def open_config_file():
    """Open .env in default desktop editor."""
    if ENV_FILE.exists():
        subprocess.Popen(["xdg-open", str(ENV_FILE)])


def generate_tray_icon(size: int = 64, active: bool = False) -> Optional[Any]:
    """Generate or load an icon image for the Windows system tray."""
    if not Image:
        return None

    icon_filename = "uziclaw-active.png" if active else "uziclaw.png"
    crab_path = PROJECT_ROOT / "icons" / icon_filename
    if not crab_path.exists():
        crab_path = PROJECT_ROOT / "icons" / "uziclaw.png"
    if crab_path.exists():
        try:
            img = Image.open(crab_path).convert("RGBA")
            return img.resize((size, size), Image.Resampling.LANCZOS)
        except Exception:
            pass

    if not ImageDraw:
        return None

    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)
    draw.ellipse((2, 2, size - 3, size - 3), fill=(235, 71, 26))
    points = [(size // 2, 12), (size - 16, size - 14), (16, size - 14)]
    draw.polygon(points, fill=(255, 255, 255))
    inner_points = [(size // 2, 26), (size - 24, size - 18), (24, size - 18)]
    draw.polygon(inner_points, fill=(235, 71, 26))
    dot_color = (255, 193, 7) if active else (0, 230, 118)
    draw.ellipse((size - 18, size - 18, size - 2, size - 2), fill=dot_color, outline=(255, 255, 255), width=2)
    return img


def _resolve_windows_python(windowless: bool = False) -> str:
    """Resolve python.exe or pythonw.exe alongside the current interpreter."""
    py_exe = Path(sys.executable)
    target_name = "pythonw.exe" if windowless else "python.exe"
    candidate = py_exe.with_name(target_name)
    return str(candidate if candidate.exists() else py_exe)


def _launch_windows_terminal_command(ps_command: str, title: str = "UziClaw") -> None:
    """Open Windows Terminal (if available) or PowerShell executing a PowerShell command."""
    # Encode as UTF-16LE base64 so wt.exe never splits on ';' or mangles quotes
    encoded = base64.b64encode(ps_command.encode("utf-16le")).decode("ascii")
    ps_args = ["powershell.exe", "-NoProfile", "-NoExit", "-EncodedCommand", encoded]
    wt_bin = shutil.which("wt")
    if wt_bin:
        subprocess.Popen(
            [wt_bin, "--title", title, "-d", str(PROJECT_ROOT), "--", *ps_args],
            cwd=str(PROJECT_ROOT),
        )
    else:
        subprocess.Popen(
            ps_args,
            cwd=str(PROJECT_ROOT),
            creationflags=getattr(subprocess, "CREATE_NEW_CONSOLE", 0),
        )


def open_windows_logs() -> None:
    """Open a live tail of bot.log in Windows Terminal or PowerShell."""
    log_path = PROJECT_ROOT / "bot.log"
    escaped = str(log_path).replace("'", "''")
    ps_cmd = (
        f"Write-Host 'UziClaw Live Logs ({escaped})' -ForegroundColor Cyan; "
        f"if (-not (Test-Path -LiteralPath '{escaped}')) {{ New-Item -ItemType File -Path '{escaped}' -Force | Out-Null }}; "
        f"Get-Content -LiteralPath '{escaped}' -Tail 50 -Wait"
    )
    try:
        _launch_windows_terminal_command(ps_cmd, title="UziClaw Logs")
    except Exception as e:
        logger.error("Failed to open Windows live logs: %s", e)


def open_windows_mesh_peers() -> None:
    """Run an active UziMesh peer probe in Windows Terminal or PowerShell."""
    py_console = _resolve_windows_python(windowless=False).replace("'", "''")
    proj_dir = str(PROJECT_ROOT).replace("'", "''")
    ps_cmd = (
        f"Set-Location '{proj_dir}'; "
        f"& '{py_console}' -m src.mesh_helper peers --probe"
    )
    try:
        _launch_windows_terminal_command(ps_cmd, title="UziMesh Peers")
    except Exception as e:
        logger.error("Failed to open UziMesh peers console: %s", e)


def open_windows_config() -> None:
    """Open .env directly in Notepad on Windows."""
    if not ENV_FILE.exists():
        logger.warning("Config file not found: %s", ENV_FILE)
        return
    try:
        subprocess.Popen(["notepad.exe", str(ENV_FILE)], cwd=str(PROJECT_ROOT))
    except Exception as e:
        logger.error("Failed to open .env in Notepad: %s", e)


def spawn_windows_delayed_restart(delay_seconds: float = 2.0) -> None:
    """Spawn a detached hidden helper that restarts UziClaw after a brief shutdown delay."""
    target_exe = _resolve_windows_python(windowless=True)
    main_script = str(PROJECT_ROOT / "main.py")
    proj_dir = str(PROJECT_ROOT)
    flags = (
        getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
        | getattr(subprocess, "CREATE_NO_WINDOW", 0)
    )
    helper_code = (
        f"import time, subprocess; "
        f"time.sleep({float(delay_seconds):.2f}); "
        f"subprocess.Popen([{target_exe!r}, {main_script!r}], cwd={proj_dir!r}, creationflags={flags})"
    )
    subprocess.Popen([target_exe, "-c", helper_code], cwd=proj_dir, creationflags=flags)


def _enable_windows_dpi_and_dark_theme() -> None:
    """Enable Per-Monitor DPI Awareness v2 and Windows 11 Dark Mode context menus."""
    if sys.platform != "win32":
        return
    try:
        import ctypes

        # Per-Monitor DPI Aware v2 (-4) so tray icon & popup menu are razor-sharp on HiDPI displays
        try:
            ctypes.windll.user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
        except Exception:
            try:
                ctypes.windll.shcore.SetProcessDpiAwareness(2)
            except Exception:
                pass

        # Opt into Windows 10/11 system Dark/Light Mode for native Win32 popup menus (AllowDark = 1)
        try:
            uxtheme = ctypes.WinDLL("uxtheme")
            set_preferred_app_mode = uxtheme[135]
            set_preferred_app_mode.argtypes = [ctypes.c_int]
            set_preferred_app_mode.restype = ctypes.c_int
            set_preferred_app_mode(1)  # AllowDark

            flush_menu_themes = uxtheme[136]
            flush_menu_themes.argtypes = []
            flush_menu_themes.restype = None
            flush_menu_themes()
        except Exception:
            pass
    except Exception as e:
        logger.debug("Could not configure Windows DPI/dark theme: %s", e)


def _get_windows_menu_icon_size() -> int:
    """Return the DPI-scaled small icon size in pixels (e.g., 16 at 100%, 24 at 150%, 32 at 200%)."""
    if sys.platform == "win32":
        try:
            import ctypes

            sm_cxsmicon = 49
            size = int(ctypes.windll.user32.GetSystemMetrics(sm_cxsmicon))
            if 16 <= size <= 64:
                return size
        except Exception:
            pass
    return 24


def _render_menu_icon(kind: str, size: Optional[int] = None) -> Optional[Any]:
    """Render a crisp, supersampled full-color RGBA icon for the Windows native tray menu."""
    if not Image or not ImageDraw:
        return None

    target_size = size or _get_windows_menu_icon_size()

    if kind == "crab":
        return generate_tray_icon(target_size, active=False)

    # Supersample 4x and downsample with LANCZOS for crisp vector-like anti-aliasing
    scale = 4
    s = target_size * scale
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)
    pad = int(s * 0.10)
    cx, cy = s // 2, s // 2
    stroke = max(4, int(s * 0.09))

    if kind == "status_idle":
        outer = int(s * 0.16)
        inner = int(s * 0.25)
        draw.ellipse((outer, outer, s - outer, s - outer), fill=(34, 197, 94, 70))
        draw.ellipse((inner, inner, s - inner, s - inner), fill=(34, 197, 94, 255))
    elif kind == "status_active":
        outer = int(s * 0.14)
        draw.ellipse((outer, outer, s - outer, s - outer), fill=(245, 158, 11, 255))
        bolt = [
            (int(s * 0.54), int(s * 0.22)),
            (int(s * 0.34), int(s * 0.53)),
            (int(s * 0.49), int(s * 0.53)),
            (int(s * 0.44), int(s * 0.78)),
            (int(s * 0.66), int(s * 0.47)),
            (int(s * 0.51), int(s * 0.47)),
        ]
        draw.polygon(bolt, fill=(255, 255, 255, 255))
    elif kind in ("mesh_online", "mesh_offline", "mesh_peers"):
        color = (
            (56, 189, 248, 255)
            if kind == "mesh_online"
            else ((59, 130, 246, 255) if kind == "mesh_peers" else (148, 163, 184, 255))
        )
        p1 = (cx, int(s * 0.22))
        p2 = (int(s * 0.23), int(s * 0.74))
        p3 = (int(s * 0.77), int(s * 0.74))
        line_w = max(3, int(s * 0.07))
        draw.line([p1, p2], fill=color, width=line_w)
        draw.line([p2, p3], fill=color, width=line_w)
        draw.line([p3, p1], fill=color, width=line_w)
        nr = int(s * 0.13)
        for px, py in (p1, p2, p3):
            draw.ellipse((px - nr, py - nr, px + nr, py + nr), fill=color)
    elif kind == "interrupt":
        draw.ellipse((pad, pad, s - pad, s - pad), fill=(239, 68, 68, 255))
        sq = int(s * 0.34)
        draw.rounded_rectangle((sq, sq, s - sq, s - sq), radius=int(s * 0.05), fill=(255, 255, 255, 255))
    elif kind == "fresh":
        draw.ellipse((pad, pad, s - pad, s - pad), fill=(139, 92, 246, 255))
        arm = int(s * 0.24)
        bar = max(4, int(s * 0.10))
        draw.rounded_rectangle((cx - bar // 2, cy - arm, cx + bar // 2, cy + arm), radius=bar // 2, fill=(255, 255, 255, 255))
        draw.rounded_rectangle((cx - arm, cy - bar // 2, cx + arm, cy + bar // 2), radius=bar // 2, fill=(255, 255, 255, 255))
    elif kind == "logs":
        draw.rounded_rectangle((pad, int(s * 0.14), s - pad, int(s * 0.86)), radius=int(s * 0.14), fill=(14, 165, 233, 255))
        lw = max(4, int(s * 0.08))
        # Terminal ">_" glyph
        draw.line(
            [(int(s * 0.27), int(s * 0.36)), (int(s * 0.44), int(s * 0.50)), (int(s * 0.27), int(s * 0.64))],
            fill=(255, 255, 255, 255),
            width=lw,
            joint="curve",
        )
        draw.line(
            [(int(s * 0.52), int(s * 0.64)), (int(s * 0.74), int(s * 0.64))],
            fill=(255, 255, 255, 255),
            width=lw,
        )
    elif kind == "config":
        draw.rounded_rectangle((pad, pad, s - pad, s - pad), radius=int(s * 0.20), fill=(249, 115, 22, 255))
        lw = max(3, int(s * 0.07))
        for y_frac, knob_x in ((0.35, 0.40), (0.65, 0.62)):
            y = int(s * y_frac)
            draw.line([(int(s * 0.26), y), (int(s * 0.74), y)], fill=(255, 255, 255, 220), width=lw)
            kx = int(s * knob_x)
            kr = int(s * 0.09)
            draw.ellipse((kx - kr, y - kr, kx + kr, y + kr), fill=(255, 255, 255, 255))
    elif kind == "autostart_on":
        draw.rounded_rectangle((pad, pad, s - pad, s - pad), radius=int(s * 0.20), fill=(34, 197, 94, 255))
        cw = max(5, int(s * 0.11))
        pts = [
            (int(s * 0.27), int(s * 0.53)),
            (int(s * 0.43), int(s * 0.69)),
            (int(s * 0.74), int(s * 0.34)),
        ]
        draw.line(pts, fill=(255, 255, 255, 255), width=cw, joint="curve")
        r = cw // 2
        for px, py in pts:
            draw.ellipse((px - r, py - r, px + r, py + r), fill=(255, 255, 255, 255))
    elif kind == "autostart_off":
        draw.rounded_rectangle(
            (pad, pad, s - pad, s - pad),
            radius=int(s * 0.20),
            fill=(148, 163, 184, 30),
            outline=(148, 163, 184, 225),
            width=max(4, int(s * 0.08)),
        )
    elif kind == "restart":
        box = (int(s * 0.16), int(s * 0.16), int(s * 0.84), int(s * 0.84))
        color = (59, 130, 246, 255)
        draw.arc(box, start=35, end=315, fill=color, width=stroke)
        # Arrowhead at top-right of arc
        arrow = [
            (int(s * 0.82), int(s * 0.15)),
            (int(s * 0.84), int(s * 0.40)),
            (int(s * 0.58), int(s * 0.34)),
        ]
        draw.polygon(arrow, fill=color)
    elif kind == "quit":
        box = (int(s * 0.18), int(s * 0.20), int(s * 0.82), int(s * 0.84))
        color = (239, 68, 68, 255)
        draw.arc(box, start=-55, end=235, fill=color, width=stroke)
        draw.line([(cx, int(s * 0.12)), (cx, int(s * 0.50))], fill=color, width=stroke)
    else:
        return None

    return img.resize((target_size, target_size), Image.Resampling.LANCZOS)


def _pil_image_to_hbitmap(pil_img: Any) -> Optional[int]:
    """Convert a Pillow RGBA image to a 32-bit premultiplied BGRA Win32 HBITMAP."""
    if sys.platform != "win32" or pil_img is None:
        return None
    try:
        import ctypes
        from ctypes import wintypes

        rgba = pil_img.convert("RGBA")
        width, height = rgba.size
        raw_rgba = rgba.tobytes()

        # Premultiply RGB by Alpha and swizzle RGBA -> BGRA for Win32 32-bpp HMENU alpha blending
        buf = bytearray(len(raw_rgba))
        for i in range(0, len(raw_rgba), 4):
            r = raw_rgba[i]
            g = raw_rgba[i + 1]
            b = raw_rgba[i + 2]
            a = raw_rgba[i + 3]
            buf[i] = (b * a) // 255
            buf[i + 1] = (g * a) // 255
            buf[i + 2] = (r * a) // 255
            buf[i + 3] = a

        class BITMAPINFOHEADER(ctypes.Structure):
            _fields_ = [
                ("biSize", wintypes.DWORD),
                ("biWidth", wintypes.LONG),
                ("biHeight", wintypes.LONG),
                ("biPlanes", wintypes.WORD),
                ("biBitCount", wintypes.WORD),
                ("biCompression", wintypes.DWORD),
                ("biSizeImage", wintypes.DWORD),
                ("biXPelsPerMeter", wintypes.LONG),
                ("biYPelsPerMeter", wintypes.LONG),
                ("biClrUsed", wintypes.DWORD),
                ("biClrImportant", wintypes.DWORD),
            ]

        bmi = BITMAPINFOHEADER()
        bmi.biSize = ctypes.sizeof(BITMAPINFOHEADER)
        bmi.biWidth = width
        bmi.biHeight = -height  # top-down DIB
        bmi.biPlanes = 1
        bmi.biBitCount = 32
        bmi.biCompression = 0  # BI_RGB

        gdi32 = ctypes.windll.gdi32
        gdi32.CreateDIBSection.argtypes = [
            wintypes.HDC,
            ctypes.POINTER(BITMAPINFOHEADER),
            wintypes.UINT,
            ctypes.POINTER(ctypes.c_void_p),
            wintypes.HANDLE,
            wintypes.DWORD,
        ]
        gdi32.CreateDIBSection.restype = wintypes.HBITMAP

        bits_ptr = ctypes.c_void_p()
        hbitmap = gdi32.CreateDIBSection(None, ctypes.byref(bmi), 0, ctypes.byref(bits_ptr), None, 0)
        if not hbitmap or not bits_ptr.value:
            return None

        src = (ctypes.c_ubyte * len(buf)).from_buffer(buf)
        ctypes.memmove(bits_ptr.value, src, len(buf))
        return int(hbitmap)
    except Exception as e:
        logger.debug("Failed to convert PIL image to Win32 HBITMAP: %s", e)
        return None


if HAS_PYSTRAY and pystray is not None:
    class _ColoredMenuItem(pystray.MenuItem):
        """pystray MenuItem carrying an optional full-color Win32 HBITMAP icon key."""

        def __init__(self, *args, icon_key: Optional[Any] = None, **kwargs):
            super().__init__(*args, **kwargs)
            self.icon_key = icon_key

    class _ColoredWindowsIcon(pystray.Icon):
        """pystray Icon subclass that caches HiDPI color HBITMAP icons and refreshes on right-click."""

        def __init__(self, *args, **kwargs):
            self._hbitmap_cache: dict[str, int] = {}
            self._menu_icon_size = _get_windows_menu_icon_size()
            super().__init__(*args, **kwargs)

        def _free_item_hbitmaps(self) -> None:
            if not self._hbitmap_cache:
                return
            try:
                import ctypes

                gdi32 = ctypes.windll.gdi32
                for hbmp in self._hbitmap_cache.values():
                    try:
                        gdi32.DeleteObject(ctypes.c_void_p(hbmp))
                    except Exception:
                        pass
            finally:
                self._hbitmap_cache.clear()

        def _get_cached_hbitmap(self, key: str) -> Optional[int]:
            hbmp = self._hbitmap_cache.get(key)
            if hbmp:
                return hbmp
            pil_img = _render_menu_icon(key, size=self._menu_icon_size)
            hbmp = _pil_image_to_hbitmap(pil_img)
            if hbmp:
                self._hbitmap_cache[key] = hbmp
            return hbmp

        def _create_menu_item(self, descriptor, callbacks):
            item = super()._create_menu_item(descriptor, callbacks)
            icon_key_spec = getattr(descriptor, "icon_key", None)
            if icon_key_spec is not None:
                try:
                    from pystray._util import win32

                    key = icon_key_spec() if callable(icon_key_spec) else icon_key_spec
                    if key:
                        hbmp = self._get_cached_hbitmap(str(key))
                        if hbmp:
                            item.fMask |= win32.MIIM_BITMAP
                            item.hbmpItem = hbmp
                except Exception as e:
                    logger.debug("Failed to attach Win32 color icon to menu item: %s", e)
            return item

        def _on_notify(self, wparam, lparam):
            try:
                from pystray._util import win32

                if lparam == win32.WM_RBUTTONUP and self._menu_handle:
                    self._update_menu()
            except Exception:
                pass
            return super()._on_notify(wparam, lparam)

        def _on_stop(self, wparam, lparam):
            self._free_item_hbitmaps()
            return super()._on_stop(wparam, lparam)


class WindowsTrayManager:
    """Manages the Windows system tray icon and dynamic menus using pystray."""

    def __init__(self, session_manager=None):
        self.session_manager = session_manager
        self._icon: Optional["pystray.Icon"] = None
        self._is_running = False
        self._idle_image: Optional[Any] = None
        self._active_image: Optional[Any] = None
        self._last_active: Optional[bool] = None
        self._last_title: Optional[str] = None

    @property
    def is_available(self) -> bool:
        return HAS_PYSTRAY and pystray is not None

    def _get_mesh_service(self):
        try:
            from .mesh_server import mesh_service
            return mesh_service
        except Exception:
            return None

    def get_activity_status(self) -> tuple[bool, str]:
        """Return (is_running, human_status) across sessions and UziMesh jobs."""
        if self.session_manager:
            sessions = getattr(self.session_manager, "_sessions", {})
            for session in sessions.values():
                if session.terminal_runner and session.terminal_runner.is_running:
                    return True, "Running Shell Command"
                if session.runner and session.runner.is_running:
                    return True, "Processing Agent Turn..."
                for bg in getattr(session, "background_runners", ()):
                    if bg and bg.is_running:
                        return True, "Processing Agent Turn..."

        mesh = self._get_mesh_service()
        if mesh and getattr(mesh, "is_running", False):
            active_jobs = mesh.get_active_jobs()
            if active_jobs:
                count = len(active_jobs)
                return True, f"Running Mesh Job ({count})"

        return False, "Online (Idle)"

    def _get_status_label(self) -> str:
        _, desc = self.get_activity_status()
        return f"Status: {desc}"

    def _get_status_icon_key(self) -> str:
        is_running, _ = self.get_activity_status()
        return "status_active" if is_running else "status_idle"

    def _is_mesh_enabled(self) -> bool:
        mesh = self._get_mesh_service()
        return bool(mesh and getattr(mesh, "enabled", False))

    def _get_mesh_icon_key(self) -> str:
        mesh = self._get_mesh_service()
        if mesh and getattr(mesh, "is_running", False):
            return "mesh_online"
        return "mesh_offline"

    def _get_mesh_label(self) -> str:
        mesh = self._get_mesh_service()
        if not mesh or not getattr(mesh, "enabled", False):
            return "UziMesh: Disabled"
        if not getattr(mesh, "is_running", False):
            return f"UziMesh: {mesh.node_name} (Offline)"
        peers = mesh.get_peers()
        n = len(peers)
        peer_word = "peer" if n == 1 else "peers"
        return f"UziMesh: {mesh.node_name} ({n} {peer_word})"

    def _is_autopilot_enabled(self) -> bool:
        if self.session_manager:
            sessions = getattr(self.session_manager, "_sessions", {})
            if sessions:
                return bool(list(sessions.values())[-1].autopilot)
        try:
            from .config import AUTOPILOT_DEFAULT
            return bool(AUTOPILOT_DEFAULT)
        except Exception:
            return True

    def interrupt_current_task(self) -> None:
        """Interrupt any active agent turn, terminal command, or UziMesh job thread-safely."""
        logger.info("Windows tray clicked: Interrupt running task")
        if self.session_manager:
            sessions = getattr(self.session_manager, "_sessions", {})
            for session in sessions.values():
                runners = [
                    getattr(session, "terminal_runner", None),
                    getattr(session, "runner", None),
                    *list(getattr(session, "background_runners", ())),
                ]
                for runner in runners:
                    if runner and getattr(runner, "is_running", False):
                        if not _schedule_coro_on_main_loop(runner.interrupt()):
                            try:
                                proc = getattr(runner, "_current_process", None)
                                if proc and proc.returncode is None:
                                    runner._is_cancelled = True
                                    proc.terminate()
                            except Exception as e:
                                logger.error("Failed to interrupt runner from Windows tray: %s", e)

        mesh = self._get_mesh_service()
        if mesh and getattr(mesh, "is_running", False):
            for job in mesh.get_active_jobs():
                if not _schedule_coro_on_main_loop(mesh.cancel_job(job.job_id)):
                    try:
                        job.status = "cancelled"
                        job.error = "Cancelled from Windows system tray"
                        proc = getattr(job.runner, "_current_process", None) if job.runner else None
                        if proc and proc.returncode is None:
                            job.runner._is_cancelled = True
                            proc.terminate()
                    except Exception as e:
                        logger.error("Failed to cancel mesh job %s from Windows tray: %s", job.job_id, e)

        self.trigger_update()

    def reset_current_session(self) -> None:
        """Reset conversation context for active sessions."""
        logger.info("Windows tray clicked: Start fresh conversation")
        if self.session_manager:
            sessions = getattr(self.session_manager, "_sessions", {})
            for session in sessions.values():
                session.reset_conversation()
                try:
                    self.session_manager.save_session(session)
                except Exception:
                    pass
        self.trigger_update()

    def toggle_autopilot(self) -> None:
        """Toggle autopilot (--dangerously-skip-permissions) across active sessions."""
        new_state = not self._is_autopilot_enabled()
        logger.info("Windows tray clicked: Toggle Autopilot -> %s", new_state)
        if self.session_manager:
            sessions = getattr(self.session_manager, "_sessions", {})
            for session in sessions.values():
                session.autopilot = new_state
                try:
                    self.session_manager.save_session(session)
                except Exception:
                    pass
        self.trigger_update()

    def _is_autostart_supported(self) -> bool:
        return is_autostart_supported()

    def _is_autostart_enabled(self) -> bool:
        return is_autostart_enabled()

    def _get_autostart_icon_key(self) -> str:
        return "autostart_on" if self._is_autostart_enabled() else "autostart_off"

    def _notify_error(self, title: str, message: str) -> None:
        if not self._icon or not self._is_running:
            return
        try:
            self._icon.notify(message, title)
        except Exception as e:
            logger.debug("Failed to show Windows error toast: %s", e)

    def toggle_autostart(self) -> None:
        """Toggle Windows auto-start (HKCU Run) silently, notifying only on error."""
        target = not self._is_autostart_enabled()
        logger.info("Windows tray clicked: Toggle Start with Windows -> %s", target)
        ok, msg = set_autostart(target)
        if ok:
            logger.info("%s", msg)
        else:
            logger.error("Failed to toggle Windows auto-start: %s", msg)
            self._notify_error("UziClaw Auto-Start Failed", msg)

    def _request_main_shutdown(self, failsafe_seconds: float = 4.0) -> None:
        """Signal the main thread to shut down gracefully, with a hard-exit failsafe."""
        request_main_shutdown(failsafe_seconds=failsafe_seconds)

    def restart_app(self) -> None:
        """Cleanly stop the tray icon, schedule a detached restart, and exit this instance."""
        logger.info("Restart requested from Windows system tray.")
        self.stop()
        try:
            spawn_windows_delayed_restart(delay_seconds=2.0)
        except Exception as e:
            logger.error("Failed to spawn Windows restart process: %s", e)
        self._request_main_shutdown()

    def quit_app(self) -> None:
        """Cleanly stop the tray icon and exit UziClaw."""
        logger.info("Exit requested from Windows system tray.")
        self.stop()
        self._request_main_shutdown()

    def refresh_and_notify(self) -> None:
        """Refresh tray state and show a concise Windows toast summary."""
        self.trigger_update()
        if not self._icon or not self._is_running:
            return
        try:
            _, desc = self.get_activity_status()
            ap = "ON" if self._is_autopilot_enabled() else "OFF"
            lines = [f"Status: {desc}", f"Autopilot: {ap}"]
            if self._is_mesh_enabled():
                lines.append(self._get_mesh_label())
            self._icon.notify("\n".join(lines), "UziClaw")
        except Exception as e:
            logger.debug("Failed to show Windows tray notification: %s", e)

    def _build_menu(self):
        return pystray.Menu(
            _ColoredMenuItem(
                "UziClaw",
                lambda icon, item: open_windows_logs(),
                default=True,
                icon_key="crab",
            ),
            _ColoredMenuItem(
                lambda item: self._get_status_label(),
                lambda icon, item: self.refresh_and_notify(),
                icon_key=self._get_status_icon_key,
            ),
            _ColoredMenuItem(
                lambda item: self._get_mesh_label(),
                lambda icon, item: open_windows_mesh_peers(),
                visible=lambda item: self._is_mesh_enabled(),
                icon_key=self._get_mesh_icon_key,
            ),
            pystray.Menu.SEPARATOR,
            _ColoredMenuItem(
                "Interrupt Running Task",
                lambda icon, item: self.interrupt_current_task(),
                visible=lambda item: self.get_activity_status()[0],
                icon_key="interrupt",
            ),
            _ColoredMenuItem(
                "Start Fresh Conversation",
                lambda icon, item: self.reset_current_session(),
                icon_key="fresh",
            ),
            pystray.MenuItem(
                "Autopilot (Auto-Approve)",
                lambda icon, item: self.toggle_autopilot(),
                checked=lambda item: self._is_autopilot_enabled(),
            ),
            pystray.Menu.SEPARATOR,
            _ColoredMenuItem(
                "View Live Logs",
                lambda icon, item: open_windows_logs(),
                icon_key="logs",
            ),
            _ColoredMenuItem(
                "Edit Configuration (.env)",
                lambda icon, item: open_windows_config(),
                icon_key="config",
            ),
            _ColoredMenuItem(
                get_autostart_label(),
                lambda icon, item: self.toggle_autostart(),
                visible=lambda item: self._is_autostart_supported(),
                icon_key=self._get_autostart_icon_key,
            ),
            pystray.Menu.SEPARATOR,
            _ColoredMenuItem(
                "Restart UziClaw",
                lambda icon, item: self.restart_app(),
                icon_key="restart",
            ),
            _ColoredMenuItem(
                "Stop UziClaw",
                lambda icon, item: self.quit_app(),
                icon_key="quit",
            ),
        )

    def start(self) -> bool:
        """Start the system tray icon detached on its own thread."""
        if not self.is_available:
            logger.info("Windows system tray is not available (pystray or Pillow not installed).")
            return False

        if self._is_running:
            return True

        _enable_windows_dpi_and_dark_theme()

        self._idle_image = generate_tray_icon(64, active=False)
        self._active_image = generate_tray_icon(64, active=True) or self._idle_image
        if not self._idle_image:
            return False

        try:
            self._icon = _ColoredWindowsIcon(
                name="UziClaw",
                icon=self._idle_image,
                title="UziClaw: Online",
                menu=self._build_menu(),
            )
            ready_event = threading.Event()

            def _setup(icon):
                icon.visible = True
                ready_event.set()

            thread = threading.Thread(
                target=self._icon.run,
                kwargs={"setup": _setup},
                name="UziClawWindowsTray",
                daemon=True,
            )
            thread.start()
            ready_event.wait(timeout=2.0)
            self._is_running = True
            self._last_active = False
            self._last_title = "UziClaw: Online"
            logger.info("UziClaw Windows system tray icon started successfully.")
            return True
        except Exception as e:
            logger.error("Failed to launch Windows system tray icon: %s", e)
            return False

    def update_tooltip(self, text: str) -> None:
        """Update the hover tooltip text on the tray icon."""
        if self._icon and self._is_running:
            try:
                title = f"UziClaw: {text}"
                if title != self._last_title:
                    self._last_title = title
                    self._icon.title = title
            except Exception:
                pass

    def trigger_update(self) -> None:
        """Refresh Windows tray icon image and tooltip without rebuilding the Win32 menu cross-thread."""
        if not self._icon or not self._is_running:
            return
        try:
            is_running, desc = self.get_activity_status()
            if is_running != self._last_active:
                self._last_active = is_running
                target_img = self._active_image if is_running else self._idle_image
                if target_img is not None:
                    self._icon.icon = target_img
            title = f"UziClaw: {desc}"
            if title != self._last_title:
                self._last_title = title
                self._icon.title = title
        except Exception as e:
            logger.debug("Failed to refresh Windows tray state: %s", e)

    def stop(self) -> None:
        """Stop and remove the tray icon."""
        if self._icon and self._is_running:
            try:
                self._icon.stop()
            except Exception:
                pass
            finally:
                self._icon = None
                self._is_running = False
                self._last_active = None
                self._last_title = None
                logger.info("Windows system tray icon stopped.")


# Alias for compatibility with earlier Windows branch
SystemTrayManager = WindowsTrayManager
tray_manager = WindowsTrayManager()

_active_tray_instance = None
_main_event_loop: Optional[Any] = None
_main_application: Optional[Any] = None


def set_tray_event_loop(loop: Optional[Any]) -> None:
    """Register the main asyncio event loop for thread-safe tray callbacks."""
    global _main_event_loop
    _main_event_loop = loop


def set_tray_application(app: Optional[Any]) -> None:
    """Register the PTB Application instance so tray/commands can trigger clean shutdown."""
    global _main_application
    _main_application = app


def _schedule_coro_on_main_loop(coro: Any) -> bool:
    """Schedule an awaitable onto the registered main asyncio loop from a background thread."""
    import asyncio

    loop = _main_event_loop
    if loop is not None and not loop.is_closed() and loop.is_running():
        try:
            asyncio.run_coroutine_threadsafe(coro, loop)
            return True
        except Exception as e:
            logger.debug("Failed to schedule coroutine on main loop: %s", e)
    # Close unscheduled coroutine to avoid RuntimeWarning: coroutine was never awaited
    try:
        coro.close()
    except Exception:
        pass
    return False


def request_main_shutdown(failsafe_seconds: float = 4.0) -> None:
    """Ask the main PTB Application to stop gracefully, with a hard-exit failsafe."""
    import _thread

    def _failsafe():
        time.sleep(failsafe_seconds)
        os._exit(0)

    threading.Thread(target=_failsafe, name="UziClawExitFailsafe", daemon=True).start()

    app = _main_application
    stop_running = getattr(app, "stop_running", None)
    if callable(stop_running):
        try:
            stop_running()
            return
        except Exception as e:
            logger.debug("Application.stop_running() failed, falling back to interrupt_main: %s", e)
    _thread.interrupt_main()


def notify_tray_state_changed() -> None:
    """Thread-safe trigger to immediately refresh the tray icon and state."""
    global _active_tray_instance
    if _active_tray_instance and hasattr(_active_tray_instance, "trigger_update"):
        _active_tray_instance.trigger_update()


def start_tray_in_background(session_manager=None):
    """Initialize and start the cross-platform system tray icon in background."""
    global _active_tray_instance

    if sys.platform == "win32":
        if not HAS_PYSTRAY:
            logger.info("Windows system tray disabled (pystray/Pillow not available).")
            return None
        tray = WindowsTrayManager(session_manager=session_manager)
        if tray.start():
            _active_tray_instance = tray
            return tray
        return None

    # Linux desktop with D-Bus
    if not HAS_DBUS:
        logger.info("System tray disabled (D-Bus/GLib not available).")
        return None

    # Check if graphical session / D-Bus session bus is available
    if not os.environ.get("DBUS_SESSION_BUS_ADDRESS") and not os.environ.get("DISPLAY") and not os.environ.get("WAYLAND_DISPLAY"):
        logger.info("No graphical session or session bus detected; skipping system tray.")
        return None

    try:
        app = TelegramBridgeTrayApp(session_manager=session_manager)
        thread = threading.Thread(target=app.run, name="UziClawTray", daemon=True)
        thread.start()
        logger.info("UziClaw tray icon started in background thread.")
        _active_tray_instance = app
        return app
    except Exception as e:
        logger.warning("Could not initialize system tray indicator: %s", e)
        return None


def stop_tray() -> None:
    """Stop active system tray instance if running."""
    global _active_tray_instance
    if _active_tray_instance:
        try:
            if hasattr(_active_tray_instance, "stop"):
                _active_tray_instance.stop()
        except Exception as e:
            logger.debug("Failed to stop system tray cleanly: %s", e)
        finally:
            _active_tray_instance = None


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO)
    from src.session_manager import session_manager as default_sm
    print("Starting standalone UziClaw tray indicator...")
    if sys.platform == "win32":
        tray = WindowsTrayManager(session_manager=default_sm)
        tray.start()
        import time
        try:
            while True:
                time.sleep(1)
        except KeyboardInterrupt:
            tray.stop()
    else:
        tray = TelegramBridgeTrayApp(session_manager=default_sm)
        tray.run()
