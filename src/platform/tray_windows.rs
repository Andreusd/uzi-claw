use crate::config::Config;
use crate::platform::autostart::{
    is_autostart_enabled, set_autostart_enabled, trigger_service_restart, trigger_service_stop,
};
use crate::sessions::TrayActivity;
use anyhow::{Context, Result, bail};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::thread;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::{debug, info, warn};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, ReleaseDC,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
    HICON, HMENU, ICONINFO, InsertMenuItemW, MENUITEMINFOW, MFS_DEFAULT, MFS_DISABLED, MFS_ENABLED,
    MFT_SEPARATOR, MFT_STRING, MIIM_BITMAP, MIIM_FTYPE, MIIM_ID, MIIM_STATE, MIIM_STRING, MSG,
    PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SM_CXSMICON,
    SW_SHOWNORMAL, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP,
    WM_NULL, WM_RBUTTONUP, WNDCLASSEXW,
};

// Embed the crab PNG tray icons directly into the Windows binary so it works from any install path.
const ICON_IDLE_PNG: &[u8] = include_bytes!("../../icons/uziclaw.png");
const ICON_BUSY_PNG: &[u8] = include_bytes!("../../icons/uziclaw-active.png");
const ICON_ERROR_PNG: &[u8] = include_bytes!("../../icons/uziclaw-error.png");

const WM_TRAY_CALLBACK: u32 = WM_APP + 10;
const WM_TRAY_UPDATE: u32 = WM_APP + 11;
const TRAY_ICON_UID: u32 = 1;
const CF_UNICODETEXT: u32 = 13;

// Menu item IDs
const ID_HEADER: u32 = 1001;
const ID_STATUS: u32 = 1002;
const ID_AUTOPILOT: u32 = 1005;
const ID_HARNESS: u32 = 1006;
const ID_INTERRUPT: u32 = 1007;
const ID_TOGGLE_WEB: u32 = 1009;
const ID_OPEN_WEB: u32 = 1010;
const ID_PIN_DISPLAY: u32 = 1011;
const ID_RESET_PIN: u32 = 1012;
const ID_VIEW_LOGS: u32 = 1020;
const ID_EDIT_CONFIG: u32 = 1021;
const ID_AUTOSTART: u32 = 1022;
const ID_RESTART: u32 = 1023;
const ID_STOP: u32 = 1030;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    Idle,
    Busy,
    Error,
}

