use crate::platform::autostart::{
    is_autostart_enabled, set_autostart_enabled, trigger_service_restart, trigger_service_stop,
};
use crate::sessions::TrayActivity;
use anyhow::Result;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::{debug, info, warn};
use zbus::connection::Builder;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Str, StructureBuilder, Value};
use zbus::{Connection, Proxy, interface};

const SNI_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";

// Fixed non-overlapping DBusMenu item IDs (prevents GNOME AppIndicator separator collisions)
const ID_HEADER: i32 = 10;
const ID_STATUS: i32 = 11;
const ID_CHAT: i32 = 12;
const ID_DIR: i32 = 13;
const ID_AUTOPILOT: i32 = 14;
const ID_HARNESS: i32 = 15;
const ID_SEP_TOP: i32 = 20;
const ID_TOGGLE_WEB: i32 = 29;
const ID_OPEN_WEB: i32 = 30;
const ID_PIN: i32 = 31;
const ID_RESET_PIN: i32 = 32;
const ID_SEP_WEB: i32 = 40;
const ID_INTERRUPT: i32 = 50;
const ID_RESET: i32 = 51;
const ID_SEP_ACTIONS: i32 = 60;
const ID_VIEW_LOGS: i32 = 70;
const ID_EDIT_CONFIG: i32 = 71;
const ID_AUTOSTART: i32 = 72;
const ID_RESTART: i32 = 73;
const ID_STOP: i32 = 74;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    Idle,
    Busy,
    Error,
}

impl TrayStatus {
    fn icon_name(self) -> &'static str {
        match self {
            Self::Idle => "uziclaw",
            Self::Busy => "uziclaw-active",
            Self::Error => "uziclaw-error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    InterruptTask,
    ResetSession,
    ToggleWeb,
    ResetPin,
    Quit,
}

enum TrayUpdate {
    Activity(TrayActivity),
    #[allow(dead_code)]
    Status(TrayStatus),
    WebState { enabled: bool, url: String, pin: String },
    Refresh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MenuItemSpec {
    id: i32,
    is_separator: bool,
    label: String,
    enabled: bool,
    toggle_checked: Option<bool>,
}

struct SharedTrayState {
    status: TrayStatus,
    activity: TrayActivity,
    node_name: String,
    web_enabled: bool,
    url: String,
    pin: String,
    env_path: PathBuf,
    autostart: bool,
    last_autostart_check: Instant,
    revision: u32,
    icon_theme_path: String,
    menu_items: Vec<MenuItemSpec>,
    cmd_tx: UnboundedSender<TrayCommand>,
    update_tx: UnboundedSender<TrayUpdate>,
}

impl SharedTrayState {
    fn title(&self) -> String {
        match self.status {
            TrayStatus::Busy => format!("UziClaw ({}): {}", self.node_name, self.activity.description),
            TrayStatus::Error => format!("UziClaw ({}): Error", self.node_name),
            TrayStatus::Idle => format!("UziClaw ({}): Online", self.node_name),
        }
    }

    fn rebuild_menu(&mut self) {
        self.menu_items = build_menu_specs(
            self.status,
            &self.activity,
            self.web_enabled,
            &self.url,
            &self.pin,
            self.autostart,
        );
    }

