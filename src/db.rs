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

#[cfg(test)]
mod tests {
    use super::*;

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
