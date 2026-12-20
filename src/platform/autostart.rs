use anyhow::Result;

#[cfg(target_os = "linux")]
const SERVICE_NAME: &str = "uziclaw.service";

#[cfg(target_os = "windows")]
const RUN_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(target_os = "windows")]
const RUN_REG_VALUE: &str = "UziClaw";

#[cfg(target_os = "windows")]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns the preferred command line for background launch on Windows.
/// Uses the sibling GUI-subsystem `uziclaww.exe` launcher when present so login/restart
/// never flashes a console window; falls back to `uziclaw.exe serve`.
#[cfg(target_os = "windows")]
pub fn windows_launch_target() -> Option<(std::path::PathBuf, Vec<String>)> {
    let exe = std::env::current_exe().ok()?;
    if let Some(dir) = exe.parent() {
        let launcher = dir.join("uziclaww.exe");
        if launcher.is_file() {
            return Some((launcher, Vec::new()));
        }
    }
    Some((exe, vec!["serve".to_string()]))
}

pub fn is_autostart_enabled() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("systemctl")
            .args(["--user", "is-enabled", SERVICE_NAME])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        use std::ptr;
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
        };

        let subkey = to_wide(RUN_REG_SUBKEY);
        let val_name = to_wide(RUN_REG_VALUE);
        let mut hkey: HKEY = ptr::null_mut();

        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey)
                != ERROR_SUCCESS
            {
                return false;
            }
            let mut reg_type: u32 = 0;
            let mut data_len: u32 = 0;
            let exists = RegQueryValueExW(
                hkey,
                val_name.as_ptr(),
                ptr::null(),
                &mut reg_type,
                ptr::null_mut(),
                &mut data_len,
            ) == ERROR_SUCCESS
                && data_len > 0;
            RegCloseKey(hkey);
            exists
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

pub fn set_autostart_enabled(enable: bool) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        let action = if enable { "enable" } else { "disable" };
        let status = std::process::Command::new("systemctl")
            .args(["--user", action, SERVICE_NAME])
            .status()?;
        Ok(status.success())
    }
    #[cfg(target_os = "windows")]
    {
        use std::mem::size_of;
        use std::ptr;
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_SZ, RegCloseKey, RegDeleteValueW,
            RegOpenKeyExW, RegSetValueExW,
        };

        let subkey = to_wide(RUN_REG_SUBKEY);
        let val_name = to_wide(RUN_REG_VALUE);
        let mut hkey: HKEY = ptr::null_mut();

        let ok = unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_WRITE, &mut hkey)
                != ERROR_SUCCESS
            {
                return Ok(false);
            }

            let rc = if enable {
                let cmd = match windows_launch_target() {
                    Some((target, args)) if args.is_empty() => format!("\"{}\"", target.display()),
                    Some((target, args)) => format!("\"{}\" {}", target.display(), args.join(" ")),
                    None => {
                        let exe = std::env::current_exe()?;
                        format!("\"{}\" serve", exe.display())
                    }
                };
                let data = to_wide(&cmd);
                let byte_len = (data.len() * size_of::<u16>()) as u32;
                RegSetValueExW(
                    hkey,
                    val_name.as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr() as *const u8,
                    byte_len,
                )
            } else {
                RegDeleteValueW(hkey, val_name.as_ptr())
            };

            RegCloseKey(hkey);
            rc == ERROR_SUCCESS || (!enable && !is_autostart_enabled())
        };
        Ok(ok)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = enable;
        Ok(false)
    }
}

pub fn trigger_service_restart() {
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "restart", SERVICE_NAME])
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        if let Some((target, args)) = windows_launch_target() {
            let target_escaped = target.to_string_lossy().replace('\'', "''");
            let ps_script = if args.is_empty() {
                format!(
                    "Start-Sleep -Seconds 2; Start-Process -FilePath '{target_escaped}' -WindowStyle Hidden"
                )
            } else {
                let arg_list = args
                    .iter()
                    .map(|a| format!("'{}'", a.replace('\'', "''")))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "Start-Sleep -Seconds 2; Start-Process -FilePath '{target_escaped}' -ArgumentList @({arg_list}) -WindowStyle Hidden"
                )
            };
            let _ = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    &ps_script,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
        std::process::exit(0);
    }
}

pub fn trigger_service_stop() {
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "stop", SERVICE_NAME])
            .spawn();
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::process::exit(0);
    }
}
