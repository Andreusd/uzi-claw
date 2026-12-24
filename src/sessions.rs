use crate::config::Config;
use crate::db::{SessionDb, SessionRecord, now_unix_f64};
use crate::harness::RunControl;
use crate::platform::sleep_inhibitor::SleepInhibitor;
use crate::terminal_runner::TerminalRunner;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Mutex, RwLock};
use tracing::error;

/// RAII guard tracking an active in-flight turn (including final Telegram message delivery)
/// so graceful reloads never exit before the response is sent.
pub struct ActiveTurnGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub struct SessionHandle {
    pub state: Arc<Mutex<SessionState>>,
    pub turn_lock: Arc<Mutex<()>>,
}

pub struct SessionState {
    pub chat_id: i64,
    pub thread_id: Option<i64>,
    pub forum_topic_id: Option<i64>,
    pub conversation_id: Option<String>,
    pub cwd: String,
    pub autopilot: bool,
    pub mode: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub harness: String,
    pub terminal_mode: bool,
    pub is_busy: bool,
    pub cancel_requested: bool,
    pub queued_count: usize,
    pub queue_generation: u64,
    pub updated_at: f64,
    pub recent_conversations: Vec<String>,
    pub runner_control: RunControl,
    pub background_controls: Vec<RunControl>,
    pub terminal_runner: TerminalRunner,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayActivity {
    pub is_running: bool,
    pub description: String,
    pub conversation_id: Option<String>,
    pub cwd: Option<String>,
    pub autopilot: Option<bool>,
    pub harness: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_key: String,
    pub chat_id: i64,
    pub thread_id: Option<i64>,
    pub conversation_id: Option<String>,
    pub cwd: String,
    pub autopilot: bool,
    pub mode: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub harness: String,
    pub terminal_mode: bool,
    pub is_busy: bool,
    pub queued_count: usize,
}

impl SessionState {
    pub fn to_record(&self) -> SessionRecord {
        SessionRecord {
            session_key: SessionDb::session_key(self.chat_id, self.thread_id),
            chat_id: self.chat_id,
            thread_id: self.thread_id,
            forum_topic_id: self.forum_topic_id,
            conversation_id: self.conversation_id.clone(),
            cwd: self.cwd.clone(),
            autopilot: self.autopilot,
            mode: self.mode.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            harness: self.harness.clone(),
            updated_at: now_unix_f64(),
        }
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            session_key: SessionDb::session_key(self.chat_id, self.thread_id),
            chat_id: self.chat_id,
            thread_id: self.thread_id,
            conversation_id: self.conversation_id.clone(),
            cwd: self.cwd.clone(),
            autopilot: self.autopilot,
            mode: self.mode.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            harness: self.harness.clone(),
            terminal_mode: self.terminal_mode,
            is_busy: self.is_busy,
            queued_count: self.queued_count,
        }
    }

    pub fn clear_queue(&mut self) {
        self.cancel_requested = true;
        self.queue_generation = self.queue_generation.wrapping_add(1);
    }

    pub fn reset_conversation(&mut self) {
        self.conversation_id = None;
        self.forum_topic_id = None;
        self.terminal_mode = false;
        self.cancel_requested = false;
        self.queue_generation = self.queue_generation.wrapping_add(1);
    }
}

pub struct SessionManager {
    db: SessionDb,
    cfg: Config,
    sleep: Arc<SleepInhibitor>,
    sessions: RwLock<HashMap<String, SessionHandle>>,
    active_turns: Arc<AtomicUsize>,
}

