use crate::config::Config;
use crate::db::{SessionDb, SessionRecord, now_unix_f64};
use crate::harness::RunControl;
use crate::platform::sleep_inhibitor::SleepInhibitor;
use crate::terminal_runner::TerminalRunner;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use tracing::error;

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
    pub recent_conversations: Vec<String>,
    pub runner_control: RunControl,
    pub background_controls: Vec<RunControl>,
    pub terminal_runner: TerminalRunner,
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
}

impl SessionManager {
    pub fn new(db: SessionDb, cfg: Config, sleep: Arc<SleepInhibitor>) -> Self {
        Self {
            db,
            cfg,
            sleep,
            sessions: RwLock::new(HashMap::new()),
        }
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
        let rec = handle.state.lock().await.to_record();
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

    pub async fn any_busy(&self) -> bool {
        let map = self.sessions.read().await;
        for h in map.values() {
            let st = h.state.lock().await;
            if st.is_busy || st.runner_control.is_running().await || st.terminal_runner.is_running().await {
                return true;
            }
        }
        false
    }
}
