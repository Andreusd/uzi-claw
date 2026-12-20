use anyhow::Result;

#[cfg(target_os = "linux")]
const SERVICE_NAME: &str = "uziclaw.service";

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
        let out = std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "UziClaw",
            ])
            .output();
        out.map(|o| o.status.success()).unwrap_or(false)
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
        if enable {
            let exe = std::env::current_exe()?;
            let cmd = format!("\"{}\" serve", exe.display());
            let status = std::process::Command::new("reg")
                .args([
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "UziClaw",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &cmd,
                    "/f",
                ])
                .status()?;
            Ok(status.success())
        } else {
            let status = std::process::Command::new("reg")
                .args([
                    "delete",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "UziClaw",
                    "/f",
                ])
                .status()?;
            Ok(status.success())
        }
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
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new("cmd")
                .args([
                    "/C",
                    &format!("timeout /t 2 /nobreak >nul & start \"\" \"{}\" serve", exe.display()),
                ])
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
