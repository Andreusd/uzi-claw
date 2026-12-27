use std::env;
use std::path::{Path, PathBuf};

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Config {
    pub project_root: PathBuf,
    pub config_dir: PathBuf,
    pub telegram_token: String,

    // Multi-harness CLI binaries
    pub default_harness: String,
    pub agy_bin_path: String,
    pub claude_bin_path: String,
    pub codex_bin_path: String,

    // Workspace & agent defaults
    pub default_workspace: String,
    pub autopilot_default: bool,
    pub default_mode: Option<String>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub inject_telegram_context: bool,
    pub default_shell: String,
    pub enable_tray_icon: bool,
    pub prevent_sleep_while_busy: bool,

    // Paths
    pub media_dir: PathBuf,
    pub icons_dir: PathBuf,
    pub authorized_users_file: PathBuf,
    pub sessions_db_path: PathBuf,
    pub schedules_db_path: PathBuf,
    pub schedule_check_interval: u64,
    pub agy_history_file: PathBuf,
    pub agy_presence_dir: PathBuf,
    pub agy_brain_dir: PathBuf,
    pub claude_projects_dir: PathBuf,

    // Forum & Multi-Bot Supergroup
    pub forum_group_id: Option<i64>,
    pub group_default_bot: bool,
    pub group_peer_bots: Vec<String>,
    pub topic_name_prefix: String,

    // UziMesh
    pub mesh_enabled: bool,
    pub mesh_node_name: String,
    pub mesh_node_desc: String,
    pub mesh_token: String,
    pub mesh_bind_host: String,
    pub mesh_port: u16,
    pub mesh_discovery_enabled: bool,
    pub mesh_discovery_port: u16,
    pub mesh_discovery_interval: u64,
    pub mesh_allowed_subnets: Vec<String>,
    pub mesh_max_hops: u32,
    pub mesh_max_concurrent_jobs: usize,
    pub mesh_notify_telegram: bool,
    pub mesh_notify_chat_id: Option<i64>,
    pub mesh_peers_file: PathBuf,
    pub mesh_peers_cache_file: PathBuf,

    // Web UI (Uzi PWA standard: HTTPS TLS 1.3 + 6-digit PIN on port 8005)
    pub web_enabled: bool,
    pub web_bind: String,
    pub web_port: u16,
    pub web_tls: bool,
    pub web_require_pin: bool,
}

