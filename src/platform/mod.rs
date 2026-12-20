pub mod autostart;
pub mod device_stats;
pub mod sleep_inhibitor;

#[cfg(target_os = "linux")]
pub mod tray_linux;
#[cfg(target_os = "windows")]
pub mod tray_windows;
