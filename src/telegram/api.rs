use crate::formatters::{markdown_to_telegram_html, safe_truncate_html};
use crate::media::{MediaKind, detect_media_kind};
use anyhow::{Result, bail};
use reqwest::Client;
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::RwLock;
use std::time::Duration;
use tracing::{debug, warn};

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct TgUser {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub first_name: String,
    pub last_name: Option<String>,
    pub username: Option<String>,
}

impl TgUser {
    pub fn full_name(&self) -> String {
        match &self.last_name {
            Some(l) if !l.is_empty() => format!("{} {}", self.first_name, l),
            _ if !self.first_name.is_empty() => self.first_name.clone(),
            _ => "Unknown".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct TgChat {
    pub id: i64,
    #[serde(rename = "type", default)]
    pub chat_type: String,
    #[serde(default)]
    pub is_forum: bool,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgMessageEntity {
    #[serde(rename = "type")]
    pub entity_type: String,
    pub offset: usize,
    pub length: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgPhotoSize {
    pub file_id: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgVoice {
    pub file_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgAudio {
    pub file_id: String,
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgDocument {
    pub file_id: String,
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgVideo {
    pub file_id: String,
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgSticker {
    pub emoji: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgForumTopicCreated {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgMessage {
    pub message_id: i64,
    pub message_thread_id: Option<i64>,
    #[serde(default)]
    pub is_topic_message: bool,
    pub from: Option<TgUser>,
    pub chat: TgChat,
    pub text: Option<String>,
    pub caption: Option<String>,
    #[serde(default)]
    pub entities: Vec<TgMessageEntity>,
    #[serde(default)]
    pub caption_entities: Vec<TgMessageEntity>,
    #[serde(default)]
    pub photo: Vec<TgPhotoSize>,
    pub voice: Option<TgVoice>,
    pub audio: Option<TgAudio>,
    pub document: Option<TgDocument>,
    pub video: Option<TgVideo>,
    pub sticker: Option<TgSticker>,
    pub media_group_id: Option<String>,
    pub reply_to_message: Option<Box<TgMessage>>,
    pub forum_topic_created: Option<TgForumTopicCreated>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgCallbackQuery {
    pub id: String,
    pub from: TgUser,
    pub message: Option<TgMessage>,
    pub data: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgUpdate {
    pub update_id: i64,
    pub message: Option<TgMessage>,
    pub callback_query: Option<TgCallbackQuery>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TgForumTopic {
    pub message_thread_id: i64,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct TgApiResp<T> {
    ok: bool,
    result: Option<T>,
    #[serde(default)]
    error_code: Option<i64>,
    description: Option<String>,
    parameters: Option<TgRespParams>,
}

#[derive(Debug, Clone, Deserialize)]
struct TgRespParams {
    retry_after: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct TgFile {
    file_path: Option<String>,
}

pub struct TelegramClient {
    token: String,
    base_url: String,
    http: Client,
    poll_http: Client,
    me: RwLock<Option<TgUser>>,
}

pub struct TypingIndicator {
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TypingIndicator {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl TelegramClient {
    pub fn new(token: String) -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("reqwest client");
        let poll_http = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(65))
            .build()
            .expect("reqwest poll client");
        let base_url = format!("https://api.telegram.org/bot{token}");
        Self {
            token,
            base_url,
            http,
            poll_http,
            me: RwLock::new(None),
        }
    }

    pub fn interrupt_keyboard() -> Value {
        json!({
            "inline_keyboard": [[{
                "text": "⏹️ Interromper Tarefa",
                "callback_data": "interrupt_task"
            }]]
        })
    }

    pub fn bot_identity(&self) -> (Option<i64>, Option<String>) {
        let g = self.me.read().unwrap();
        match g.as_ref() {
            Some(u) => (Some(u.id), u.username.as_ref().map(|s| s.to_lowercase())),
            None => (None, None),
        }
    }

    async fn post_json<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        body: &Value,
        max_retries: usize,
    ) -> Result<T> {
        let url = format!("{}/{method}", self.base_url);
        let mut last_err = String::new();
        let attempts = max_retries.max(1);
        for attempt in 1..=attempts {
            let resp = self.http.post(&url).json(body).send().await;
            match resp {
                Ok(r) => {
                    let status = r.status();
                    let parsed: TgApiResp<T> = match r.json().await {
                        Ok(p) => p,
                        Err(e) => {
                            last_err = format!("Invalid JSON from Telegram {method} (HTTP {status}): {e}");
                            if attempt < attempts {
                                warn!("{last_err} (attempt {attempt}/{attempts}), retrying...");
                                let delay = Duration::from_millis(500 * (1u64 << (attempt - 1)));
                                tokio::time::sleep(delay).await;
                                continue;
                            }
                            bail!("{last_err}");
                        }
                    };
                    if parsed.ok {
                        if let Some(res) = parsed.result {
                            return Ok(res);
                        }
                        bail!("Telegram {method} returned ok=true without result");
                    }
                    let desc = parsed.description.unwrap_or_else(|| "Unknown error".into());
                    if let Some(ra) = parsed.parameters.and_then(|p| p.retry_after) {
                        if attempt < attempts {
                            warn!("Telegram {method} RetryAfter {ra}s (attempt {attempt}/{attempts})");
                            tokio::time::sleep(Duration::from_secs(ra + 1)).await;
                            continue;
                        }
                    }
                    let is_server_err = status.is_server_error()
                        || parsed.error_code.is_some_and(|c| c >= 500)
                        || is_transient_tg_error(&desc);
                    if is_server_err && attempt < attempts {
                        warn!("Telegram {method} transient error '{desc}' (attempt {attempt}/{attempts}), retrying...");
                        let delay = Duration::from_millis(750 * (1u64 << (attempt - 1)));
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    bail!("{desc}");
                }
                Err(e) => {
                    last_err = e.to_string();
                    if attempt < attempts {
                        warn!("Telegram {method} transport error: {last_err} (attempt {attempt}/{attempts}), retrying...");
                        let delay = Duration::from_millis(500 * (1u64 << (attempt - 1)));
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
        bail!("Telegram {method} failed after {attempts} attempts: {last_err}")
    }

    pub async fn get_me(&self) -> Result<TgUser> {
        let user: TgUser = self.post_json("getMe", &json!({}), 3).await?;
        *self.me.write().unwrap() = Some(user.clone());
        Ok(user)
    }

    pub async fn get_updates(&self, offset: i64, timeout_secs: u64) -> Result<Vec<TgUpdate>> {
        let url = format!("{}/getUpdates", self.base_url);
        let body = json!({
            "offset": offset,
            "timeout": timeout_secs,
            "allowed_updates": ["message", "callback_query"]
        });
        let resp = self.poll_http.post(&url).json(&body).send().await?;
        let parsed: TgApiResp<Vec<TgUpdate>> = resp.json().await?;
        if parsed.ok {
            Ok(parsed.result.unwrap_or_default())
        } else {
            bail!(
                "getUpdates error: {}",
                parsed.description.unwrap_or_default()
            )
        }
    }

    pub async fn safe_send(
        &self,
        chat_id: i64,
        text: &str,
        thread_id: Option<i64>,
        reply_markup: Option<Value>,
    ) -> Result<TgMessage> {
        self.send_internal(chat_id, text, thread_id, None, reply_markup, true, false)
            .await
    }

    pub async fn safe_send_silent(
        &self,
        chat_id: i64,
        text: &str,
        thread_id: Option<i64>,
        reply_markup: Option<Value>,
    ) -> Result<TgMessage> {
        self.send_internal(chat_id, text, thread_id, None, reply_markup, true, true)
            .await
    }

    pub async fn safe_reply(
        &self,
        orig: &TgMessage,
        text: &str,
        reply_markup: Option<Value>,
    ) -> Result<TgMessage> {
        let tid = if orig.is_topic_message {
            orig.message_thread_id
        } else {
            None
        };
        self.send_internal(
            orig.chat.id,
            text,
            tid,
            Some(orig.message_id),
            reply_markup,
            true,
            false,
        )
        .await
    }

    pub async fn safe_reply_silent(
        &self,
        orig: &TgMessage,
        text: &str,
        reply_markup: Option<Value>,
    ) -> Result<TgMessage> {
        let tid = if orig.is_topic_message {
            orig.message_thread_id
        } else {
            None
        };
        self.send_internal(
            orig.chat.id,
            text,
            tid,
            Some(orig.message_id),
            reply_markup,
            true,
            true,
        )
        .await
    }

    async fn send_internal(
        &self,
        chat_id: i64,
        text: &str,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        reply_markup: Option<Value>,
        use_html: bool,
        disable_notification: bool,
    ) -> Result<TgMessage> {
        if text.is_empty() {
            bail!("Empty message text");
        }
        let formatted = if use_html {
            let h = markdown_to_telegram_html(text);
            safe_truncate_html(&h, 4000)
        } else if text.chars().count() > 4000 {
            let cut: String = text.chars().take(3980).collect();
            format!("{cut}...")
        } else {
            text.to_string()
        };

        let mut payload = json!({
            "chat_id": chat_id,
            "text": formatted,
        });
        if use_html {
            payload["parse_mode"] = Value::String("HTML".into());
        }
        if disable_notification {
            payload["disable_notification"] = Value::Bool(true);
        }
        if let Some(tid) = thread_id {
            payload["message_thread_id"] = Value::from(tid);
        }
        if let Some(rid) = reply_to {
            payload["reply_parameters"] = json!({"message_id": rid, "allow_sending_without_reply": true});
        }
        if let Some(ref rm) = reply_markup {
            payload["reply_markup"] = rm.clone();
        }

        match self.post_json::<TgMessage>("sendMessage", &payload, 3).await {
            Ok(msg) => Ok(msg),
            Err(e) if use_html && is_parse_error(&e.to_string()) => {
                debug!("HTML parse error in sendMessage ({e}), falling back to plain text");
                Box::pin(self.send_internal(
                    chat_id,
                    text,
                    thread_id,
                    reply_to,
                    reply_markup,
                    false,
                    disable_notification,
                ))
                .await
            }
            Err(e) => Err(e),
        }
    }

    #[allow(dead_code)]
    pub async fn delete_message(&self, chat_id: i64, message_id: i64) {
        let _ = self
            .post_json::<Value>(
                "deleteMessage",
                &json!({
                    "chat_id": chat_id,
                    "message_id": message_id,
                }),
                1,
            )
            .await;
    }

    pub async fn safe_edit(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        reply_markup: Option<Value>,
    ) -> Result<()> {
        let h = safe_truncate_html(&markdown_to_telegram_html(text), 4000);
        let mut payload = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": h,
            "parse_mode": "HTML",
        });
        if let Some(ref rm) = reply_markup {
            payload["reply_markup"] = rm.clone();
        } else {
            payload["reply_markup"] = json!({"inline_keyboard": []});
        }

        match self.post_json::<Value>("editMessageText", &payload, 3).await {
            Ok(_) => Ok(()),
            Err(e) if e.to_string().to_lowercase().contains("message is not modified") => Ok(()),
            Err(e) if is_parse_error(&e.to_string()) => {
                warn!("HTML parse error in editMessageText ({e}), falling back to plain text");
                let plain = if text.chars().count() > 4000 {
                    let cut: String = text.chars().take(3990).collect();
                    format!("{cut}...")
                } else {
                    text.to_string()
                };
                let mut p2 = json!({
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "text": plain,
                });
                if let Some(rm) = reply_markup {
                    p2["reply_markup"] = rm;
                } else {
                    p2["reply_markup"] = json!({"inline_keyboard": []});
                }
                match self.post_json::<Value>("editMessageText", &p2, 2).await {
                    Ok(_) => Ok(()),
                    Err(e2) if e2.to_string().to_lowercase().contains("message is not modified") => {
                        Ok(())
                    }
                    Err(e2) => Err(e2),
                }
            }
            Err(e) => Err(e),
        }
    }

    pub async fn clear_reply_markup(&self, chat_id: i64, message_id: i64) {
        let _ = self
            .post_json::<Value>(
                "editMessageReplyMarkup",
                &json!({
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "reply_markup": {"inline_keyboard": []}
                }),
                1,
            )
            .await;
    }

    pub async fn answer_callback_query(&self, callback_query_id: &str, text: Option<&str>) {
        let mut body = json!({"callback_query_id": callback_query_id});
        if let Some(t) = text {
            body["text"] = Value::String(t.to_string());
        }
        let _ = self
            .post_json::<Value>("answerCallbackQuery", &body, 1)
            .await;
    }

    pub async fn send_chat_action(&self, chat_id: i64, action: &str, thread_id: Option<i64>) {
        let mut body = json!({
            "chat_id": chat_id,
            "action": action,
        });
        if let Some(tid) = thread_id.filter(|&t| t > 1) {
            body["message_thread_id"] = json!(tid);
        }
        let _ = self.post_json::<Value>("sendChatAction", &body, 1).await;
    }

    pub async fn set_message_reaction(
        &self,
        chat_id: i64,
        message_id: i64,
        emoji: Option<&str>,
    ) {
        let reaction = match emoji {
            Some(e) => json!([{"type": "emoji", "emoji": e}]),
            None => json!([]),
        };
        let body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reaction": reaction,
        });
        let _ = self
            .post_json::<Value>("setMessageReaction", &body, 1)
            .await;
    }

    /// Starts a background `typing` chat action loop (renewed every 4s) for the given chat/topic.
    /// Automatically stops when the returned guard is dropped.
    pub fn start_typing(self: &std::sync::Arc<Self>, chat_id: i64, thread_id: Option<i64>) -> TypingIndicator {
        let tg = std::sync::Arc::clone(self);
        let handle = tokio::spawn(async move {
            loop {
                tg.send_chat_action(chat_id, "typing", thread_id).await;
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
        });
        TypingIndicator { handle }
    }

    pub async fn create_forum_topic(
        &self,
        chat_id: i64,
        name: &str,
        icon_custom_emoji_id: Option<&str>,
    ) -> Result<TgForumTopic> {
        let truncated: String = name.chars().take(128).collect();
        let mut body = json!({
            "chat_id": chat_id,
            "name": truncated,
        });
        if let Some(icon) = icon_custom_emoji_id {
            body["icon_custom_emoji_id"] = Value::String(icon.to_string());
        }
        self.post_json("createForumTopic", &body, 3).await
    }

    pub async fn edit_forum_topic(
        &self,
        chat_id: i64,
        thread_id: i64,
        name: Option<&str>,
        icon_custom_emoji_id: Option<&str>,
    ) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id,
            "message_thread_id": thread_id,
        });
        if let Some(n) = name {
            let truncated: String = n.chars().take(128).collect();
            body["name"] = Value::String(truncated);
        }
        if let Some(icon) = icon_custom_emoji_id {
            body["icon_custom_emoji_id"] = Value::String(icon.to_string());
        }
        let _: Value = self.post_json("editForumTopic", &body, 2).await?;
        Ok(())
    }

    pub async fn delete_my_commands(&self) -> Result<()> {
        let _: Value = self.post_json("deleteMyCommands", &json!({}), 2).await?;
        Ok(())
    }

    pub async fn set_my_commands_for_chat(
        &self,
        chat_id: i64,
        commands: &[(&str, &str)],
    ) -> Result<()> {
        let cmds: Vec<Value> = commands
            .iter()
            .map(|(c, d)| json!({"command": c, "description": d}))
            .collect();
        let body = json!({
            "commands": cmds,
            "scope": {"type": "chat", "chat_id": chat_id}
        });
        let _: Value = self.post_json("setMyCommands", &body, 2).await?;
        Ok(())
    }

    pub async fn download_file(&self, file_id: &str, dest_path: &Path) -> Result<()> {
        let file_info: TgFile = self
            .post_json("getFile", &json!({"file_id": file_id}), 3)
            .await?;
        let Some(rel_path) = file_info.file_path else {
            bail!("Telegram getFile returned no file_path");
        };
        let url = format!("https://api.telegram.org/file/bot{}/{rel_path}", self.token);
        let bytes = self.http.get(&url).send().await?.bytes().await?;
        if let Some(parent) = dest_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(dest_path, &bytes).await?;
        Ok(())
    }

    pub async fn send_media_file(
        &self,
        chat_id: i64,
        file_path: &Path,
        caption: Option<&str>,
        thread_id: Option<i64>,
        override_kind: &str,
    ) -> Result<TgMessage> {
        if !file_path.is_file() {
            bail!("File not found: {}", file_path.display());
        }
        let bytes = tokio::fs::read(file_path).await?;
        if bytes.is_empty() {
            bail!("File is empty (0 bytes): {}", file_path.display());
        }
        let filename = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let kind = detect_media_kind(file_path, override_kind);
        let (method, field) = match kind {
            MediaKind::Photo => ("sendPhoto", "photo"),
            MediaKind::Audio => ("sendAudio", "audio"),
            MediaKind::Video => ("sendVideo", "video"),
            MediaKind::Document => ("sendDocument", "document"),
        };

        let send_once = |m: &'static str, f: &'static str, data: Vec<u8>, fname: String| {
            let url = format!("{}/{m}", self.base_url);
            let mut form = Form::new()
                .text("chat_id", chat_id.to_string())
                .part(f.to_string(), Part::bytes(data).file_name(fname));
            if let Some(tid) = thread_id {
                form = form.text("message_thread_id", tid.to_string());
            }
            if let Some(cap) = caption.filter(|s| !s.trim().is_empty()) {
                let short: String = cap.chars().take(1020).collect();
                form = form.text("caption", short);
            }
            let client = self.http.clone();
            async move {
                let resp = client.post(&url).multipart(form).send().await?;
                let parsed: TgApiResp<TgMessage> = resp.json().await?;
                if parsed.ok {
                    parsed
                        .result
                        .ok_or_else(|| anyhow::anyhow!("Empty result from {m}"))
                } else {
                    bail!("{}", parsed.description.unwrap_or_else(|| "Upload failed".into()))
                }
            }
        };

        match send_once(method, field, bytes.clone(), filename.clone()).await {
            Ok(msg) => Ok(msg),
            Err(e) if kind != MediaKind::Document => {
                warn!("send_media {method} failed ({e}), falling back to sendDocument");
                send_once("sendDocument", "document", bytes, filename).await
            }
            Err(e) => Err(e),
        }
    }
}

fn is_parse_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("can't parse entities")
        || lower.contains("unsupported start tag")
        || lower.contains("unexpected end tag")
        || lower.contains("can't find end tag")
        || lower.contains("entity must be")
        || lower.contains("formatting")
}

fn is_transient_tg_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("bad gateway")
        || lower.contains("gateway timeout")
        || lower.contains("internal server error")
        || lower.contains("service unavailable")
        || lower.contains("too many requests")
        || lower.contains("restart")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_parse_and_transient_errors() {
        assert!(is_parse_error("Bad Request: can't parse entities: Unsupported start tag"));
        assert!(is_parse_error("Bad Request: can't find end tag corresponding to start tag"));
        assert!(!is_parse_error("Bad Gateway"));
        assert!(!is_parse_error("Bad Request: message to edit not found"));

        assert!(is_transient_tg_error("Bad Gateway"));
        assert!(is_transient_tg_error("504 Gateway Timeout"));
        assert!(is_transient_tg_error("Too Many Requests"));
        assert!(!is_transient_tg_error("Bad Request: message is too long"));
    }
}