impl SessionManager {
    pub fn new(db: SessionDb, cfg: Config, sleep: Arc<SleepInhibitor>) -> Self {
        Self {
            db,
            cfg,
            sleep,
            sessions: RwLock::new(HashMap::new()),
            active_turns: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn begin_active_turn(&self) -> ActiveTurnGuard {
        self.active_turns.fetch_add(1, Ordering::SeqCst);
        ActiveTurnGuard {
            counter: Arc::clone(&self.active_turns),
        }
    }

    pub fn active_turn_count(&self) -> usize {
        self.active_turns.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub fn db(&self) -> &SessionDb {
        &self.db
    }

    pub async fn get_session(&self, chat_id: i64, thread_id: Option<i64>) -> SessionHandle {
        let key = SessionDb::session_key(chat_id, thread_id);
        if let Some(existing) = self.sessions.read().await.get(&key) {
            return existing.clone();
        }

        let loaded = self
            .db
            .load_session(
                chat_id,
                thread_id,
                &self.cfg.default_workspace,
                &self.cfg.default_harness,
            )
            .ok()
            .flatten();

        let state = if let Some(rec) = loaded {
            SessionState {
                chat_id,
                thread_id,
                forum_topic_id: rec.forum_topic_id,
                conversation_id: rec.conversation_id,
                cwd: rec.cwd,
                autopilot: rec.autopilot,
                mode: rec.mode,
                model: rec.model,
                effort: rec.effort,
                harness: rec.harness,
                terminal_mode: false,
                is_busy: false,
                cancel_requested: false,
                queued_count: 0,
                queue_generation: 0,
                updated_at: rec.updated_at,
                recent_conversations: Vec::new(),
                runner_control: RunControl::new(),
                background_controls: Vec::new(),
                terminal_runner: TerminalRunner::new(
                    self.cfg.default_shell.clone(),
                    Arc::clone(&self.sleep),
                ),
            }
        } else {
            SessionState {
                chat_id,
                thread_id,
                forum_topic_id: None,
                conversation_id: None,
                cwd: self.cfg.default_workspace.clone(),
                autopilot: self.cfg.autopilot_default,
                mode: self.cfg.default_mode.clone(),
                model: self.cfg.default_model.clone(),
                effort: self.cfg.default_effort.clone(),
                harness: self.cfg.default_harness.clone(),
                terminal_mode: false,
                is_busy: false,
                cancel_requested: false,
                queued_count: 0,
                queue_generation: 0,
                updated_at: now_unix_f64(),
                recent_conversations: Vec::new(),
                runner_control: RunControl::new(),
                background_controls: Vec::new(),
                terminal_runner: TerminalRunner::new(
                    self.cfg.default_shell.clone(),
                    Arc::clone(&self.sleep),
                ),
            }
        };

        let handle = SessionHandle {
            state: Arc::new(Mutex::new(state)),
            turn_lock: Arc::new(Mutex::new(())),
        };

        let mut map = self.sessions.write().await;
        map.entry(key).or_insert_with(|| handle.clone()).clone()
    }

    pub async fn save_handle(&self, handle: &SessionHandle) {
        let rec = {
            let mut st = handle.state.lock().await;
            st.updated_at = now_unix_f64();
            st.to_record()
        };
        if let Err(e) = self.db.save_session(&rec) {
            error!("Failed to save session {}: {e}", rec.session_key);
        }
    }

    pub async fn claim_topic(&self, chat_id: i64, thread_id: i64) -> SessionHandle {
        let handle = self.get_session(chat_id, Some(thread_id)).await;
        self.save_handle(&handle).await;
        handle
    }

    pub fn get_topic_owner(&self, chat_id: i64, thread_id: i64) -> Option<String> {
        self.db.get_topic_owner(chat_id, thread_id).ok().flatten()
    }

    pub fn mark_topic_owner(&self, chat_id: i64, thread_id: i64, owner: &str) {
        let _ = self.db.mark_topic_owner(chat_id, thread_id, owner);
    }

    pub async fn find_topic_for_conversation(&self, cid: &str) -> Option<i64> {
        let map = self.sessions.read().await;
        for h in map.values() {
            let st = h.state.lock().await;
            if st.conversation_id.as_deref() == Some(cid) {
                if let Some(ft) = st.forum_topic_id.filter(|&t| t > 1) {
                    return Some(ft);
                }
                if let Some(tid) = st.thread_id.filter(|&t| t > 1) {
                    return Some(tid);
                }
            }
        }
        drop(map);
        self.db
            .find_topic_for_conversation(cid, self.cfg.forum_group_id)
            .ok()
            .flatten()
    }

    pub async fn list_snapshots(&self, limit: usize) -> Vec<SessionSnapshot> {
        let mut by_key: HashMap<String, SessionSnapshot> = HashMap::new();
        if let Ok(db_rows) = self.db.list_sessions(limit, &self.cfg.default_harness) {
            for r in db_rows {
                by_key.insert(
                    r.session_key.clone(),
                    SessionSnapshot {
                        session_key: r.session_key,
                        chat_id: r.chat_id,
                        thread_id: r.thread_id,
                        conversation_id: r.conversation_id,
                        cwd: r.cwd,
                        autopilot: r.autopilot,
                        mode: r.mode,
                        model: r.model,
                        effort: r.effort,
                        harness: r.harness,
                        terminal_mode: false,
                        is_busy: false,
                        queued_count: 0,
                    },
                );
            }
        }
        let map = self.sessions.read().await;
        for (k, h) in map.iter() {
            let snap = h.state.lock().await.snapshot();
            by_key.insert(k.clone(), snap);
        }
        let mut out: Vec<SessionSnapshot> = by_key.into_values().collect();
        out.sort_by(|a, b| b.is_busy.cmp(&a.is_busy).then_with(|| a.session_key.cmp(&b.session_key)));
        out.truncate(limit);
        out
    }

    #[allow(dead_code)]
    pub async fn any_busy(&self) -> bool {
        if self.active_turn_count() > 0 {
            return true;
        }
        let map = self.sessions.read().await;
        for h in map.values() {
            let st = h.state.lock().await;
            if st.is_busy
                || st.queued_count > 0
                || st.runner_control.is_running().await
                || st.terminal_runner.is_running().await
            {
                return true;
            }
        }
        false
    }

    #[allow(dead_code)]
    pub async fn tray_activity(&self, active_mesh_jobs: usize) -> TrayActivity {
        let handles: Vec<SessionHandle> = self.sessions.read().await.values().cloned().collect();

        let mut latest_idle: Option<(f64, TrayActivity)> = None;

        for h in &handles {
            let st = h.state.lock().await;
            if st.terminal_runner.is_running().await {
                return TrayActivity {
                    is_running: true,
                    description: "Running Shell Command".to_string(),
                    conversation_id: st
                        .conversation_id
                        .clone()
                        .or_else(|| Some("Shell".to_string())),
                    cwd: Some(st.cwd.clone()),
                    autopilot: Some(st.autopilot),
                    harness: Some(st.harness.clone()),
                };
            }
            if st.is_busy || st.runner_control.is_running().await {
                return TrayActivity {
                    is_running: true,
                    description: format!("Processing Agent Turn ({})...", st.harness),
                    conversation_id: st
                        .conversation_id
                        .clone()
                        .or_else(|| Some("New Turn".to_string())),
                    cwd: Some(st.cwd.clone()),
                    autopilot: Some(st.autopilot),
                    harness: Some(st.harness.clone()),
                };
            }
            for bg in &st.background_controls {
                if bg.is_running().await {
                    return TrayActivity {
                        is_running: true,
                        description: format!("Processing Agent Turn ({})...", st.harness),
                        conversation_id: st
                            .conversation_id
                            .clone()
                            .or_else(|| Some("Background Turn".to_string())),
                        cwd: Some(st.cwd.clone()),
                        autopilot: Some(st.autopilot),
                        harness: Some(st.harness.clone()),
                    };
                }
            }

            let candidate = TrayActivity {
                is_running: false,
                description: "Online (Idle)".to_string(),
                conversation_id: st.conversation_id.clone(),
                cwd: Some(st.cwd.clone()),
                autopilot: Some(st.autopilot),
                harness: Some(st.harness.clone()),
            };
            let take = latest_idle
                .as_ref()
                .map(|(ts, _)| st.updated_at >= *ts)
                .unwrap_or(true);
            if take {
                latest_idle = Some((st.updated_at, candidate));
            }
        }

        if active_mesh_jobs > 0 {
            return TrayActivity {
                is_running: true,
                description: format!("Running Mesh Job ({active_mesh_jobs})"),
                conversation_id: None,
                cwd: None,
                autopilot: None,
                harness: None,
            };
        }

        if let Some((_, act)) = latest_idle {
            return act;
        }

        if let Ok(mut db_rows) = self.db.list_sessions(1, &self.cfg.default_harness) {
            if let Some(r) = db_rows.pop() {
                return TrayActivity {
                    is_running: false,
                    description: "Online (Idle)".to_string(),
                    conversation_id: r.conversation_id,
                    cwd: Some(r.cwd),
                    autopilot: Some(r.autopilot),
                    harness: Some(r.harness),
                };
            }
        }

        TrayActivity {
            is_running: false,
            description: "Online (Idle)".to_string(),
            conversation_id: None,
            cwd: None,
            autopilot: None,
            harness: None,
        }
    }

    #[allow(dead_code)]
    pub async fn interrupt_all_running(&self) -> usize {
        let handles: Vec<SessionHandle> = self.sessions.read().await.values().cloned().collect();
        let mut interrupted = 0usize;
        for h in handles {
            let (main_ctrl, bg_ctrls, term_running) = {
                let mut st = h.state.lock().await;
                let term_running = st.terminal_runner.is_running().await;
                let main_running = st.is_busy || st.runner_control.is_running().await;
                if term_running || main_running {
                    st.clear_queue();
                }
                if term_running {
                    let _ = st.terminal_runner.interrupt().await;
                    interrupted += 1;
                }
                let main_ctrl = if main_running {
                    st.runner_control.mark_cancelled();
                    Some(st.runner_control.clone())
                } else {
                    None
                };
                let mut bg_ctrls = Vec::new();
                for bg in &st.background_controls {
                    if bg.is_running().await {
                        bg.mark_cancelled();
                        bg_ctrls.push(bg.clone());
                    }
                }
                (main_ctrl, bg_ctrls, term_running)
            };
            let _ = term_running;
            if let Some(ctrl) = main_ctrl {
                let _ = ctrl.cancel().await;
                interrupted += 1;
            }
            for bg in bg_ctrls {
                let _ = bg.cancel().await;
                interrupted += 1;
            }
        }
        interrupted
    }

    #[allow(dead_code)]
    pub async fn reset_all_conversations(&self) -> usize {
        let handles: Vec<SessionHandle> = self.sessions.read().await.values().cloned().collect();
        let count = handles.len();
        for h in handles {
            {
                let mut st = h.state.lock().await;
                st.reset_conversation();
            }
            self.save_handle(&h).await;
        }
        count
    }
}