impl TrayStatus {
    fn status_icon_key(self) -> MenuIconKey {
        match self {
            Self::Idle => MenuIconKey::StatusIdle,
            Self::Busy => MenuIconKey::StatusBusy,
            Self::Error => MenuIconKey::StatusError,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    InterruptTask,
    ToggleWeb,
    ResetPin,
    Quit,
}

enum TrayUpdate {
    Activity(TrayActivity),
    #[allow(dead_code)]
    Status(TrayStatus),
    WebState { enabled: bool, url: String, pin: String },
    #[allow(dead_code)]
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum MenuIconKey {
    Header,
    StatusIdle,
    StatusBusy,
    StatusError,
    AutopilotOn,
    AutopilotOff,
    Harness,
    Interrupt,
    WebOn,
    WebOff,
    OpenWeb,
    Pin,
    ResetPin,
    Logs,
    Config,
    AutostartOn,
    AutostartOff,
    Restart,
    Stop,
}

struct MenuIconCache {
    size: i32,
    bitmaps: HashMap<MenuIconKey, HBITMAP>,
}

impl MenuIconCache {
    fn new() -> Self {
        let sm = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let size = if (16..=64).contains(&sm) { sm } else { 24 };
        Self {
            size,
            bitmaps: HashMap::new(),
        }
    }

    fn get(&mut self, key: MenuIconKey) -> HBITMAP {
        if let Some(&hbmp) = self.bitmaps.get(&key) {
            return hbmp;
        }
        let rgba = match key {
            MenuIconKey::Header => decode_and_scale_png(ICON_IDLE_PNG, self.size)
                .unwrap_or_else(|_| render_menu_icon_rgba(key, self.size)),
            _ => render_menu_icon_rgba(key, self.size),
        };
        let hbmp = rgba_to_premultiplied_hbitmap(&rgba, self.size, self.size);
        if !hbmp.is_null() {
            self.bitmaps.insert(key, hbmp);
        }
        hbmp
    }
}

impl Drop for MenuIconCache {
    fn drop(&mut self) {
        unsafe {
            for (_, hbmp) in self.bitmaps.drain() {
                if !hbmp.is_null() {
                    DeleteObject(hbmp);
                }
            }
        }
    }
}

struct TrayIcons {
    idle: HICON,
    busy: HICON,
    error: HICON,
}

impl TrayIcons {
    fn load_all() -> Result<Self> {
        let sm = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let target = if (16..=64).contains(&sm) { sm.max(32) } else { 32 };
        Ok(Self {
            idle: create_hicon_from_png(ICON_IDLE_PNG, target)?,
            busy: create_hicon_from_png(ICON_BUSY_PNG, target)?,
            error: create_hicon_from_png(ICON_ERROR_PNG, target)?,
        })
    }

    fn for_status(&self, status: TrayStatus) -> HICON {
        match status {
            TrayStatus::Idle => self.idle,
            TrayStatus::Busy => self.busy,
            TrayStatus::Error => self.error,
        }
    }
}

impl Drop for TrayIcons {
    fn drop(&mut self) {
        unsafe {
            for icon in [self.idle, self.busy, self.error] {
                if !icon.is_null() {
                    DestroyIcon(icon);
                }
            }
        }
    }
}

struct TrayThreadState {
    status: TrayStatus,
    activity: TrayActivity,
    node_name: String,
    env_path: PathBuf,
    web_enabled: bool,
    url: String,
    pin: String,
    autostart: bool,
    icons: TrayIcons,
    menu_icons: MenuIconCache,
    taskbar_created_msg: u32,
    cmd_tx: UnboundedSender<TrayCommand>,
    update_rx: UnboundedReceiver<TrayUpdate>,
}

impl TrayThreadState {
    fn tooltip(&self) -> String {
        match self.status {
            TrayStatus::Busy => format!("UziClaw ({}): {}", self.node_name, self.activity.description),
            TrayStatus::Error => format!("UziClaw ({}): Error", self.node_name),
            TrayStatus::Idle => format!("UziClaw ({}): Online", self.node_name),
        }
    }
}

thread_local! {
    static TRAY_STATE: RefCell<Option<TrayThreadState>> = const { RefCell::new(None) };
}

#[derive(Clone)]
pub struct TrayHandle {
    hwnd: Arc<AtomicIsize>,
    update_tx: UnboundedSender<TrayUpdate>,
}

impl TrayHandle {
    fn wake(&self) {
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                PostMessageW(raw as HWND, WM_TRAY_UPDATE, 0, 0);
            }
        }
    }

    pub fn set_activity(&self, activity: TrayActivity) {
        let _ = self.update_tx.send(TrayUpdate::Activity(activity));
        self.wake();
    }

    #[allow(dead_code)]
    pub fn set_status(&self, status: TrayStatus) {
        let _ = self.update_tx.send(TrayUpdate::Status(status));
        self.wake();
    }

    pub fn set_web_state(&self, enabled: bool, url: String, pin: String) {
        let _ = self
            .update_tx
            .send(TrayUpdate::WebState { enabled, url, pin });
        self.wake();
    }
}

pub async fn start_tray(
    node_name: String,
    _icons_dir: PathBuf,
    env_path: PathBuf,
    web_enabled: bool,
    url: String,
    pin: String,
    initial_activity: TrayActivity,
) -> Result<(TrayHandle, UnboundedReceiver<TrayCommand>)> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (update_tx, update_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<isize>>(1);

    let node_for_log = node_name.clone();
    let url_for_log = url.clone();

    thread::Builder::new()
        .name("uziclaw-win-tray".to_string())
        .spawn(move || {
            run_tray_thread(
                node_name,
                env_path,
                web_enabled,
                url,
                pin,
                initial_activity,
                cmd_tx,
                update_rx,
                ready_tx,
            );
        })
        .context("Failed to spawn Windows tray thread")?;

    let hwnd_val = tokio::task::spawn_blocking(move || match ready_rx.recv() {
        Ok(res) => res,
        Err(_) => bail!("Windows tray thread exited unexpectedly during startup"),
    })
    .await
    .context("Windows tray startup task panicked")??;

    info!("Registered native Windows system tray for node={node_for_log} (Web UI: {url_for_log})");

    Ok((
        TrayHandle {
            hwnd: Arc::new(AtomicIsize::new(hwnd_val)),
            update_tx,
        },
        cmd_rx,
    ))
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn fill_tip(buf: &mut [u16; 128], text: &str) {
    buf.fill(0);
    for (dst, src) in buf.iter_mut().take(127).zip(text.encode_utf16()) {
        *dst = src;
    }
}

fn make_nid(hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_UID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = icon;
    fill_tip(&mut nid.szTip, tip);
    nid
}

fn remove_tray_icon(hwnd: HWND) {
    unsafe {
        let mut del_nid: NOTIFYICONDATAW = std::mem::zeroed();
        del_nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        del_nid.hWnd = hwnd;
        del_nid.uID = TRAY_ICON_UID;
        Shell_NotifyIconW(NIM_DELETE, &del_nid);
    }
}

/// Opts native Win32 popup menus into Windows 10/11 system Dark/Light Mode.
fn enable_windows_dark_menus() {
    unsafe {
        let dll = to_wide("uxtheme.dll");
        let hmod = LoadLibraryW(dll.as_ptr());
        if hmod.is_null() {
            return;
        }
        // Ordinal 135: SetPreferredAppMode(AllowDark = 1)
        if let Some(proc) = GetProcAddress(hmod, 135usize as *const u8) {
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(proc);
            let _ = set_mode(1);
        }
        // Ordinal 136: FlushMenuThemes()
        if let Some(proc) = GetProcAddress(hmod, 136usize as *const u8) {
            let flush: unsafe extern "system" fn() = std::mem::transmute(proc);
            flush();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_tray_thread(
    node_name: String,
    env_path: PathBuf,
    web_enabled: bool,
    url: String,
    pin: String,
    initial_activity: TrayActivity,
    cmd_tx: UnboundedSender<TrayCommand>,
    update_rx: UnboundedReceiver<TrayUpdate>,
    ready_tx: std::sync::mpsc::SyncSender<Result<isize>>,
) {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    enable_windows_dark_menus();

    let icons = match TrayIcons::load_all() {
        Ok(i) => i,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let class_name = to_wide("UziClawTrayWindowClass");
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };

    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(tray_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: ptr::null_mut(),
        hCursor: ptr::null_mut(),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    unsafe {
        RegisterClassExW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            to_wide("UziClaw Tray").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        )
    };

    if hwnd.is_null() {
        let err = std::io::Error::last_os_error();
        let _ = ready_tx.send(Err(anyhow::anyhow!(
            "Failed to create Win32 tray window: {err}"
        )));
        return;
    }

    let taskbar_created_msg = unsafe { RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr()) };

    let initial_status = if initial_activity.is_running {
        TrayStatus::Busy
    } else {
        TrayStatus::Idle
    };
    let initial_tip = match initial_status {
        TrayStatus::Busy => format!("UziClaw ({node_name}): {}", initial_activity.description),
        TrayStatus::Error => format!("UziClaw ({node_name}): Error"),
        TrayStatus::Idle => format!("UziClaw ({node_name}): Online"),
    };
    let nid = make_nid(hwnd, icons.for_status(initial_status), &initial_tip);
    if unsafe { Shell_NotifyIconW(NIM_ADD, &nid) } == 0 {
        let err = std::io::Error::last_os_error();
        unsafe { DestroyWindow(hwnd) };
        let _ = ready_tx.send(Err(anyhow::anyhow!(
            "Shell_NotifyIconW(NIM_ADD) failed: {err}"
        )));
        return;
    }

    let autostart = is_autostart_enabled();

    TRAY_STATE.with(|slot| {
        *slot.borrow_mut() = Some(TrayThreadState {
            status: initial_status,
            activity: initial_activity,
            node_name,
            env_path,
            web_enabled,
            url,
            pin,
            autostart,
            icons,
            menu_icons: MenuIconCache::new(),
            taskbar_created_msg,
            cmd_tx,
            update_rx,
        });
    });

    let _ = ready_tx.send(Ok(hwnd as isize));

    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        remove_tray_icon(hwnd);
        DestroyWindow(hwnd);
    }

    TRAY_STATE.with(|slot| {
        *slot.borrow_mut() = None;
    });
    debug!("Windows tray thread exited cleanly");
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Re-add tray icon if Windows Explorer restarts
    let is_taskbar_recreated = TRAY_STATE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|st| st.taskbar_created_msg != 0 && msg == st.taskbar_created_msg)
            .unwrap_or(false)
    });
    if is_taskbar_recreated {
        TRAY_STATE.with(|slot| {
            if let Some(st) = slot.borrow().as_ref() {
                let nid = make_nid(hwnd, st.icons.for_status(st.status), &st.tooltip());
                unsafe {
                    Shell_NotifyIconW(NIM_ADD, &nid);
                }
            }
        });
        return 0;
    }