impl Config {
    pub fn home_dir() -> PathBuf {
        env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn default_config_dir() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            if let Some(app_data) = env::var_os("APPDATA") {
                return PathBuf::from(app_data).join("uziclaw");
            }
        }
        if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("uziclaw");
        }
        Self::home_dir().join(".config").join("uziclaw")
    }

    #[allow(dead_code)]
    pub fn log_file_path() -> PathBuf {
        Self::default_config_dir().join("uziclaw.log")
    }

    pub fn detect_project_root() -> PathBuf {
        if let Ok(explicit) = env::var("UZICLAW_HOME") {
            let p = PathBuf::from(explicit.trim());
            if p.exists() {
                return p;
            }
        }
        let cfg_dir = Self::default_config_dir();
        if cfg_dir.join(".env").exists() || cfg_dir.join("authorized_users.txt").exists() {
            return cfg_dir;
        }
        if let Ok(cwd) = env::current_dir() {
            if cwd.join(".env").exists() || cwd.join("authorized_users.txt").exists() {
                return cwd;
            }
        }
        if let Ok(exe) = env::current_exe() {
            if let Some(parent) = exe.parent() {
                if parent.join(".env").exists() || parent.join("authorized_users.txt").exists() {
                    return parent.to_path_buf();
                }
            }
        }
        cfg_dir
    }

    fn detect_icons_dir(project_root: &Path) -> PathBuf {
        let installed = Self::home_dir()
            .join(".local")
            .join("share")
            .join("uziclaw")
            .join("icons");
        if installed.join("uziclaw.png").exists() {
            return installed;
        }
        let in_root = project_root.join("icons");
        if in_root.join("uziclaw.png").exists() {
            return in_root;
        }
        if let Ok(exe) = env::current_exe() {
            for anc in exe.ancestors().skip(1).take(4) {
                let candidate = anc.join("icons");
                if candidate.join("uziclaw.png").exists() {
                    return candidate;
                }
            }
        }
        installed
    }

    pub fn load() -> Self {
        let project_root = Self::detect_project_root();
        let config_dir = Self::default_config_dir();

        // Load .env from project root first, then fallback to ~/.config/uziclaw/.env
        let root_env = project_root.join(".env");
        if root_env.exists() {
            load_dotenv_file(&root_env);
        } else {
            let cfg_env = config_dir.join(".env");
            if cfg_env.exists() {
                load_dotenv_file(&cfg_env);
            }
        }

        let home = Self::home_dir();

        let telegram_token = env_str("TELEGRAM_TOKEN").unwrap_or_default();
        let default_harness = env_str("DEFAULT_HARNESS")
            .unwrap_or_else(|| "agy".to_string())
            .to_lowercase();

        let agy_bin_path = resolve_binary(
            "AGY_BIN_PATH",
            "agy",
            &[
                home.join(".local/bin/agy"),
                home.join("AppData/Local/agy/bin/agy.exe"),
                home.join("AppData/Local/Programs/agy/bin/agy.exe"),
                home.join("AppData/Local/Google/Antigravity/bin/agy.exe"),
            ],
        );
        let claude_bin_path = resolve_binary(
            "CLAUDE_BIN_PATH",
            "claude",
            &[
                home.join(".local/bin/claude"),
                home.join(".local/bin/claude.exe"),
                home.join(".claude/local/claude"),
                home.join(".claude/local/claude.exe"),
                home.join("AppData/Roaming/npm/claude.cmd"),
            ],
        );
        let codex_bin_path = resolve_binary(
            "CODEX_BIN_PATH",
            "codex",
            &[
                home.join(".local/bin/codex"),
                home.join(".local/bin/codex.exe"),
                home.join("AppData/Roaming/npm/codex.cmd"),
            ],
        );

        let default_workspace =
            env_str("DEFAULT_WORKSPACE").unwrap_or_else(|| home.to_string_lossy().to_string());
        let autopilot_default = env_bool("AUTOPILOT_DEFAULT", true);
        let default_mode = env_str("DEFAULT_MODE").filter(|s| !s.is_empty());
        let default_model = env_str("DEFAULT_MODEL").filter(|s| !s.is_empty());
        let default_effort = env_str("DEFAULT_EFFORT").filter(|s| !s.is_empty());
        let inject_telegram_context = env_bool("INJECT_TELEGRAM_CONTEXT", true);
        let default_shell = env_str("DEFAULT_SHELL")
            .unwrap_or_else(|| if cfg!(windows) { "powershell" } else { "bash" }.to_string());
        let enable_tray_icon = env_bool(
            "ENABLE_TRAY_ICON",
            env_bool("ENABLE_TRAY", true),
        );
        let prevent_sleep_while_busy = env_bool("PREVENT_SLEEP_WHILE_BUSY", true);

        let media_dir = project_root.join("media");
        let _ = std::fs::create_dir_all(&media_dir);
        let icons_dir = Self::detect_icons_dir(&project_root);
        let authorized_users_file = project_root.join("authorized_users.txt");
        let data_dir = project_root.join("data");
        let _ = std::fs::create_dir_all(&data_dir);
        let sessions_db_path = data_dir.join("sessions.db");
        let schedules_db_path = data_dir.join("schedules.db");
        let schedule_check_interval = env_u64("SCHEDULE_CHECK_INTERVAL", 30).max(5);

        let agy_base = home.join(".gemini").join("antigravity-cli");
        let agy_history_file = agy_base.join("history.jsonl");
        let agy_presence_dir = agy_base.join("presence");
        let agy_brain_dir = agy_base.join("brain");
        let claude_projects_dir = home.join(".claude").join("projects");

        let forum_group_id = env_str("FORUM_GROUP_ID").and_then(|s| s.parse::<i64>().ok());
        let group_default_bot = env_bool("GROUP_DEFAULT_BOT", true);
        let group_peer_bots = env_str("GROUP_PEER_BOTS")
            .unwrap_or_default()
            .split(',')
            .map(|b| b.trim().trim_start_matches('@').to_lowercase())
            .filter(|b| !b.is_empty())
            .collect();
        let topic_name_prefix = env_str("TOPIC_NAME_PREFIX").unwrap_or_default();

        let mesh_enabled = env_bool("MESH_ENABLED", false);
        let mesh_node_name = env_str("MESH_NODE_NAME")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(crate::tls::local_hostname)
            .to_lowercase();
        let mesh_node_desc = env_str("MESH_NODE_DESC").unwrap_or_default();
        let mesh_token = env_str("MESH_TOKEN").unwrap_or_default();
        let mesh_bind_host = env_str("MESH_BIND_HOST")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_string());
        let mesh_port = env_u16("MESH_PORT", 8765);
        let mesh_discovery_enabled = env_bool("MESH_DISCOVERY_ENABLED", true);
        let mesh_discovery_port = env_u16("MESH_DISCOVERY_PORT", 8766);
        let mesh_discovery_interval = env_u64("MESH_DISCOVERY_INTERVAL", 15).max(3);
        let raw_subnets = env_str("MESH_ALLOWED_SUBNETS").unwrap_or_else(|| {
            "127.0.0.1/32,::1/128,192.168.0.0/16,10.0.0.0/8,172.16.0.0/12".to_string()
        });
        let mesh_allowed_subnets = raw_subnets
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let mesh_max_hops = env_u64("MESH_MAX_HOPS", 3).max(1) as u32;
        let mesh_max_concurrent_jobs = env_u64("MESH_MAX_CONCURRENT_JOBS", 3).max(1) as usize;
        let mesh_notify_telegram = env_bool("MESH_NOTIFY_TELEGRAM", true);
        let mesh_notify_chat_id = env_str("MESH_NOTIFY_CHAT_ID").and_then(|s| s.parse::<i64>().ok());
        let mesh_peers_file = project_root.join("mesh_peers.json");
        let mesh_peers_cache_file = data_dir.join("mesh_peers_cache.json");

        let web_enabled = env_bool("WEB_ENABLED", true);
        let web_bind = env_str("WEB_BIND")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_string());
        let web_port = env_u16("WEB_PORT", 8005);
        let web_tls = env_bool("WEB_TLS", true);
        let web_require_pin = env_bool("WEB_REQUIRE_PIN", true);

        Self {
            project_root,
            config_dir,
            telegram_token,
            default_harness,
            agy_bin_path,
            claude_bin_path,
            codex_bin_path,
            default_workspace,
            autopilot_default,
            default_mode,
            default_model,
            default_effort,
            inject_telegram_context,
            default_shell,
            enable_tray_icon,
            prevent_sleep_while_busy,
            media_dir,
            icons_dir,
            authorized_users_file,
            sessions_db_path,
            schedules_db_path,
            schedule_check_interval,
            agy_history_file,
            agy_presence_dir,
            agy_brain_dir,
            claude_projects_dir,
            forum_group_id,
            group_default_bot,
            group_peer_bots,
            topic_name_prefix,
            mesh_enabled,
            mesh_node_name,
            mesh_node_desc,
            mesh_token,
            mesh_bind_host,
            mesh_port,
            mesh_discovery_enabled,
            mesh_discovery_port,
            mesh_discovery_interval,
            mesh_allowed_subnets,
            mesh_max_hops,
            mesh_max_concurrent_jobs,
            mesh_notify_telegram,
            mesh_notify_chat_id,
            mesh_peers_file,
            mesh_peers_cache_file,
            web_enabled,
            web_bind,
            web_port,
            web_tls,
            web_require_pin,
        }
    }

    #[allow(dead_code)]
    pub fn harness_bin_path(&self, harness: &str) -> &str {
        match harness.to_lowercase().as_str() {
            "claude" | "claude-code" => &self.claude_bin_path,
            "codex" => &self.codex_bin_path,
            _ => &self.agy_bin_path,
        }
    }
}

