use crate::config::Config;
use crate::formatters::{TELEGRAM_MAX_LENGTH, format_usage_data, split_message};
use crate::harness::HarnessRegistry;
use crate::mesh::client::check_peer_health;
use crate::mesh::server::MeshService;
use crate::platform::autostart::{trigger_service_restart, trigger_service_stop};
use crate::platform::device_stats::format_device_stats_telegram;
use crate::scheduler::{SchedulerService, compute_next_run, format_timestamp};
use crate::sessions::{SessionHandle, SessionManager};
use crate::telegram::api::{TelegramClient, TgCallbackQuery, TgMessage};
use crate::telegram::forum::{
    FORUM_TOPIC_ICON_CHAT, apply_topic_name_prefix, generate_topic_name, get_topic_icon_id,
    is_forum_general_chat,
};
use chrono::Local;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{error, info};

pub const BOT_COMMANDS: &[(&str, &str)] = &[
    ("status", "Show session status, harness & working directory"),
    ("harness", "Switch AI CLI harness (agy/claude/codex)"),
    ("model", "Select AI model for this session"),
    ("effort", "Set reasoning effort (none/low/medium/high/xhigh/max)"),
    ("mode", "Set execution mode (plan/accept-edits/auto/clear)"),
    ("usage", "Show model quotas & limits remaining"),
    ("schedules", "View & manage scheduled tasks (no LLM)"),
    ("schedule", "Directly create a scheduled task"),
    ("device", "Check device stats (battery, CPU, RAM, disk)"),
    ("mesh", "Show LAN mesh peers & active remote jobs"),
    ("terminal", "Toggle direct terminal mode (no LLM)"),
    ("interrupt", "Interrupt current prompt"),
    ("cancel", "Cancel currently running turn"),
    ("new", "Start a fresh conversation"),
    ("recent", "View recent CLI conversations"),
    ("resume", "Resume a previous conversation (ID or number)"),
    ("cd", "Change working directory"),
    ("autopilot", "Toggle tool auto-approval (on/off)"),
    ("restart", "Restart UziClaw service"),
    ("shutdown", "Stop/shutdown UziClaw service completely"),
    ("id", "Show numeric Telegram User ID"),
    ("help", "Show help and command guide"),
];

pub const VALID_MODES: &[&str] = &["plan", "accept-edits", "auto"];
pub const VALID_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

#[derive(Clone)]
pub struct BotContext {
    pub cfg: Config,
    pub tg: Arc<TelegramClient>,
    pub harnesses: Arc<HarnessRegistry>,
    pub sessions: Arc<SessionManager>,
    pub scheduler: Arc<SchedulerService>,
    pub mesh: Arc<MeshService>,
}

pub async fn session_for_message(ctx: &BotContext, msg: &TgMessage) -> SessionHandle {
    let tid = if is_forum_general_chat(&msg.chat, Some(msg)) {
        None
    } else if msg.is_topic_message {
        msg.message_thread_id
    } else {
        None
    };
    ctx.sessions.get_session(msg.chat.id, tid).await
}

pub async fn dispatch_command(ctx: &BotContext, msg: &TgMessage, raw_cmd: &str, args: Vec<String>) {
    let base_cmd = raw_cmd
        .split('@')
        .next()
        .unwrap_or(raw_cmd)
        .trim_start_matches('/')
        .to_lowercase();

    // Support clickable suffix commands: /resume_1, /cancel_schedule_3, /run_schedule_3
    if let Some(suffix) = base_cmd.strip_prefix("resume_") {
        let mut a = args;
        if a.is_empty() {
            a.push(suffix.to_string());
        }
        cmd_resume(ctx, msg, a).await;
        return;
    }
    if let Some(suffix) = base_cmd
        .strip_prefix("cancel_schedule_")
        .or_else(|| base_cmd.strip_prefix("cancelar_agendamento_"))
    {
        let mut a = args;
        if a.is_empty() {
            a.push(suffix.to_string());
        }
        cmd_cancel_schedule(ctx, msg, a).await;
        return;
    }
    if let Some(suffix) = base_cmd.strip_prefix("run_schedule_") {
        let mut a = args;
        if a.is_empty() {
            a.push(suffix.to_string());
        }
        cmd_run_schedule(ctx, msg, a).await;
        return;
    }

    match base_cmd.as_str() {
        "start" | "help" => cmd_help(ctx, msg).await,
        "status" => cmd_status(ctx, msg).await,
        "usage" => cmd_usage(ctx, msg).await,
        "id" => cmd_id(ctx, msg).await,
        "new" | "reset" => cmd_new(ctx, msg).await,
        "cancel" => cmd_cancel(ctx, msg).await,
        "interrupt" => cmd_interrupt(ctx, msg).await,
        "device" | "stats" | "battery" => cmd_device(ctx, msg).await,
        "mesh" | "nodes" => cmd_mesh(ctx, msg).await,
        "terminal" => cmd_terminal(ctx, msg, args).await,
        "cd" => cmd_cd(ctx, msg, args).await,
        "autopilot" => cmd_autopilot(ctx, msg, args).await,
        "mode" => cmd_mode(ctx, msg, args).await,
        "model" => cmd_model(ctx, msg, args).await,
        "effort" => cmd_effort(ctx, msg, args).await,
        "harness" | "backend" => cmd_harness(ctx, msg, args).await,
        "recent" => cmd_recent(ctx, msg).await,
        "resume" => cmd_resume(ctx, msg, args).await,
        "schedules" | "agendamentos" => cmd_schedules(ctx, msg).await,
        "schedule" | "agendar" => cmd_schedule(ctx, msg, args).await,
        "cancel_schedule" | "cancelar_agendamento" => cmd_cancel_schedule(ctx, msg, args).await,
        "run_schedule" => cmd_run_schedule(ctx, msg, args).await,
        "restart" | "reiniciar" => cmd_restart(ctx, msg).await,
        "shutdown" | "desligar" | "stop" => cmd_shutdown(ctx, msg).await,
        _ => {
            let sess = session_for_message(ctx, msg).await;
            let in_term = sess.state.lock().await.terminal_mode;
            if in_term {
                if let Some(txt) = msg.text.as_deref() {
                    crate::telegram::chat::execute_terminal_command(ctx, msg, txt.trim()).await;
                    return;
                }
            }
            let _ = ctx
                .tg
                .safe_reply(msg, "❓ Unknown command. Send /help for available commands.", None)
                .await;
        }
    }
}

