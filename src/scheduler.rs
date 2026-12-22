use crate::config::Config;
use crate::db::{ScheduleDb, ScheduleRecord, now_unix_f64};
use crate::formatters::{LiveStatusTracker, TELEGRAM_MAX_LENGTH, split_message};
use crate::harness::{AgentEvent, HarnessRegistry, RunControl, RunRequest};
use crate::sessions::SessionManager;
use crate::telegram::api::TelegramClient;
use crate::telegram::forum::{
    apply_topic_name_prefix, generate_topic_name, get_topic_icon_id,
};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use cron::Schedule as CronSchedule;
use regex::Regex;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use tokio::sync::{Mutex, mpsc};
use tokio::time::{Duration, Instant};
use tracing::{info, warn};

static RE_REL_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\d+)\s*([smhdw]?)$").unwrap());

pub fn parse_relative_time(expr: &str, base_time: Option<f64>) -> Option<f64> {
    let clean = expr.trim().to_lowercase();
    let base = base_time.unwrap_or_else(now_unix_f64);
    let cap = RE_REL_TIME.captures(&clean)?;
    let val: f64 = cap[1].parse().ok()?;
    let unit = cap.get(2).map(|m| m.as_str()).unwrap_or("s");
    let mult = match unit {
        "m" => 60.0,
        "h" => 3600.0,
        "d" => 86400.0,
        "w" => 604800.0,
        _ => 1.0,
    };
    Some(base + val * mult)
}

pub fn parse_datetime_str(expr: &str) -> Option<f64> {
    let clean = expr.trim();
    let formats = [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%d/%m/%Y %H:%M:%S",
        "%d/%m/%Y %H:%M",
    ];
    for fmt in formats {
        if let Ok(naive) = NaiveDateTime::parse_from_str(clean, fmt) {
            if let Some(local_dt) = Local.from_local_datetime(&naive).single() {
                return Some(local_dt.timestamp() as f64);
            }
        }
    }
    None
}

/// Convert standard 5-field cron (min hour dom mon dow) to 6-field (sec min hour dom mon dow) for the `cron` crate.
pub fn normalize_cron_expr(expr: &str) -> String {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() == 5 {
        // Note: `cron` crate expects 1-7 or SUN-SAT; 0 (Sunday) -> 7
        let dow = if parts[4] == "0" { "7" } else { parts[4] };
        format!("0 {} {} {} {} {}", parts[0], parts[1], parts[2], parts[3], dow)
    } else {
        expr.trim().to_string()
    }
}

pub fn compute_next_run(schedule_type: &str, expression: &str, base_time: Option<f64>) -> Option<f64> {
    let base = base_time.unwrap_or_else(now_unix_f64);
    match schedule_type.trim().to_lowercase().as_str() {
        "cron" => {
            let norm = normalize_cron_expr(expression);
            let sched = CronSchedule::from_str(&norm).ok()?;
            let base_dt = DateTime::from_timestamp(base as i64, 0)?.with_timezone(&Local);
            let next = sched.after(&base_dt).next()?;
            Some(next.timestamp() as f64)
        }
        "once" => {
            if let Some(rel) = parse_relative_time(expression, Some(base)) {
                return Some(rel);
            }
            if let Ok(ts) = expression.trim().parse::<f64>() {
                return Some(ts);
            }
            parse_datetime_str(expression)
        }
        _ => None,
    }
}

