use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_key: String,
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
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRecord {
    pub id: i64,
    pub chat_id: i64,
    pub prompt: String,
    pub schedule_type: String,
    pub expression: String,
    pub human_desc: String,
    pub next_run: f64,
    pub last_run: Option<f64>,
    pub created_at: f64,
    pub status: String,
    pub target_cwd: Option<String>,
    pub forum_topic_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct SessionDb {
    path: PathBuf,
}

impl SessionDb {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Self { path };
        db.ensure_schema()?;
        Ok(db)
    }

    fn connect(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)
            .with_context(|| format!("Failed to open sessions DB {}", self.path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(conn)
    }

    fn ensure_schema(&self) -> Result<()> {
        let conn = self.connect()?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS sessions (
                 session_key TEXT PRIMARY KEY,
                 chat_id INTEGER NOT NULL,
                 thread_id INTEGER,
                 conversation_id TEXT,
                 cwd TEXT NOT NULL,
                 autopilot INTEGER NOT NULL,
                 mode TEXT,
                 model TEXT,
                 effort TEXT,
                 updated_at REAL NOT NULL,
                 forum_topic_id INTEGER,
                 harness TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_sessions_conversation_id ON sessions(conversation_id);
             CREATE TABLE IF NOT EXISTS topic_ownership (
                 chat_id INTEGER NOT NULL,
                 thread_id INTEGER NOT NULL,
                 owner TEXT NOT NULL,
                 updated_at REAL NOT NULL,
                 PRIMARY KEY (chat_id, thread_id)
             );",
        )?;

        // Safe migrations for existing Python UziClaw DBs
        let mut stmt = conn.prepare("PRAGMA table_info(sessions)")?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .collect();
        if !cols.iter().any(|c| c == "forum_topic_id") {
            conn.execute("ALTER TABLE sessions ADD COLUMN forum_topic_id INTEGER;", [])?;
        }
        if !cols.iter().any(|c| c == "harness") {
            conn.execute("ALTER TABLE sessions ADD COLUMN harness TEXT;", [])?;
        }
        Ok(())
    }

    pub fn session_key(chat_id: i64, thread_id: Option<i64>) -> String {
        format!("{chat_id}:{}", thread_id.unwrap_or(0))
    }

    pub fn save_session(&self, rec: &SessionRecord) -> Result<()> {
        let conn = self.connect()?;
        let now = now_unix_f64();
        conn.execute(
            "INSERT INTO sessions (
                session_key, chat_id, thread_id, conversation_id,
                cwd, autopilot, mode, model, effort, updated_at, forum_topic_id, harness
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(session_key) DO UPDATE SET
                conversation_id = excluded.conversation_id,
                cwd = excluded.cwd,
                autopilot = excluded.autopilot,
                mode = excluded.mode,
                model = excluded.model,
                effort = excluded.effort,
                updated_at = excluded.updated_at,
                forum_topic_id = excluded.forum_topic_id,
                harness = excluded.harness",
            params![
                rec.session_key,
                rec.chat_id,
                rec.thread_id,
                rec.conversation_id,
                rec.cwd,
                if rec.autopilot { 1 } else { 0 },
                rec.mode,
                rec.model,
                rec.effort,
                now,
                rec.forum_topic_id,
                rec.harness,
            ],
        )?;
        if let Some(tid) = rec.thread_id {
            if tid > 1 {
                conn.execute(
                    "INSERT INTO topic_ownership (chat_id, thread_id, owner, updated_at)
                     VALUES (?1, ?2, 'self', ?3)
                     ON CONFLICT(chat_id, thread_id) DO UPDATE SET
                        owner = 'self',
                        updated_at = excluded.updated_at",
                    params![rec.chat_id, tid, now],
                )?;
            }
        }
        Ok(())
    }

    pub fn load_session(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        default_workspace: &str,
        default_harness: &str,
    ) -> Result<Option<SessionRecord>> {
        let key = Self::session_key(chat_id, thread_id);
        let conn = self.connect()?;
        let row = conn
            .query_row(
                "SELECT conversation_id, cwd, autopilot, mode, model, effort, forum_topic_id, harness, updated_at
                 FROM sessions WHERE session_key = ?1",
                params![key],
                |r| {
                    let cwd: Option<String> = r.get(1)?;
                    let harness: Option<String> = r.get(7)?;
                    Ok(SessionRecord {
                        session_key: Self::session_key(chat_id, thread_id),
                        chat_id,
                        thread_id,
                        conversation_id: r.get(0)?,
                        cwd: cwd.filter(|s| !s.is_empty()).unwrap_or_else(|| default_workspace.to_string()),
                        autopilot: r.get::<_, i64>(2)? != 0,
                        mode: r.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty()),
                        model: r.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty()),
                        effort: r.get::<_, Option<String>>(5)?.filter(|s| !s.is_empty()),
                        forum_topic_id: r.get(6)?,
                        harness: harness
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| default_harness.to_string()),
                        updated_at: r.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_sessions(&self, limit: usize, default_harness: &str) -> Result<Vec<SessionRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT session_key, chat_id, thread_id, conversation_id, cwd, autopilot, mode, model, effort, forum_topic_id, harness, updated_at
             FROM sessions ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                let harness: Option<String> = r.get(10)?;
                Ok(SessionRecord {
                    session_key: r.get(0)?,
                    chat_id: r.get(1)?,
                    thread_id: r.get(2)?,
                    conversation_id: r.get(3)?,
                    cwd: r.get(4)?,
                    autopilot: r.get::<_, i64>(5)? != 0,
                    mode: r.get::<_, Option<String>>(6)?.filter(|s| !s.is_empty()),
                    model: r.get::<_, Option<String>>(7)?.filter(|s| !s.is_empty()),
                    effort: r.get::<_, Option<String>>(8)?.filter(|s| !s.is_empty()),
                    forum_topic_id: r.get(9)?,
                    harness: harness
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| default_harness.to_string()),
                    updated_at: r.get(11)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn get_topic_owner(&self, chat_id: i64, thread_id: i64) -> Result<Option<String>> {
        if thread_id <= 1 {
            return Ok(None);
        }
        let conn = self.connect()?;
        if let Some(owner) = conn
            .query_row(
                "SELECT owner FROM topic_ownership WHERE chat_id = ?1 AND thread_id = ?2",
                params![chat_id, thread_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            if owner == "self" || owner == "other" {
                return Ok(Some(owner));
            }
        }
        let key = Self::session_key(chat_id, Some(thread_id));
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sessions WHERE session_key = ?1 LIMIT 1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Ok(Some("self".to_string()));
        }
        Ok(None)
    }

    pub fn mark_topic_owner(&self, chat_id: i64, thread_id: i64, owner: &str) -> Result<()> {
        if thread_id <= 1 || (owner != "self" && owner != "other") {
            return Ok(());
        }
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO topic_ownership (chat_id, thread_id, owner, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat_id, thread_id) DO UPDATE SET
                owner = excluded.owner,
                updated_at = excluded.updated_at",
            params![chat_id, thread_id, owner, now_unix_f64()],
        )?;
        Ok(())
    }

    pub fn find_topic_for_conversation(
        &self,
        cid: &str,
        forum_group_id: Option<i64>,
    ) -> Result<Option<i64>> {
        let conn = self.connect()?;
        if let Some(fgid) = forum_group_id {
            if let Some(tid) = conn
                .query_row(
                    "SELECT thread_id FROM sessions
                     WHERE chat_id = ?1 AND conversation_id = ?2 AND thread_id IS NOT NULL AND thread_id > 1
                     ORDER BY updated_at DESC LIMIT 1",
                    params![fgid, cid],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            {
                return Ok(Some(tid));
            }
        }
        let tid = conn
            .query_row(
                "SELECT forum_topic_id FROM sessions
                 WHERE conversation_id = ?1 AND forum_topic_id IS NOT NULL AND forum_topic_id > 1
                 ORDER BY updated_at DESC LIMIT 1",
                params![cid],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(tid)
    }
}

#[derive(Debug, Clone)]
pub struct ScheduleDb {
    path: PathBuf,
}

impl ScheduleDb {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Self { path };
        db.ensure_schema()?;
        Ok(db)
    }

    fn connect(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)
            .with_context(|| format!("Failed to open schedules DB {}", self.path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(conn)
    }

    fn ensure_schema(&self) -> Result<()> {
        let conn = self.connect()?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS schedules (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 chat_id INTEGER NOT NULL,
                 prompt TEXT NOT NULL,
                 schedule_type TEXT NOT NULL,
                 expression TEXT NOT NULL,
                 human_desc TEXT NOT NULL,
                 next_run REAL NOT NULL,
                 last_run REAL,
                 created_at REAL NOT NULL,
                 status TEXT NOT NULL DEFAULT 'active',
                 target_cwd TEXT,
                 forum_topic_id INTEGER
             );
             CREATE INDEX IF NOT EXISTS idx_schedules_next_run ON schedules(status, next_run);",
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_schedule(
        &self,
        chat_id: i64,
        prompt: &str,
        schedule_type: &str,
        expression: &str,
        human_desc: &str,
        next_run: f64,
        target_cwd: Option<&str>,
        forum_topic_id: Option<i64>,
    ) -> Result<ScheduleRecord> {
        let conn = self.connect()?;
        let now = now_unix_f64();
        conn.execute(
            "INSERT INTO schedules (
                chat_id, prompt, schedule_type, expression, human_desc,
                next_run, last_run, created_at, status, target_cwd, forum_topic_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, 'active', ?8, ?9)",
            params![
                chat_id,
                prompt,
                schedule_type,
                expression,
                human_desc,
                next_run,
                now,
                target_cwd,
                forum_topic_id,
            ],
        )?;
        let id = conn.last_insert_rowid();
        Ok(ScheduleRecord {
            id,
            chat_id,
            prompt: prompt.to_string(),
            schedule_type: schedule_type.to_string(),
            expression: expression.to_string(),
            human_desc: human_desc.to_string(),
            next_run,
            last_run: None,
            created_at: now,
            status: "active".to_string(),
            target_cwd: target_cwd.map(|s| s.to_string()),
            forum_topic_id,
        })
    }

    pub fn list_schedules(&self, chat_id: Option<i64>, active_only: bool) -> Result<Vec<ScheduleRecord>> {
        let conn = self.connect()?;
        let sql = match (chat_id.is_some(), active_only) {
            (true, true) => "SELECT id, chat_id, prompt, schedule_type, expression, human_desc, next_run, last_run, created_at, status, target_cwd, forum_topic_id FROM schedules WHERE chat_id = ?1 AND status = 'active' ORDER BY next_run ASC",
            (true, false) => "SELECT id, chat_id, prompt, schedule_type, expression, human_desc, next_run, last_run, created_at, status, target_cwd, forum_topic_id FROM schedules WHERE chat_id = ?1 ORDER BY id DESC LIMIT 50",
            (false, true) => "SELECT id, chat_id, prompt, schedule_type, expression, human_desc, next_run, last_run, created_at, status, target_cwd, forum_topic_id FROM schedules WHERE status = 'active' ORDER BY next_run ASC",
            (false, false) => "SELECT id, chat_id, prompt, schedule_type, expression, human_desc, next_run, last_run, created_at, status, target_cwd, forum_topic_id FROM schedules ORDER BY id DESC LIMIT 50",
        };
        let mut stmt = conn.prepare(sql)?;
        let mapper = |r: &rusqlite::Row| -> rusqlite::Result<ScheduleRecord> {
            Ok(ScheduleRecord {
                id: r.get(0)?,
                chat_id: r.get(1)?,
                prompt: r.get(2)?,
                schedule_type: r.get(3)?,
                expression: r.get(4)?,
                human_desc: r.get(5)?,
                next_run: r.get(6)?,
                last_run: r.get(7)?,
                created_at: r.get(8)?,
                status: r.get(9)?,
                target_cwd: r.get(10)?,
                forum_topic_id: r.get(11)?,
            })
        };
        let rows = if let Some(cid) = chat_id {
            stmt.query_map(params![cid], mapper)?
                .filter_map(|r| r.ok())
                .collect()
        } else {
            stmt.query_map([], mapper)?
                .filter_map(|r| r.ok())
                .collect()
        };
        Ok(rows)
    }

    pub fn get_schedule(&self, id: i64) -> Result<Option<ScheduleRecord>> {
        let conn = self.connect()?;
        let row = conn
            .query_row(
                "SELECT id, chat_id, prompt, schedule_type, expression, human_desc, next_run, last_run, created_at, status, target_cwd, forum_topic_id FROM schedules WHERE id = ?1",
                params![id],
                |r| {
                    Ok(ScheduleRecord {
                        id: r.get(0)?,
                        chat_id: r.get(1)?,
                        prompt: r.get(2)?,
                        schedule_type: r.get(3)?,
                        expression: r.get(4)?,
                        human_desc: r.get(5)?,
                        next_run: r.get(6)?,
                        last_run: r.get(7)?,
                        created_at: r.get(8)?,
                        status: r.get(9)?,
                        target_cwd: r.get(10)?,
                        forum_topic_id: r.get(11)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_due_schedules(&self, now: f64) -> Result<Vec<ScheduleRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, prompt, schedule_type, expression, human_desc, next_run, last_run, created_at, status, target_cwd, forum_topic_id
             FROM schedules WHERE status = 'active' AND next_run <= ?1 ORDER BY next_run ASC",
        )?;
        let rows = stmt
            .query_map(params![now], |r| {
                Ok(ScheduleRecord {
                    id: r.get(0)?,
                    chat_id: r.get(1)?,
                    prompt: r.get(2)?,
                    schedule_type: r.get(3)?,
                    expression: r.get(4)?,
                    human_desc: r.get(5)?,
                    next_run: r.get(6)?,
                    last_run: r.get(7)?,
                    created_at: r.get(8)?,
                    status: r.get(9)?,
                    target_cwd: r.get(10)?,
                    forum_topic_id: r.get(11)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn cancel_schedule(&self, id: i64) -> Result<bool> {
        let conn = self.connect()?;
        let n = conn.execute(
            "UPDATE schedules SET status = 'cancelled' WHERE id = ?1 AND status = 'active'",
            params![id],
        )?;
        Ok(n > 0)
    }

    pub fn update_after_run(&self, id: i64, last_run: f64, next_run: Option<f64>) -> Result<()> {
        let conn = self.connect()?;
        if let Some(nr) = next_run {
            conn.execute(
                "UPDATE schedules SET last_run = ?1, next_run = ?2 WHERE id = ?3",
                params![last_run, nr, id],
            )?;
        } else {
            conn.execute(
                "UPDATE schedules SET last_run = ?1, status = 'completed' WHERE id = ?2",
                params![last_run, id],
            )?;
        }
        Ok(())
    }

    pub fn set_forum_topic_id(&self, id: i64, topic_id: i64) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE schedules SET forum_topic_id = ?1 WHERE id = ?2",
            params![topic_id, id],
        )?;
        Ok(())
    }
}

// =========================================================================
// Local Web Messenger persistence (web_chat.db)
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebAttachment {
    pub id: String,
    pub stored_name: String,
    pub name: String,
    pub path: String,
    pub mime: String,
    pub size: u64,
    /// "image" | "video" | "audio" | "file"
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebToolStep {
    pub name: String,
    pub desc: String,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebTopicRecord {
    pub id: String,
    pub title: String,
    pub pinned: bool,
    pub harness: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub autopilot: bool,
    pub cwd: String,
    pub conversation_id: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
    #[serde(default)]
    pub message_count: i64,
    #[serde(default)]
    pub last_message_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebMessageRecord {
    pub id: i64,
    pub topic_id: String,
    pub role: String,
    pub content: String,
    pub thoughts: Option<String>,
    pub tools: Vec<WebToolStep>,
    pub attachments: Vec<WebAttachment>,
    /// "done" | "running" | "queued" | "cancelled" | "error"
    pub status: String,
    pub error: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub duration_secs: Option<f64>,
    pub total_tokens: Option<i64>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone)]
pub struct WebChatDb {
    path: PathBuf,
}

impl WebChatDb {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Self { path };
        db.ensure_schema()?;
        db.recover_interrupted_runs()?;
        Ok(db)
    }

    fn connect(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)
            .with_context(|| format!("Failed to open web chat DB {}", self.path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let _ = conn.execute_batch("PRAGMA foreign_keys=ON;");
        Ok(conn)
    }

    fn ensure_schema(&self) -> Result<()> {
        let conn = self.connect()?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS web_topics (
                 id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 pinned INTEGER NOT NULL DEFAULT 0,
                 harness TEXT NOT NULL,
                 model TEXT,
                 effort TEXT,
                 mode TEXT,
                 autopilot INTEGER NOT NULL DEFAULT 1,
                 cwd TEXT NOT NULL,
                 conversation_id TEXT,
                 created_at REAL NOT NULL,
                 updated_at REAL NOT NULL
             );
             CREATE TABLE IF NOT EXISTS web_messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 topic_id TEXT NOT NULL REFERENCES web_topics(id) ON DELETE CASCADE,
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 thoughts TEXT,
                 tools_json TEXT,
                 attachments_json TEXT,
                 status TEXT NOT NULL,
                 error TEXT,
                 harness TEXT,
                 model TEXT,
                 duration_secs REAL,
                 total_tokens INTEGER,
                 created_at REAL NOT NULL,
                 updated_at REAL NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_web_messages_topic ON web_messages(topic_id, id);
             CREATE TABLE IF NOT EXISTS web_media (
                 id TEXT PRIMARY KEY,
                 stored_name TEXT NOT NULL,
                 name TEXT NOT NULL,
                 path TEXT NOT NULL,
                 mime TEXT NOT NULL,
                 size INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 created_at REAL NOT NULL
             );",
        )?;
        Ok(())
    }

    /// Marks any leftover running/queued messages from a prior process restart as cancelled.
    fn recover_interrupted_runs(&self) -> Result<()> {
        let conn = self.connect()?;
        let now = now_unix_f64();
        conn.execute(
            "UPDATE web_messages
             SET status = 'cancelled',
                 error = COALESCE(error, 'Interrupted by service restart'),
                 updated_at = ?1
             WHERE status IN ('running', 'queued')",
            params![now],
        )?;
        Ok(())
    }

    pub fn ensure_default_topic(&self, default_harness: &str, default_cwd: &str, default_autopilot: bool) -> Result<WebTopicRecord> {
        let topics = self.list_topics()?;
        if let Some(first) = topics.into_iter().next() {
            return Ok(first);
        }
        self.create_topic(
            "New Chat",
            default_harness,
            None,
            None,
            None,
            default_autopilot,
            default_cwd,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_topic(
        &self,
        title: &str,
        harness: &str,
        model: Option<&str>,
        effort: Option<&str>,
        mode: Option<&str>,
        autopilot: bool,
        cwd: &str,
        conversation_id: Option<&str>,
    ) -> Result<WebTopicRecord> {
        let conn = self.connect()?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_unix_f64();
        let clean_title = title.trim();
        let final_title = if clean_title.is_empty() { "New Chat" } else { clean_title };
        conn.execute(
            "INSERT INTO web_topics
             (id, title, pinned, harness, model, effort, mode, autopilot, cwd, conversation_id, created_at, updated_at)
             VALUES (?1, ?2, 0, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                final_title,
                harness,
                model,
                effort,
                mode,
                if autopilot { 1 } else { 0 },
                cwd,
                conversation_id,
                now,
                now
            ],
        )?;
        Ok(WebTopicRecord {
            id,
            title: final_title.to_string(),
            pinned: false,
            harness: harness.to_string(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            mode: mode.map(str::to_string),
            autopilot,
            cwd: cwd.to_string(),
            conversation_id: conversation_id.map(str::to_string),
            created_at: now,
            updated_at: now,
            message_count: 0,
            last_message_preview: None,
        })
    }

    pub fn get_topic(&self, topic_id: &str) -> Result<Option<WebTopicRecord>> {
        let conn = self.connect()?;
        let row = conn
            .query_row(
                "SELECT t.id, t.title, t.pinned, t.harness, t.model, t.effort, t.mode, t.autopilot,
                        t.cwd, t.conversation_id, t.created_at, t.updated_at,
                        (SELECT COUNT(*) FROM web_messages m WHERE m.topic_id = t.id),
                        (SELECT COALESCE(NULLIF(m.content, ''), m.error) FROM web_messages m WHERE m.topic_id = t.id ORDER BY m.id DESC LIMIT 1)
                 FROM web_topics t WHERE t.id = ?1",
                params![topic_id],
                Self::map_topic_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_topics(&self) -> Result<Vec<WebTopicRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT t.id, t.title, t.pinned, t.harness, t.model, t.effort, t.mode, t.autopilot,
                    t.cwd, t.conversation_id, t.created_at, t.updated_at,
                    (SELECT COUNT(*) FROM web_messages m WHERE m.topic_id = t.id),
                    (SELECT COALESCE(NULLIF(m.content, ''), m.error) FROM web_messages m WHERE m.topic_id = t.id ORDER BY m.id DESC LIMIT 1)
             FROM web_topics t
             ORDER BY t.pinned DESC, t.updated_at DESC",
        )?;
        let rows = stmt
            .query_map([], Self::map_topic_row)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    fn map_topic_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WebTopicRecord> {
        let preview_raw: Option<String> = r.get(13)?;
        let last_message_preview = preview_raw.map(|s| {
            let single = s.replace('\n', " ");
            let trimmed = single.trim();
            if trimmed.chars().count() > 90 {
                let head: String = trimmed.chars().take(89).collect();
                format!("{head}…")
            } else {
                trimmed.to_string()
            }
        });
        Ok(WebTopicRecord {
            id: r.get(0)?,
            title: r.get(1)?,
            pinned: r.get::<_, i64>(2)? != 0,
            harness: r.get(3)?,
            model: r.get(4)?,
            effort: r.get(5)?,
            mode: r.get(6)?,
            autopilot: r.get::<_, i64>(7)? != 0,
            cwd: r.get(8)?,
            conversation_id: r.get(9)?,
            created_at: r.get(10)?,
            updated_at: r.get(11)?,
            message_count: r.get(12)?,
            last_message_preview,
        })
    }

    pub fn update_topic(&self, rec: &WebTopicRecord) -> Result<()> {
        let conn = self.connect()?;
        let now = now_unix_f64();
        conn.execute(
            "UPDATE web_topics
             SET title = ?1, pinned = ?2, harness = ?3, model = ?4, effort = ?5,
                 mode = ?6, autopilot = ?7, cwd = ?8, conversation_id = ?9, updated_at = ?10
             WHERE id = ?11",
            params![
                rec.title,
                if rec.pinned { 1 } else { 0 },
                rec.harness,
                rec.model,
                rec.effort,
                rec.mode,
                if rec.autopilot { 1 } else { 0 },
                rec.cwd,
                rec.conversation_id,
                now,
                rec.id
            ],
        )?;
        Ok(())
    }

    pub fn touch_topic(&self, topic_id: &str, conversation_id: Option<&str>) -> Result<()> {
        let conn = self.connect()?;
        let now = now_unix_f64();
        if let Some(cid) = conversation_id {
            conn.execute(
                "UPDATE web_topics SET conversation_id = ?1, updated_at = ?2 WHERE id = ?3",
                params![cid, now, topic_id],
            )?;
        } else {
            conn.execute(
                "UPDATE web_topics SET updated_at = ?1 WHERE id = ?2",
                params![now, topic_id],
            )?;
        }
        Ok(())
    }

    pub fn delete_topic(&self, topic_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let n = conn.execute("DELETE FROM web_topics WHERE id = ?1", params![topic_id])?;
        Ok(n > 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_message(
        &self,
        topic_id: &str,
        role: &str,
        content: &str,
        attachments: &[WebAttachment],
        status: &str,
        harness: Option<&str>,
        model: Option<&str>,
    ) -> Result<WebMessageRecord> {
        let conn = self.connect()?;
        let now = now_unix_f64();
        let att_json = if attachments.is_empty() {
            None
        } else {
            Some(serde_json::to_string(attachments)?)
        };
        conn.execute(
            "INSERT INTO web_messages
             (topic_id, role, content, thoughts, tools_json, attachments_json, status, error, harness, model, duration_secs, total_tokens, created_at, updated_at)
             VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5, NULL, ?6, ?7, NULL, NULL, ?8, ?9)",
            params![topic_id, role, content, att_json, status, harness, model, now, now],
        )?;
        let id = conn.last_insert_rowid();
        conn.execute(
            "UPDATE web_topics SET updated_at = ?1 WHERE id = ?2",
            params![now, topic_id],
        )?;
        Ok(WebMessageRecord {
            id,
            topic_id: topic_id.to_string(),
            role: role.to_string(),
            content: content.to_string(),
            thoughts: None,
            tools: Vec::new(),
            attachments: attachments.to_vec(),
            status: status.to_string(),
            error: None,
            harness: harness.map(str::to_string),
            model: model.map(str::to_string),
            duration_secs: None,
            total_tokens: None,
            created_at: now,
            updated_at: now,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_message(
        &self,
        msg_id: i64,
        content: &str,
        thoughts: Option<&str>,
        tools: &[WebToolStep],
        attachments: &[WebAttachment],
        status: &str,
        error: Option<&str>,
        model: Option<&str>,
        duration_secs: Option<f64>,
        total_tokens: Option<i64>,
    ) -> Result<()> {
        let conn = self.connect()?;
        let now = now_unix_f64();
        let tools_json = if tools.is_empty() {
            None
        } else {
            Some(serde_json::to_string(tools)?)
        };
        let att_json = if attachments.is_empty() {
            None
        } else {
            Some(serde_json::to_string(attachments)?)
        };
        conn.execute(
            "UPDATE web_messages
             SET content = ?1, thoughts = ?2, tools_json = ?3, attachments_json = ?4,
                 status = ?5, error = ?6, model = COALESCE(?7, model),
                 duration_secs = ?8, total_tokens = ?9, updated_at = ?10
             WHERE id = ?11",
            params![
                content,
                thoughts,
                tools_json,
                att_json,
                status,
                error,
                model,
                duration_secs,
                total_tokens,
                now,
                msg_id
            ],
        )?;
        Ok(())
    }

    pub fn set_message_status(&self, msg_id: i64, status: &str, error: Option<&str>) -> Result<()> {
        let conn = self.connect()?;
        let now = now_unix_f64();
        conn.execute(
            "UPDATE web_messages SET status = ?1, error = COALESCE(?2, error), updated_at = ?3 WHERE id = ?4",
            params![status, error, now, msg_id],
        )?;
        Ok(())
    }

    pub fn list_messages(&self, topic_id: &str, limit: usize) -> Result<Vec<WebMessageRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, topic_id, role, content, thoughts, tools_json, attachments_json,
                    status, error, harness, model, duration_secs, total_tokens, created_at, updated_at
             FROM (
                 SELECT id, topic_id, role, content, thoughts, tools_json, attachments_json,
                        status, error, harness, model, duration_secs, total_tokens, created_at, updated_at
                 FROM web_messages
                 WHERE topic_id = ?1
                 ORDER BY id DESC
                 LIMIT ?2
             )
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![topic_id, limit as i64], |r| {
                let tools_raw: Option<String> = r.get(5)?;
                let att_raw: Option<String> = r.get(6)?;
                let tools = tools_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Vec<WebToolStep>>(s).ok())
                    .unwrap_or_default();
                let attachments = att_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Vec<WebAttachment>>(s).ok())
                    .unwrap_or_default();
                Ok(WebMessageRecord {
                    id: r.get(0)?,
                    topic_id: r.get(1)?,
                    role: r.get(2)?,
                    content: r.get(3)?,
                    thoughts: r.get(4)?,
                    tools,
                    attachments,
                    status: r.get(7)?,
                    error: r.get(8)?,
                    harness: r.get(9)?,
                    model: r.get(10)?,
                    duration_secs: r.get(11)?,
                    total_tokens: r.get(12)?,
                    created_at: r.get(13)?,
                    updated_at: r.get(14)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn save_media(&self, att: &WebAttachment) -> Result<()> {
        let conn = self.connect()?;
        let now = now_unix_f64();
        conn.execute(
            "INSERT OR REPLACE INTO web_media (id, stored_name, name, path, mime, size, kind, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                att.id,
                att.stored_name,
                att.name,
                att.path,
                att.mime,
                att.size as i64,
                att.kind,
                now
            ],
        )?;
        Ok(())
    }

    pub fn get_media(&self, media_id: &str) -> Result<Option<WebAttachment>> {
        let conn = self.connect()?;
        let row = conn
            .query_row(
                "SELECT id, stored_name, name, path, mime, size, kind FROM web_media WHERE id = ?1",
                params![media_id],
                |r| {
                    Ok(WebAttachment {
                        id: r.get(0)?,
                        stored_name: r.get(1)?,
                        name: r.get(2)?,
                        path: r.get(3)?,
                        mime: r.get(4)?,
                        size: r.get::<_, i64>(5)?.max(0) as u64,
                        kind: r.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_chat_db_topics_messages_media_and_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("web_chat.db");
        let db = WebChatDb::open(&db_path).unwrap();

        let t1 = db.ensure_default_topic("agy", "/tmp", true).unwrap();
        assert_eq!(t1.title, "New Chat");

        let mut t2 = db
            .create_topic("Rust Refactor", "claude", Some("sonnet"), Some("high"), None, true, "/tmp", None)
            .unwrap();
        t2.pinned = true;
        db.update_topic(&t2).unwrap();

        let att = WebAttachment {
            id: "att-1".into(),
            stored_name: "att-1_pic.png".into(),
            name: "pic.png".into(),
            path: "/tmp/att-1_pic.png".into(),
            mime: "image/png".into(),
            size: 1234,
            kind: "image".into(),
        };
        db.save_media(&att).unwrap();
        assert_eq!(db.get_media("att-1").unwrap().unwrap().name, "pic.png");

        let m_user = db
            .add_message(&t2.id, "user", "Check this screenshot", &[att.clone()], "done", Some("claude"), None)
            .unwrap();
        assert_eq!(m_user.attachments.len(), 1);

        let m_asst = db
            .add_message(&t2.id, "assistant", "", &[], "running", Some("claude"), None)
            .unwrap();
        assert_eq!(m_asst.status, "running");

        // Re-opening recovers interrupted 'running' runs cleanly
        let db2 = WebChatDb::open(&db_path).unwrap();
        let msgs = db2.list_messages(&t2.id, 50).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].status, "cancelled");

        // Pinned topic comes first
        let topics = db2.list_topics().unwrap();
        assert_eq!(topics.len(), 2);
        assert_eq!(topics[0].id, t2.id);
        assert!(topics[0].pinned);
        assert_eq!(topics[0].message_count, 2);

        // Cascade delete
        assert!(db2.delete_topic(&t2.id).unwrap());
        assert!(db2.list_messages(&t2.id, 50).unwrap().is_empty());
    }

    #[test]
    fn session_db_migrates_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let db = SessionDb::open(dir.path().join("sessions.db")).unwrap();
        let rec = SessionRecord {
            session_key: SessionDb::session_key(-100123, Some(42)),
            chat_id: -100123,
            thread_id: Some(42),
            forum_topic_id: Some(42),
            conversation_id: Some("conv-abc".into()),
            cwd: "/tmp".into(),
            autopilot: true,
            mode: Some("auto".into()),
            model: Some("claude-sonnet-5-5-medium".into()),
            effort: Some("high".into()),
            harness: "claude".into(),
            updated_at: now_unix_f64(),
        };
        db.save_session(&rec).unwrap();
        let loaded = db.load_session(-100123, Some(42), "/home", "agy").unwrap().unwrap();
        assert_eq!(loaded.harness, "claude");
        assert_eq!(loaded.model.as_deref(), Some("claude-sonnet-5-5-medium"));
        assert_eq!(db.get_topic_owner(-100123, 42).unwrap().as_deref(), Some("self"));
    }

    #[test]
    fn schedule_db_crud() {
        let dir = tempfile::tempdir().unwrap();
        let db = ScheduleDb::open(dir.path().join("schedules.db")).unwrap();
        let s = db
            .add_schedule(123, "say hi", "once", "10m", "Greeting", 100.0, None, None)
            .unwrap();
        assert_eq!(db.get_due_schedules(200.0).unwrap().len(), 1);
        assert!(db.cancel_schedule(s.id).unwrap());
        assert_eq!(db.get_due_schedules(200.0).unwrap().len(), 0);
    }
}