pub fn env_str(key: &str) -> Option<String> {
    env::var(key).ok().map(|v| v.trim().to_string())
}

pub fn env_bool(key: &str, default: bool) -> bool {
    match env_str(key) {
        Some(v) if !v.is_empty() => matches!(v.to_lowercase().as_str(), "true" | "1" | "yes" | "on"),
        _ => default,
    }
}

pub fn env_u64(key: &str, default: u64) -> u64 {
    env_str(key)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

pub fn env_u16(key: &str, default: u16) -> u16 {
    env_str(key)
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(default)
}

pub fn which_binary(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in [".exe", ".cmd", ".bat"] {
                let c2 = dir.join(format!("{name}{ext}"));
                if c2.is_file() {
                    return Some(c2);
                }
            }
        }
    }
    None
}

fn resolve_binary(env_key: &str, default_name: &str, fallbacks: &[PathBuf]) -> String {
    if let Some(custom) = env_str(env_key) {
        if !custom.is_empty() && Path::new(&custom).exists() {
            return custom;
        }
    }
    if let Some(found) = which_binary(default_name) {
        return found.to_string_lossy().to_string();
    }
    for cand in fallbacks {
        if cand.exists() {
            return cand.to_string_lossy().to_string();
        }
    }
    default_name.to_string()
}

