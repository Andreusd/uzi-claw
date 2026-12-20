use super::{
    AgentEvent, AgentHarness, ConversationTurn, HarnessInfo, ModelInfo, RecentConversation,
    RunControl, RunRequest, RunResult, TokenUsage, clean_prompt_display, make_harness_info,
    truncate_preview,
};
use crate::config::Config;
use crate::platform::sleep_inhibitor::SleepInhibitor;
use async_trait::async_trait;
use chrono::{DateTime, Local};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use tokio::io::{AsyncBufReadExt, BufReader as AsyncBufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{Duration, timeout};
use tracing::{debug, info, warn};

static RE_ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap());
static RE_MODEL_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z0-9][a-z0-9._-]+)(?:\t+|\s{2,})(.+)$").unwrap());

pub struct AgyHarness {
    bin_path: String,
    history_file: PathBuf,
    presence_dir: PathBuf,
    brain_dir: PathBuf,
    sleep: Arc<SleepInhibitor>,
}

impl AgyHarness {
    pub fn new(cfg: &Config, sleep: Arc<SleepInhibitor>) -> Self {
        Self {
            bin_path: cfg.agy_bin_path.clone(),
            history_file: cfg.agy_history_file.clone(),
            presence_dir: cfg.agy_presence_dir.clone(),
            brain_dir: cfg.agy_brain_dir.clone(),
            sleep,
        }
    }

    fn apply_platform_flags(cmd: &mut Command) {
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
            // Prevent agy's internal background auto-updater from flashing a console window on Windows
            if std::env::var_os("AGY_CLI_DISABLE_AUTO_UPDATE").is_none() {
                cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
            }
        }
    }
}

pub fn parse_agy_models_output(raw: &str) -> Vec<ModelInfo> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for raw_line in raw.lines() {
        let seg = raw_line.rsplit('\r').next().unwrap_or(raw_line);
        let cleaned = RE_ANSI.replace_all(seg, "").trim().to_string();
        if cleaned.is_empty() {
            continue;
        }
        if let Some(cap) = RE_MODEL_LINE.captures(&cleaned) {
            let id = cap[1].trim().to_string();
            let display_name = cap[2].trim().to_string();
            if seen.insert(id.clone()) {
                models.push(ModelInfo { id, display_name });
            }
        }
    }
    models
}

