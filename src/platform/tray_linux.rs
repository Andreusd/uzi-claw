use crate::platform::autostart::{
    is_autostart_enabled, set_autostart_enabled, trigger_service_restart, trigger_service_stop,
};
use anyhow::Result;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::{debug, info, warn};
use zbus::connection::Builder;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, Proxy, interface};

const SNI_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";

const ID_HEADER: i32 = 10;
const ID_STATUS: i32 = 11;
const ID_SEP_1: i32 = 20;
const ID_OPEN_WEB: i32 = 30;
const ID_PIN: i32 = 31;
const ID_RESET_PIN: i32 = 32;
const ID_SEP_2: i32 = 40;
const ID_AUTOSTART: i32 = 50;
const ID_RESTART: i32 = 51;
const ID_STOP: i32 = 52;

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

    fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle (Ready)",
            Self::Busy => "Active (Running Task)",
            Self::Error => "Error",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum TrayCommand {
    ResetPin,
    Quit,
}

enum TrayUpdate {
    Status(TrayStatus),
    WebInfo { url: String, pin: String },
    Refresh,
}

struct SharedTrayState {
    status: TrayStatus,
    node_name: String,
    url: String,
    pin: String,
    autostart: bool,
    revision: u32,
    icon_theme_path: String,
    cmd_tx: UnboundedSender<TrayCommand>,
    update_tx: UnboundedSender<TrayUpdate>,
}

struct StatusNotifierItem {
    shared: Arc<Mutex<SharedTrayState>>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "uziclaw"
    }

    #[zbus(property)]
    fn title(&self) -> String {
        let g = self.shared.lock().unwrap();
        format!("UziClaw ({}) — {}", g.node_name, g.status.label())
    }

    #[zbus(property)]
    fn status(&self) -> &str {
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
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str_unchecked(MENU_PATH)
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }

    fn activate(&self, _x: i32, _y: i32) {
        let url = self.shared.lock().unwrap().url.clone();
        if !url.is_empty() {
            let _ = Command::new("xdg-open").arg(&url).spawn();
        }
    }

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

struct DBusMenu {
    shared: Arc<Mutex<SharedTrayState>>,
}

type MenuItem = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

fn make_item(
    id: i32,
    label: Option<&str>,
    enabled: bool,
    is_sep: bool,
    toggle_checked: Option<bool>,
) -> MenuItem {
    let mut props: HashMap<String, OwnedValue> = HashMap::new();
    if is_sep {
        props.insert("type".into(), Value::from("separator").try_into().unwrap());
    } else {
        if let Some(l) = label {
            props.insert("label".into(), Value::from(l).try_into().unwrap());
        }
        props.insert("enabled".into(), Value::from(enabled).try_into().unwrap());
        props.insert("visible".into(), Value::from(true).try_into().unwrap());
        if let Some(checked) = toggle_checked {
            props.insert("toggle-type".into(), Value::from("checkmark").try_into().unwrap());
            props.insert(
                "toggle-state".into(),
                Value::from(if checked { 1i32 } else { 0i32 })
                    .try_into()
                    .unwrap(),
            );
        }
    }
    (id, props, Vec::new())
}