pub fn format_timestamp(ts: Option<f64>) -> String {
    let Some(v) = ts.filter(|&x| x > 0.0) else {
        return "N/A".to_string();
    };
    DateTime::from_timestamp(v as i64, 0)
        .map(|dt| {
            dt.with_timezone(&Local)
                .format("%d/%m/%Y %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| format!("{v:.0}"))
}

pub struct SchedulerService {
    db: ScheduleDb,
    cfg: Config,
    harnesses: Arc<HarnessRegistry>,
    sessions: Arc<SessionManager>,
    tg: Option<Arc<TelegramClient>>,
    active_controls: Arc<Mutex<HashMap<i64, (i64, Option<i64>, RunControl)>>>,
}

impl SchedulerService {
    pub fn new(
        db: ScheduleDb,
        cfg: Config,
        harnesses: Arc<HarnessRegistry>,
        sessions: Arc<SessionManager>,
        tg: Option<Arc<TelegramClient>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            cfg,
            harnesses,
            sessions,
            tg,
            active_controls: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn db(&self) -> &ScheduleDb {
        &self.db
    }

    pub fn start_background(self: &Arc<Self>) {
        let svc = Arc::clone(self);
        let interval = self.cfg.schedule_check_interval;
        tokio::spawn(async move {
            info!("Scheduler loop started (interval={}s)", interval);
            loop {
                let now = now_unix_f64();
                if let Ok(due) = svc.db.get_due_schedules(now) {
                    for job in due {
                        let next_run = if job.schedule_type == "cron" {
                            compute_next_run("cron", &job.expression, Some(now + 1.0))
                        } else {
                            None
                        };
                        let _ = svc.db.update_after_run(job.id, now, next_run);
                        let svc_c = Arc::clone(&svc);
                        tokio::spawn(async move {
                            svc_c.execute_job(job, false).await;
                        });
                    }
                }
                tokio::time::sleep(Duration::from_secs(interval)).await;
            }
        });
    }

    pub async fn cancel_active_jobs_for_chat(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
    ) -> Vec<i64> {
        let mut cancelled = Vec::new();
        let controls: Vec<(i64, RunControl)> = {
            let map = self.active_controls.lock().await;
            map.iter()
                .filter(|(_, (cid, tid, _))| {
                    *cid == chat_id && (thread_id.is_none() || *tid == thread_id)
                })
                .map(|(id, (_, _, ctrl))| (*id, ctrl.clone()))
                .collect()
        };
        for (id, ctrl) in controls {
            if ctrl.cancel().await {
                cancelled.push(id);
            }
        }
        cancelled
    }

    pub async fn execute_job(self: &Arc<Self>, job: ScheduleRecord, is_manual: bool) {
        let control = RunControl::new();
        let mut target_thread_id = job.forum_topic_id;

        if let Some(tg) = &self.tg {
            if target_thread_id.is_none() && self.cfg.forum_group_id == Some(job.chat_id) {
                let base_title = generate_topic_name(
                    if job.human_desc.is_empty() {
                        &job.prompt
                    } else {
                        &job.human_desc
                    },
                    "Agendamento",
                );
                let topic_name = apply_topic_name_prefix(&base_title, &self.cfg.topic_name_prefix);
                let icon_id = get_topic_icon_id(
                    Some(if job.human_desc.is_empty() {
                        &job.prompt
                    } else {
                        &job.human_desc
                    }),
                    None,
                );
                if let Ok(topic) = tg
                    .create_forum_topic(job.chat_id, &topic_name, Some(icon_id))
                    .await
                {
                    target_thread_id = Some(topic.message_thread_id);
                    let _ = self.db.set_forum_topic_id(job.id, topic.message_thread_id);
                    let _ = self.sessions.claim_topic(job.chat_id, topic.message_thread_id).await;
                }
            }
        }

        let session = self.sessions.get_session(job.chat_id, target_thread_id).await;
        let my_gen = {
            let mut st = session.state.lock().await;
            st.queued_count += 1;
            st.queue_generation
        };

        let _turn_guard = session.turn_lock.lock().await;

        let (cancelled_before_start, req_params, harness_id) = {
            let mut st = session.state.lock().await;
            st.queued_count = st.queued_count.saturating_sub(1);
            if st.cancel_requested || st.queue_generation != my_gen {
                st.cancel_requested = false;
                (true, None, st.harness.clone())
            } else {
                st.is_busy = true;
                st.cancel_requested = false;
                st.runner_control = control.clone();

                let cwd = job
                    .target_cwd
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| st.cwd.clone());

                let full_prompt = format!(
                    "[Context: Scheduled Task #{} triggered {} via UziClaw Scheduler. \
                     Description: {}. \
                     Please execute the requested action and report concise results to the user.]\n\n{}",
                    job.id,
                    if is_manual { "manually" } else { "automatically" },
                    job.human_desc,
                    job.prompt
                );

                (
                    false,
                    Some(RunRequest {
                        prompt: full_prompt,
                        conversation_id: st.conversation_id.clone(),
                        cwd,
                        autopilot: true,
                        mode: st.mode.clone(),
                        model: st.model.clone(),
                        effort: st.effort.clone(),
                    }),
                    st.harness.clone(),
                )
            }
        };

        if cancelled_before_start {
            info!("Scheduled task #{} dropped because queue was cancelled.", job.id);
            return;
        }

        {
            self.active_controls.lock().await.insert(
                job.id,
                (job.chat_id, target_thread_id, control.clone()),
            );
        }

        let header = format!(
            "⏰ **Scheduled Task #{}**{}\n_{}_",
            job.id,
            if is_manual { " (manual)" } else { "" },
            job.human_desc
        );

        let status_msg = if let Some(tg) = &self.tg {
            tg.safe_send_silent(
                job.chat_id,
                &format!("{header}\n\n⏳ _Executando..._"),
                target_thread_id,
                Some(TelegramClient::interrupt_keyboard()),
            )
            .await
            .ok()
        } else {
            None
        };

        let typing_guard = self
            .tg
            .as_ref()
            .map(|tg| tg.start_typing(job.chat_id, target_thread_id));

        let harness = self.harnesses.get_or_default(&harness_id);
        let req = req_params.unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();
        let tg_stream = self.tg.clone();
        let status_msg_id = status_msg.as_ref().map(|m| m.message_id);
        let chat_id = job.chat_id;
        let header_c = header.clone();

        let stream_task = tokio::spawn(async move {
            let mut tracker = LiveStatusTracker::new(Some(header_c), 3);
            let mut last_edit = Instant::now() - Duration::from_secs(10);
            while let Some(ev) = rx.recv().await {
                match ev {
                    AgentEvent::ToolStart { name, params } => tracker.on_tool_start(&name, &params),
                    AgentEvent::ToolDone { .. } => tracker.on_tool_done(),
                    AgentEvent::Thought { text } => tracker.on_thought(&text),
                    AgentEvent::TextDelta { text } => tracker.on_text_delta(&text),
                    _ => continue,
                }
                if last_edit.elapsed() >= Duration::from_millis(1600) {
                    if let (Some(tg), Some(mid)) = (&tg_stream, status_msg_id) {
                        let _ = tg
                            .safe_edit(
                                chat_id,
                                mid,
                                &tracker.build_dashboard_text(),
                                Some(TelegramClient::interrupt_keyboard()),
                            )
                            .await;
                        last_edit = Instant::now();
                    }
                }
            }
        });

        let result = harness.run(req, control, Some(tx)).await;

        let _ = stream_task.await;
        drop(typing_guard);
        self.active_controls.lock().await.remove(&job.id);

        {
            let mut st = session.state.lock().await;
            st.is_busy = false;
            if let Some(cid) = &result.conversation_id {
                st.conversation_id = Some(cid.clone());
            }
            if let Some(tid) = target_thread_id {
                st.forum_topic_id = Some(tid);
            }
        }
        self.sessions.save_handle(&session).await;

        if let Some(tg) = &self.tg {
            let is_err = result.status == "ERROR";
            let final_text = if is_err {
                format!(
                    "{header}\n\n❌ **Erro:** `{}`",
                    result.error.as_deref().unwrap_or("Unknown error")
                )
            } else if result.response.trim().is_empty() {
                format!("{header}\n\n✅ Tarefa concluída sem saída.")
            } else {
                format!("{header}\n\n{}", result.response)
            };

            let chunks = split_message(&final_text, TELEGRAM_MAX_LENGTH);
            if let Some(first) = chunks.first() {
                let mut edited = false;
                if let Some(mid) = status_msg_id {
                    edited = tg.safe_edit(job.chat_id, mid, first, None).await.is_ok();
                }
                if !edited {
                    let _ = tg.safe_send(job.chat_id, first, target_thread_id, None).await;
                }
                for chunk in chunks.iter().skip(1) {
                    let _ = tg.safe_send(job.chat_id, chunk, target_thread_id, None).await;
                }
                if edited {
                    let done_note = if is_err {
                        "❌ Tarefa agendada finalizada com erro."
                    } else {
                        "✅ Tarefa agendada concluída."
                    };
                    let _ = tg
                        .safe_send(job.chat_id, done_note, target_thread_id, None)
                        .await;
                }
            }
        }
        if result.status == "ERROR" {
            warn!("Scheduled task #{} failed: {:?}", job.id, result.error);
        } else {
            info!("Scheduled task #{} completed ({})", job.id, result.status);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_relative_and_cron_schedules() {
        assert_eq!(parse_relative_time("10m", Some(1000.0)), Some(1600.0));
        assert_eq!(parse_relative_time("2h", Some(1000.0)), Some(8200.0));
        assert!(compute_next_run("cron", "0 18 * * 5", Some(1_700_000_000.0)).is_some());
        assert_eq!(compute_next_run("once", "30s", Some(100.0)), Some(130.0));
    }
}
