use crate::formatters::html_escape;
use crate::telegram::api::{TelegramClient, TgMessage, TgUser};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime};
use tracing::{info, warn};

const MAX_ALERTS_PER_WINDOW: usize = 5;
const ALERT_WINDOW_SECS: u64 = 60;

struct AuthCache {
    mtime: Option<SystemTime>,
    users: HashSet<String>,
    alerts: HashMap<i64, Vec<Instant>>,
}

pub struct TelegramAuth {
    file_path: PathBuf,
    cache: Mutex<AuthCache>,
}

impl TelegramAuth {
    pub fn new(file_path: PathBuf) -> Self {
        Self {
            file_path,
            cache: Mutex::new(AuthCache {
                mtime: None,
                users: HashSet::new(),
                alerts: HashMap::new(),
            }),
        }
    }

    pub fn load_users(&self) -> HashSet<String> {
        let mut g = self.cache.lock().unwrap();
        let mtime = std::fs::metadata(&self.file_path)
            .and_then(|m| m.modified())
            .ok();
        if mtime.is_some() && mtime == g.mtime && !g.users.is_empty() {
            return g.users.clone();
        }
        let mut set = HashSet::new();
        if let Ok(raw) = std::fs::read_to_string(&self.file_path) {
            for line in raw.lines() {
                let cleaned = line.split('#').next().unwrap_or("").trim();
                if !cleaned.is_empty() {
                    set.insert(cleaned.trim_start_matches('@').to_lowercase());
                }
            }
        }
        // Also support TELEGRAM_ALLOWED_USERS env var
        if let Ok(extra) = std::env::var("TELEGRAM_ALLOWED_USERS") {
            for part in extra.split(',') {
                let c = part.trim().trim_start_matches('@').to_lowercase();
                if !c.is_empty() {
                    set.insert(c);
                }
            }
        }
        g.mtime = mtime;
        g.users = set.clone();
        set
    }

    pub fn is_authorized(&self, user: Option<&TgUser>) -> bool {
        let Some(u) = user else {
            return false;
        };
        let allowed = self.load_users();
        if allowed.is_empty() {
            return false;
        }
        if allowed.contains(&u.id.to_string()) {
            return true;
        }
        if let Some(uname) = &u.username {
            if allowed.contains(&uname.trim_start_matches('@').to_lowercase()) {
                return true;
            }
        }
        false
    }

    pub fn numeric_admin_ids(&self) -> Vec<i64> {
        self.load_users()
            .into_iter()
            .filter_map(|s| s.parse::<i64>().ok())
            .collect()
    }

    pub async fn notify_unauthorized(
        &self,
        tg: &TelegramClient,
        user: Option<&TgUser>,
        msg: Option<&TgMessage>,
    ) {
        let uid = user.map(|u| u.id).unwrap_or(0);
        let throttled = {
            let mut g = self.cache.lock().unwrap();
            let now = Instant::now();
            let list = g.alerts.entry(uid).or_default();
            list.retain(|t| now.duration_since(*t).as_secs() < ALERT_WINDOW_SECS);
            if list.len() >= MAX_ALERTS_PER_WINDOW {
                true
            } else {
                list.push(now);
                false
            }
        };
        if throttled {
            warn!("Throttled unauthorized access alert for user id={uid}");
            return;
        }

        let full_name = user
            .map(|u| u.full_name())
            .unwrap_or_else(|| "Unknown".into());
        let username = user
            .and_then(|u| u.username.as_ref())
            .map(|s| format!("@{s}"))
            .unwrap_or_else(|| "None".into());
        let content = msg
            .and_then(|m| m.text.as_deref().or(m.caption.as_deref()))
            .unwrap_or("(Non-text content)");
        let preview = crate::formatters::truncate_chars(content, 2500);

        let alert = format!(
            "🚨 <b>Unauthorized Access Attempt</b>\n\n\
             👤 <b>Sender:</b> {} ({})\n\
             🆔 <b>User ID:</b> <code>{}</code>\n\n\
             💬 <b>Content:</b>\n<pre>{}</pre>",
            html_escape(&full_name),
            html_escape(&username),
            uid,
            html_escape(&preview),
        );

        for admin_id in self.numeric_admin_ids() {
            if tg.safe_send(admin_id, &alert, None, None).await.is_ok() {
                info!("Sent unauthorized access alert to admin {admin_id}");
            }
        }
    }

    #[allow(dead_code)]
    pub fn file_path(&self) -> &Path {
        &self.file_path
    }
}