    match msg {
        WM_TRAY_UPDATE => {
            let mut should_quit = false;
            TRAY_STATE.with(|slot| {
                let mut borrow = slot.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return;
                };
                let mut icon_or_tip_changed = false;
                while let Ok(upd) = st.update_rx.try_recv() {
                    match upd {
                        TrayUpdate::Activity(act) => {
                            let new_status = if act.is_running {
                                TrayStatus::Busy
                            } else {
                                TrayStatus::Idle
                            };
                            if st.status != new_status
                                || st.activity.description != act.description
                            {
                                icon_or_tip_changed = true;
                            }
                            st.status = new_status;
                            st.activity = act;
                        }
                        TrayUpdate::Status(new_status) => {
                            if st.status != new_status {
                                st.status = new_status;
                                icon_or_tip_changed = true;
                            }
                        }
                        TrayUpdate::WebState { enabled, url, pin } => {
                            st.web_enabled = enabled;
                            st.url = url;
                            st.pin = pin;
                        }
                        TrayUpdate::Shutdown => {
                            should_quit = true;
                        }
                    }
                }
                if icon_or_tip_changed {
                    let nid = make_nid(hwnd, st.icons.for_status(st.status), &st.tooltip());
                    unsafe {
                        Shell_NotifyIconW(NIM_MODIFY, &nid);
                    }
                }
            });
            if should_quit {
                unsafe {
                    PostQuitMessage(0);
                }
            }
            0
        }
        WM_TRAY_CALLBACK => {
            let mouse_msg = (lparam & 0xFFFF) as u32;
            if matches!(mouse_msg, WM_RBUTTONUP | WM_LBUTTONUP | WM_CONTEXTMENU) {
                unsafe {
                    show_context_menu(hwnd);
                }
            }
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u32;
            handle_menu_command(hwnd, id);
            0
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn insert_menu_item(
    hmenu: HMENU,
    pos: u32,
    id: u32,
    label: &str,
    state: u32,
    hbmp: HBITMAP,
) {
    let mut wide = to_wide(label);
    let mut mii: MENUITEMINFOW = unsafe { std::mem::zeroed() };
    mii.cbSize = size_of::<MENUITEMINFOW>() as u32;
    mii.fMask = MIIM_ID | MIIM_FTYPE | MIIM_STRING | MIIM_STATE;
    mii.fType = MFT_STRING;
    mii.fState = state;
    mii.wID = id;
    mii.dwTypeData = wide.as_mut_ptr();
    mii.cch = label.encode_utf16().count() as u32;
    if !hbmp.is_null() {
        mii.fMask |= MIIM_BITMAP;
        mii.hbmpItem = hbmp;
    }
    unsafe {
        InsertMenuItemW(hmenu, pos, 1, &mii);
    }
}

unsafe fn insert_separator(hmenu: HMENU, pos: u32) {
    let mut mii: MENUITEMINFOW = unsafe { std::mem::zeroed() };
    mii.cbSize = size_of::<MENUITEMINFOW>() as u32;
    mii.fMask = MIIM_FTYPE;
    mii.fType = MFT_SEPARATOR;
    unsafe {
        InsertMenuItemW(hmenu, pos, 1, &mii);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MenuRow {
    Separator,
    Item {
        id: u32,
        label: String,
        state: u32,
        icon: MenuIconKey,
    },
}

fn build_menu_rows(
    status: TrayStatus,
    activity: &TrayActivity,
    web_enabled: bool,
    url: &str,
    pin: &str,
    autostart: bool,
) -> Vec<MenuRow> {
    let mut rows = Vec::with_capacity(20);

    // 1. Bold header with crab icon (1:1 with Linux tray header)
    rows.push(MenuRow::Item {
        id: ID_HEADER,
        label: "UziClaw - Remote Agent Access".to_string(),
        state: MFS_ENABLED | MFS_DEFAULT,
        icon: MenuIconKey::Header,
    });

    // 2. Status & agent info rows (MFS_ENABLED keeps Win32 menu icons in full color; click is no-op)
    let status_desc = match status {
        TrayStatus::Error => "Error",
        TrayStatus::Busy | TrayStatus::Idle => activity.description.as_str(),
    };
    rows.push(MenuRow::Item {
        id: ID_STATUS,
        label: format!("Status: {status_desc}"),
        state: MFS_ENABLED,
        icon: status.status_icon_key(),
    });

    if let Some(ap) = activity.autopilot {
        let ap_text = if ap {
            "Enabled (auto-run)"
        } else {
            "Disabled (ask)"
        };
        rows.push(MenuRow::Item {
            id: ID_AUTOPILOT,
            label: format!("Autopilot: {ap_text}"),
            state: MFS_ENABLED,
            icon: if ap {
                MenuIconKey::AutopilotOn
            } else {
                MenuIconKey::AutopilotOff
            },
        });
    }

    if let Some(harness) = activity.harness.as_deref().filter(|s| !s.is_empty()) {
        rows.push(MenuRow::Item {
            id: ID_HARNESS,
            label: format!("Harness: {harness}"),
            state: MFS_ENABLED,
            icon: MenuIconKey::Harness,
        });
    }

    // 3. Active task action (only shown while busy)
    if activity.is_running || status == TrayStatus::Busy {
        rows.push(MenuRow::Separator);
        rows.push(MenuRow::Item {
            id: ID_INTERRUPT,
            label: "Interrupt Running Task".to_string(),
            state: MFS_ENABLED,
            icon: MenuIconKey::Interrupt,
        });
    }

    rows.push(MenuRow::Separator);

    // 4. Web UI & Pairing section (Wi-Fi waves toggle + globe Open Web)
    rows.push(MenuRow::Item {
        id: ID_TOGGLE_WEB,
        label: if web_enabled {
            "Web Interface: ON".to_string()
        } else {
            "Web Interface: OFF".to_string()
        },
        state: MFS_ENABLED,
        icon: if web_enabled {
            MenuIconKey::WebOn
        } else {
            MenuIconKey::WebOff
        },
    });

    if web_enabled {
        rows.push(MenuRow::Item {
            id: ID_OPEN_WEB,
            label: "Open UziClaw Web".to_string(),
            state: if url.is_empty() {
                MFS_DISABLED
            } else {
                MFS_ENABLED
            },
            icon: MenuIconKey::OpenWeb,
        });

        if !pin.is_empty() {
            rows.push(MenuRow::Item {
                id: ID_PIN_DISPLAY,
                label: format!("Pairing PIN: {pin} (Copy)"),
                state: MFS_ENABLED,
                icon: MenuIconKey::Pin,
            });
        }

        rows.push(MenuRow::Item {
            id: ID_RESET_PIN,
            label: "Reset Pairing PIN".to_string(),
            state: MFS_ENABLED,
            icon: MenuIconKey::ResetPin,
        });
    }

    rows.push(MenuRow::Separator);

    // 5. Utility & service actions (1:1 with Linux & UziMouse)
    rows.push(MenuRow::Item {
        id: ID_VIEW_LOGS,
        label: "View Live Logs (Terminal)".to_string(),
        state: MFS_ENABLED,
        icon: MenuIconKey::Logs,
    });
    rows.push(MenuRow::Item {
        id: ID_EDIT_CONFIG,
        label: "Edit Configuration".to_string(),
        state: MFS_ENABLED,
        icon: MenuIconKey::Config,
    });
    rows.push(MenuRow::Item {
        id: ID_AUTOSTART,
        label: "Start with Windows".to_string(),
        state: MFS_ENABLED,
        icon: if autostart {
            MenuIconKey::AutostartOn
        } else {
            MenuIconKey::AutostartOff
        },
    });
    rows.push(MenuRow::Item {
        id: ID_RESTART,
        label: "Restart Service".to_string(),
        state: MFS_ENABLED,
        icon: MenuIconKey::Restart,
    });
    rows.push(MenuRow::Item {
        id: ID_STOP,
        label: "Stop Service".to_string(),
        state: MFS_ENABLED,
        icon: MenuIconKey::Stop,
    });

    rows
}

unsafe fn show_context_menu(hwnd: HWND) {
    let hmenu = unsafe { CreatePopupMenu() };
    if hmenu.is_null() {
        return;
    }

    TRAY_STATE.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let Some(st) = borrow.as_mut() else {
            return;
        };
        st.autostart = is_autostart_enabled();

        let rows = build_menu_rows(
            st.status,
            &st.activity,
            st.web_enabled,
            &st.url,
            &st.pin,
            st.autostart,
        );

        for (pos, row) in rows.into_iter().enumerate() {
            match row {
                MenuRow::Separator => unsafe {
                    insert_separator(hmenu, pos as u32);
                },
                MenuRow::Item {
                    id,
                    label,
                    state,
                    icon,
                } => {
                    let bmp = st.menu_icons.get(icon);
                    unsafe {
                        insert_menu_item(hmenu, pos as u32, id, &label, state, bmp);
                    }
                }
            }
        }
    });

    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(hmenu);
    }
}

fn handle_menu_command(hwnd: HWND, id: u32) {
    match id {
        ID_HEADER => {
            let (web_enabled, url) = TRAY_STATE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .map(|st| (st.web_enabled, st.url.clone()))
                    .unwrap_or((false, String::new()))
            });
            if web_enabled && !url.is_empty() {
                open_url(&url);
            } else {
                open_live_logs();
            }
        }
        ID_OPEN_WEB => {
            let url = TRAY_STATE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .filter(|st| st.web_enabled)
                    .map(|st| st.url.clone())
                    .unwrap_or_default()
            });
            if !url.is_empty() {
                open_url(&url);
            }
        }
        ID_INTERRUPT => {
            info!("Tray clicked: Interrupt Running Task");
            TRAY_STATE.with(|slot| {
                if let Some(st) = slot.borrow().as_ref() {
                    let _ = st.cmd_tx.send(TrayCommand::InterruptTask);
                }
            });
        }
        ID_TOGGLE_WEB => {
            info!("Tray clicked: Toggle Web Interface");
            TRAY_STATE.with(|slot| {
                if let Some(st) = slot.borrow().as_ref() {
                    let _ = st.cmd_tx.send(TrayCommand::ToggleWeb);
                }
            });
        }
        ID_PIN_DISPLAY => {
            let pin = TRAY_STATE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .map(|st| st.pin.clone())
                    .unwrap_or_default()
            });
            if !pin.is_empty() {
                if copy_to_clipboard(&pin) {
                    info!("Copied UziClaw Pairing PIN to clipboard");
                } else {
                    warn!("Failed to copy UziClaw Pairing PIN to clipboard");
                }
            }
        }
        ID_RESET_PIN => {
            TRAY_STATE.with(|slot| {
                if let Some(st) = slot.borrow().as_ref() {
                    let _ = st.cmd_tx.send(TrayCommand::ResetPin);
                }
            });
        }
        ID_VIEW_LOGS => {
            info!("Tray clicked: View Live Logs (Terminal)");
            open_live_logs();
        }
        ID_EDIT_CONFIG => {
            info!("Tray clicked: Edit Configuration (.env)");
            let env_path = TRAY_STATE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .map(|st| st.env_path.clone())
            });
            if let Some(path) = env_path {
                open_config_file(&path);
            }
        }
        ID_AUTOSTART => {
            TRAY_STATE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    let target = !st.autostart;
                    info!("Tray clicked: Toggle Start with Windows -> {target}");
                    if let Ok(true) = set_autostart_enabled(target) {
                        st.autostart = is_autostart_enabled();
                    }
                }
            });
        }
        ID_RESTART => {
            info!("Tray clicked: Restart Service");
            remove_tray_icon(hwnd);
            trigger_service_restart();
        }
        ID_STOP => {
            info!("Tray clicked: Stop Service");
            remove_tray_icon(hwnd);
            TRAY_STATE.with(|slot| {
                if let Some(st) = slot.borrow().as_ref() {
                    let _ = st.cmd_tx.send(TrayCommand::Quit);
                }
            });
            trigger_service_stop();
        }
        _ => {}
    }
}

