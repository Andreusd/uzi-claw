use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatteryStats {
    pub present: bool,
    pub percent: Option<u8>,
    pub status: String,
    pub power_watts: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceStats {
    pub hostname: String,
    pub os: String,
    pub uptime_seconds: u64,
    pub cpu_percent: Option<f64>,
    pub load_avg: Option<(f64, f64, f64)>,
    pub ram_total_mb: u64,
    pub ram_used_mb: u64,
    pub ram_percent: f64,
    pub disk_total_gb: f64,
    pub disk_used_gb: f64,
    pub disk_percent: f64,
    pub battery: Option<BatteryStats>,
}

pub fn collect_device_stats() -> DeviceStats {
    let hostname = crate::tls::local_hostname();
    let os = detect_os_pretty();
    let uptime_seconds = read_uptime_seconds();
    let (ram_total_mb, ram_used_mb, ram_percent) = read_memory_stats();
    let (disk_total_gb, disk_used_gb, disk_percent) = read_disk_stats();
    let load_avg = read_load_avg();
    let cpu_percent = read_cpu_usage_quick();
    let battery = read_battery_stats();

    DeviceStats {
        hostname,
        os,
        uptime_seconds,
        cpu_percent,
        load_avg,
        ram_total_mb,
        ram_used_mb,
        ram_percent,
        disk_total_gb,
        disk_used_gb,
        disk_percent,
        battery,
    }
}

pub fn format_device_stats_telegram() -> String {
    let s = collect_device_stats();
    let mut lines = vec![
        "🖥️ **Device & System Stats**\n".to_string(),
        format!("• **Host:** `{}` ({})", s.hostname, s.os),
        format!("• **Uptime:** {}", format_duration(s.uptime_seconds)),
    ];

    if let Some(cpu) = s.cpu_percent {
        let load = s
            .load_avg
            .map(|(l1, l5, l15)| format!(" (load: `{l1:.2}, {l5:.2}, {l15:.2}`)"))
            .unwrap_or_default();
        lines.push(format!("• **CPU:** `{cpu:.1}%`{load}"));
    } else if let Some((l1, l5, l15)) = s.load_avg {
        lines.push(format!("• **Load Avg:** `{l1:.2}, {l5:.2}, {l15:.2}`"));
    }

    if s.ram_total_mb > 0 {
        lines.push(format!(
            "• **RAM:** `{:.1} / {:.1} GB` (`{:.1}%`)",
            s.ram_used_mb as f64 / 1024.0,
            s.ram_total_mb as f64 / 1024.0,
            s.ram_percent
        ));
    }
    if s.disk_total_gb > 0.0 {
        lines.push(format!(
            "• **Disk:** `{:.1} / {:.1} GB` (`{:.1}%`)",
            s.disk_used_gb, s.disk_total_gb, s.disk_percent
        ));
    }

    if let Some(bat) = &s.battery {
        if bat.present {
            let pct = bat
                .percent
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "?".to_string());
            let watts = bat
                .power_watts
                .map(|w| format!(" · `{w:.1}W`"))
                .unwrap_or_default();
            let icon = if bat.status.eq_ignore_ascii_case("charging") {
                "⚡"
            } else {
                "🔋"
            };
            lines.push(format!("• **Battery:** {icon} `{pct}` ({}){watts}", bat.status));
        }
    }

    lines.join("\n")
}

pub fn format_duration(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

fn detect_os_pretty() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = fs::read_to_string("/etc/os-release") {
            for line in raw.lines() {
                if let Some(val) = line.strip_prefix("PRETTY_NAME=") {
                    return val.trim_matches('"').to_string();
                }
            }
        }
        "Linux".to_string()
    }
    #[cfg(target_os = "windows")]
    {
        detect_windows_os_pretty().unwrap_or_else(|| "Windows".to_string())
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        std::env::consts::OS.to_string()
    }
}

fn read_uptime_seconds() -> u64 {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .map(|v| v as u64)
            .unwrap_or(0)
    }
    #[cfg(target_os = "windows")]
    {
        unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() / 1000 }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        0
    }
}

