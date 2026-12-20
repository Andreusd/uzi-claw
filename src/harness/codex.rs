use super::{
    AgentEvent, AgentHarness, HarnessInfo, ModelInfo, RunControl, RunRequest, RunResult,
    TokenUsage, make_harness_info,
};
use crate::config::Config;
use crate::platform::sleep_inhibitor::SleepInhibitor;
use async_trait::async_trait;
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, info};

pub struct CodexHarness {
    bin_path: String,
    sleep: Arc<SleepInhibitor>,
}

impl CodexHarness {
    pub fn new(cfg: &Config, sleep: Arc<SleepInhibitor>) -> Self {
        Self {
            bin_path: cfg.codex_bin_path.clone(),
            sleep,
        }
    }
}

#[async_trait]
impl AgentHarness for CodexHarness {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "OpenAI Codex CLI"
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
            true,
            false,
            &["auto", "plan"],
        )
    }

    async fn run(
        &self,
        req: RunRequest,
        control: RunControl,
        event_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
    ) -> RunResult {
        let _sleep_guard = self.sleep.hold("codex");

        let mut args = vec!["exec".to_string(), "--json".to_string()];
        if req.autopilot {
            args.push("--full-auto".to_string());
        }
        if let Some(model) = req.model.as_deref().filter(|s| !s.is_empty()) {
            args.push("--model".to_string());
            args.push(model.to_string());
        }
        if let Some(cid) = req.conversation_id.as_deref().filter(|s| !s.is_empty()) {
            args.push("resume".to_string());
            args.push(cid.to_string());
        }
        args.push(req.prompt.clone());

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

        info!("Executing codex in {}: conv={:?}", work_dir, req.conversation_id);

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
                let mut reader = BufReader::new(s).lines();
                while let Ok(Some(l)) = reader.next_line().await {
                    let t = l.trim().to_string();
                    if !t.is_empty() {
                        debug!("[codex stderr] {t}");
                        lines.push(t);
                    }
                }
            }
            lines
        });

        let mut captured_cid = req.conversation_id.clone();
        let mut streamed_text = String::new();
        let mut final_usage = None;

        if let Some(s) = stdout {
            let mut reader = BufReader::new(s).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let Ok(payload) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                match payload.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "thread.started" => {
                        if let Some(tid) = payload.get("thread_id").and_then(|v| v.as_str()) {
                            captured_cid = Some(tid.to_string());
                        }
                        if let Some(tx) = &event_tx {
                            let _ = tx.send(AgentEvent::Init {
                                conversation_id: captured_cid.clone(),
                                model: req.model.clone(),
                            });
                        }
                    }
                    "item.started" => {
                        if let Some(item) = payload.get("item") {
                            let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            if matches!(itype, "command_execution" | "file_change") {
                                if let Some(tx) = &event_tx {
                                    let _ = tx.send(AgentEvent::ToolStart {
                                        name: itype.to_string(),
                                        params: item.clone(),
                                    });
                                }
                            }
                        }
                    }
                    "item.completed" => {
                        if let Some(item) = payload.get("item") {
                            match item.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                                "agent_message" => {
                                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                        if !streamed_text.is_empty() {
                                            streamed_text.push('\n');
                                        }
                                        streamed_text.push_str(t);
                                        if let Some(tx) = &event_tx {
                                            let _ = tx.send(AgentEvent::TextDelta {
                                                text: t.to_string(),
                                            });
                                        }
                                    }
                                }
                                "reasoning" => {
                                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                        if let Some(tx) = &event_tx {
                                            let _ = tx.send(AgentEvent::Thought {
                                                text: t.to_string(),
                                            });
                                        }
                                    }
                                }
                                itype @ ("command_execution" | "file_change") => {
                                    let out = item
                                        .get("aggregated_output")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    if let Some(tx) = &event_tx {
                                        let _ = tx.send(AgentEvent::ToolDone {
                                            name: itype.to_string(),
                                            output: out,
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "turn.completed" => {
                        if let Some(u) = payload.get("usage") {
                            let inp = u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                            let out = u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                            let cache = u
                                .get("cached_input_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            final_usage = Some(TokenUsage {
                                input_tokens: inp,
                                output_tokens: out,
                                thinking_tokens: 0,
                                cache_read_tokens: cache,
                                total_tokens: inp + out,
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
                duration_secs: None,
                usage: final_usage,
            };
        }

        if exit_code != 0 && streamed_text.is_empty() {
            return RunResult {
                conversation_id: captured_cid,
                response: String::new(),
                status: "ERROR".into(),
                error: Some(if stderr_lines.is_empty() {
                    format!("Codex exited with code {exit_code}")
                } else {
                    stderr_lines.join("\n")
                }),
                duration_secs: None,
                usage: final_usage,
            };
        }

        RunResult {
            conversation_id: captured_cid,
            response: streamed_text,
            status: "SUCCESS".into(),
            error: None,
            duration_secs: None,
            usage: final_usage,
        }
    }

    async fn list_models(&self) -> Vec<ModelInfo> {
        vec![
            ModelInfo {
                id: "gpt-5-codex".into(),
                display_name: "GPT-5 Codex".into(),
            },
            ModelInfo {
                id: "gpt-5".into(),
                display_name: "GPT-5".into(),
            },
            ModelInfo {
                id: "o3".into(),
                display_name: "OpenAI o3".into(),
            },
            ModelInfo {
                id: "o4-mini".into(),
                display_name: "OpenAI o4-mini".into(),
            },
        ]
    }
}