#[interface(name = "com.canonical.dbusmenu")]
impl DBusMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    fn get_layout(
        &self,
        _parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, MenuItem) {
        let g = self.shared.lock().unwrap();
        let rev = g.revision;
        let items = vec![
            make_item(ID_HEADER, Some(&format!("UziClaw v2.0 ({})", g.node_name)), false, false, None),
            make_item(ID_STATUS, Some(&format!("Status: {}", g.status.label())), false, false, None),
            make_item(ID_SEP_1, None, false, true, None),
            make_item(ID_OPEN_WEB, Some(&format!("Open Web UI ({})", g.url)), !g.url.is_empty(), false, None),
            make_item(ID_PIN, Some(&format!("Web PIN: {}", g.pin)), false, false, None),
            make_item(ID_RESET_PIN, Some("Rotate Web PIN"), true, false, None),
            make_item(ID_SEP_2, None, false, true, None),
            make_item(ID_AUTOSTART, Some("Start on Login"), true, false, Some(g.autostart)),
            make_item(ID_RESTART, Some("Restart UziClaw"), true, false, None),
            make_item(ID_STOP, Some("Shutdown UziClaw"), true, false, None),
        ];

        let children: Vec<OwnedValue> = items
            .into_iter()
            .filter_map(|it| Value::from(it).try_into().ok())
            .collect();
        let mut root_props: HashMap<String, OwnedValue> = HashMap::new();
        root_props.insert("children-display".into(), Value::from("submenu").try_into().unwrap());
        (rev, (0, root_props, children))
    }

    fn event(&self, id: i32, event_id: &str, _data: Value<'_>, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        let (url, cmd_tx, upd_tx, cur_auto) = {
            let g = self.shared.lock().unwrap();
            (
                g.url.clone(),
                g.cmd_tx.clone(),
                g.update_tx.clone(),
                g.autostart,
            )
        };
        match id {
            ID_OPEN_WEB => {
                if !url.is_empty() {
                    let _ = Command::new("xdg-open").arg(&url).spawn();
                }
            }
            ID_RESET_PIN => {
                let _ = cmd_tx.send(TrayCommand::ResetPin);
            }
            ID_AUTOSTART => {
                let target = !cur_auto;
                if let Ok(true) = set_autostart_enabled(target) {
                    self.shared.lock().unwrap().autostart = target;
                    let _ = upd_tx.send(TrayUpdate::Refresh);
                }
            }
            ID_RESTART => {
                trigger_service_restart();
            }
            ID_STOP => {
                let _ = cmd_tx.send(TrayCommand::Quit);
                trigger_service_stop();
            }
            _ => {}
        }
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    #[zbus(signal)]
    async fn layout_updated(emitter: &SignalEmitter<'_>, revision: u32, parent: i32) -> zbus::Result<()>;
}

#[derive(Clone)]
pub struct TrayHandle {
    update_tx: UnboundedSender<TrayUpdate>,
}

impl TrayHandle {
    pub fn set_status(&self, status: TrayStatus) {
        let _ = self.update_tx.send(TrayUpdate::Status(status));
    }

    pub fn set_web_info(&self, url: String, pin: String) {
        let _ = self.update_tx.send(TrayUpdate::WebInfo { url, pin });
    }
}

pub async fn start_tray(
    node_name: String,
    icons_dir: PathBuf,
    url: String,
    pin: String,
) -> Result<(TrayHandle, UnboundedReceiver<TrayCommand>)> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (update_tx, mut update_rx) = mpsc::unbounded_channel();

    let shared = Arc::new(Mutex::new(SharedTrayState {
        status: TrayStatus::Idle,
        node_name,
        url,
        pin,
        autostart: is_autostart_enabled(),
        revision: 1,
        icon_theme_path: icons_dir.to_string_lossy().to_string(),
        cmd_tx,
        update_tx: update_tx.clone(),
    }));

    let service_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    let conn: Connection = Builder::session()?
        .name(service_name.as_str())?
        .serve_at(SNI_PATH, StatusNotifierItem { shared: Arc::clone(&shared) })?
        .serve_at(MENU_PATH, DBusMenu { shared: Arc::clone(&shared) })?
        .build()
        .await?;

    if let Ok(proxy) = Proxy::new(
        &conn,
        "org.kde.StatusNotifierWatcher",
        "/StatusNotifierWatcher",
        "org.kde.StatusNotifierWatcher",
    )
    .await
    {
        if let Err(e) = proxy.call_method("RegisterStatusNotifierItem", &(service_name.as_str(),)).await {
            debug!("StatusNotifierWatcher registration skipped: {e}");
        } else {
            info!("Registered native Linux D-Bus StatusNotifierItem tray ({service_name})");
        }
    }

    let shared_loop = Arc::clone(&shared);
    tokio::spawn(async move {
        while let Some(upd) = update_rx.recv().await {
            let rev = {
                let mut g = shared_loop.lock().unwrap();
                match upd {
                    TrayUpdate::Status(s) => g.status = s,
                    TrayUpdate::WebInfo { url, pin } => {
                        g.url = url;
                        g.pin = pin;
                    }
                    TrayUpdate::Refresh => {}
                }
                g.revision = g.revision.wrapping_add(1);
                g.revision
            };
            if let Ok(sni_ref) = conn.object_server().interface::<_, StatusNotifierItem>(SNI_PATH).await {
                let _ = StatusNotifierItem::new_icon(sni_ref.signal_emitter()).await;
                let _ = StatusNotifierItem::new_title(sni_ref.signal_emitter()).await;
            }
            if let Ok(menu_ref) = conn.object_server().interface::<_, DBusMenu>(MENU_PATH).await {
                let _ = DBusMenu::layout_updated(menu_ref.signal_emitter(), rev, 0).await;
            }
        }
        warn!("Linux tray update loop exited");
    });

    Ok((TrayHandle { update_tx }, cmd_rx))
}