pub async fn dispatch_callback(ctx: &BotContext, q: &TgCallbackQuery) {
    let data = q.data.as_deref().unwrap_or("");
    let msg = q.message.as_ref();

    if matches!(data, "interrupt_task" | "task_interrupt" | "interrupt") {
        if let Some(m) = msg {
            ctx.tg.clear_reply_markup(m.chat.id, m.message_id).await;
            let sess = session_for_message(ctx, m).await;
            let tid = if m.is_topic_message { m.message_thread_id } else { None };
            let (ok, _) = interrupt_session(ctx, &sess, m.chat.id, tid).await;
            if ok {
                ctx.tg.answer_callback_query(&q.id, Some("⏹️ Interrompendo tarefa...")).await;
                let _ = ctx
                    .tg
                    .safe_edit(m.chat.id, m.message_id, "⏹️ _Interrompendo tarefa pelo usuário..._", None)
                    .await;
            } else {
                ctx.tg.answer_callback_query(&q.id, Some("⚪ Nenhuma tarefa em execução.")).await;
            }
        }
        return;
    }

    if let Some(chosen) = data.strip_prefix("model_set:") {
        if let Some(m) = msg {
            let sess = session_for_message(ctx, m).await;
            if chosen == "__clear__" {
                sess.state.lock().await.model = None;
                ctx.sessions.save_handle(&sess).await;
                ctx.tg.answer_callback_query(&q.id, Some("🔄 Model reset to default")).await;
                let _ = ctx
                    .tg
                    .safe_edit(m.chat.id, m.message_id, "🔄 **Model reset to default.**", None)
                    .await;
            } else {
                sess.state.lock().await.model = Some(chosen.to_string());
                ctx.sessions.save_handle(&sess).await;
                ctx.tg.answer_callback_query(&q.id, Some(&format!("🤖 Model: {chosen}"))).await;
                let _ = ctx
                    .tg
                    .safe_edit(m.chat.id, m.message_id, &format!("🤖 **Model set to:** `{chosen}`"), None)
                    .await;
            }
        }
        return;
    }

    if let Some(chosen) = data.strip_prefix("effort_set:") {
        if let Some(m) = msg {
            let sess = session_for_message(ctx, m).await;
            if chosen == "__clear__" {
                sess.state.lock().await.effort = None;
                ctx.sessions.save_handle(&sess).await;
                ctx.tg.answer_callback_query(&q.id, Some("🔄 Effort reset to default")).await;
                let _ = ctx
                    .tg
                    .safe_edit(
                        m.chat.id,
                        m.message_id,
                        "🔄 **Reasoning effort reset to default.**",
                        None,
                    )
                    .await;
            } else if VALID_EFFORTS.contains(&chosen) {
                sess.state.lock().await.effort = Some(chosen.to_string());
                ctx.sessions.save_handle(&sess).await;
                ctx.tg.answer_callback_query(&q.id, Some(&format!("🧠 Effort: {chosen}"))).await;
                let _ = ctx
                    .tg
                    .safe_edit(
                        m.chat.id,
                        m.message_id,
                        &format!("🧠 **Reasoning effort set to:** `{chosen}`"),
                        None,
                    )
                    .await;
            }
        }
        return;
    }

    if let Some(chosen) = data.strip_prefix("harness_set:") {
        if let Some(m) = msg {
            if let Some(h) = ctx.harnesses.get(chosen) {
                let sess = session_for_message(ctx, m).await;
                {
                    let mut st = sess.state.lock().await;
                    if st.harness != h.id() {
                        st.harness = h.id().to_string();
                        st.conversation_id = None;
                        st.model = None;
                    }
                }
                ctx.sessions.save_handle(&sess).await;
                ctx.tg
                    .answer_callback_query(&q.id, Some(&format!("🔌 Harness: {}", h.display_name())))
                    .await;
                let _ = ctx
                    .tg
                    .safe_edit(
                        m.chat.id,
                        m.message_id,
                        &format!(
                            "🔌 **Harness switched to:** `{}` ({})\n_Conversation ID and model override reset for the new harness._",
                            h.id(),
                            h.display_name()
                        ),
                        None,
                    )
                    .await;
            } else {
                ctx.tg.answer_callback_query(&q.id, Some("❌ Unknown harness")).await;
            }
        }
        return;
    }

    if let Some(job_id) = data.strip_prefix("mesh_cancel_job:") {
        let cancelled = ctx.mesh.cancel_job(job_id).await.map(|(c, _)| c).unwrap_or(false);
        if cancelled {
            ctx.tg.answer_callback_query(&q.id, Some("⏹️ Job cancelado")).await;
            if let Some(m) = msg {
                ctx.tg.clear_reply_markup(m.chat.id, m.message_id).await;
            }
        } else {
            ctx.tg.answer_callback_query(&q.id, Some("⚪ Job já finalizado ou não encontrado")).await;
        }
        return;
    }

    if let Some(id_str) = data.strip_prefix("sched_cancel:") {
        if let Ok(id) = id_str.parse::<i64>() {
            let ok = ctx.scheduler.db().cancel_schedule(id).unwrap_or(false);
            ctx.tg
                .answer_callback_query(
                    &q.id,
                    Some(if ok { "🗑️ Agendamento cancelado" } else { "⚠️ Não encontrado" }),
                )
                .await;
            if ok {
                if let Some(m) = msg {
                    let _ = ctx
                        .tg
                        .safe_edit(m.chat.id, m.message_id, &format!("🗑️ Agendamento **#{id}** cancelado."), None)
                        .await;
                }
            }
        }
        return;
    }

    if let Some(id_str) = data.strip_prefix("sched_run:") {
        if let Ok(id) = id_str.parse::<i64>() {
            if let Ok(Some(job)) = ctx.scheduler.db().get_schedule(id) {
                ctx.tg.answer_callback_query(&q.id, Some("▶️ Executando agora...")).await;
                let sched = Arc::clone(&ctx.scheduler);
                tokio::spawn(async move {
                    sched.execute_job(job, true).await;
                });
            } else {
                ctx.tg.answer_callback_query(&q.id, Some("❌ Não encontrado")).await;
            }
        }
    }
}