fn open_config_file(env_path: &Path) {
    if !env_path.exists() {
        warn!("Config file not found at {}", env_path.display());
        return;
    }
    let path_w = to_wide(&env_path.to_string_lossy());
    let verb_w = to_wide("open");
    let res = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb_w.as_ptr(),
            path_w.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res as usize) <= 32 {
        // Fallback to Notepad if no .env file association is registered
        if let Err(err) = std::process::Command::new("notepad.exe")
            .arg(env_path)
            .spawn()
        {
            warn!("Failed to open config file in Notepad: {err}");
        }
    }
}

fn open_url(url: &str) {
    let verb = to_wide("open");
    let target = to_wide(url);
    unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn open_live_logs() {
    let log_path = Config::log_file_path();
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !log_path.exists() {
        let _ = std::fs::write(&log_path, b"");
    }

    let escaped = log_path.to_string_lossy().replace('\'', "''");
    let ps_cmd = format!(
        "$Host.UI.RawUI.WindowTitle = 'UziClaw Live Logs'; \
         Write-Host '=== UziClaw Live Logs ({escaped}) ===' -ForegroundColor Cyan; \
         Get-Content -LiteralPath '{escaped}' -Tail 50 -Wait"
    );

    let params = format!("-NoLogo -NoExit -Command \"{ps_cmd}\"");
    let verb_w = to_wide("open");
    let exe_w = to_wide("powershell.exe");
    let params_w = to_wide(&params);
    let res = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb_w.as_ptr(),
            exe_w.as_ptr(),
            params_w.as_ptr(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res as usize) <= 32 {
        warn!(
            "Failed to open live logs terminal via ShellExecuteW (code={})",
            res as usize
        );
    }
}

fn copy_to_clipboard(text: &str) -> bool {
    let wide = to_wide(text);
    let byte_len = wide.len() * size_of::<u16>();

    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return false;
        }
        let _ = EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            CloseClipboard();
            return false;
        }
        let ptr_dst = GlobalLock(hmem) as *mut u16;
        if ptr_dst.is_null() {
            CloseClipboard();
            return false;
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), ptr_dst, wide.len());
        GlobalUnlock(hmem);

        let ok = !SetClipboardData(CF_UNICODETEXT, hmem).is_null();
        CloseClipboard();
        ok
    }
}

// ============================================================================
// 4x Supersampled Full-Color Win32 Menu Icon Renderer
// ============================================================================

struct Canvas {
    size: i32,
    data: Vec<u8>,
}