#[async_trait]
impl AgentHarness for AgyHarness {
    fn id(&self) -> &'static str {
        "agy"
    }

    fn display_name(&self) -> &'static str {
        "Antigravity CLI (agy)"
    }

    fn bin_path(&self) -> &str {
        &self.bin_path
    }

    fn info(&self) -> HarnessInfo {
        make_harness_info(
            self.id(),
            self.display_name(),
            &self.bin_path,
            true,
            true,
            true,
            &["plan", "accept-edits", "auto"],
        )
    }

    async fn run(
        &self,
        req: RunRequest,
        control: RunControl,
        event_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
    ) -> RunResult {
        let _sleep_guard = self.sleep.hold("antigravity");

        let mut args = vec!["--output-format=stream-json".to_string()];
        if let Some(cid) = req.conversation_id.as_deref().filter(|s| !s.is_empty()) {
            args.push(format!("--conversation={cid}"));
        }
        if req.autopilot {
            args.push("--dangerously-skip-permissions".to_string());
        }
        if let Some(mode) = req.mode.as_deref().filter(|s| !s.is_empty()) {
            args.push(format!("--mode={mode}"));
        }
        if let Some(model) = req.model.as_deref().filter(|s| !s.is_empty()) {
            args.push(format!("--model={model}"));
        }
        if let Some(effort) = req.effort.as_deref().filter(|s| !s.is_empty()) {
            args.push(format!("--effort={effort}"));
        }
        args.push(format!("-p={}", req.prompt));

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
        Self::apply_platform_flags(&mut cmd);

        info!(
            "Executing agy in {}: conv={:?}, autopilot={}, model={:?}",
            work_dir, req.conversation_id, req.autopilot, req.model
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
                        debug!("[agy stderr] {t}");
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
                    debug!("[agy non-json] {trimmed}");
                    continue;
                };

                let event_type = payload.get("event").and_then(|v| v.as_str()).unwrap_or("");
                match event_type {
                    "init" => {
                        if let Some(cid) = payload.get("conversation_id").and_then(|v| v.as_str()) {
                            if !cid.is_empty() {
                                captured_cid = Some(cid.to_string());
                            }
                        }
                        if let Some(tx) = &event_tx {
                            let _ = tx.send(AgentEvent::Init {
                                conversation_id: captured_cid.clone(),
                                model: req.model.clone(),
                            });
                        }
                    }
                    "step_update" => {
                        let Some(step) = payload.get("step_update") else {
                            continue;
                        };
                        let step_type = step.get("step_type").and_then(|v| v.as_str()).unwrap_or("");
                        let state = step.get("state").and_then(|v| v.as_str()).unwrap_or("");

                        match step_type {
                            "agent_response" => {
                                if let Some(delta) = step.get("text_delta").and_then(|v| v.as_str())
                                {
                                    if !delta.is_empty() {
                                        streamed_text.push_str(delta);
                                        if let Some(tx) = &event_tx {
                                            let _ = tx.send(AgentEvent::TextDelta {
                                                text: delta.to_string(),
                                            });
                                        }
                                    }
                                }
                            }
                            "tool" => {
                                let tinfo = step.get("tool_info");
                                let tool_name = step
                                    .get("tool_name")
                                    .and_then(|v| v.as_str())
                                    .or_else(|| tinfo.and_then(|t| t.get("name")).and_then(|v| v.as_str()))
                                    .unwrap_or("tool")
                                    .to_string();
                                if state == "ACTIVE" {
                                    let params = tinfo
                                        .and_then(|t| t.get("parameters"))
                                        .cloned()
                                        .unwrap_or(Value::Object(Default::default()));
                                    if let Some(tx) = &event_tx {
                                        let _ = tx.send(AgentEvent::ToolStart {
                                            name: tool_name,
                                            params,
                                        });
                                    }
                                } else if state == "DONE" {
                                    let output = tinfo
                                        .and_then(|t| t.get("output"))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    if let Some(tx) = &event_tx {
                                        let _ = tx.send(AgentEvent::ToolDone {
                                            name: tool_name,
                                            output,
                                        });
                                    }
                                }
                            }
                            "thought" => {
                                if let Some(t) = step.get("text_delta").and_then(|v| v.as_str()) {
                                    if !t.is_empty() {
                                        if let Some(tx) = &event_tx {
                                            let _ = tx.send(AgentEvent::Thought {
                                                text: t.to_string(),
                                            });
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    "result" => {
                        if let Some(res) = payload.get("result") {
                            if let Some(cid) = res.get("conversation_id").and_then(|v| v.as_str()) {
                                if !cid.is_empty() {
                                    captured_cid = Some(cid.to_string());
                                }
                            }
                            if let Some(resp) = res.get("response").and_then(|v| v.as_str()) {
                                if !resp.is_empty() {
                                    final_response = resp.to_string();
                                }
                            }
                            final_duration = res.get("duration_seconds").and_then(|v| v.as_f64());
                            if let Some(u) = res.get("usage") {
                                final_usage = Some(TokenUsage {
                                    input_tokens: u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                                    output_tokens: u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                                    thinking_tokens: u.get("thinking_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                                    cache_read_tokens: u.get("cache_read_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                                    total_tokens: u.get("total_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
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
                    }
                    _ => {}
                }
            }
        }

        let status_res = child.wait().await;
        let stderr_lines = stderr_task.await.unwrap_or_default();
        control.set_pid(None).await;

        let exit_code = status_res.ok().and_then(|s| s.code()).unwrap_or(-1);
        let stderr_joined = stderr_lines.join("\n");
        let interrupted = control.is_cancelled()
            || matches!(exit_code, 130 | 143)
            || stderr_joined.to_lowercase().contains("interrupted");

        if interrupted {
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
            let err = if stderr_joined.is_empty() {
                format!("Process exited with code {exit_code}")
            } else {
                stderr_joined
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
        let mut cmd = Command::new(&self.bin_path);
        cmd.arg("models")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Self::apply_platform_flags(&mut cmd);

        match timeout(Duration::from_secs(30), cmd.output()).await {
            Ok(Ok(out)) => parse_agy_models_output(&String::from_utf8_lossy(&out.stdout)),
            Ok(Err(e)) => {
                warn!("Failed to execute `agy models`: {e}");
                Vec::new()
            }
            Err(_) => {
                warn!("Timed out waiting for `agy models`");
                Vec::new()
            }
        }
    }

    async fn get_usage(&self) -> (Option<Value>, Option<String>) {
        let mut cmd = Command::new(&self.bin_path);
        cmd.args(["--output-format=stream-json", "-p=/usage"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Self::apply_platform_flags(&mut cmd);

        let Ok(Ok(out)) = timeout(Duration::from_secs(30), cmd.output()).await else {
            return (None, None);
        };
        let stdout_str = String::from_utf8_lossy(&out.stdout);
        let mut usage_data: Option<Value> = None;
        let mut raw_response = String::new();

        for line in stdout_str.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(payload) = serde_json::from_str::<Value>(trimmed) {
                match payload.get("event").and_then(|v| v.as_str()) {
                    Some("command_result") => {
                        if let Some(c) = payload.get("command") {
                            if c.get("name").and_then(|v| v.as_str()) == Some("usage") {
                                usage_data = c.get("data").cloned();
                            }
                        }
                    }
                    Some("result") => {
                        if let Some(r) = payload
                            .get("result")
                            .and_then(|v| v.get("response"))
                            .and_then(|v| v.as_str())
                        {
                            raw_response = r.trim().to_string();
                        }
                    }
                    _ => {}
                }
            }
        }

        if usage_data.is_none() && raw_response.is_empty() && !stdout_str.trim().is_empty() {
            raw_response = stdout_str.trim().to_string();
        }
        (
            usage_data,
            if raw_response.is_empty() {
                None
            } else {
                Some(raw_response)
            },
        )
    }

    fn list_recent_conversations(&self, limit: usize) -> Vec<RecentConversation> {
        let mut conv_map: HashMap<String, RecentConversation> = HashMap::new();

        // 1. Scan brain transcripts
        if self.brain_dir.is_dir() {
            if let Ok(entries) = fs::read_dir(&self.brain_dir) {
                let mut dirs: Vec<(PathBuf, std::time::SystemTime)> = entries
                    .flatten()
                    .filter_map(|e| {
                        let p = e.path();
                        if p.is_dir() {
                            let mtime = e.metadata().ok()?.modified().ok()?;
                            Some((p, mtime))
                        } else {
                            None
                        }
                    })
                    .collect();
                dirs.sort_by(|a, b| b.1.cmp(&a.1));

                for (cdir, mtime) in dirs.into_iter().take(40) {
                    let cid = cdir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    let tpath = cdir.join(".system_generated/logs/transcript.jsonl");
                    if !tpath.is_file() {
                        continue;
                    }
                    let default_ts = mtime
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    let (first_p, latest_p, ts) = extract_agy_transcript_prompts(&tpath, default_ts);
                    if let Some(chosen) = first_p.or(latest_p) {
                        conv_map.insert(
                            cid.clone(),
                            RecentConversation {
                                id: cid,
                                timestamp_ms: ts,
                                time_str: String::new(),
                                preview: truncate_preview(&chosen, 60),
                                workspace: String::new(),
                                is_running: false,
                                harness: "agy".to_string(),
                            },
                        );
                    }
                }
            }
        }

        // 2. Merge history.jsonl
        if let Ok(f) = File::open(&self.history_file) {
            for line in BufReader::new(f).lines().map_while(Result::ok) {
                let Ok(entry) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(cid) = entry.get("conversationId").and_then(|v| v.as_str()) else {
                    continue;
                };
                let ts = entry.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
                let display = entry
                    .get("display")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let ws = entry
                    .get("workspace")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(existing) = conv_map.get_mut(cid) {
                    existing.timestamp_ms = existing.timestamp_ms.max(ts);
                    if !ws.is_empty() {
                        existing.workspace = ws;
                    }
                    if existing.preview.is_empty() && !display.is_empty() {
                        existing.preview = truncate_preview(display, 60);
                    }
                } else if !display.is_empty() {
                    conv_map.insert(
                        cid.to_string(),
                        RecentConversation {
                            id: cid.to_string(),
                            timestamp_ms: ts,
                            time_str: String::new(),
                            preview: truncate_preview(display, 60),
                            workspace: ws,
                            is_running: false,
                            harness: "agy".to_string(),
                        },
                    );
                }
            }
        }

        let mut list: Vec<RecentConversation> = conv_map.into_values().collect();
        list.sort_by(|a, b| b.timestamp_ms.cmp(&a.timestamp_ms));
        list.truncate(limit);
        for item in &mut list {
            if item.timestamp_ms > 0 {
                if let Some(dt) = DateTime::from_timestamp_millis(item.timestamp_ms) {
                    item.time_str = dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string();
                }
            }
            item.is_running = self.is_conversation_running(&item.id);
        }
        list
    }

    fn get_conversation_first_prompt(&self, cid: &str) -> Option<String> {
        let tpath = self
            .brain_dir
            .join(cid)
            .join(".system_generated/logs/transcript.jsonl");
        if tpath.is_file() {
            let (first, _, _) = extract_agy_transcript_prompts(&tpath, 0);
            if first.is_some() {
                return first;
            }
        }
        if let Ok(f) = File::open(&self.history_file) {
            for line in BufReader::new(f).lines().map_while(Result::ok) {
                if !line.contains(cid) {
                    continue;
                }
                if let Ok(entry) = serde_json::from_str::<Value>(&line) {
                    if entry.get("conversationId").and_then(|v| v.as_str()) == Some(cid) {
                        if let Some(d) = entry.get("display").and_then(|v| v.as_str()) {
                            let d = d.trim();
                            if !d.is_empty() && !d.starts_with('/') {
                                return Some(d.to_string());
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn get_conversation_turns(&self, cid: &str, max_turns: usize) -> Vec<ConversationTurn> {
        let tpath = self
            .brain_dir
            .join(cid)
            .join(".system_generated/logs/transcript.jsonl");
        let Ok(f) = File::open(&tpath) else {
            return Vec::new();
        };

        let mut turns = Vec::new();
        let mut cur_user: Option<String> = None;
        let mut cur_asst: Option<String> = None;
        let mut tools: Vec<String> = Vec::new();

        for line in BufReader::new(f).lines().map_while(Result::ok) {
            let Ok(entry) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match entry.get("type").and_then(|v| v.as_str()) {
                Some("USER_INPUT") => {
                    if cur_user.is_some() || cur_asst.is_some() {
                        turns.push(ConversationTurn {
                            user: clean_prompt_display(cur_user.as_deref().unwrap_or("")),
                            assistant: cur_asst.unwrap_or_default().trim().to_string(),
                            tools: std::mem::take(&mut tools),
                        });
                    }
                    cur_user = entry
                        .get("content")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    cur_asst = None;
                }
                Some("PLANNER_RESPONSE") => {
                    if let Some(c) = entry.get("content").and_then(|v| v.as_str()) {
                        if !c.is_empty() {
                            cur_asst = Some(c.to_string());
                        }
                    }
                    if let Some(arr) = entry.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc in arr {
                            if let Some(name) = tc.get("name").and_then(|v| v.as_str()) {
                                if !tools.iter().any(|t| t == name) {
                                    tools.push(name.to_string());
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if cur_user.is_some() || cur_asst.is_some() {
            turns.push(ConversationTurn {
                user: clean_prompt_display(cur_user.as_deref().unwrap_or("")),
                assistant: cur_asst.unwrap_or_default().trim().to_string(),
                tools,
            });
        }

        turns.retain(|t| !t.user.is_empty() || !t.assistant.is_empty());
        if turns.len() > max_turns {
            turns.split_off(turns.len() - max_turns)
        } else {
            turns
        }
    }

    fn is_conversation_running(&self, cid: &str) -> bool {
        let lock_path = self.presence_dir.join(format!("{cid}.lock"));
        if !lock_path.exists() {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            if let Ok(f) = fs::OpenOptions::new().read(true).write(true).open(&lock_path) {
                let res = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if res != 0 {
                    return true;
                }
                unsafe {
                    libc::flock(f.as_raw_fd(), libc::LOCK_UN);
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const ERROR_SHARING_VIOLATION: i32 = 32;
            const ERROR_LOCK_VIOLATION: i32 = 33;
            match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&lock_path)
            {
                Ok(_) => return false,
                Err(e) => {
                    if matches!(
                        e.raw_os_error(),
                        Some(ERROR_SHARING_VIOLATION) | Some(ERROR_LOCK_VIOLATION)
                    ) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn extract_agy_transcript_prompts(path: &Path, default_ts: i64) -> (Option<String>, Option<String>, i64) {
    let mut first = None;
    let mut latest = None;
    let mut ts = default_ts;
    let Ok(f) = File::open(path) else {
        return (None, None, ts);
    };
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if !line.contains("\"USER_INPUT\"") {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<Value>(&line) {
            if entry.get("type").and_then(|v| v.as_str()) == Some("USER_INPUT") {
                if let Some(content) = entry.get("content").and_then(|v| v.as_str()) {
                    let cleaned = clean_prompt_display(content);
                    if !cleaned.is_empty() && cleaned != "Reply with the single word: PONG" {
                        if first.is_none() {
                            first = Some(cleaned.clone());
                        }
                        latest = Some(cleaned);
                        if let Some(ca) = entry.get("created_at").and_then(|v| v.as_str()) {
                            if let Ok(dt) = DateTime::parse_from_rfc3339(ca) {
                                ts = ts.max(dt.timestamp_millis());
                            }
                        }
                    }
                }
            }
        }
    }
    (first, latest, ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_models_both_tab_and_spaces() {
        let raw = "\r⠋ Fetching...\rgemini-4-neon-high\tGemini Neon (High)\ngemini-helium-xhigh   Gemini Helium (XHigh)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
        let models = parse_agy_models_output(raw);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "gemini-4-neon-high");
        assert_eq!(models[1].id, "gemini-helium-xhigh");
        assert_eq!(models[2].display_name, "Claude Opus 5.5 (High)");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn detects_windows_presence_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("conv-123.lock");
        fs::write(&lock_path, b"").unwrap();

        let h = AgyHarness {
            bin_path: "agy".to_string(),
            history_file: dir.path().join("history.jsonl"),
            presence_dir: dir.path().to_path_buf(),
            brain_dir: dir.path().join("brain"),
            sleep: SleepInhibitor::new(false),
        };

        assert!(!h.is_conversation_running("conv-123"));

        let _held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert!(h.is_conversation_running("conv-123"));
    }
}
