use crate::formatters::{
    LiveStatusTracker, TELEGRAM_MAX_LENGTH, format_terminal_output, split_message,
};
use crate::harness::{AgentEvent, RunControl, RunRequest};
use crate::media::parse_media_tags;
use crate::telegram::api::{TelegramClient, TgMessage};
use crate::telegram::commands::{BotContext, session_for_message};
use crate::telegram::forum::{
    FORUM_TOPIC_ICON_CHAT, FORUM_TOPIC_ICON_TERMINAL, apply_topic_name_prefix,
    clean_prompt_for_display, format_user_prompt_preview, generate_topic_name, get_topic_icon_id,
    is_forum_general_chat, strip_bot_mention,
};
use chrono::Local;
use regex::Regex;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

static RE_STRIP_MD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[*_`#~\[\]\(\)]").unwrap());
static RE_LEAD_NUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]+\.|\-|\*)\s*").unwrap());

pub fn build_prompt_with_context(
    ctx: &BotContext,
    raw_prompt: &str,
    msg: &TgMessage,
    thread_id: Option<i64>,
    harness_id: &str,
    is_followup: bool,
) -> String {
    if !ctx.cfg.inject_telegram_context {
        return raw_prompt.to_string();
    }
    let user_str = msg
        .from
        .as_ref()
        .and_then(|u| u.username.as_ref().map(|un| format!("@{un}")))
        .unwrap_or_else(|| {
            msg.from
                .as_ref()
                .map(|u| u.first_name.clone())
                .unwrap_or_else(|| "User".into())
        });
    let chat_id = msg.chat.id;
    let tid_flag = thread_id
        .map(|t| format!(" --thread-id {t}"))
        .unwrap_or_default();

    if is_followup {
        let tid_part = thread_id
            .map(|t| format!(" thread={t}"))
            .unwrap_or_default();
        let node_part = if ctx.mesh.is_enabled() {
            format!(" node={}", ctx.mesh.node_name())
        } else {
            String::new()
        };
        return format!(
            "[Context: TG chat={chat_id}{tid_part} user={user_str}{node_part} harness={harness_id}]\n\n\
             {raw_prompt}"
        );
    }

    let mesh_note = if ctx.mesh.is_enabled() {
        format!(
            " You are node '{}' in UziMesh (LAN agent-to-agent network). \
             To check online peers run 'uziclaw mesh peers'. \
             To delegate a task run 'uziclaw mesh ask --to <peer> --prompt \"<task>\"' (pass '--conversation-id <id>' on follow-ups to reuse the same remote thread/topic, or 'uziclaw mesh wait --to <peer> --job-id <id>' if a poll times out).",
            ctx.mesh.node_name()
        )
    } else {
        String::new()
    };

    format!(
        "[Context: You are UziClaw (harness '{harness_id}'), an autonomous personal AI assistant \
         running locally on the user's machine and communicating via Telegram with {user_str}. \
         Keep responses clear, concise, and mobile-friendly where appropriate. Avoid expecting interactive terminal input. \
         When the user requests a scheduled or recurring task, register it using: \
         'uziclaw schedule add --chat-id {chat_id}{tid_flag} --type <cron|once> --expr <cron_or_offset> --desc <description> --prompt <task_prompt>'. \
         When you generate, build, or want to send a file, APK, photo, or document to the user in this chat, execute: \
         'uziclaw media send --chat-id {chat_id}{tid_flag} --file <path> --caption <optional_caption>'.{mesh_note}]\n\n\
         {raw_prompt}"
    )
}

async fn prepare_prompt_from_messages(
    ctx: &BotContext,
    messages: &[TgMessage],
    strip_username: Option<&str>,
) -> (String, String) {
    let clean = |raw: Option<&str>| -> String {
        let t = raw.unwrap_or("").trim();
        if t.is_empty() {
            String::new()
        } else {
            strip_bot_mention(t, strip_username)
        }
    };

    if messages.len() == 1 {
        let msg = &messages[0];
        if let Some(voice) = &msg.voice {
            let short = &voice.file_id[..voice.file_id.len().min(8)];
            let path = ctx.cfg.media_dir.join(format!("voice_{}_{short}.ogg", msg.message_id));
            if let Err(e) = ctx.tg.download_file(&voice.file_id, &path).await {
                error!("Voice download failed: {e}");
                return (String::new(), String::new());
            }
            let cap = clean(msg.caption.as_deref());
            let cap_part = if cap.is_empty() {
                String::new()
            } else {
                format!("\nUser's note: {cap}")
            };
            let prompt = format!(
                "[Attached Voice Note: {} (Use read_file to inspect/listen)]\n\n\
                 The user sent a voice message. Please listen to or inspect this audio file and respond to the user's spoken request.{cap_part}",
                path.display()
            );
            return (prompt, "🎙️ Processing voice message...".into());
        }

        if let Some(photo) = msg.photo.last() {
            let short = &photo.file_id[..photo.file_id.len().min(8)];
            let path = ctx.cfg.media_dir.join(format!("photo_{}_{short}.jpg", msg.message_id));
            if let Err(e) = ctx.tg.download_file(&photo.file_id, &path).await {
                error!("Photo download failed: {e}");
                return (String::new(), String::new());
            }
            let cap = clean(msg.caption.as_deref());
            let req = if cap.is_empty() {
                "Please inspect the attached image and assist me with it.".to_string()
            } else {
                cap
            };
            let prompt = format!(
                "[Attached Image: {} (Use read_file to inspect)]\n\n{req}",
                path.display()
            );
            return (prompt, "🖼️ Processing image...".into());
        }

        if let Some(audio) = &msg.audio {
            let short = &audio.file_id[..audio.file_id.len().min(8)];
            let ext = audio
                .file_name
                .as_deref()
                .and_then(|n| std::path::Path::new(n).extension().and_then(|e| e.to_str()))
                .map(|e| format!(".{e}"))
                .unwrap_or_else(|| ".mp3".into());
            let path = ctx.cfg.media_dir.join(format!("audio_{}_{short}{ext}", msg.message_id));
            if let Err(e) = ctx.tg.download_file(&audio.file_id, &path).await {
                error!("Audio download failed: {e}");
                return (String::new(), String::new());
            }
            let cap = clean(msg.caption.as_deref());
            let cap_part = if cap.is_empty() {
                String::new()
            } else {
                format!("\nUser's note: {cap}")
            };
            let prompt = format!(
                "[Attached Audio File: {} (Use read_file to inspect/listen)]\n\n\
                 Please listen to or analyze this audio file and assist me with it.{cap_part}",
                path.display()
            );
            return (prompt, "🎵 Processing audio file...".into());
        }

        if let Some(doc) = &msg.document {
            let orig = doc.file_name.as_deref().unwrap_or("file");
            let safe: String = orig
                .chars()
                .filter(|c| c.is_alphanumeric() || "._- ".contains(*c))
                .collect();
            let path = ctx.cfg.media_dir.join(format!("doc_{}_{safe}", msg.message_id));
            if let Err(e) = ctx.tg.download_file(&doc.file_id, &path).await {
                error!("Document download failed: {e}");
                return (String::new(), String::new());
            }
            let cap = clean(msg.caption.as_deref());
            let req = if cap.is_empty() {
                format!("Please inspect the attached file ({orig}).")
            } else {
                cap
            };
            let prompt = format!(
                "[Attached Document: {} (Use read_file to inspect)]\n\n{req}",
                path.display()
            );
            return (prompt, format!("📄 Processing document ({orig})..."));
        }

        if let Some(video) = &msg.video {
            let short = &video.file_id[..video.file_id.len().min(8)];
            let ext = video
                .file_name
                .as_deref()
                .and_then(|n| std::path::Path::new(n).extension().and_then(|e| e.to_str()))
                .map(|e| format!(".{e}"))
                .unwrap_or_else(|| ".mp4".into());
            let path = ctx.cfg.media_dir.join(format!("video_{}_{short}{ext}", msg.message_id));
            if let Err(e) = ctx.tg.download_file(&video.file_id, &path).await {
                error!("Video download failed: {e}");
                return (String::new(), String::new());
            }
            let cap = clean(msg.caption.as_deref());
            let req = if cap.is_empty() {
                "Please inspect the attached video and assist me with it.".to_string()
            } else {
                cap
            };
            let prompt = format!(
                "[Attached Video: {} (Use read_file to inspect)]\n\n{req}",
                path.display()
            );
            return (prompt, "🎬 Processing video...".into());
        }

        let txt = clean(msg.text.as_deref());
        if !txt.is_empty() {
            return (txt, "🤖 *UziClaw:* Initializing...".into());
        }
        return (String::new(), String::new());
    }

    // Multi-message album
    let mut lines = Vec::new();
    let mut captions = Vec::new();
    for msg in messages {
        let cap = clean(msg.caption.as_deref());
        if !cap.is_empty() {
            captions.push(cap);
        }
        if let Some(photo) = msg.photo.last() {
            let short = &photo.file_id[..photo.file_id.len().min(8)];
            let path = ctx.cfg.media_dir.join(format!("photo_{}_{short}.jpg", msg.message_id));
            if ctx.tg.download_file(&photo.file_id, &path).await.is_ok() {
                lines.push(format!("[Attached Image: {} (Use read_file to inspect)]", path.display()));
            }
        } else if let Some(doc) = &msg.document {
            let orig = doc.file_name.as_deref().unwrap_or("file");
            let safe: String = orig
                .chars()
                .filter(|c| c.is_alphanumeric() || "._- ".contains(*c))
                .collect();
            let path = ctx.cfg.media_dir.join(format!("doc_{}_{safe}", msg.message_id));
            if ctx.tg.download_file(&doc.file_id, &path).await.is_ok() {
                lines.push(format!("[Attached Document: {} (Use read_file to inspect)]", path.display()));
            }
        } else if let Some(vid) = &msg.video {
            let short = &vid.file_id[..vid.file_id.len().min(8)];
            let path = ctx.cfg.media_dir.join(format!("video_{}_{short}.mp4", msg.message_id));
            if ctx.tg.download_file(&vid.file_id, &path).await.is_ok() {
                lines.push(format!("[Attached Video: {} (Use read_file to inspect)]", path.display()));
            }
        }
    }
    if lines.is_empty() {
        return (String::new(), String::new());
    }
    let count = lines.len();
    let req = if captions.is_empty() {
        format!("Please inspect the attached {count} files and assist me with them.")
    } else {
        captions.join("\n")
    };
    let prompt = format!("{}\n\n{req}", lines.join("\n"));
    (prompt, format!("📁 Processing {count} files..."))
}

pub async fn dispatch_media_tags(
    ctx: &BotContext,
    response_text: &str,
    chat_id: i64,
    thread_id: Option<i64>,
) -> String {
    let tags = parse_media_tags(response_text);
    if tags.is_empty() {
        return response_text.to_string();
    }
    let mut cleaned = response_text.to_string();
    for tag in tags {
        let p = PathBuf::from(&tag.path);
        match ctx
            .tg
            .send_media_file(chat_id, &p, tag.caption.as_deref(), thread_id, "auto")
            .await
        {
            Ok(_) => {
                cleaned = cleaned.replace(&tag.raw_tag, "").trim().to_string();
            }
            Err(e) => {
                warn!("Auto-dispatch media tag failed for {}: {e}", tag.path);
            }
        }
    }
    cleaned
}

pub async fn handle_messages(
    ctx: &BotContext,
    messages: Vec<TgMessage>,
    mentioned_self: bool,
    bot_username: Option<String>,
) {
    let _active_turn = ctx.sessions.begin_active_turn();
    let Some(target_msg) = messages.last().cloned() else {
        return;
    };
    let is_general = is_forum_general_chat(&target_msg.chat, Some(&target_msg));

    // Direct terminal mode check
    if !is_general {
        let sess = session_for_message(ctx, &target_msg).await;
        if sess.state.lock().await.terminal_mode {
            if let Some(txt) = target_msg.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                execute_terminal_command(ctx, &target_msg, txt).await;
                return;
            }
        }
    } else if let Some(txt) = target_msg.text.as_deref() {
        let cleaned_txt = strip_bot_mention(txt, bot_username.as_deref());
        if let Some(cmd) = cleaned_txt.strip_prefix("$ ").map(str::trim).filter(|s| !s.is_empty()) {
            execute_terminal_command(ctx, &target_msg, cmd).await;
            return;
        }
    }

    let (prompt_text, init_status) =
        prepare_prompt_from_messages(ctx, &messages, bot_username.as_deref()).await;

    if prompt_text.is_empty() {
        if is_general && mentioned_self {
            let now_str = Local::now().format("%d/%m %H:%M").to_string();
            let title = apply_topic_name_prefix(
                &format!("Nova Conversa {now_str}"),
                &ctx.cfg.topic_name_prefix,
            );
            if let Ok(topic) = ctx
                .tg
                .create_forum_topic(target_msg.chat.id, &title, Some(FORUM_TOPIC_ICON_CHAT))
                .await
            {
                let sess = ctx
                    .sessions
                    .claim_topic(target_msg.chat.id, topic.message_thread_id)
                    .await;
                sess.state.lock().await.reset_conversation();
                ctx.sessions.save_handle(&sess).await;
                let _ = ctx
                    .tg
                    .safe_send(
                        target_msg.chat.id,
                        "✨ **Nova conversa iniciada!**\nEnvie sua mensagem, áudio ou prompt diretamente aqui neste tópico.",
                        Some(topic.message_thread_id),
                        None,
                    )
                    .await;
            }
        }
        return;
    }

    // Forum General -> auto-create dedicated topic
    let (target_thread_id, raw_topic_name, session) = if is_general {
        let raw_name = generate_topic_name(&prompt_text, "Conversa");
        let topic_name = apply_topic_name_prefix(&raw_name, &ctx.cfg.topic_name_prefix);
        let icon_id = get_topic_icon_id(Some(&prompt_text), None);
        let topic = match ctx
            .tg
            .create_forum_topic(target_msg.chat.id, &topic_name, Some(icon_id))
            .await
        {
            Ok(t) => t,
            Err(e) => {
                error!("Failed to create forum topic for General message: {e}");
                return;
            }
        };
        let tid = topic.message_thread_id;
        let sess = ctx.sessions.claim_topic(target_msg.chat.id, tid).await;
        sess.state.lock().await.reset_conversation();
        ctx.sessions.save_handle(&sess).await;

        let preview = format_user_prompt_preview(&prompt_text);
        let _ = ctx.tg.safe_send(target_msg.chat.id, &preview, Some(tid), None).await;
        (Some(tid), Some(raw_name), sess)
    } else {
        let tid = if target_msg.is_topic_message {
            target_msg.message_thread_id
        } else {
            None
        };
        let sess = ctx.sessions.get_session(target_msg.chat.id, tid).await;
        (tid, None, sess)
    };

    let status_msg = if is_general {
        ctx.tg
            .safe_send_silent(
                target_msg.chat.id,
                &init_status,
                target_thread_id,
                Some(TelegramClient::interrupt_keyboard()),
            )
            .await
            .ok()
    } else {
        ctx.tg
            .safe_reply_silent(
                &target_msg,
                &init_status,
                Some(TelegramClient::interrupt_keyboard()),
            )
            .await
            .ok()
    };

    let (my_gen, was_busy) = {
        let mut st = session.state.lock().await;
        st.queued_count += 1;
        (st.queue_generation, st.is_busy)
    };

    let status_mid = status_msg.as_ref().map(|m| m.message_id);
    if was_busy {
        ctx.tg
            .set_message_reaction(target_msg.chat.id, target_msg.message_id, Some("🫡"))
            .await;
        if let Some(mid) = status_mid {
            let _ = ctx
                .tg
                .safe_edit(
                    target_msg.chat.id,
                    mid,
                    "⏳ _Aguardando turno anterior finalizar..._",
                    Some(TelegramClient::interrupt_keyboard()),
                )
                .await;
        }
    }

    let _guard = session.turn_lock.lock().await;

    let (cancelled_before_start, req_params, harness_id, control) = {
        let mut st = session.state.lock().await;
        st.queued_count = st.queued_count.saturating_sub(1);
        if st.cancel_requested || st.queue_generation != my_gen {
            st.cancel_requested = false;
            (true, None, st.harness.clone(), RunControl::new())
        } else {
            st.is_busy = true;
            let ctrl = RunControl::new();
            st.runner_control = ctrl.clone();
            let full_prompt = build_prompt_with_context(
                ctx,
                &prompt_text,
                &target_msg,
                target_thread_id,
                &st.harness,
                st.conversation_id.is_some(),
            );
            (
                false,
                Some(RunRequest {
                    prompt: full_prompt,
                    conversation_id: st.conversation_id.clone(),
                    cwd: st.cwd.clone(),
                    autopilot: st.autopilot,
                    mode: st.mode.clone(),
                    model: st.model.clone(),
                    effort: st.effort.clone(),
                }),
                st.harness.clone(),
                ctrl,
            )
        }
    };

    if cancelled_before_start {
        ctx.tg
            .set_message_reaction(target_msg.chat.id, target_msg.message_id, None)
            .await;
        if let Some(mid) = status_mid {
            let _ = ctx
                .tg
                .safe_edit(target_msg.chat.id, mid, "⏹️ Turno cancelado na fila.", None)
                .await;
        }
        return;
    }

    let req = req_params.unwrap();
    let harness = ctx.harnesses.get_or_default(&harness_id);
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();

    let tg_stream = Arc::clone(&ctx.tg);
    let chat_id = target_msg.chat.id;

    // Live Telegram indicators: 👀 reaction on user message + animated "typing..." in topic list
    ctx.tg
        .set_message_reaction(chat_id, target_msg.message_id, Some("👀"))
        .await;
    let typing_guard = ctx.tg.start_typing(chat_id, target_thread_id);

    // Live silent progress dashboard; deleted at turn end so the final response arrives
    // as a brand-new message with unread badge + push notification.
    let stream_task = tokio::spawn(async move {
        let mut tracker = LiveStatusTracker::new(None, 3);
        let mut last_edit = Instant::now() - Duration::from_secs(10);
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolStart { name, params } => tracker.on_tool_start(&name, &params),
                AgentEvent::ToolDone { .. } => tracker.on_tool_done(),
                AgentEvent::Thought { text } => tracker.on_thought(&text),
                AgentEvent::TextDelta { text } => tracker.on_text_delta(&text),
                _ => continue,
            }
            if let Some(mid) = status_mid {
                if last_edit.elapsed() >= Duration::from_millis(1500) {
                    let _ = tg_stream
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

    let result = harness.run(req, control, Some(ev_tx)).await;
    let _ = stream_task.await;
    drop(typing_guard);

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
    ctx.sessions.save_handle(&session).await;

    if result.status == "ERROR" {
        ctx.tg
            .set_message_reaction(chat_id, target_msg.message_id, Some("👎"))
            .await;
        let err_text = format!(
            "❌ **Erro ({}):**\n`{}`",
            harness.id(),
            result.error.unwrap_or_else(|| "Unknown error".into())
        );
        let mut edited = false;
        if let Some(mid) = status_mid {
            match ctx.tg.safe_edit(chat_id, mid, &err_text, None).await {
                Ok(()) => edited = true,
                Err(e) => warn!("Failed to edit status bubble {mid} with error text: {e}"),
            }
        }
        let mut delivered = edited;
        if !edited {
            let send_res = if is_general {
                ctx.tg.safe_send(chat_id, &err_text, target_thread_id, None).await
            } else {
                ctx.tg.safe_reply(&target_msg, &err_text, None).await
            };
            match send_res {
                Ok(_) => {
                    delivered = true;
                    if let Some(mid) = status_mid {
                        ctx.tg.clear_reply_markup(chat_id, mid).await;
                    }
                }
                Err(e) => error!("Failed to deliver error response to chat {chat_id}: {e}"),
            }
        }
        if delivered {
            let _ = ctx
                .tg
                .safe_send(chat_id, "❌ Tarefa finalizada com erro.", target_thread_id, None)
                .await;
        }
        return;
    }

    if result.status == "CANCELLED" {
        ctx.tg
            .set_message_reaction(chat_id, target_msg.message_id, None)
            .await;
        let cancel_text = if result.response.trim().is_empty() {
            "⏹️ Execução cancelada ou interrompida.".to_string()
        } else {
            result.response.clone()
        };
        let mut edited = false;
        if let Some(mid) = status_mid {
            match ctx.tg.safe_edit(chat_id, mid, &cancel_text, None).await {
                Ok(()) => edited = true,
                Err(e) => warn!("Failed to edit status bubble {mid} with cancel text: {e}"),
            }
        }
        if !edited {
            let send_res = if is_general {
                ctx.tg.safe_send(chat_id, &cancel_text, target_thread_id, None).await
            } else {
                ctx.tg.safe_reply(&target_msg, &cancel_text, None).await
            };
            if let Err(e) = send_res {
                warn!("Failed to deliver cancel notice in chat {chat_id}: {e}");
            }
            if let Some(mid) = status_mid {
                ctx.tg.clear_reply_markup(chat_id, mid).await;
            }
        }
        return;
    }

    ctx.tg
        .set_message_reaction(chat_id, target_msg.message_id, Some("👍"))
        .await;

    let response_text = dispatch_media_tags(ctx, &result.response, chat_id, target_thread_id).await;
    let final_text = if response_text.trim().is_empty() {
        "⚠️ Turn completed with empty output.".to_string()
    } else {
        response_text.clone()
    };

    let chunks = split_message(&final_text, TELEGRAM_MAX_LENGTH);
    if let Some(first) = chunks.first() {
        let mut edited = false;
        if let Some(mid) = status_mid {
            match ctx.tg.safe_edit(chat_id, mid, first, None).await {
                Ok(()) => edited = true,
                Err(e) => {
                    warn!("Final safe_edit failed for msg {mid}: {e}; falling back to fresh message");
                }
            }
        }
        let mut delivered = edited;
        if !edited {
            let send_res = if is_general {
                ctx.tg.safe_send(chat_id, first, target_thread_id, None).await
            } else {
                ctx.tg.safe_reply(&target_msg, first, None).await
            };
            match send_res {
                Ok(_) => {
                    delivered = true;
                    if let Some(mid) = status_mid {
                        ctx.tg.clear_reply_markup(chat_id, mid).await;
                    }
                }
                Err(e) => {
                    error!("Fallback delivery of final response failed in chat {chat_id}: {e}");
                    if let Some(mid) = status_mid {
                        ctx.tg.clear_reply_markup(chat_id, mid).await;
                    }
                    let _ = ctx
                        .tg
                        .safe_send(
                            chat_id,
                            &format!("⚠️ Resposta concluída, mas o envio ao Telegram falhou ({e})."),
                            target_thread_id,
                            None,
                        )
                        .await;
                }
            }
        }
        if delivered {
            for (idx, chunk) in chunks.iter().skip(1).enumerate() {
                if let Err(e) = ctx.tg.safe_send(chat_id, chunk, target_thread_id, None).await {
                    error!("Failed to send chunk #{} in chat {chat_id}: {e}", idx + 2);
                }
            }
            // Send a short fresh completion message so Telegram triggers unread badge,
            // topic bump, and push notification even when the answer was delivered via edit.
            let _ = ctx
                .tg
                .safe_send(chat_id, "✅ Tarefa concluída.", target_thread_id, None)
                .await;
        }
    }

    // Refine voice-note topic title & icon after response
    if let (Some(raw_name), Some(tid)) = (raw_topic_name, target_thread_id) {
        if raw_name.starts_with("Áudio") && !response_text.is_empty() {
            let refined_icon = get_topic_icon_id(Some(&response_text), None);
            let cleaned_resp = clean_prompt_for_display(&response_text);
            if let Some(cand) = cleaned_resp
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with(['#', '-', '*', '>']))
            {
                let stripped = RE_STRIP_MD.replace_all(cand, "");
                let stripped = RE_LEAD_NUM.replace(&stripped, "").trim().to_string();
                if !stripped.is_empty() {
                    let titled = apply_topic_name_prefix(
                        &crate::formatters::truncate_chars(&stripped, 120),
                        &ctx.cfg.topic_name_prefix,
                    );
                    if let Err(e) = ctx
                        .tg
                        .edit_forum_topic(chat_id, tid, Some(&titled), Some(refined_icon))
                        .await
                    {
                        debug!("Voice topic auto-refine failed: {e}");
                    }
                }
            }
        }
    }
}

pub async fn execute_terminal_command(ctx: &BotContext, msg: &TgMessage, command: &str) {
    let _active_turn = ctx.sessions.begin_active_turn();
    let is_general = is_forum_general_chat(&msg.chat, Some(msg));
    let cmd_preview = crate::formatters::truncate_chars(command, 50);

    let (target_tid, session) = if is_general {
        let topic_name =
            apply_topic_name_prefix(&format!("$ {cmd_preview}"), &ctx.cfg.topic_name_prefix);
        match ctx
            .tg
            .create_forum_topic(msg.chat.id, &topic_name, Some(FORUM_TOPIC_ICON_TERMINAL))
            .await
        {
            Ok(t) => {
                let s = ctx.sessions.claim_topic(msg.chat.id, t.message_thread_id).await;
                (Some(t.message_thread_id), s)
            }
            Err(e) => {
                error!("Failed to create terminal topic: {e}");
                return;
            }
        }
    } else {
        let tid = if msg.is_topic_message {
            msg.message_thread_id
        } else {
            None
        };
        let s = ctx.sessions.get_session(msg.chat.id, tid).await;
        (tid, s)
    };

    let (term_runner, cwd) = {
        let mut st = session.state.lock().await;
        st.is_busy = true;
        (st.terminal_runner.clone(), st.cwd.clone())
    };

    let status_msg = if is_general {
        ctx.tg
            .safe_send_silent(
                msg.chat.id,
                &format!("💻 `$ {cmd_preview}`\n⏳ _Running..._"),
                target_tid,
                Some(TelegramClient::interrupt_keyboard()),
            )
            .await
            .ok()
    } else {
        ctx.tg
            .safe_reply_silent(
                msg,
                &format!("💻 `$ {cmd_preview}`\n⏳ _Running..._"),
                Some(TelegramClient::interrupt_keyboard()),
            )
            .await
            .ok()
    };

    ctx.tg
        .set_message_reaction(msg.chat.id, msg.message_id, Some("👀"))
        .await;
    let typing_guard = ctx.tg.start_typing(msg.chat.id, target_tid);

    let res = term_runner.run(command, &cwd, 120).await;
    drop(typing_guard);
    ctx.tg
        .set_message_reaction(
            msg.chat.id,
            msg.message_id,
            if res.status == "CANCELLED" {
                None
            } else if res.status == "ERROR" || res.status == "TIMEOUT" {
                Some("👎")
            } else {
                Some("👍")
            },
        )
        .await;

    {
        let mut st = session.state.lock().await;
        st.is_busy = false;
        if let Some(new_cwd) = &res.new_cwd {
            st.cwd = new_cwd.clone();
        }
    }
    ctx.sessions.save_handle(&session).await;

    let chunks = format_terminal_output(
        command,
        &res.status,
        res.exit_code,
        &res.output,
        res.new_cwd.as_deref(),
        res.timeout_secs,
    );
    if let Some(first) = chunks.first() {
        let mut edited = false;
        if let Some(sm) = &status_msg {
            match ctx.tg.safe_edit(sm.chat.id, sm.message_id, first, None).await {
                Ok(()) => edited = true,
                Err(e) => warn!("Terminal safe_edit failed for msg {}: {e}", sm.message_id),
            }
        }
        let mut delivered = edited;
        if !edited {
            let send_res = if is_general {
                ctx.tg.safe_send(msg.chat.id, first, target_tid, None).await
            } else {
                ctx.tg.safe_reply(msg, first, None).await
            };
            match send_res {
                Ok(_) => {
                    delivered = true;
                    if let Some(sm) = &status_msg {
                        ctx.tg.clear_reply_markup(sm.chat.id, sm.message_id).await;
                    }
                }
                Err(e) => {
                    error!("Failed to deliver terminal output in chat {}: {e}", msg.chat.id);
                    if let Some(sm) = &status_msg {
                        ctx.tg.clear_reply_markup(sm.chat.id, sm.message_id).await;
                    }
                }
            }
        }
        if delivered {
            for chunk in chunks.iter().skip(1) {
                if let Err(e) = ctx.tg.safe_send(msg.chat.id, chunk, target_tid, None).await {
                    error!("Failed to send terminal chunk in chat {}: {e}", msg.chat.id);
                }
            }
            if res.status != "CANCELLED" {
                let done_note = if res.status == "ERROR" || res.status == "TIMEOUT" {
                    "❌ Tarefa finalizada com erro."
                } else {
                    "✅ Tarefa concluída."
                };
                let _ = ctx.tg.safe_send(msg.chat.id, done_note, target_tid, None).await;
            }
        }
    }
    info!("Terminal command completed: status={}, exit={}", res.status, res.exit_code);
}