impl Canvas {
    fn new(size: i32) -> Self {
        Self {
            size,
            data: vec![0u8; (size * size * 4) as usize],
        }
    }

    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, rgba: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.size || y >= self.size || rgba[3] == 0 {
            return;
        }
        let idx = ((y * self.size + x) * 4) as usize;
        let sa = rgba[3] as f32 / 255.0;
        let da = self.data[idx + 3] as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.0 {
            return;
        }
        for c in 0..3 {
            let sc = rgba[c] as f32;
            let dc = self.data[idx + c] as f32;
            let oc = (sc * sa + dc * da * (1.0 - sa)) / out_a;
            self.data[idx + c] = oc.round().clamp(0.0, 255.0) as u8;
        }
        self.data[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, rgba: [u8; 4]) {
        let r2 = r * r;
        let x0 = (cx - r - 1.0).floor().max(0.0) as i32;
        let y0 = (cy - r - 1.0).floor().max(0.0) as i32;
        let x1 = (cx + r + 1.0).ceil().min((self.size - 1) as f32) as i32;
        let y1 = (cy + r + 1.0).ceil().min((self.size - 1) as f32) as i32;
        for y in y0..=y1 {
            let dy = y as f32 + 0.5 - cy;
            for x in x0..=x1 {
                let dx = x as f32 + 0.5 - cx;
                if dx * dx + dy * dy <= r2 {
                    self.blend_px(x, y, rgba);
                }
            }
        }
    }

    fn stroke_arc(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        thickness: f32,
        start_deg: f32,
        end_deg: f32,
        rgba: [u8; 4],
    ) {
        let half = thickness * 0.5;
        let r_in = (r - half).max(0.0);
        let r_out = r + half;
        let r_in2 = r_in * r_in;
        let r_out2 = r_out * r_out;
        let x0 = (cx - r_out - 1.0).floor().max(0.0) as i32;
        let y0 = (cy - r_out - 1.0).floor().max(0.0) as i32;
        let x1 = (cx + r_out + 1.0).ceil().min((self.size - 1) as f32) as i32;
        let y1 = (cy + r_out + 1.0).ceil().min((self.size - 1) as f32) as i32;

        for y in y0..=y1 {
            let dy = y as f32 + 0.5 - cy;
            for x in x0..=x1 {
                let dx = x as f32 + 0.5 - cx;
                let d2 = dx * dx + dy * dy;
                if d2 < r_in2 || d2 > r_out2 {
                    continue;
                }
                let mut deg = dy.atan2(dx).to_degrees();
                while deg < start_deg {
                    deg += 360.0;
                }
                if deg <= end_deg {
                    self.blend_px(x, y, rgba);
                }
            }
        }
        for deg in [start_deg, end_deg] {
            let rad = deg.to_radians();
            self.fill_circle(cx + r * rad.cos(), cy + r * rad.sin(), half, rgba);
        }
    }