async fn cmd_help(ctx: &BotContext, msg: &TgMessage) {
    let _ = ctx.tg.set_my_commands_for_chat(msg.chat.id, BOT_COMMANDS).await;
    let first = msg
        .from
        .as_ref()
        .map(|u| u.first_name.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("there");
    let text = format!(
        "👋 Hello {first}!\n\n\
         I am **UziClaw (Rust v2.0)**, your multi-harness AI agent bridge.\n\
         Send me any message, photo, voice note, video, or document.\n\n\
         🛠 **Available Commands:**\n\
         • `/status` - Current session, harness, model & directory\n\
         • `/harness [agy|claude|codex]` - Switch AI CLI harness\n\
         • `/model [id|clear]` - Select or reset AI model\n\
         • `/effort [none|low|medium|high|xhigh|max|clear]` - Reasoning effort\n\
         • `/mode [plan|accept-edits|auto|clear]` - Execution mode\n\
         • `/usage` - Model quotas & limits remaining\n\
         • `/schedules` / `/schedule` - Manage scheduled tasks\n\
         • `/device` - Host stats (CPU, RAM, disk, battery)\n\
         • `/mesh` - UziMesh LAN peers & active remote jobs\n\
         • `/terminal` - Toggle direct shell mode (no LLM)\n\
         • `/interrupt` / `/cancel` - Stop running turn\n\
         • `/new` - Start a fresh conversation\n\
         • `/recent` / `/resume <id|n>` - Resume past sessions\n\
         • `/cd <path>` - Change working directory\n\
         • `/autopilot <on|off>` - Toggle tool auto-approval\n\
         • `/restart` / `/shutdown` - Service control"
    );
    let _ = ctx.tg.safe_reply(msg, &text, None).await;
}

async fn cmd_status(ctx: &BotContext, msg: &TgMessage) {
    let sess = session_for_message(ctx, msg).await;
    let snap = sess.state.lock().await.snapshot();
    let term_running = sess.state.lock().await.terminal_runner.is_running().await;
    let agent_running = snap.is_busy || sess.state.lock().await.runner_control.is_running().await;
    let harness = ctx.harnesses.get_or_default(&snap.harness);

    let mut status_str = if term_running {
        "🟢 Running (terminal)".to_string()
    } else if agent_running {
        "🟢 Running (agent)".to_string()
    } else {
        "⚪ Idle".to_string()
    };
    if snap.queued_count > 0 {
        status_str.push_str(&format!(" ({} queued)", snap.queued_count));
    }

    let cid = snap
        .conversation_id
        .as_deref()
        .unwrap_or("*(None - will create new)*");
    let uid = msg.from.as_ref().map(|u| u.id.to_string()).unwrap_or_else(|| "unknown".into());
    let text = format!(
        "📊 **UziClaw Session Status** _(Rust v2.0)_\n\n\
         • **Status:** {status_str}\n\
         • **Telegram User ID:** `{uid}`\n\
         • **Harness:** `{}` ({})\n\
         • **Conversation ID:** `{cid}`\n\
         • **Working Directory:** `{}`\n\
         • **Terminal Mode:** {}\n\
         • **Autopilot:** {}\n\
         • **Mode:** `{}`\n\
         • **Model:** `{}`\n\
         • **Effort:** `{}`\n\
         • **CLI Binary:** `{}`",
        harness.id(),
        harness.display_name(),
        snap.cwd,
        if snap.terminal_mode { "🟢 Active (shell)" } else { "⚪ Inactive (LLM)" },
        if snap.autopilot { "Enabled" } else { "Disabled" },
        snap.mode.as_deref().unwrap_or("default"),
        snap.model.as_deref().unwrap_or("default"),
        snap.effort.as_deref().unwrap_or("default"),
        harness.bin_path(),
    );
    let _ = ctx.tg.safe_reply(msg, &text, None).await;
}

async fn cmd_usage(ctx: &BotContext, msg: &TgMessage) {
    let sess = session_for_message(ctx, msg).await;
    let harness_id = sess.state.lock().await.harness.clone();
    let harness = ctx.harnesses.get_or_default(&harness_id);
    let status_msg = ctx
        .tg
        .safe_reply(msg, &format!("⏳ Fetching quota usage from `{}`...", harness.id()), None)
        .await
        .ok();
    let (data, raw) = harness.get_usage().await;
    let formatted = if let Some(val) = data {
        format_usage_data(&val)
    } else if let Some(txt) = raw {
        format!("📊 *UziClaw Quota Usage*\n\n```\n{txt}\n```")
    } else {
        format!("❌ Could not retrieve usage quota from `{}`.", harness.id())
    };
    if let Some(sm) = status_msg {
        if ctx.tg.safe_edit(sm.chat.id, sm.message_id, &formatted, None).await.is_err() {
            let _ = ctx.tg.safe_reply(msg, &formatted, None).await;
        }
    } else {
        let _ = ctx.tg.safe_reply(msg, &formatted, None).await;
    }
}

async fn cmd_id(ctx: &BotContext, msg: &TgMessage) {
    let uid = msg.from.as_ref().map(|u| u.id.to_string()).unwrap_or_else(|| "unknown".into());
    let _ = ctx
        .tg
        .safe_reply(msg, &format!("🆔 Your numeric Telegram User ID is:\n`{uid}`"), None)
        .await;
}

async fn cmd_new(ctx: &BotContext, msg: &TgMessage) {
    let is_general = is_forum_general_chat(&msg.chat, Some(msg));
    let is_private = msg.chat.chat_type.eq_ignore_ascii_case("private");
    let now_str = Local::now().format("%d/%m %H:%M").to_string();

    if is_general || !is_private {
        let topic_name =
            apply_topic_name_prefix(&format!("Nova Conversa {now_str}"), &ctx.cfg.topic_name_prefix);
        match ctx
            .tg
            .create_forum_topic(msg.chat.id, &topic_name, Some(FORUM_TOPIC_ICON_CHAT))
            .await
        {
            Ok(topic) => {
                let sess = ctx
                    .sessions
                    .claim_topic(msg.chat.id, topic.message_thread_id)
                    .await;
                sess.state.lock().await.reset_conversation();
                ctx.sessions.save_handle(&sess).await;
                if !is_general {
                    let _ = ctx
                        .tg
                        .safe_reply(msg, &format!("✨ Nova conversa iniciada no tópico **{}**.", topic.name), None)
                        .await;
                }
                let _ = ctx
                    .tg
                    .safe_send(
                        msg.chat.id,
                        "✨ **Nova conversa iniciada!**\nEnvie sua mensagem ou prompt diretamente aqui neste tópico.",
                        Some(topic.message_thread_id),
                        None,
                    )
                    .await;
                return;
            }
            Err(e) => {
                error!("Failed to create topic for /new: {e}");
            }
        }
    }

    let sess = session_for_message(ctx, msg).await;
    sess.state.lock().await.reset_conversation();
    ctx.sessions.save_handle(&sess).await;
    let _ = ctx
        .tg
        .safe_reply(msg, "✨ **Nova conversa iniciada!**\nSua próxima mensagem começará em um contexto novo.", None)
        .await;
}

pub async fn interrupt_session(
    ctx: &BotContext,
    sess: &SessionHandle,
    chat_id: i64,
    thread_id: Option<i64>,
) -> (bool, String) {
    let (term_runner, runner_ctrl, bg_ctrls, is_busy) = {
        let st = sess.state.lock().await;
        (
            st.terminal_runner.clone(),
            st.runner_control.clone(),
            st.background_controls.clone(),
            st.is_busy,
        )
    };
    if term_runner.is_running().await && term_runner.interrupt().await {
        return (true, "⏹️ Sent interrupt (Ctrl+C / SIGINT) to running terminal command.".into());
    }
    if runner_ctrl.is_running().await && runner_ctrl.interrupt().await {
        return (true, "⏹️ Interrupted active agent turn.".into());
    }
    for bg in bg_ctrls {
        if bg.is_running().await && bg.interrupt().await {
            return (true, "⏹️ Interrupted background agent turn.".into());
        }
    }
    let scheds = ctx.scheduler.cancel_active_jobs_for_chat(chat_id, thread_id).await;
    if !scheds.is_empty() {
        let ids: Vec<String> = scheds.into_iter().map(|i| format!("#{i}")).collect();
        return (true, format!("⏹️ Interrupted active scheduled task(s) ({}).", ids.join(", ")));
    }
    if is_busy {
        sess.state.lock().await.cancel_requested = true;
        return (true, "⏹️ Interrupted pending prompt before startup.".into());
    }
    (false, "⚪ No task or prompt is currently running.".into())
}

async fn cmd_interrupt(ctx: &BotContext, msg: &TgMessage) {
    let sess = session_for_message(ctx, msg).await;
    let tid = if msg.is_topic_message { msg.message_thread_id } else { None };
    let (_, reply) = interrupt_session(ctx, &sess, msg.chat.id, tid).await;
    let _ = ctx.tg.safe_reply(msg, &reply, None).await;
}

async fn cmd_cancel(ctx: &BotContext, msg: &TgMessage) {
    let sess = session_for_message(ctx, msg).await;
    let tid = if msg.is_topic_message { msg.message_thread_id } else { None };
    let (had_queued, term_runner, runner_ctrl, bg_ctrls, is_busy) = {
        let mut st = sess.state.lock().await;
        let q = st.queued_count > 0;
        if q {
            st.clear_queue();
        }
        (
            q,
            st.terminal_runner.clone(),
            st.runner_control.clone(),
            std::mem::take(&mut st.background_controls),
            st.is_busy,
        )
    };
    if term_runner.is_running().await && term_runner.cancel().await {
        let _ = ctx.tg.safe_reply(msg, "⏹️ Cancelled running terminal command.", None).await;
        return;
    }
    let mut cancelled_any = false;
    if runner_ctrl.is_running().await && runner_ctrl.cancel().await {
        cancelled_any = true;
    }
    for bg in bg_ctrls {
        if bg.is_running().await && bg.cancel().await {
            cancelled_any = true;
        }
    }
    if !ctx.scheduler.cancel_active_jobs_for_chat(msg.chat.id, tid).await.is_empty() {
        cancelled_any = true;
    }
    let reply = if cancelled_any {
        "⏹️ Cancelled active agent process."
    } else if is_busy {
        sess.state.lock().await.cancel_requested = true;
        "⏹️ Cancelled pending turn."
    } else if had_queued {
        "⏹️ Cleared queued messages."
    } else {
        "⚪ No task is currently running."
    };
    let _ = ctx.tg.safe_reply(msg, reply, None).await;
}

async fn cmd_device(ctx: &BotContext, msg: &TgMessage) {
    let stats = tokio::task::spawn_blocking(format_device_stats_telegram)
        .await
        .unwrap_or_else(|_| "❌ Failed to collect device stats.".into());
    let _ = ctx.tg.safe_reply(msg, &stats, None).await;
}

async fn cmd_mesh(ctx: &BotContext, msg: &TgMessage) {
    if !ctx.mesh.is_enabled() {
        let _ = ctx
            .tg
            .safe_reply(msg, "🕸️ **UziMesh** is currently disabled (`MESH_ENABLED=false`).", None)
            .await;
        return;
    }
    let peers = ctx.mesh.get_peers().await;
    let jobs = ctx.mesh.list_jobs().await;
    let lan_ip = crate::tls::detect_lan_ip().unwrap_or_else(|| "unknown".into());
    let mut lines = vec![
        format!("🕸️ **UziMesh Status** (`{}`)", ctx.mesh.node_name()),
        format!("• **LAN Endpoint:** `http://{}:{}`", lan_ip, ctx.cfg.mesh_port),
        String::new(),
        format!("**Peers ({}):**", peers.len()),
    ];
    if peers.is_empty() {
        lines.push("_(No peers discovered yet)_".into());
    } else {
        let mut names: Vec<String> = peers.keys().cloned().collect();
        names.sort();
        for name in names {
            let p = &peers[&name];
            let (ok, _) = check_peer_health(&ctx.cfg, p).await;
            let dot = if ok { "🟢" } else { "🔴" };
            let desc = if p.desc.is_empty() {
                String::new()
            } else {
                format!(" — _{}_", p.desc)
            };
            lines.push(format!("{dot} `{}` (`{}`){desc}", p.name, p.url));
        }
    }
    let active_jobs: Vec<_> = jobs
        .iter()
        .filter(|j| matches!(j.status.as_str(), "queued" | "running"))
        .collect();
    if !active_jobs.is_empty() {
        lines.push(String::new());
        lines.push(format!("**Active Remote Jobs ({}):**", active_jobs.len()));
        for j in active_jobs {
            lines.push(format!("• `{}` from `{}` ({})", j.job_id, j.from_node, j.status));
        }
    }
    let _ = ctx.tg.safe_reply(msg, &lines.join("\n"), None).await;
}

async fn cmd_terminal(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    if !args.is_empty() {
        crate::telegram::chat::execute_terminal_command(ctx, msg, &args.join(" ")).await;
        return;
    }
    let sess = session_for_message(ctx, msg).await;
    let new_mode = {
        let mut st = sess.state.lock().await;
        st.terminal_mode = !st.terminal_mode;
        st.terminal_mode
    };
    let text = if new_mode {
        "💻 **Terminal mode ON** — messages here run directly in the shell (no LLM). Send `/terminal` again to exit."
    } else {
        "🤖 **Terminal mode OFF** — back to AI agent mode."
    };
    let _ = ctx.tg.safe_reply(msg, text, None).await;
}

async fn cmd_cd(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    if args.is_empty() {
        let _ = ctx.tg.safe_reply(msg, "Usage: `/cd <directory_path>`", None).await;
        return;
    }
    let raw = args.join(" ");
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        Config::home_dir().join(rest)
    } else if raw == "~" {
        Config::home_dir()
    } else {
        PathBuf::from(&raw)
    };
    let Ok(resolved) = expanded.canonicalize() else {
        let _ = ctx
            .tg
            .safe_reply(msg, &format!("❌ Directory does not exist:\n`{}`", expanded.display()), None)
            .await;
        return;
    };
    if !resolved.is_dir() {
        let _ = ctx
            .tg
            .safe_reply(msg, &format!("❌ Not a directory:\n`{}`", resolved.display()), None)
            .await;
        return;
    }
    let sess = session_for_message(ctx, msg).await;
    let cwd_str = resolved.to_string_lossy().to_string();
    sess.state.lock().await.cwd = cwd_str.clone();
    ctx.sessions.save_handle(&sess).await;
    let _ = ctx
        .tg
        .safe_reply(msg, &format!("📁 Working directory changed to:\n`{cwd_str}`"), None)
        .await;
}

