use super::{
    AgentEvent, AgentHarness, HarnessInfo, ModelInfo, RecentConversation, RunControl, RunRequest,
    RunResult, TokenUsage, clean_prompt_display, make_harness_info, truncate_preview,
};
use crate::config::Config;
use crate::platform::sleep_inhibitor::SleepInhibitor;
use async_trait::async_trait;
use chrono::{DateTime, Local};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader as AsyncBufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, info};

pub struct ClaudeHarness {
    bin_path: String,
    projects_dir: PathBuf,
    sleep: Arc<SleepInhibitor>,
}

impl ClaudeHarness {
    pub fn new(cfg: &Config, sleep: Arc<SleepInhibitor>) -> Self {
        Self {
            bin_path: cfg.claude_bin_path.clone(),
            projects_dir: cfg.claude_projects_dir.clone(),
            sleep,
        }
    }
}

#[async_trait]
impl AgentHarness for ClaudeHarness {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn display_name(&self) -> &'static str {
        "Claude Code CLI"
    }

    fn bin_path(&self) -> &str {
        &self.bin_path
    }

    fn info(&self) -> HarnessInfo {
        make_harness_info(
            self.id(),
            self.display_name(),
            &self.bin_path,
            false,
            false,
            false,
            &["plan", "accept-edits", "auto"],
        )
    }

    async fn run(
        &self,
        req: RunRequest,
        control: RunControl,
        event_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
    ) -> RunResult {
        let _sleep_guard = self.sleep.hold("claude-code");

        let mut args = vec![
            "-p".to_string(),
            req.prompt.clone(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
        ];

        if let Some(cid) = req.conversation_id.as_deref().filter(|s| !s.is_empty()) {
            args.push("--resume".to_string());
            args.push(cid.to_string());
        }
        if req.autopilot {
            args.push("--dangerously-skip-permissions".to_string());
        }
        if let Some(mode) = req.mode.as_deref().filter(|s| !s.is_empty()) {
            let mapped = match mode {
                "accept-edits" => "acceptEdits",
                "plan" => "plan",
                "auto" => "bypassPermissions",
                other => other,
            };
            args.push("--permission-mode".to_string());
            args.push(mapped.to_string());
        }
        if let Some(model) = req.model.as_deref().filter(|s| !s.is_empty()) {
            args.push("--model".to_string());
            args.push(model.to_string());
        }

        let work_dir = if Path::new(&req.cwd).is_dir() {
            req.cwd.clone()
        } else {
            Config::home_dir().to_string_lossy().to_string()
        };

        let mut cmd = Command::new(&self.bin_path);
        cmd.args(&args)
            .current_dir(&work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000 | 0x0000_0200);

        info!(
            "Executing claude in {}: conv={:?}, model={:?}",
            work_dir, req.conversation_id, req.model
        );

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return RunResult {
                    conversation_id: req.conversation_id,
                    response: String::new(),
                    status: "ERROR".into(),
                    error: Some(format!("Failed to spawn `{}`: {e}", self.bin_path)),
                    duration_secs: None,
                    usage: None,
                };
            }
        };

        control.set_pid(child.id()).await;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let stderr_task = tokio::spawn(async move {
            let mut lines = Vec::new();
            if let Some(s) = stderr {
                let mut reader = AsyncBufReader::new(s).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let t = line.trim().to_string();
                    if !t.is_empty() {
                        debug!("[claude stderr] {t}");
                        lines.push(t);
                    }
                }
            }
            lines
        });

        let mut captured_cid = req.conversation_id.clone();
        let mut final_response = String::new();
        let mut streamed_text = String::new();
        let mut final_duration = None;
        let mut final_usage = None;

        if let Some(s) = stdout {
            let mut reader = AsyncBufReader::new(s).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(payload) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                if let Some(sid) = payload.get("session_id").and_then(|v| v.as_str()) {
                    if !sid.is_empty() {
                        captured_cid = Some(sid.to_string());
                    }
                }

                let msg_type = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match msg_type {
                    "system" => {
                        let model = payload
                            .get("model")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        if let Some(tx) = &event_tx {
                            let _ = tx.send(AgentEvent::Init {
                                conversation_id: captured_cid.clone(),
                                model,
                            });
                        }
                    }
                    "assistant" => {
                        if let Some(blocks) = payload
                            .get("message")
                            .and_then(|m| m.get("content"))
                            .and_then(|c| c.as_array())
                        {
                            for block in blocks {
                                match block.get("type").and_then(|v| v.as_str()) {
                                    Some("thinking") => {
                                        if let Some(t) = block.get("thinking").and_then(|v| v.as_str()) {
                                            if let Some(tx) = &event_tx {
                                                let _ = tx.send(AgentEvent::Thought {
                                                    text: t.to_string(),
                                                });
                                            }
                                        }
                                    }
                                    Some("tool_use") => {
                                        let name = block
                                            .get("name")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("tool")
                                            .to_string();
                                        let params = block
                                            .get("input")
                                            .cloned()
                                            .unwrap_or(Value::Object(Default::default()));
                                        if let Some(tx) = &event_tx {
                                            let _ = tx.send(AgentEvent::ToolStart { name, params });
                                        }
                                    }
                                    Some("text") => {
                                        if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                                            if !t.is_empty() {
                                                streamed_text.push_str(t);
                                                if let Some(tx) = &event_tx {
                                                    let _ = tx.send(AgentEvent::TextDelta {
                                                        text: t.to_string(),
                                                    });
                                                }
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "user" => {
                        // Tool results come back as user message blocks
                        if let Some(blocks) = payload
                            .get("message")
                            .and_then(|m| m.get("content"))
                            .and_then(|c| c.as_array())
                        {
                            for block in blocks {
                                if block.get("type").and_then(|v| v.as_str()) == Some("tool_result") {
                                    let out = block
                                        .get("content")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    if let Some(tx) = &event_tx {
                                        let _ = tx.send(AgentEvent::ToolDone {
                                            name: "tool".to_string(),
                                            output: out,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    "result" => {
                        if let Some(r) = payload.get("result").and_then(|v| v.as_str()) {
                            final_response = r.to_string();
                        }
                        if let Some(ms) = payload.get("duration_ms").and_then(|v| v.as_f64()) {
                            final_duration = Some(ms / 1000.0);
                        }
                        if let Some(u) = payload.get("usage") {
                            let inp = u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                            let out = u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                            let cache = u
                                .get("cache_read_input_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            final_usage = Some(TokenUsage {
                                input_tokens: inp,
                                output_tokens: out,
                                thinking_tokens: 0,
                                cache_read_tokens: cache,
                                total_tokens: inp + out + cache,
                            });
                        }
                        if let Some(tx) = &event_tx {
                            let _ = tx.send(AgentEvent::Result {
                                conversation_id: captured_cid.clone(),
                                response: if final_response.is_empty() {
                                    streamed_text.clone()
                                } else {
                                    final_response.clone()
                                },
                                duration_secs: final_duration,
                                usage: final_usage.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        let status_res = child.wait().await;
        let stderr_lines = stderr_task.await.unwrap_or_default();
        control.set_pid(None).await;

        let exit_code = status_res.ok().and_then(|s| s.code()).unwrap_or(-1);
        if control.is_cancelled() || matches!(exit_code, 130 | 143) {
            return RunResult {
                conversation_id: captured_cid,
                response: if streamed_text.is_empty() {
                    "⏹️ Execução cancelada ou interrompida.".to_string()
                } else {
                    streamed_text
                },
                status: "CANCELLED".into(),
                error: None,
                duration_secs: final_duration,
                usage: final_usage,
            };
        }

        if exit_code != 0 && final_response.is_empty() && streamed_text.is_empty() {
            let err = if stderr_lines.is_empty() {
                format!("Claude Code exited with code {exit_code}")
            } else {
                stderr_lines.join("\n")
            };
            return RunResult {
                conversation_id: captured_cid,
                response: String::new(),
                status: "ERROR".into(),
                error: Some(err),
                duration_secs: final_duration,
                usage: final_usage,
            };
        }

        RunResult {
            conversation_id: captured_cid,
            response: if final_response.is_empty() {
                streamed_text
            } else {
                final_response
            },
            status: "SUCCESS".into(),
            error: None,
            duration_secs: final_duration,
            usage: final_usage,
        }
    }

    async fn list_models(&self) -> Vec<ModelInfo> {
        vec![
            ModelInfo {
                id: "opus".into(),
                display_name: "Claude Opus (Latest)".into(),
            },
            ModelInfo {
                id: "sonnet".into(),
                display_name: "Claude Sonnet (Latest)".into(),
            },
            ModelInfo {
                id: "haiku".into(),
                display_name: "Claude Haiku (Fast)".into(),
            },
        ]
    }

    fn list_recent_conversations(&self, limit: usize) -> Vec<RecentConversation> {
        if !self.projects_dir.is_dir() {
            return Vec::new();
        }
        let mut items: Vec<RecentConversation> = Vec::new();
        if let Ok(proj_dirs) = fs::read_dir(&self.projects_dir) {
            for proj in proj_dirs.flatten() {
                let pdir = proj.path();
                if !pdir.is_dir() {
                    continue;
                }
                if let Ok(files) = fs::read_dir(&pdir) {
                    for fentry in files.flatten() {
                        let fpath = fentry.path();
                        if fpath.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                            continue;
                        }
                        let Some(cid) = fpath.file_stem().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        let mtime = fentry
                            .metadata()
                            .ok()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0);
                        let preview = extract_claude_first_prompt(&fpath)
                            .map(|p| truncate_preview(&p, 60))
                            .unwrap_or_else(|| format!("Claude session {}", &cid[..cid.len().min(8)]));
                        let time_str = DateTime::from_timestamp_millis(mtime)
                            .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
                            .unwrap_or_default();
                        items.push(RecentConversation {
                            id: cid.to_string(),
                            timestamp_ms: mtime,
                            time_str,
                            preview,
                            workspace: pdir
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_string(),
                            is_running: false,
                            harness: "claude".to_string(),
                        });
                    }
                }
            }
        }
        items.sort_by(|a, b| b.timestamp_ms.cmp(&a.timestamp_ms));
        items.truncate(limit);
        items
    }
}

fn extract_claude_first_prompt(path: &Path) -> Option<String> {
    let f = File::open(path).ok()?;
    for line in BufReader::new(f).lines().take(50).map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("type").and_then(|t| t.as_str()) == Some("user") {
            if let Some(content) = v.get("message").and_then(|m| m.get("content")) {
                if let Some(s) = content.as_str() {
                    let clean = clean_prompt_display(s);
                    if !clean.is_empty() {
                        return Some(clean);
                    }
                } else if let Some(arr) = content.as_array() {
                    for b in arr {
                        if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                            let clean = clean_prompt_display(t);
                            if !clean.is_empty() {
                                return Some(clean);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}