    fn refresh_autostart_if_stale(&mut self) -> bool {
        if self.last_autostart_check.elapsed().as_secs_f64() < 2.0 {
            return false;
        }
        self.last_autostart_check = Instant::now();
        let current = is_autostart_enabled();
        if current != self.autostart {
            self.autostart = current;
            self.rebuild_menu();
            self.revision = self.revision.wrapping_add(1);
            return true;
        }
        false
    }
}

fn push_item(
    items: &mut Vec<MenuItemSpec>,
    id: i32,
    label: String,
    enabled: bool,
    toggle_checked: Option<bool>,
) {
    items.push(MenuItemSpec {
        id,
        is_separator: false,
        label,
        enabled,
        toggle_checked,
    });
}

fn push_sep(items: &mut Vec<MenuItemSpec>, id: i32) {
    items.push(MenuItemSpec {
        id,
        is_separator: true,
        label: String::new(),
        enabled: false,
        toggle_checked: None,
    });
}

fn build_menu_specs(
    status: TrayStatus,
    activity: &TrayActivity,
    web_enabled: bool,
    url: &str,
    pin: &str,
    autostart: bool,
) -> Vec<MenuItemSpec> {
    let mut items = Vec::with_capacity(18);

    // 1. Header
    push_item(
        &mut items,
        ID_HEADER,
        "🦀 UziClaw - Remote Agent Access".to_string(),
        false,
        None,
    );

    // 2. Status & active session details (indented, matching original UziClaw tray)
    let (status_bullet, status_desc) = match status {
        TrayStatus::Busy => ("⚡", activity.description.as_str()),
        TrayStatus::Error => ("🔴", "Error"),
        TrayStatus::Idle => ("🟢", activity.description.as_str()),
    };
    push_item(
        &mut items,
        ID_STATUS,
        format!("    {status_bullet} Status: {status_desc}"),
        false,
        None,
    );

    if let Some(cid) = activity.conversation_id.as_deref().filter(|s| !s.is_empty()) {
        let preview = if cid.chars().count() > 10 {
            let short: String = cid.chars().take(8).collect();
            format!("{short}...")
        } else {
            cid.to_string()
        };
        push_item(
            &mut items,
            ID_CHAT,
            format!("    💬 Chat: {preview}"),
            false,
            None,
        );
    }

    if let Some(cwd) = activity.cwd.as_deref().filter(|s| !s.is_empty()) {
        let cwd_name = Path::new(cwd)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(cwd);
        push_item(
            &mut items,
            ID_DIR,
            format!("    📁 Dir: {cwd_name}"),
            false,
            None,
        );
    }

    if let Some(ap) = activity.autopilot {
        let ap_text = if ap {
            "Enabled (auto-run)"
        } else {
            "Disabled (ask)"
        };
        push_item(
            &mut items,
            ID_AUTOPILOT,
            format!("    🤖 Autopilot: {ap_text}"),
            false,
            None,
        );
    }

    if let Some(harness) = activity.harness.as_deref().filter(|s| !s.is_empty()) {
        push_item(
            &mut items,
            ID_HARNESS,
            format!("    🧠 Harness: {harness}"),
            false,
            None,
        );
    }

    push_sep(&mut items, ID_SEP_TOP);

    // 3. Session actions
    if activity.is_running || status == TrayStatus::Busy {
        push_item(
            &mut items,
            ID_INTERRUPT,
            "🛑 Interrupt Running Task".to_string(),
            true,
            None,
        );
    }
    push_item(
        &mut items,
        ID_RESET,
        "🆕 Start Fresh Conversation".to_string(),
        true,
        None,
    );

    push_sep(&mut items, ID_SEP_WEB);

    // 4. Web UI & Pairing section
    push_item(
        &mut items,
        ID_TOGGLE_WEB,
        "🌐 Web Interface".to_string(),
        true,
        Some(web_enabled),
    );
    if web_enabled {
        push_item(
            &mut items,
            ID_OPEN_WEB,
            "↗️ Open UziClaw Web".to_string(),
            !url.is_empty(),
            None,
        );
        if !pin.is_empty() {
            push_item(
                &mut items,
                ID_PIN,
                format!("🔑 Pairing PIN: {pin} (Copy)"),
                true,
                None,
            );
        }
        push_item(
            &mut items,
            ID_RESET_PIN,
            "♻️ Reset Pairing PIN".to_string(),
            true,
            None,
        );
    }

    push_sep(&mut items, ID_SEP_ACTIONS);

    // 5. Utility & service actions
    push_item(
        &mut items,
        ID_VIEW_LOGS,
        "📋 View Live Logs (Terminal)".to_string(),
        true,
        None,
    );
    push_item(
        &mut items,
        ID_EDIT_CONFIG,
        "⚙️ Edit Configuration".to_string(),
        true,
        None,
    );
    push_item(
        &mut items,
        ID_AUTOSTART,
        "🚀 Start with Linux".to_string(),
        true,
        Some(autostart),
    );
    push_item(
        &mut items,
        ID_RESTART,
        "🔄 Restart Service".to_string(),
        true,
        None,
    );
    push_item(&mut items, ID_STOP, "⏹️ Stop Service".to_string(), true, None);

    items
}

fn item_props_map(spec: &MenuItemSpec) -> HashMap<String, OwnedValue> {
    let mut map = HashMap::new();
    if spec.is_separator {
        map.insert("type".to_string(), OwnedValue::from(Str::from("separator")));
        map.insert("label".to_string(), OwnedValue::from(Str::from("")));
        map.insert("visible".to_string(), OwnedValue::from(true));
    } else {
        map.insert("type".to_string(), OwnedValue::from(Str::from("standard")));
        map.insert(
            "label".to_string(),
            OwnedValue::from(Str::from(spec.label.clone())),
        );
        map.insert("enabled".to_string(), OwnedValue::from(spec.enabled));
        map.insert("visible".to_string(), OwnedValue::from(true));
        if let Some(checked) = spec.toggle_checked {
            map.insert(
                "toggle-type".to_string(),
                OwnedValue::from(Str::from("checkmark")),
            );
            map.insert(
                "toggle-state".to_string(),
                OwnedValue::from(if checked { 1i32 } else { 0i32 }),
            );
        }
    }
    map
}

fn item_node_as_variant(spec: &MenuItemSpec) -> OwnedValue {
    let props = item_props_map(spec);
    let empty_children: Vec<OwnedValue> = Vec::new();
    let structure = StructureBuilder::new()
        .add_field(spec.id)
        .add_field(props)
        .add_field(empty_children)
        .build()
        .expect("valid dbusmenu item struct");
    OwnedValue::try_from(Value::Structure(structure)).expect("valid OwnedValue")
}

fn command_exists(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn open_terminal_logs() {
    let journal_cmd = ["journalctl", "--user", "-u", "uziclaw.service", "-f"];
    for term in ["ptyxis", "gnome-terminal", "kgx", "xterm"] {
        if !command_exists(term) {
            continue;
        }
        let spawned = match term {
            "ptyxis" | "gnome-terminal" | "kgx" => Command::new(term)
                .arg("--")
                .args(journal_cmd)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn(),
            _ => Command::new(term)
                .arg("-e")
                .arg(journal_cmd.join(" "))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn(),
        };
        if spawned.is_ok() {
            return;
        }
    }
    warn!("No supported terminal emulator found (ptyxis/gnome-terminal/kgx/xterm) to open logs");
}

fn open_config_file(env_path: &Path) {
    if !env_path.exists() {
        warn!("Config file not found at {}", env_path.display());
        return;
    }
    let _ = Command::new("xdg-open")
        .arg(env_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn copy_to_clipboard(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (bin, args) in candidates {
        if !command_exists(bin) {
            continue;
        }
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                if stdin.write_all(text.as_bytes()).is_ok() {
                    drop(stdin);
                    if child.wait().map(|s| s.success()).unwrap_or(false) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn notify_desktop(title: &str, body: &str) {
    if command_exists("notify-send") {
        let _ = Command::new("notify-send")
            .args(["-a", "UziClaw", "-i", "uziclaw", title, body])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

struct StatusNotifierItem {
    shared: Arc<Mutex<SharedTrayState>>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &'static str {
        "uziclaw"
    }

    #[zbus(property)]
    fn title(&self) -> String {
        self.shared.lock().unwrap().title()
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "Active"
    }

    #[zbus(property)]
    fn icon_name(&self) -> String {
        self.shared.lock().unwrap().status.icon_name().to_string()
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> String {
        self.shared.lock().unwrap().icon_theme_path.clone()
    }

    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(MENU_PATH).expect("valid object path")
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    fn activate(&self, _x: i32, _y: i32) {
        let (web_enabled, url) = {
            let g = self.shared.lock().unwrap();
            (g.web_enabled, g.url.clone())
        };
        if web_enabled && !url.is_empty() {
            let _ = Command::new("xdg-open").arg(&url).spawn();
        } else {
            open_terminal_logs();
        }
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

struct DBusMenu {
    shared: Arc<Mutex<SharedTrayState>>,
}

type DBusMenuLayout = (u32, (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>));

#[interface(name = "com.canonical.dbusmenu")]
impl DBusMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> &'static str {
        "ltr"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "normal"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        vec![self.shared.lock().unwrap().icon_theme_path.clone()]
    }

    fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> DBusMenuLayout {
        let g = self.shared.lock().unwrap();
        let rev = g.revision;

        if parent_id != 0 {
            let props = g
                .menu_items
                .iter()
                .find(|m| m.id == parent_id)
                .map(item_props_map)
                .unwrap_or_default();
            return (rev, (parent_id, props, Vec::new()));
        }

        let children: Vec<OwnedValue> = g.menu_items.iter().map(item_node_as_variant).collect();
        let mut root_props: HashMap<String, OwnedValue> = HashMap::new();
        root_props.insert(
            "children-display".to_string(),
            OwnedValue::from(Str::from("submenu")),
        );
        (rev, (0, root_props, children))
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let g = self.shared.lock().unwrap();
        let filter = !property_names.is_empty();
        let mut result = Vec::new();
        for id in ids {
            if let Some(spec) = g.menu_items.iter().find(|m| m.id == id) {
                let mut props = item_props_map(spec);
                if filter {
                    props.retain(|k, _| property_names.iter().any(|p| p == k));
                }
                result.push((id, props));
            }
        }
        result
    }

    fn get_property(&self, id: i32, name: String) -> OwnedValue {
        let g = self.shared.lock().unwrap();
        if let Some(spec) = g.menu_items.iter().find(|m| m.id == id) {
            let mut props = item_props_map(spec);
            if let Some(val) = props.remove(&name) {
                return val;
            }
        }
        OwnedValue::from(Str::from(""))
    }

    fn about_to_show(&self, id: i32) -> bool {
        if id == 0 {
            return self.shared.lock().unwrap().refresh_autostart_if_stale();
        }
        false
    }

    fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        let (url, pin, env_path, cmd_tx, upd_tx, cur_auto) = {
            let g = self.shared.lock().unwrap();
            (
                g.url.clone(),
                g.pin.clone(),
                g.env_path.clone(),
                g.cmd_tx.clone(),
                g.update_tx.clone(),
                g.autostart,
            )
        };
        match id {
            ID_TOGGLE_WEB => {
                info!("Tray clicked: Toggle Web Interface");
                let _ = cmd_tx.send(TrayCommand::ToggleWeb);
            }
            ID_OPEN_WEB => {
                if !url.is_empty() {
                    let _ = Command::new("xdg-open").arg(&url).spawn();
                }
            }
            ID_PIN => {
                if !pin.is_empty() {
                    if copy_to_clipboard(&pin) {
                        info!("Copied UziClaw Pairing PIN to clipboard");
                        notify_desktop(
                            "UziClaw Pairing PIN",
                            &format!("PIN {pin} copied to clipboard"),
                        );
                    } else {
                        warn!("Clipboard tool (wl-copy/xclip/xsel) unavailable to copy Pairing PIN");
                    }
                }
            }
            ID_RESET_PIN => {
                let _ = cmd_tx.send(TrayCommand::ResetPin);
            }
            ID_INTERRUPT => {
                info!("Tray clicked: Interrupt Running Task");
                let _ = cmd_tx.send(TrayCommand::InterruptTask);
            }
            ID_RESET => {
                info!("Tray clicked: Start Fresh Conversation");
                let _ = cmd_tx.send(TrayCommand::ResetSession);
            }
            ID_VIEW_LOGS => {
                info!("Tray clicked: View Live Logs (Terminal)");
                open_terminal_logs();
            }
            ID_EDIT_CONFIG => {
                info!("Tray clicked: Edit Configuration (.env)");
                open_config_file(&env_path);
            }
            ID_AUTOSTART => {
                let target = !cur_auto;
                info!("Tray clicked: Toggle Start with Linux -> {target}");
                match set_autostart_enabled(target) {
                    Ok(true) => {
                        let mut g = self.shared.lock().unwrap();
                        g.autostart = target;
                        g.last_autostart_check = Instant::now();
                        g.rebuild_menu();
                        let _ = upd_tx.send(TrayUpdate::Refresh);
                    }
                    Ok(false) => {
                        warn!("Failed to toggle Linux autostart");
                        notify_desktop("UziClaw Auto-Start Failed", "Could not update systemd user unit.");
                    }
                    Err(e) => {
                        warn!("Error toggling Linux autostart: {e}");
                        notify_desktop("UziClaw Auto-Start Failed", &e.to_string());
                    }
                }
            }
            ID_RESTART => {
                info!("Tray clicked: Restart Service");
                trigger_service_restart();
            }
            ID_STOP => {
                info!("Tray clicked: Stop Service");
                let _ = cmd_tx.send(TrayCommand::Quit);
                trigger_service_stop();
            }
            _ => {}
        }
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

#[derive(Clone)]
pub struct TrayHandle {
    update_tx: UnboundedSender<TrayUpdate>,
}

impl TrayHandle {
    pub fn set_activity(&self, activity: TrayActivity) {
        let _ = self.update_tx.send(TrayUpdate::Activity(activity));
    }

    #[allow(dead_code)]
    pub fn set_status(&self, status: TrayStatus) {
        let _ = self.update_tx.send(TrayUpdate::Status(status));
    }

    pub fn set_web_state(&self, enabled: bool, url: String, pin: String) {
        let _ = self
            .update_tx
            .send(TrayUpdate::WebState { enabled, url, pin });
    }
}

async fn register_with_watcher(conn: &Connection, service_name: &str) -> bool {
    for watcher_name in [
        "org.kde.StatusNotifierWatcher",
        "org.ayatana.StatusNotifierWatcher",
    ] {
        if let Ok(proxy) = Proxy::new(
            conn,
            watcher_name,
            "/StatusNotifierWatcher",
            watcher_name,
        )
        .await
        {
            match proxy
                .call_method("RegisterStatusNotifierItem", &(service_name,))
                .await
            {
                Ok(_) => {
                    info!(
                        "Registered native Linux D-Bus StatusNotifierItem tray with {watcher_name} ({service_name})"
                    );
                    return true;
                }
                Err(e) => {
                    debug!("Registration with {watcher_name} skipped: {e}");
                }
            }
        }
    }
    false
}

pub async fn start_tray(
    node_name: String,
    icons_dir: PathBuf,
    env_path: PathBuf,
    web_enabled: bool,
    url: String,
    pin: String,
    initial_activity: TrayActivity,
) -> Result<(TrayHandle, UnboundedReceiver<TrayCommand>)> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (update_tx, mut update_rx) = mpsc::unbounded_channel();

    let initial_status = if initial_activity.is_running {
        TrayStatus::Busy
    } else {
        TrayStatus::Idle
    };
    let autostart = is_autostart_enabled();
    let initial_items = build_menu_specs(
        initial_status,
        &initial_activity,
        web_enabled,
        &url,
        &pin,
        autostart,
    );

    let shared = Arc::new(Mutex::new(SharedTrayState {
        status: initial_status,
        activity: initial_activity,
        node_name,
        web_enabled,
        url,
        pin,
        env_path,
        autostart,
        last_autostart_check: Instant::now(),
        revision: 1,
        icon_theme_path: icons_dir.to_string_lossy().to_string(),
        menu_items: initial_items,
        cmd_tx,
        update_tx: update_tx.clone(),
    }));

    let service_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    let conn: Connection = Builder::session()?
        .name(service_name.as_str())?
        .serve_at(
            SNI_PATH,
            StatusNotifierItem {
                shared: Arc::clone(&shared),
            },
        )?
        .serve_at(
            MENU_PATH,
            DBusMenu {
                shared: Arc::clone(&shared),
            },
        )?
        .build()
        .await?;

    let _ = register_with_watcher(&conn, &service_name).await;

    let shared_loop = Arc::clone(&shared);
    tokio::spawn(async move {
        while let Some(upd) = update_rx.recv().await {
            let (rev, icon_or_title_changed) = {
                let mut g = shared_loop.lock().unwrap();
                let prev_status = g.status;
                let prev_desc = g.activity.description.clone();
                match upd {
                    TrayUpdate::Activity(act) => {
                        g.status = if act.is_running {
                            TrayStatus::Busy
                        } else {
                            TrayStatus::Idle
                        };
                        g.activity = act;
                    }
                    TrayUpdate::Status(s) => {
                        g.status = s;
                    }
                    TrayUpdate::WebState { enabled, url, pin } => {
                        g.web_enabled = enabled;
                        g.url = url;
                        g.pin = pin;
                    }
                    TrayUpdate::Refresh => {}
                }
                g.rebuild_menu();
                g.revision = g.revision.wrapping_add(1);
                let sni_changed = g.status != prev_status || g.activity.description != prev_desc;
                (g.revision, sni_changed)
            };

            if icon_or_title_changed {
                if let Ok(sni_ref) = conn
                    .object_server()
                    .interface::<_, StatusNotifierItem>(SNI_PATH)
                    .await
                {
                    let _ = StatusNotifierItem::new_icon(sni_ref.signal_emitter()).await;
                    let _ = StatusNotifierItem::new_title(sni_ref.signal_emitter()).await;
                }
            }
            if let Ok(menu_ref) = conn
                .object_server()
                .interface::<_, DBusMenu>(MENU_PATH)
                .await
            {
                let _ = DBusMenu::layout_updated(menu_ref.signal_emitter(), rev, 0).await;
            }
        }
        warn!("Linux tray update loop exited");
    });

    Ok((TrayHandle { update_tx }, cmd_rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn menu_has_unique_ids_and_restored_items_when_idle() {
        let act = TrayActivity {
            is_running: false,
            description: "Online (Idle)".to_string(),
            conversation_id: Some("0273b181-df2d-4752-a532-433ce27d365f".to_string()),
            cwd: Some("/home/andreusd/Documents/Projects/UziClaw".to_string()),
            autopilot: Some(true),
            harness: Some("agy".to_string()),
        };
        let items = build_menu_specs(
            TrayStatus::Idle,
            &act,
            true,
            "https://192.168.0.30:8005",
            "821957",
            true,
        );

        // No duplicate IDs
        let mut seen = HashSet::new();
        for it in &items {
            assert!(seen.insert(it.id), "duplicate menu id {}", it.id);
        }

        // Restored header, status details, Web UI, session & utility items
        assert!(items.iter().any(|i| i.id == ID_HEADER && i.label.contains("🦀")));
        assert!(items.iter().any(|i| i.id == ID_STATUS && i.label.contains("🟢 Status: Online (Idle)")));
        assert!(items.iter().any(|i| i.id == ID_CHAT && i.label.contains("💬 Chat: 0273b181...")));
        assert!(items.iter().any(|i| i.id == ID_DIR && i.label.contains("📁 Dir: UziClaw")));
        assert!(items.iter().any(|i| i.id == ID_AUTOPILOT && i.label.contains("🤖 Autopilot: Enabled")));
        assert!(items.iter().any(|i| i.id == ID_HARNESS && i.label.contains("🧠 Harness: agy")));
        assert!(items.iter().any(|i| i.id == ID_TOGGLE_WEB && i.label == "🌐 Web Interface" && i.toggle_checked == Some(true)));
        assert!(items.iter().any(|i| i.id == ID_OPEN_WEB && i.label == "↗️ Open UziClaw Web"));
        assert!(items.iter().any(|i| i.id == ID_PIN && i.label == "🔑 Pairing PIN: 821957 (Copy)" && i.enabled));
        assert!(items.iter().any(|i| i.id == ID_RESET_PIN && i.label == "♻️ Reset Pairing PIN"));
        assert!(!items.iter().any(|i| i.id == ID_INTERRUPT));
        assert!(items.iter().any(|i| i.id == ID_RESET && i.label.contains("🆕 Start Fresh Conversation")));
        assert!(items.iter().any(|i| i.id == ID_VIEW_LOGS && i.label == "📋 View Live Logs (Terminal)"));
        assert!(items.iter().any(|i| i.id == ID_EDIT_CONFIG && i.label == "⚙️ Edit Configuration"));
        assert!(items.iter().any(|i| i.id == ID_AUTOSTART && i.label == "🚀 Start with Linux" && i.toggle_checked == Some(true)));
        assert!(items.iter().any(|i| i.id == ID_RESTART && i.label == "🔄 Restart Service"));
        assert!(items.iter().any(|i| i.id == ID_STOP && i.label == "⏹️ Stop Service"));

        // When Web Interface is OFF, Open/PIN/Reset items are hidden
        let items_off = build_menu_specs(
            TrayStatus::Idle,
            &act,
            false,
            "https://192.168.0.30:8005",
            "821957",
            true,
        );
        assert!(items_off.iter().any(|i| i.id == ID_TOGGLE_WEB && i.toggle_checked == Some(false)));
        assert!(!items_off.iter().any(|i| i.id == ID_OPEN_WEB));
        assert!(!items_off.iter().any(|i| i.id == ID_PIN));
        assert!(!items_off.iter().any(|i| i.id == ID_RESET_PIN));
    }

    #[test]
    fn menu_shows_interrupt_when_busy() {
        let act = TrayActivity {
            is_running: true,
            description: "Processing Agent Turn (agy)...".to_string(),
            conversation_id: Some("abc".to_string()),
            cwd: Some("/home/andreusd".to_string()),
            autopilot: Some(false),
            harness: Some("agy".to_string()),
        };
        let items = build_menu_specs(
            TrayStatus::Busy,
            &act,
            true,
            "https://192.168.0.30:8005",
            "821957",
            false,
        );
        assert!(items.iter().any(|i| i.id == ID_STATUS && i.label.contains("⚡ Status:")));
        assert!(items.iter().any(|i| i.id == ID_INTERRUPT && i.label.contains("🛑 Interrupt Running Task")));
        assert!(items.iter().any(|i| i.id == ID_AUTOPILOT && i.label.contains("Disabled (ask)")));
        assert!(items.iter().any(|i| i.id == ID_AUTOSTART && i.toggle_checked == Some(false)));
    }
}