pub fn binary_is_available(bin: &str) -> bool {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        p.is_file()
    } else {
        which_binary(bin).is_some()
    }
}

/// Permissive python-dotenv compatible `.env` loader (supports unquoted values with spaces).
pub fn load_dotenv_file(path: &Path) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed.strip_prefix("export ").map(str::trim).unwrap_or(trimmed);
        let Some((raw_key, raw_val)) = body.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        // Do not overwrite explicitly exported process environment variables
        if env::var_os(key).is_some() {
            continue;
        }
        let val = parse_dotenv_value(raw_val.trim());
        // SAFETY: called once at startup before spawning worker threads.
        unsafe {
            env::set_var(key, val);
        }
    }
}

fn parse_dotenv_value(v: &str) -> String {
    if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) {
        let inner = &v[1..v.len() - 1];
        if v.starts_with('"') {
            return inner
                .replace("\\n", "\n")
                .replace("\\r", "\r")
                .replace("\\t", "\t")
                .replace("\\\"", "\"");
        }
        return inner.to_string();
    }
    v.to_string()
}

/// Persists `WEB_ENABLED=true|false` in `<project_root>/.env` while preserving all other lines.
pub fn save_dotenv_bool(path: &Path, key: &str, value: bool) -> std::io::Result<()> {
    let val_str = if value { "true" } else { "false" };
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;

    for line in existing.lines() {
        let trimmed = line.trim();
        let body = trimmed.strip_prefix("export ").map(str::trim).unwrap_or(trimmed);
        if let Some((k, _)) = body.split_once('=') {
            if k.trim() == key {
                lines.push(format!("{key}={val_str}"));
                replaced = true;
                continue;
            }
        }
        lines.push(line.to_string());
    }

    if !replaced {
        lines.push(format!("{key}={val_str}"));
    }

    let mut out = lines.join("\n");
    out.push('\n');
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_unquoted_spaces_like_python_dotenv() {
        assert_eq!(
            parse_dotenv_value("Fedora Linux, HD externo, TV Samsung, qBittorrent"),
            "Fedora Linux, HD externo, TV Samsung, qBittorrent"
        );
        assert_eq!(parse_dotenv_value("\"quoted val\""), "quoted val");
        assert_eq!(parse_dotenv_value("'single val'"), "single val");
        assert_eq!(parse_dotenv_value(""), "");
    }

    #[test]
    fn saves_dotenv_bool_in_place_or_appends() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "# header\nFOO=bar\nWEB_ENABLED=true\n").unwrap();
        save_dotenv_bool(&env_path, "WEB_ENABLED", false).unwrap();
        let after = std::fs::read_to_string(&env_path).unwrap();
        assert!(after.contains("FOO=bar"));
        assert!(after.contains("WEB_ENABLED=false"));
        assert!(!after.contains("WEB_ENABLED=true"));
    }
}