async fn cmd_autopilot(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    let sess = session_for_message(ctx, msg).await;
    if args.is_empty() {
        let cur = if sess.state.lock().await.autopilot { "ON" } else { "OFF" };
        let _ = ctx
            .tg
            .safe_reply(msg, &format!("Autopilot is currently **{cur}**.\nUse `/autopilot on` or `/autopilot off`."), None)
            .await;
        return;
    }
    match args[0].to_lowercase().as_str() {
        "on" | "true" | "1" | "enable" => {
            sess.state.lock().await.autopilot = true;
            ctx.sessions.save_handle(&sess).await;
            let _ = ctx.tg.safe_reply(msg, "🚀 Autopilot turned **ON**.", None).await;
        }
        "off" | "false" | "0" | "disable" => {
            sess.state.lock().await.autopilot = false;
            ctx.sessions.save_handle(&sess).await;
            let _ = ctx.tg.safe_reply(msg, "🛡️ Autopilot turned **OFF**.", None).await;
        }
        _ => {
            let _ = ctx.tg.safe_reply(msg, "Usage: `/autopilot <on|off>`", None).await;
        }
    }
}

async fn cmd_mode(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    let sess = session_for_message(ctx, msg).await;
    if args.is_empty() {
        let cur = sess
            .state
            .lock()
            .await
            .mode
            .clone()
            .unwrap_or_else(|| "default".into());
        let _ = ctx
            .tg
            .safe_reply(
                msg,
                &format!("Current mode: `{cur}`\nUsage: `/mode <plan|accept-edits|auto|clear>`"),
                None,
            )
            .await;
        return;
    }
    let arg = args[0].to_lowercase();
    if matches!(arg.as_str(), "clear" | "none" | "reset" | "default") {
        sess.state.lock().await.mode = None;
        ctx.sessions.save_handle(&sess).await;
        let _ = ctx.tg.safe_reply(msg, "🔄 Mode reset to default.", None).await;
    } else if VALID_MODES.contains(&arg.as_str()) {
        sess.state.lock().await.mode = Some(arg.clone());
        ctx.sessions.save_handle(&sess).await;
        let _ = ctx.tg.safe_reply(msg, &format!("⚙️ Mode set to: `{arg}`"), None).await;
    } else {
        let _ = ctx
            .tg
            .safe_reply(msg, "Invalid mode. Choose `plan`, `accept-edits`, `auto`, or `clear`.", None)
            .await;
    }
}

