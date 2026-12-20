use anyhow::Result;
use std::path::PathBuf;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tracing::info;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    Idle,
    Busy,
    Error,
}

#[derive(Debug, Clone, Copy)]
pub enum TrayCommand {
    ResetPin,
    Quit,
}

#[derive(Clone)]
pub struct TrayHandle;

impl TrayHandle {
    pub fn set_status(&self, _status: TrayStatus) {}
    pub fn set_web_info(&self, _url: String, _pin: String) {}
}

pub async fn start_tray(
    node_name: String,
    _icons_dir: PathBuf,
    url: String,
    pin: String,
) -> Result<(TrayHandle, UnboundedReceiver<TrayCommand>)> {
    let (_tx, rx) = mpsc::unbounded_channel();
    info!("Windows tray initialized for node={node_name} (Web UI: {url}, PIN: {pin})");
    Ok((TrayHandle, rx))
}