fn read_load_avg() -> Option<(f64, f64, f64)> {
    #[cfg(target_os = "linux")]
    {
        let raw = fs::read_to_string("/proc/loadavg").ok()?;
        let mut it = raw.split_whitespace();
        let l1 = it.next()?.parse().ok()?;
        let l5 = it.next()?.parse().ok()?;
        let l15 = it.next()?.parse().ok()?;
        Some((l1, l5, l15))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn read_cpu_usage_quick() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let sample = || -> Option<(u64, u64)> {
            let raw = fs::read_to_string("/proc/stat").ok()?;
            let line = raw.lines().next()?;
            let vals: Vec<u64> = line
                .split_whitespace()
                .skip(1)
                .filter_map(|v| v.parse().ok())
                .collect();
            if vals.len() < 4 {
                return None;
            }
            let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
            let total: u64 = vals.iter().sum();
            Some((idle, total))
        };
        let (i1, t1) = sample()?;
        std::thread::sleep(std::time::Duration::from_millis(80));
        let (i2, t2) = sample()?;
        let dt = t2.saturating_sub(t1);
        let di = i2.saturating_sub(i1);
        if dt == 0 {
            return Some(0.0);
        }
        Some(((dt.saturating_sub(di)) as f64 / dt as f64) * 100.0)
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::GetSystemTimes;

        fn ft_to_u64(ft: FILETIME) -> u64 {
            ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
        }

        let sample = || -> Option<(u64, u64)> {
            let mut idle: FILETIME = unsafe { std::mem::zeroed() };
            let mut kernel: FILETIME = unsafe { std::mem::zeroed() };
            let mut user: FILETIME = unsafe { std::mem::zeroed() };
            if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
                return None;
            }
            let idle_t = ft_to_u64(idle);
            // Note: on Windows, kernel time includes idle time.
            let total_t = ft_to_u64(kernel).saturating_add(ft_to_u64(user));
            Some((idle_t, total_t))
        };

        let (i1, t1) = sample()?;
        std::thread::sleep(std::time::Duration::from_millis(80));
        let (i2, t2) = sample()?;
        let dt = t2.saturating_sub(t1);
        let di = i2.saturating_sub(i1);
        if dt == 0 {
            return Some(0.0);
        }
        Some((((dt.saturating_sub(di)) as f64 / dt as f64) * 100.0).clamp(0.0, 100.0))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

fn read_memory_stats() -> (u64, u64, f64) {
    #[cfg(target_os = "linux")]
    {
        let Ok(raw) = fs::read_to_string("/proc/meminfo") else {
            return (0, 0, 0.0);
        };
        let mut total_kb = 0u64;
        let mut avail_kb = 0u64;
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                total_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                avail_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            }
        }
        if total_kb == 0 {
            return (0, 0, 0.0);
        }
        let used_kb = total_kb.saturating_sub(avail_kb);
        let pct = (used_kb as f64 / total_kb as f64) * 100.0;
        (total_kb / 1024, used_kb / 1024, pct)
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut mem: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 && mem.ullTotalPhys > 0 {
            let total_mb = mem.ullTotalPhys / (1024 * 1024);
            let used_mb = mem.ullTotalPhys.saturating_sub(mem.ullAvailPhys) / (1024 * 1024);
            let pct = (used_mb as f64 / total_mb as f64) * 100.0;
            return (total_mb, used_mb, pct);
        }
        (0, 0, 0.0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        (0, 0, 0.0)
    }
}

