pub mod agy;
pub mod claude;
pub mod codex;

use crate::config::{Config, binary_is_available};
use crate::platform::sleep_inhibitor::SleepInhibitor;
use crate::terminal_runner::signal_process_tree;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, mpsc};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Init {
        conversation_id: Option<String>,
        model: Option<String>,
    },
    TextDelta {
        text: String,
    },
    Thought {
        text: String,
    },
    ToolStart {
        name: String,
        params: Value,
    },
    ToolDone {
        name: String,
        output: String,
    },
    Result {
        conversation_id: Option<String>,
        response: String,
        duration_secs: Option<f64>,
        usage: Option<TokenUsage>,
    },
}

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub prompt: String,
    pub conversation_id: Option<String>,
    pub cwd: String,
    pub autopilot: bool,
    pub mode: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunResult {
    pub conversation_id: Option<String>,
    pub response: String,
    pub status: String, // "SUCCESS" | "CANCELLED" | "ERROR"
    pub error: Option<String>,
    pub duration_secs: Option<f64>,
    pub usage: Option<TokenUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessInfo {
    pub id: String,
    pub display_name: String,
    pub bin_path: String,
    pub available: bool,
    pub supports_usage: bool,
    pub supports_effort: bool,
    pub supports_native_audio: bool,
    pub supported_modes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentConversation {
    pub id: String,
    pub timestamp_ms: i64,
    pub time_str: String,
    pub preview: String,
    pub workspace: String,
    pub is_running: bool,
    pub harness: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub user: String,
    pub assistant: String,
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RunControl {
    pid: Arc<Mutex<Option<u32>>>,
    cancelled: Arc<AtomicBool>,
}

impl RunControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn set_pid(&self, pid: Option<u32>) {
        *self.pid.lock().await = pid;
    }

    pub async fn is_running(&self) -> bool {
        self.pid.lock().await.is_some()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn mark_cancelled(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub async fn interrupt(&self) -> bool {
        let pid = *self.pid.lock().await;
        let Some(p) = pid else {
            return false;
        };
        self.cancelled.store(true, Ordering::SeqCst);
        signal_process_tree(p, false).await;
        true
    }

    pub async fn cancel(&self) -> bool {
        let pid = *self.pid.lock().await;
        let Some(p) = pid else {
            return false;
        };
        self.cancelled.store(true, Ordering::SeqCst);
        signal_process_tree(p, true).await;
        true
    }
}

#[async_trait]
pub trait AgentHarness: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn bin_path(&self) -> &str;
    fn info(&self) -> HarnessInfo;

    async fn run(
        &self,
        req: RunRequest,
        control: RunControl,
        event_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
    ) -> RunResult;

    async fn list_models(&self) -> Vec<ModelInfo>;

    async fn get_usage(&self) -> (Option<Value>, Option<String>) {
        (
            None,
            Some(format!(
                "Quota usage query is not supported by harness `{}`.",
                self.id()
            )),
        )
    }

    fn list_recent_conversations(&self, _limit: usize) -> Vec<RecentConversation> {
        Vec::new()
    }

    fn get_conversation_first_prompt(&self, _cid: &str) -> Option<String> {
        None
    }

    fn get_conversation_turns(&self, _cid: &str, _max_turns: usize) -> Vec<ConversationTurn> {
        Vec::new()
    }

    fn is_conversation_running(&self, _cid: &str) -> bool {
        false
    }
}

pub struct HarnessRegistry {
    harnesses: HashMap<String, Arc<dyn AgentHarness>>,
    order: Vec<String>,
    default_id: String,
}

impl HarnessRegistry {
    pub fn from_config(cfg: &Config, sleep: Arc<SleepInhibitor>) -> Self {
        let mut harnesses: HashMap<String, Arc<dyn AgentHarness>> = HashMap::new();
        let agy_h: Arc<dyn AgentHarness> = Arc::new(agy::AgyHarness::new(cfg, Arc::clone(&sleep)));
        let claude_h: Arc<dyn AgentHarness> =
            Arc::new(claude::ClaudeHarness::new(cfg, Arc::clone(&sleep)));
        let codex_h: Arc<dyn AgentHarness> =
            Arc::new(codex::CodexHarness::new(cfg, Arc::clone(&sleep)));

        harnesses.insert("agy".into(), agy_h);
        harnesses.insert("claude".into(), claude_h);
        harnesses.insert("codex".into(), codex_h);

        let order = vec![
            "agy".to_string(),
            "claude".to_string(),
            "codex".to_string(),
        ];

        let default_id = normalize_harness_name(&cfg.default_harness);
        let default_id = if harnesses.contains_key(&default_id) {
            default_id
        } else {
            "agy".to_string()
        };

        Self {
            harnesses,
            order,
            default_id,
        }
    }

    pub fn default_id(&self) -> &str {
        &self.default_id
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn AgentHarness>> {
        let norm = normalize_harness_name(id);
        self.harnesses.get(&norm).cloned()
    }

    pub fn get_or_default(&self, id: &str) -> Arc<dyn AgentHarness> {
        self.get(id)
            .or_else(|| self.harnesses.get(&self.default_id).cloned())
            .expect("default harness registered")
    }

    pub fn list_infos(&self) -> Vec<HarnessInfo> {
        self.order
            .iter()
            .filter_map(|id| self.harnesses.get(id).map(|h| h.info()))
            .collect()
    }
}

pub fn normalize_harness_name(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "agy" | "antigravity" => "agy".to_string(),
        "claude" | "claude-code" | "claudecode" => "claude".to_string(),
        "codex" | "openai-codex" => "codex".to_string(),
        other => other.to_string(),
    }
}

pub fn make_harness_info(
    id: &str,
    display_name: &str,
    bin_path: &str,
    supports_usage: bool,
    supports_effort: bool,
    supports_native_audio: bool,
    modes: &[&str],
) -> HarnessInfo {
    HarnessInfo {
        id: id.to_string(),
        display_name: display_name.to_string(),
        bin_path: bin_path.to_string(),
        available: binary_is_available(bin_path),
        supports_usage,
        supports_effort,
        supports_native_audio,
        supported_modes: modes.iter().map(|s| s.to_string()).collect(),
    }
}

pub fn clean_prompt_display(raw: &str) -> String {
    let text = if let Some(start) = raw.find("<USER_REQUEST>") {
        let after = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            after[..end].trim()
        } else {
            raw.trim()
        }
    } else {
        raw.trim()
    };

    let text = if text.starts_with("[Context:") {
        if let Some(end) = text.find(']') {
            text[end + 1..].trim()
        } else {
            text
        }
    } else {
        text
    };

    if let Some((_, note)) = text.split_once("User's note:") {
        let first = note.lines().next().unwrap_or("").trim();
        if !first.is_empty() {
            return first.to_string();
        }
    }
    if text.starts_with("[Attached Voice Note:") {
        return "🎙️ Voice note".to_string();
    }
    if text.starts_with("[Attached Image:") {
        return "🖼️ Image".to_string();
    }
    if text.starts_with("[Attached Audio File:") {
        return "🎵 Audio file".to_string();
    }
    if text.starts_with("[Attached Document:") {
        return "📄 Document".to_string();
    }
    if text.starts_with("[Attached Video:") {
        return "🎬 Video".to_string();
    }
    text.to_string()
}

pub fn truncate_preview(text: &str, max_len: usize) -> String {
    let flat = text.replace('\n', " ");
    let trimmed = flat.trim();
    crate::formatters::truncate_chars(trimmed, max_len)
}