async fn cmd_harness(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    let sess = session_for_message(ctx, msg).await;
    if let Some(raw) = args.first() {
        if let Some(h) = ctx.harnesses.get(raw) {
            {
                let mut st = sess.state.lock().await;
                if st.harness != h.id() {
                    st.harness = h.id().to_string();
                    st.conversation_id = None;
                    st.model = None;
                }
            }
            ctx.sessions.save_handle(&sess).await;
            let avail_note = if h.info().available {
                ""
            } else {
                "\n⚠️ _Note: binary not currently detected on PATH._"
            };
            let _ = ctx
                .tg
                .safe_reply(
                    msg,
                    &format!("🔌 Harness set to: `{}` ({}){avail_note}", h.id(), h.display_name()),
                    None,
                )
                .await;
            return;
        }
        let _ = ctx
            .tg
            .safe_reply(msg, "❌ Unknown harness. Available: `agy`, `claude`, `codex`.", None)
            .await;
        return;
    }

    let current = sess.state.lock().await.harness.clone();
    let infos = ctx.harnesses.list_infos();
    let mut rows = Vec::new();
    let mut lines = vec![
        "🔌 **Multi-Harness Selection**\n".to_string(),
        format!("• **Active:** `{current}`\n"),
    ];
    for info in &infos {
        let status = if info.available { "🟢" } else { "⚪" };
        let sel = if info.id == current { "✅ " } else { "" };
        lines.push(format!("{status} `{}` — {}", info.id, info.display_name));
        rows.push(vec![json!({
            "text": format!("{sel}{} {}", status, info.display_name),
            "callback_data": format!("harness_set:{}", info.id)
        })]);
    }
    let _ = ctx
        .tg
        .safe_reply(msg, &lines.join("\n"), Some(json!({"inline_keyboard": rows})))
        .await;
}