fn read_disk_stats() -> (f64, f64, f64) {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        let path = CString::new("/").unwrap();
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } == 0 && stat.f_blocks > 0 {
            let total = (stat.f_blocks as f64) * (stat.f_frsize as f64);
            let avail = (stat.f_bavail as f64) * (stat.f_frsize as f64);
            let used = (total - avail).max(0.0);
            let gb = 1024.0 * 1024.0 * 1024.0;
            return (total / gb, used / gb, (used / total) * 100.0);
        }
        (0.0, 0.0, 0.0)
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
        let root = if drive.ends_with('\\') {
            drive
        } else {
            format!("{drive}\\")
        };
        let root_w: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;

        let ok = unsafe {
            GetDiskFreeSpaceExW(
                root_w.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            )
        };
        if ok != 0 && total_bytes > 0 {
            let used_bytes = total_bytes.saturating_sub(total_free);
            let gb = 1024.0 * 1024.0 * 1024.0;
            return (
                total_bytes as f64 / gb,
                used_bytes as f64 / gb,
                (used_bytes as f64 / total_bytes as f64) * 100.0,
            );
        }
        (0.0, 0.0, 0.0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        (0.0, 0.0, 0.0)
    }
}

fn read_battery_stats() -> Option<BatteryStats> {
    #[cfg(target_os = "linux")]
    {
        let base = Path::new("/sys/class/power_supply");
        let entries = fs::read_dir(base).ok()?;
        for entry in entries.flatten() {
            let p = entry.path();
            let typ = fs::read_to_string(p.join("type")).unwrap_or_default();
            if typ.trim().eq_ignore_ascii_case("battery") {
                let percent = fs::read_to_string(p.join("capacity"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u8>().ok());
                let status = fs::read_to_string(p.join("status"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|_| "Unknown".to_string());
                let power_watts = fs::read_to_string(p.join("power_now"))
                    .ok()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .map(|uw| uw / 1_000_000.0)
                    .or_else(|| {
                        let cur = fs::read_to_string(p.join("current_now"))
                            .ok()?
                            .trim()
                            .parse::<f64>()
                            .ok()?;
                        let volt = fs::read_to_string(p.join("voltage_now"))
                            .ok()?
                            .trim()
                            .parse::<f64>()
                            .ok()?;
                        Some((cur * volt) / 1e12)
                    });
                return Some(BatteryStats {
                    present: true,
                    percent,
                    status,
                    power_watts,
                });
            }
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
        let mut sps: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { GetSystemPowerStatus(&mut sps) } != 0 && sps.BatteryFlag != 128 {
            let percent = if sps.BatteryLifePercent <= 100 {
                Some(sps.BatteryLifePercent)
            } else {
                None
            };
            let status = if sps.ACLineStatus == 1 {
                "Charging / AC".to_string()
            } else {
                "Discharging".to_string()
            };
            return Some(BatteryStats {
                present: true,
                percent,
                status,
                power_watts: None,
            });
        }
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

#[cfg(target_os = "windows")]
fn detect_windows_os_pretty() -> Option<String> {
    use std::ptr;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    fn read_reg_sz(hkey: HKEY, name: &str) -> Option<String> {
        let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut reg_type: u32 = 0;
        let mut byte_len: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                ptr::null(),
                &mut reg_type,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        if rc != ERROR_SUCCESS || reg_type != REG_SZ || byte_len < 2 {
            return None;
        }
        let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                ptr::null(),
                &mut reg_type,
                buf.as_mut_ptr() as *mut u8,
                &mut byte_len,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    let subkey: Vec<u16> = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: HKEY = ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) }
        != ERROR_SUCCESS
    {
        return None;
    }

    let mut product = read_reg_sz(hkey, "ProductName");
    let build = read_reg_sz(hkey, "CurrentBuild").and_then(|s| s.parse::<u32>().ok());
    unsafe {
        RegCloseKey(hkey);
    }

    if let (Some(prod), Some(b)) = (product.as_mut(), build) {
        if b >= 22000 && prod.contains("Windows 10") {
            *prod = prod.replace("Windows 10", "Windows 11");
        }
    }
    product
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_platform_device_stats() {
        let stats = collect_device_stats();
        assert!(!stats.hostname.is_empty());
        assert!(!stats.os.is_empty());
        assert!(stats.ram_total_mb > 0);
        assert!(stats.disk_total_gb > 0.0);
        assert!(stats.cpu_percent.is_some());
        let cpu = stats.cpu_percent.unwrap();
        assert!((0.0..=100.0).contains(&cpu));
    }
}