    fn fill_rounded_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        rgba: [u8; 4],
    ) {
        let r = radius.min(w * 0.5).min(h * 0.5);
        let x0 = x.floor().max(0.0) as i32;
        let y0 = y.floor().max(0.0) as i32;
        let x1 = (x + w).ceil().min(self.size as f32) as i32;
        let y1 = (y + h).ceil().min(self.size as f32) as i32;
        for py in y0..y1 {
            let ly = py as f32 + 0.5 - y;
            for px in x0..x1 {
                let lx = px as f32 + 0.5 - x;
                if inside_rrect(lx, ly, w, h, r) {
                    self.blend_px(px, py, rgba);
                }
            }
        }
    }

    fn stroke_rounded_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        thick: f32,
        rgba: [u8; 4],
    ) {
        let r_out = radius.min(w * 0.5).min(h * 0.5);
        let r_in = (r_out - thick).max(0.0);
        let iw = (w - 2.0 * thick).max(0.0);
        let ih = (h - 2.0 * thick).max(0.0);
        let x0 = x.floor().max(0.0) as i32;
        let y0 = y.floor().max(0.0) as i32;
        let x1 = (x + w).ceil().min(self.size as f32) as i32;
        let y1 = (y + h).ceil().min(self.size as f32) as i32;
        for py in y0..y1 {
            let ly = py as f32 + 0.5 - y;
            for px in x0..x1 {
                let lx = px as f32 + 0.5 - x;
                if inside_rrect(lx, ly, w, h, r_out)
                    && !inside_rrect(lx - thick, ly - thick, iw, ih, r_in)
                {
                    self.blend_px(px, py, rgba);
                }
            }
        }
    }

    fn draw_capsule(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, rgba: [u8; 4]) {
        let r = width * 0.5;
        let r2 = r * r;
        let min_x = (x0.min(x1) - r - 1.0).floor().max(0.0) as i32;
        let min_y = (y0.min(y1) - r - 1.0).floor().max(0.0) as i32;
        let max_x = (x0.max(x1) + r + 1.0).ceil().min((self.size - 1) as f32) as i32;
        let max_y = (y0.max(y1) + r + 1.0).ceil().min((self.size - 1) as f32) as i32;
        let vx = x1 - x0;
        let vy = y1 - y0;
        let len2 = (vx * vx + vy * vy).max(1e-6);
        for py in min_y..=max_y {
            let fy = py as f32 + 0.5;
            for px in min_x..=max_x {
                let fx = px as f32 + 0.5;
                let t = (((fx - x0) * vx + (fy - y0) * vy) / len2).clamp(0.0, 1.0);
                let cx = x0 + t * vx;
                let cy = y0 + t * vy;
                let dx = fx - cx;
                let dy = fy - cy;
                if dx * dx + dy * dy <= r2 {
                    self.blend_px(px, py, rgba);
                }
            }
        }
    }

    fn fill_triangle(&mut self, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), rgba: [u8; 4]) {
        let min_x = p0.0.min(p1.0).min(p2.0).floor().max(0.0) as i32;
        let min_y = p0.1.min(p1.1).min(p2.1).floor().max(0.0) as i32;
        let max_x = p0
            .0
            .max(p1.0)
            .max(p2.0)
            .ceil()
            .min((self.size - 1) as f32) as i32;
        let max_y = p0
            .1
            .max(p1.1)
            .max(p2.1)
            .ceil()
            .min((self.size - 1) as f32) as i32;
        let area = edge_fn(p0, p1, p2);
        if area.abs() < 1e-5 {
            return;
        }
        let sign = area.signum();
        for py in min_y..=max_y {
            let fy = py as f32 + 0.5;
            for px in min_x..=max_x {
                let pt = (px as f32 + 0.5, fy);
                if edge_fn(p0, p1, pt) * sign >= 0.0
                    && edge_fn(p1, p2, pt) * sign >= 0.0
                    && edge_fn(p2, p0, pt) * sign >= 0.0
                {
                    self.blend_px(px, py, rgba);
                }
            }
        }
    }

    fn downsample(&self, target: i32) -> Vec<u8> {
        let factor = (self.size / target).max(1);
        let mut out = vec![0u8; (target * target * 4) as usize];
        let area = (factor * factor) as f32;
        for ty in 0..target {
            for tx in 0..target {
                let mut r_acc = 0.0f32;
                let mut g_acc = 0.0f32;
                let mut b_acc = 0.0f32;
                let mut a_acc = 0.0f32;
                for sy in 0..factor {
                    let y = ty * factor + sy;
                    for sx in 0..factor {
                        let x = tx * factor + sx;
                        let idx = ((y * self.size + x) * 4) as usize;
                        let a = self.data[idx + 3] as f32 / 255.0;
                        r_acc += self.data[idx] as f32 * a;
                        g_acc += self.data[idx + 1] as f32 * a;
                        b_acc += self.data[idx + 2] as f32 * a;
                        a_acc += a;
                    }
                }
                let oidx = ((ty * target + tx) * 4) as usize;
                let avg_a = a_acc / area;
                if a_acc > 1e-5 {
                    out[oidx] = (r_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                    out[oidx + 1] = (g_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                    out[oidx + 2] = (b_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                    out[oidx + 3] = (avg_a * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        out
    }
}

#[inline]
fn inside_rrect(lx: f32, ly: f32, w: f32, h: f32, r: f32) -> bool {
    if lx < 0.0 || ly < 0.0 || lx > w || ly > h {
        return false;
    }
    let cx = if lx < r {
        r
    } else if lx > w - r {
        w - r
    } else {
        return true;
    };
    let cy = if ly < r {
        r
    } else if ly > h - r {
        h - r
    } else {
        return true;
    };
    let dx = lx - cx;
    let dy = ly - cy;
    dx * dx + dy * dy <= r * r
}

#[inline]
fn edge_fn(a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    (c.0 - a.0) * (b.1 - a.1) - (c.1 - a.1) * (b.0 - a.0)
}

fn render_menu_icon_rgba(key: MenuIconKey, target_size: i32) -> Vec<u8> {
    let scale = 4;
    let s = target_size * scale;
    let sf = s as f32;
    let cx = sf * 0.5;
    let cy = sf * 0.5;
    let pad = sf * 0.10;
    let stroke = (sf * 0.095).max(3.5);
    let mut c = Canvas::new(s);

    const WHITE: [u8; 4] = [255, 255, 255, 255];

    match key {
        MenuIconKey::Header => {
            c.fill_circle(cx, cy, sf * 0.38, [235, 72, 26, 255]);
        }
        MenuIconKey::StatusIdle => {
            c.fill_circle(cx, cy, sf * 0.36, [34, 197, 94, 75]);
            c.fill_circle(cx, cy, sf * 0.25, [34, 197, 94, 255]);
        }
        MenuIconKey::StatusBusy => {
            c.fill_circle(cx, cy, sf * 0.36, [245, 158, 11, 85]);
            c.fill_circle(cx, cy, sf * 0.25, [245, 158, 11, 255]);
        }
        MenuIconKey::StatusError => {
            c.fill_circle(cx, cy, sf * 0.36, [239, 68, 68, 85]);
            c.fill_circle(cx, cy, sf * 0.25, [239, 68, 68, 255]);
        }
        MenuIconKey::AutopilotOn => {
            // Emerald robot badge
            c.fill_rounded_rect(
                pad,
                sf * 0.22,
                sf - 2.0 * pad,
                sf * 0.64,
                sf * 0.18,
                [34, 197, 94, 255],
            );
            c.draw_capsule(cx, sf * 0.10, cx, sf * 0.24, sf * 0.07, [34, 197, 94, 255]);
            c.fill_circle(sf * 0.36, sf * 0.52, sf * 0.085, WHITE);
            c.fill_circle(sf * 0.64, sf * 0.52, sf * 0.085, WHITE);
            c.draw_capsule(sf * 0.38, sf * 0.70, sf * 0.62, sf * 0.70, sf * 0.065, WHITE);
        }
        MenuIconKey::AutopilotOff => {
            // Muted slate robot outline badge
            let slate = [148, 163, 184, 235];
            c.stroke_rounded_rect(
                pad,
                sf * 0.22,
                sf - 2.0 * pad,
                sf * 0.64,
                sf * 0.18,
                (sf * 0.075).max(3.0),
                slate,
            );
            c.draw_capsule(cx, sf * 0.10, cx, sf * 0.24, sf * 0.07, slate);
            c.fill_circle(sf * 0.36, sf * 0.52, sf * 0.075, slate);
            c.fill_circle(sf * 0.64, sf * 0.52, sf * 0.075, slate);
        }
        MenuIconKey::Harness => {
            // Vivid violet AI chip badge
            let violet = [139, 92, 246, 255];
            c.fill_rounded_rect(
                sf * 0.16,
                sf * 0.16,
                sf * 0.68,
                sf * 0.68,
                sf * 0.16,
                violet,
            );
            let pw = (sf * 0.065).max(2.6);
            for offset in [0.36f32, 0.64f32] {
                c.draw_capsule(sf * offset, sf * 0.07, sf * offset, sf * 0.17, pw, violet);
                c.draw_capsule(sf * offset, sf * 0.83, sf * offset, sf * 0.93, pw, violet);
                c.draw_capsule(sf * 0.07, sf * offset, sf * 0.17, sf * offset, pw, violet);
                c.draw_capsule(sf * 0.83, sf * offset, sf * 0.93, sf * offset, pw, violet);
            }
            c.fill_rounded_rect(sf * 0.34, sf * 0.34, sf * 0.32, sf * 0.32, sf * 0.07, WHITE);
        }
        MenuIconKey::Interrupt => {
            // Vibrant red circle with crisp white stop square
            c.fill_circle(cx, cy, sf * 0.40, [239, 68, 68, 255]);
            c.fill_rounded_rect(sf * 0.33, sf * 0.33, sf * 0.34, sf * 0.34, sf * 0.06, WHITE);
        }
        MenuIconKey::WebOn => {
            // Vivid sky-blue circle with crisp white Wi-Fi signal waves (matches UziMouse)
            c.fill_circle(cx, cy, sf * 0.41, [14, 165, 233, 255]);
            let wy = sf * 0.67;
            c.fill_circle(cx, wy, sf * 0.065, WHITE);
            c.stroke_arc(cx, wy, sf * 0.17, sf * 0.065, 225.0, 315.0, WHITE);
            c.stroke_arc(cx, wy, sf * 0.30, sf * 0.065, 225.0, 315.0, WHITE);
        }
        MenuIconKey::WebOff => {
            // Muted slate ring with subtle Wi-Fi signal (matches UziMouse)
            let slate = [148, 163, 184, 235];
            c.stroke_rounded_rect(
                pad,
                pad,
                sf - 2.0 * pad,
                sf - 2.0 * pad,
                sf * 0.40,
                sf * 0.075,
                slate,
            );
            let wy = sf * 0.66;
            c.fill_circle(cx, wy, sf * 0.055, slate);
            c.stroke_arc(cx, wy, sf * 0.16, sf * 0.06, 225.0, 315.0, slate);
            c.stroke_arc(cx, wy, sf * 0.27, sf * 0.06, 225.0, 315.0, slate);
        }
        MenuIconKey::OpenWeb => {
            // Vivid sky-blue globe with meridians
            let blue = [14, 165, 233, 255];
            c.fill_circle(cx, cy, sf * 0.41, blue);
            let lw = (sf * 0.065).max(2.6);
            c.stroke_arc(cx, cy, sf * 0.28, lw, 0.0, 359.0, WHITE);
            c.draw_capsule(cx - sf * 0.28, cy, cx + sf * 0.28, cy, lw, WHITE);
            c.draw_capsule(cx, cy - sf * 0.28, cx, cy + sf * 0.28, lw, WHITE);
        }
        MenuIconKey::Pin => {
            // Warm gold badge with key silhouette
            c.fill_rounded_rect(
                pad,
                pad,
                sf - 2.0 * pad,
                sf - 2.0 * pad,
                sf * 0.22,
                [234, 179, 8, 255],
            );
            c.stroke_arc(sf * 0.36, cy, sf * 0.12, sf * 0.07, 0.0, 359.0, WHITE);
            c.draw_capsule(sf * 0.48, cy, sf * 0.74, cy, sf * 0.08, WHITE);
            c.draw_capsule(sf * 0.63, cy, sf * 0.63, sf * 0.62, sf * 0.07, WHITE);
            c.draw_capsule(sf * 0.73, cy, sf * 0.73, sf * 0.60, sf * 0.07, WHITE);
        }
        MenuIconKey::ResetPin => {
            // Amber/orange circular refresh arrow
            let amber = [245, 158, 11, 255];
            c.stroke_arc(cx, cy, sf * 0.33, stroke, 35.0, 315.0, amber);
            c.fill_triangle(
                (sf * 0.82, sf * 0.15),
                (sf * 0.84, sf * 0.41),
                (sf * 0.58, sf * 0.34),
                amber,
            );
        }
        MenuIconKey::Logs => {
            // Sky-blue terminal with ">_" prompt
            c.fill_rounded_rect(
                pad,
                sf * 0.14,
                sf - 2.0 * pad,
                sf * 0.72,
                sf * 0.15,
                [14, 165, 233, 255],
            );
            let lw = (sf * 0.08).max(3.0);
            c.draw_capsule(sf * 0.27, sf * 0.36, sf * 0.44, sf * 0.50, lw, WHITE);
            c.draw_capsule(sf * 0.44, sf * 0.50, sf * 0.27, sf * 0.64, lw, WHITE);
            c.draw_capsule(sf * 0.52, sf * 0.64, sf * 0.74, sf * 0.64, lw, WHITE);
        }
        MenuIconKey::Config => {
            // Vivid orange rounded square with white sliders (matches UziMouse)
            c.fill_rounded_rect(
                pad,
                pad,
                sf - 2.0 * pad,
                sf - 2.0 * pad,
                sf * 0.20,
                [249, 115, 22, 255],
            );
            let lw = (sf * 0.07).max(2.8);
            let track = [255, 255, 255, 220];
            for (yf, kf) in [(0.35f32, 0.40f32), (0.65f32, 0.62f32)] {
                let y = sf * yf;
                c.draw_capsule(sf * 0.26, y, sf * 0.74, y, lw, track);
                c.fill_circle(sf * kf, y, sf * 0.095, WHITE);
            }
        }
        MenuIconKey::AutostartOn => {
            c.fill_rounded_rect(
                pad,
                pad,
                sf - 2.0 * pad,
                sf - 2.0 * pad,
                sf * 0.20,
                [34, 197, 94, 255],
            );
            let cw = (sf * 0.11).max(3.5);
            c.draw_capsule(sf * 0.27, sf * 0.53, sf * 0.43, sf * 0.69, cw, WHITE);
            c.draw_capsule(sf * 0.43, sf * 0.69, sf * 0.74, sf * 0.34, cw, WHITE);
        }
        MenuIconKey::AutostartOff => {
            c.fill_rounded_rect(
                pad,
                pad,
                sf - 2.0 * pad,
                sf - 2.0 * pad,
                sf * 0.20,
                [148, 163, 184, 30],
            );
            c.stroke_rounded_rect(
                pad,
                pad,
                sf - 2.0 * pad,
                sf - 2.0 * pad,
                sf * 0.20,
                (sf * 0.08).max(3.0),
                [148, 163, 184, 225],
            );
        }
        MenuIconKey::Restart => {
            // Vivid blue circular refresh arrow
            let blue = [59, 130, 246, 255];
            c.stroke_arc(cx, cy, sf * 0.33, stroke, 35.0, 315.0, blue);
            c.fill_triangle(
                (sf * 0.82, sf * 0.15),
                (sf * 0.84, sf * 0.41),
                (sf * 0.58, sf * 0.34),
                blue,
            );
        }
        MenuIconKey::Stop => {
            // Vibrant red power symbol
            let red = [239, 68, 68, 255];
            c.stroke_arc(cx, sf * 0.52, sf * 0.31, stroke, -55.0, 235.0, red);
            c.draw_capsule(cx, sf * 0.14, cx, sf * 0.49, stroke, red);
        }
    }

    c.downsample(target_size)
}

fn rgba_to_premultiplied_hbitmap(rgba: &[u8], w: i32, h: i32) -> HBITMAP {
    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // Top-down DIB
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut std::ffi::c_void = ptr::null_mut();
        let hbmp = CreateDIBSection(
            ptr::null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            ptr::null_mut(),
            0,
        );
        if hbmp.is_null() || bits.is_null() {
            return ptr::null_mut();
        }

        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for (src, d) in rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            let a = src[3] as u32;
            d[0] = ((src[2] as u32 * a + 127) / 255) as u8; // Premultiplied B
            d[1] = ((src[1] as u32 * a + 127) / 255) as u8; // Premultiplied G
            d[2] = ((src[0] as u32 * a + 127) / 255) as u8; // Premultiplied R
            d[3] = a as u8;
        }
        hbmp
    }
}

fn decode_png_rgba(png_bytes: &[u8]) -> Result<(i32, i32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .context("Failed to decode embedded PNG tray icon")?;

    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf)?;
    let w = info.width as i32;
    let h = info.height as i32;

    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for chunk in buf[..info.buffer_size()].chunks_exact(3) {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        other => bail!("Unsupported PNG color type for tray icon: {other:?}"),
    };
    Ok((w, h, rgba))
}

/// Bilinear RGBA resize (premultiplied alpha to avoid dark fringes on crab edges).
fn resize_rgba_bilinear(src: &[u8], sw: i32, sh: i32, dw: i32, dh: i32) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    let x_scale = sw as f32 / dw as f32;
    let y_scale = sh as f32 / dh as f32;

    for dy in 0..dh {
        let sy = ((dy as f32 + 0.5) * y_scale - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as i32;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = sy - y0 as f32;

        for dx in 0..dw {
            let sx = ((dx as f32 + 0.5) * x_scale - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = sx.floor() as i32;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = sx - x0 as f32;

            let weights = [
                (x0, y0, (1.0 - wx) * (1.0 - wy)),
                (x1, y0, wx * (1.0 - wy)),
                (x0, y1, (1.0 - wx) * wy),
                (x1, y1, wx * wy),
            ];
            let mut r = 0.0f32;
            let mut g = 0.0f32;
            let mut b = 0.0f32;
            let mut a = 0.0f32;

            for (px, py, w) in weights {
                let idx = ((py * sw + px) * 4) as usize;
                let pa = src[idx + 3] as f32 / 255.0;
                r += src[idx] as f32 * pa * w;
                g += src[idx + 1] as f32 * pa * w;
                b += src[idx + 2] as f32 * pa * w;
                a += pa * w;
            }

            let oidx = ((dy * dw + dx) * 4) as usize;
            if a > 1e-5 {
                out[oidx] = (r / a).round().clamp(0.0, 255.0) as u8;
                out[oidx + 1] = (g / a).round().clamp(0.0, 255.0) as u8;
                out[oidx + 2] = (b / a).round().clamp(0.0, 255.0) as u8;
                out[oidx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

fn decode_and_scale_png(png_bytes: &[u8], target: i32) -> Result<Vec<u8>> {
    let (w, h, rgba) = decode_png_rgba(png_bytes)?;
    Ok(resize_rgba_bilinear(&rgba, w, h, target, target))
}

fn create_hicon_from_png(png_bytes: &[u8], target: i32) -> Result<HICON> {
    let rgba = decode_and_scale_png(png_bytes, target)?;
    let w = target;
    let h = target;

    unsafe {
        let screen_dc = GetDC(ptr::null_mut());
        let mem_dc = CreateCompatibleDC(screen_dc);
        ReleaseDC(ptr::null_mut(), screen_dc);
        if mem_dc.is_null() {
            bail!("CreateCompatibleDC failed while creating tray icon");
        }

        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // Top-down DIB
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut std::ffi::c_void = ptr::null_mut();
        let hbm_color =
            CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        DeleteDC(mem_dc);
        if hbm_color.is_null() || bits.is_null() {
            bail!("CreateDIBSection failed while creating tray icon");
        }

        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for (src, d) in rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            d[0] = src[2]; // B
            d[1] = src[1]; // G
            d[2] = src[0]; // R
            d[3] = src[3]; // A
        }

        let hbm_mask = CreateBitmap(w, h, 1, 1, ptr::null());
        if hbm_mask.is_null() {
            DeleteObject(hbm_color);
            bail!("CreateBitmap mask failed while creating tray icon");
        }

        let icon_info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&icon_info);
        DeleteObject(hbm_color);
        DeleteObject(hbm_mask);

        if hicon.is_null() {
            bail!(
                "CreateIconIndirect failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(hicon)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_embedded_crab_pngs_and_builds_hicons() {
        let icons = TrayIcons::load_all().expect("load embedded crab icons");
        assert!(!icons.idle.is_null());
        assert!(!icons.busy.is_null());
        assert!(!icons.error.is_null());
    }

    #[test]
    fn menu_matches_linux_standard_when_idle_and_busy() {
        let act = TrayActivity {
            is_running: false,
            description: "Online (Idle)".to_string(),
            conversation_id: Some("0273b181-df2d-4752-a532-433ce27d365f".to_string()),
            cwd: Some(r"C:\Projects\UziClaw".to_string()),
            autopilot: Some(true),
            harness: Some("agy".to_string()),
        };
        let rows = build_menu_rows(
            TrayStatus::Idle,
            &act,
            true,
            "https://192.168.0.30:8005",
            "821957",
            true,
        );

        let has_item = |target_id: u32, expected_label: &str| {
            rows.iter().any(|r| {
                matches!(r, MenuRow::Item { id, label, .. } if *id == target_id && label == expected_label)
            })
        };

        assert!(has_item(ID_HEADER, "UziClaw - Remote Agent Access"));
        assert!(has_item(ID_STATUS, "Status: Online (Idle)"));
        assert!(has_item(ID_AUTOPILOT, "Autopilot: Enabled (auto-run)"));
        assert!(has_item(ID_HARNESS, "Harness: agy"));
        assert!(!rows.iter().any(|r| matches!(r, MenuRow::Item { id, .. } if *id == ID_INTERRUPT)));
        assert!(has_item(ID_TOGGLE_WEB, "Web Interface: ON"));
        assert!(has_item(ID_OPEN_WEB, "Open UziClaw Web"));
        assert!(has_item(ID_PIN_DISPLAY, "Pairing PIN: 821957 (Copy)"));
        assert!(has_item(ID_RESET_PIN, "Reset Pairing PIN"));
        assert!(has_item(ID_VIEW_LOGS, "View Live Logs (Terminal)"));
        assert!(has_item(ID_EDIT_CONFIG, "Edit Configuration"));
        assert!(has_item(ID_AUTOSTART, "Start with Windows"));
        assert!(has_item(ID_RESTART, "Restart Service"));
        assert!(has_item(ID_STOP, "Stop Service"));

        // Info rows use MFS_ENABLED so Win32 renders their custom colored icons without graying them out
        assert!(rows.iter().any(|r| matches!(
            r,
            MenuRow::Item { id, state, .. } if *id == ID_STATUS && *state == MFS_ENABLED
        )));

        // When Web Interface is OFF, web sub-items are hidden
        let rows_off = build_menu_rows(
            TrayStatus::Idle,
            &act,
            false,
            "https://192.168.0.30:8005",
            "821957",
            false,
        );
        assert!(rows_off.iter().any(|r| matches!(
            r,
            MenuRow::Item { id, label, icon, .. }
            if *id == ID_TOGGLE_WEB && label == "Web Interface: OFF" && *icon == MenuIconKey::WebOff
        )));
        assert!(!rows_off.iter().any(|r| matches!(r, MenuRow::Item { id, .. } if *id == ID_OPEN_WEB)));
        assert!(!rows_off.iter().any(|r| matches!(r, MenuRow::Item { id, .. } if *id == ID_PIN_DISPLAY)));
        assert!(!rows_off.iter().any(|r| matches!(r, MenuRow::Item { id, .. } if *id == ID_RESET_PIN)));

        // When busy, Interrupt Running Task appears
        let busy_act = TrayActivity {
            is_running: true,
            description: "Processing Agent Turn (agy)...".to_string(),
            ..act
        };
        let rows_busy = build_menu_rows(
            TrayStatus::Busy,
            &busy_act,
            true,
            "https://192.168.0.30:8005",
            "821957",
            true,
        );
        assert!(rows_busy.iter().any(|r| matches!(
            r,
            MenuRow::Item { id, label, .. }
            if *id == ID_INTERRUPT && label == "Interrupt Running Task"
        )));
    }
}