async fn cmd_model(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    let sess = session_for_message(ctx, msg).await;
    if let Some(arg) = args.first() {
        let clean = arg.trim();
        if matches!(clean.to_lowercase().as_str(), "clear" | "none" | "reset" | "default") {
            sess.state.lock().await.model = None;
            ctx.sessions.save_handle(&sess).await;
            let _ = ctx.tg.safe_reply(msg, "🔄 Model reset to default.", None).await;
        } else {
            sess.state.lock().await.model = Some(clean.to_string());
            ctx.sessions.save_handle(&sess).await;
            let _ = ctx.tg.safe_reply(msg, &format!("🤖 Model set to: `{clean}`"), None).await;
        }
        return;
    }

    let (harness_id, current_model) = {
        let st = sess.state.lock().await;
        (st.harness.clone(), st.model.clone())
    };
    let harness = ctx.harnesses.get_or_default(&harness_id);
    let status_msg = ctx
        .tg
        .safe_reply(msg, &format!("⏳ Fetching available models from `{}`...", harness.id()), None)
        .await
        .ok();
    let models = harness.list_models().await;

    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut row: Vec<Value> = Vec::new();
    for m in &models {
        let cb = format!("model_set:{}", m.id);
        if cb.len() > 64 {
            continue;
        }
        let prefix = if current_model.as_deref() == Some(m.id.as_str()) {
            "✅ "
        } else {
            ""
        };
        row.push(json!({"text": format!("{prefix}{}", m.display_name), "callback_data": cb}));
        if row.len() == 2 {
            rows.push(std::mem::take(&mut row));
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    let clr_pref = if current_model.is_none() { "✅ " } else { "" };
    rows.push(vec![json!({
        "text": format!("{clr_pref}🔄 Default (clear)"),
        "callback_data": "model_set:__clear__"
    })]);

    let cur = current_model.as_deref().unwrap_or("default");
    let text = format!(
        "🤖 **Model Selection** (`{}`)\n\n• **Current:** `{cur}`\nUse `/model <id>`, `/model clear`, or tap below:",
        harness.id()
    );
    let kb = json!({"inline_keyboard": rows});
    if let Some(sm) = status_msg {
        if ctx.tg.safe_edit(sm.chat.id, sm.message_id, &text, Some(kb.clone())).await.is_err() {
            let _ = ctx.tg.safe_reply(msg, &text, Some(kb)).await;
        }
    } else {
        let _ = ctx.tg.safe_reply(msg, &text, Some(kb)).await;
    }
}

async fn cmd_effort(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    let sess = session_for_message(ctx, msg).await;
    if let Some(arg) = args.first() {
        let low = arg.trim().to_lowercase();
        if matches!(low.as_str(), "clear" | "reset" | "default") {
            sess.state.lock().await.effort = None;
            ctx.sessions.save_handle(&sess).await;
            let _ = ctx.tg.safe_reply(msg, "🔄 Reasoning effort reset to default.", None).await;
            return;
        }
        if VALID_EFFORTS.contains(&low.as_str()) {
            sess.state.lock().await.effort = Some(low.clone());
            ctx.sessions.save_handle(&sess).await;
            let _ = ctx.tg.safe_reply(msg, &format!("🧠 Reasoning effort set to: `{low}`"), None).await;
            return;
        }
        let _ = ctx
            .tg
            .safe_reply(msg, "Invalid effort. Choose `none`, `low`, `medium`, `high`, `xhigh`, `max`, or `clear`.", None)
            .await;
        return;
    }

    let current = sess.state.lock().await.effort.clone();
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut row: Vec<Value> = Vec::new();
    for lvl in VALID_EFFORTS {
        let pref = if current.as_deref() == Some(*lvl) { "✅ " } else { "" };
        row.push(json!({"text": format!("{pref}{lvl}"), "callback_data": format!("effort_set:{lvl}")}));
        if row.len() == 3 {
            rows.push(std::mem::take(&mut row));
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    let clr_pref = if current.is_none() { "✅ " } else { "" };
    rows.push(vec![json!({
        "text": format!("{clr_pref}🔄 Default (clear)"),
        "callback_data": "effort_set:__clear__"
    })]);
    let text = format!(
        "🧠 **Reasoning Effort**\n\n• **Current:** `{}`\nUse `/effort <level|clear>` or tap below:",
        current.as_deref().unwrap_or("default")
    );
    let _ = ctx.tg.safe_reply(msg, &text, Some(json!({"inline_keyboard": rows}))).await;
}

async fn cmd_recent(ctx: &BotContext, msg: &TgMessage) {
    let sess = session_for_message(ctx, msg).await;
    let harness_id = sess.state.lock().await.harness.clone();
    let harness = ctx.harnesses.get_or_default(&harness_id);
    let h_clone = Arc::clone(&harness);
    let convs = tokio::task::spawn_blocking(move || h_clone.list_recent_conversations(7))
        .await
        .unwrap_or_default();
    if convs.is_empty() {
        let _ = ctx
            .tg
            .safe_reply(msg, &format!("No recent conversations found for harness `{}`.", harness.id()), None)
            .await;
        return;
    }
    sess.state.lock().await.recent_conversations = convs.iter().map(|c| c.id.clone()).collect();
    let mut lines = vec![format!("🕒 **Recent Conversations ({}):**\n", harness.id())];
    for (i, c) in convs.iter().enumerate() {
        let short = &c.id[..c.id.len().min(8)];
        let tag = if c.is_running { " 🟢 *[Running]*" } else { "" };
        lines.push(format!(
            "{}. `{short}...` ({}){tag}\n   _{}_\n   👉 /resume_{}\n",
            i + 1,
            c.time_str,
            c.preview,
            i + 1
        ));
    }
    let _ = ctx.tg.safe_reply(msg, &lines.join("\n"), None).await;
}

async fn cmd_resume(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    if args.is_empty() {
        cmd_recent(ctx, msg).await;
        return;
    }
    let sess = session_for_message(ctx, msg).await;
    let harness_id = sess.state.lock().await.harness.clone();
    let harness = ctx.harnesses.get_or_default(&harness_id);
    let raw_arg = args[0].trim();

    let cid = if let Ok(idx) = raw_arg.parse::<usize>() {
        let mut recent = sess.state.lock().await.recent_conversations.clone();
        if recent.is_empty() {
            let hc = Arc::clone(&harness);
            let convs = tokio::task::spawn_blocking(move || hc.list_recent_conversations(7))
                .await
                .unwrap_or_default();
            recent = convs.into_iter().map(|c| c.id).collect();
            sess.state.lock().await.recent_conversations = recent.clone();
        }
        if idx >= 1 && idx <= recent.len() {
            recent[idx - 1].clone()
        } else {
            let _ = ctx.tg.safe_reply(msg, "⚠️ Invalid conversation index. Check /recent.", None).await;
            return;
        }
    } else {
        raw_arg.replace('_', "-")
    };

    let is_general = is_forum_general_chat(&msg.chat, Some(msg));
    let mut target_tid = if msg.is_topic_message { msg.message_thread_id } else { None };
    let mut created_topic_name = None;

    if is_general && ctx.cfg.forum_group_id == Some(msg.chat.id) {
        if let Some(existing) = ctx.sessions.find_topic_for_conversation(&cid).await {
            target_tid = Some(existing);
        } else {
            let hc = Arc::clone(&harness);
            let cid_c = cid.clone();
            let first = tokio::task::spawn_blocking(move || hc.get_conversation_first_prompt(&cid_c))
                .await
                .ok()
                .flatten();
            let base = generate_topic_name(
                first.as_deref().unwrap_or(&format!("Conversa {}", &cid[..cid.len().min(8)])),
                "PC CLI",
            );
            let tname = apply_topic_name_prefix(&base, &ctx.cfg.topic_name_prefix);
            let icon = get_topic_icon_id(first.as_deref(), None);
            if let Ok(topic) = ctx.tg.create_forum_topic(msg.chat.id, &tname, Some(icon)).await {
                target_tid = Some(topic.message_thread_id);
                created_topic_name = Some(topic.name);
                let tsess = ctx.sessions.claim_topic(msg.chat.id, topic.message_thread_id).await;
                {
                    let mut st = tsess.state.lock().await;
                    st.conversation_id = Some(cid.clone());
                    st.harness = harness_id.clone();
                }
                ctx.sessions.save_handle(&tsess).await;
            }
        }
    } else {
        sess.state.lock().await.conversation_id = Some(cid.clone());
        ctx.sessions.save_handle(&sess).await;
    }

    let hc = Arc::clone(&harness);
    let cid_c = cid.clone();
    let turns = tokio::task::spawn_blocking(move || hc.get_conversation_turns(&cid_c, 2))
        .await
        .unwrap_or_default();

    let confirm = format!("🔄 **Conversa conectada com sucesso!**\n`{cid}`\nSua próxima mensagem continuará este contexto.");
    if is_general && target_tid.is_some() {
        for turn in &turns {
            let block = format!("👤 **Você:**\n{}\n\n🤖 **Agent:**\n{}", turn.user, turn.assistant);
            for piece in split_message(&block, TELEGRAM_MAX_LENGTH) {
                let _ = ctx.tg.safe_send(msg.chat.id, &piece, target_tid, None).await;
            }
        }
        let _ = ctx.tg.safe_send(msg.chat.id, &confirm, target_tid, None).await;
        let note = match created_topic_name {
            Some(n) => format!("🔄 Conversa conectada no novo tópico **{n}**!"),
            None => format!("🔄 Conversa conectada no tópico existente (ID `{}`).", target_tid.unwrap()),
        };
        let _ = ctx.tg.safe_reply(msg, &note, None).await;
    } else {
        let _ = ctx.tg.safe_reply(msg, &confirm, None).await;
        for turn in &turns {
            let block = format!("👤 **Você:**\n{}\n\n🤖 **Agent:**\n{}", turn.user, turn.assistant);
            for piece in split_message(&block, TELEGRAM_MAX_LENGTH) {
                let _ = ctx.tg.safe_reply(msg, &piece, None).await;
            }
        }
    }
}

async fn cmd_schedules(ctx: &BotContext, msg: &TgMessage) {
    let items = ctx
        .scheduler
        .db()
        .list_schedules(Some(msg.chat.id), true)
        .unwrap_or_default();
    if items.is_empty() {
        let _ = ctx.tg.safe_reply(msg, "⏰ No active scheduled tasks for this chat.", None).await;
        return;
    }
    let mut lines = vec!["⏰ **Active Scheduled Tasks:**\n".to_string()];
    let mut rows = Vec::new();
    for it in &items {
        lines.push(format!(
            "• **#{}** `[{}]` `{}`\n  _{}_\n  Next: `{}`",
            it.id,
            it.schedule_type.to_uppercase(),
            it.expression,
            it.human_desc,
            format_timestamp(Some(it.next_run))
        ));
        rows.push(vec![
            json!({"text": format!("▶️ Run #{}", it.id), "callback_data": format!("sched_run:{}", it.id)}),
            json!({"text": format!("🗑️ Cancel #{}", it.id), "callback_data": format!("sched_cancel:{}", it.id)}),
        ]);
    }
    let _ = ctx
        .tg
        .safe_reply(msg, &lines.join("\n"), Some(json!({"inline_keyboard": rows})))
        .await;
}

async fn cmd_schedule(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    if args.len() < 2 {
        let _ = ctx
            .tg
            .safe_reply(
                msg,
                "Usage:\n• `/schedule 10m Check disk usage`\n• `/schedule \"0 9 * * *\" Daily morning summary`",
                None,
            )
            .await;
        return;
    }
    let joined = args.join(" ");
    let (expr, prompt) = if let Some(rest) = joined.strip_prefix('"') {
        if let Some((e, p)) = rest.split_once('"') {
            (e.trim().to_string(), p.trim().to_string())
        } else {
            (args[0].clone(), args[1..].join(" "))
        }
    } else {
        (args[0].clone(), args[1..].join(" "))
    };
    if prompt.is_empty() {
        let _ = ctx.tg.safe_reply(msg, "❌ Missing prompt for schedule.", None).await;
        return;
    }
    let stype = if expr.split_whitespace().count() >= 5 {
        "cron"
    } else {
        "once"
    };
    let Some(next_run) = compute_next_run(stype, &expr, None) else {
        let _ = ctx
            .tg
            .safe_reply(msg, &format!("❌ Invalid schedule expression: `{expr}`"), None)
            .await;
        return;
    };
    let sess = session_for_message(ctx, msg).await;
    let cwd = sess.state.lock().await.cwd.clone();
    let tid = if msg.is_topic_message { msg.message_thread_id } else { None };
    match ctx.scheduler.db().add_schedule(
        msg.chat.id,
        &prompt,
        stype,
        &expr,
        &crate::formatters::truncate_chars(&prompt, 80),
        next_run,
        Some(&cwd),
        tid,
    ) {
        Ok(s) => {
            let _ = ctx
                .tg
                .safe_reply(
                    msg,
                    &format!(
                        "✅ **Scheduled #{}** (`{}`)\n• **Next run:** `{}`\n• **Prompt:** {}",
                        s.id,
                        s.expression,
                        format_timestamp(Some(s.next_run)),
                        s.prompt
                    ),
                    None,
                )
                .await;
        }
        Err(e) => {
            let _ = ctx.tg.safe_reply(msg, &format!("❌ Failed to create schedule: `{e}`"), None).await;
        }
    }
}

async fn cmd_cancel_schedule(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    let Some(id) = args.first().and_then(|s| s.parse::<i64>().ok()) else {
        let _ = ctx.tg.safe_reply(msg, "Usage: `/cancel_schedule <id>`", None).await;
        return;
    };
    let ok = ctx.scheduler.db().cancel_schedule(id).unwrap_or(false);
    let reply = if ok {
        format!("🗑️ Cancelled schedule **#{id}**.")
    } else {
        format!("⚠️ Schedule **#{id}** not found or already inactive.")
    };
    let _ = ctx.tg.safe_reply(msg, &reply, None).await;
}

async fn cmd_run_schedule(ctx: &BotContext, msg: &TgMessage, args: Vec<String>) {
    let Some(id) = args.first().and_then(|s| s.parse::<i64>().ok()) else {
        let _ = ctx.tg.safe_reply(msg, "Usage: `/run_schedule <id>`", None).await;
        return;
    };
    match ctx.scheduler.db().get_schedule(id) {
        Ok(Some(job)) => {
            let _ = ctx.tg.safe_reply(msg, &format!("▶️ Running schedule **#{id}** now..."), None).await;
            let sched = Arc::clone(&ctx.scheduler);
            tokio::spawn(async move {
                sched.execute_job(job, true).await;
            });
        }
        _ => {
            let _ = ctx.tg.safe_reply(msg, &format!("❌ Schedule **#{id}** not found."), None).await;
        }
    }
}

async fn cmd_restart(ctx: &BotContext, msg: &TgMessage) {
    info!("Restart requested via Telegram");
    let _ = ctx
        .tg
        .safe_reply(msg, "🔄 **Reiniciando UziClaw...**\nVoltando em instantes.", None)
        .await;
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        trigger_service_restart();
    });
}

async fn cmd_shutdown(ctx: &BotContext, msg: &TgMessage) {
    info!("Shutdown requested via Telegram");
    let _ = ctx
        .tg
        .safe_reply(msg, "🛑 **Desligando UziClaw...**", None)
        .await;
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        trigger_service_stop();
    });
}
