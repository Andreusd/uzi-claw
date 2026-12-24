pub mod api;
pub mod auth;
pub mod chat;
pub mod commands;
pub mod forum;

use crate::telegram::api::{TgMessage, TgUpdate};
use crate::telegram::auth::TelegramAuth;
use crate::telegram::commands::{BOT_COMMANDS, BotContext, dispatch_callback, dispatch_command};
use crate::telegram::forum::evaluate_group_routing;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::Duration;
use tracing::{debug, error, info, warn};

struct MediaGroupBuffer {
    messages: Vec<TgMessage>,
}

pub async fn run_telegram_polling(
    ctx: BotContext,
    auth: Arc<TelegramAuth>,
    mut drain_rx: tokio::sync::watch::Receiver<bool>,
) {
    if ctx.cfg.telegram_token.is_empty() {
        warn!("TELEGRAM_TOKEN is empty; Telegram bot polling disabled (Web UI & Mesh remain active).");
        return;
    }

    match ctx.tg.get_me().await {
        Ok(me) => info!(
            "Telegram bot authenticated as @{} (id={})",
            me.username.as_deref().unwrap_or("unknown"),
            me.id
        ),
        Err(e) => {
            error!("Telegram getMe failed: {e}");
            return;
        }
    }

    // Register scoped commands only for authorized chats & configured forum group
    let _ = ctx.tg.delete_my_commands().await;
    let mut target_chats: HashSet<i64> = auth.numeric_admin_ids().into_iter().collect();
    if let Some(fgid) = ctx.cfg.forum_group_id {
        target_chats.insert(fgid);
    }
    for cid in target_chats {
        if ctx.tg.set_my_commands_for_chat(cid, BOT_COMMANDS).await.is_ok() {
            info!("Registered scoped BOT_COMMANDS for chat_id={cid}");
        }
    }

    let media_groups: Arc<Mutex<HashMap<String, MediaGroupBuffer>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut offset: i64 = 0;

    info!("Starting Telegram long-polling loop...");
    loop {
        if *drain_rx.borrow() {
            info!("Telegram polling paused for graceful reload.");
            break;
        }
        let poll_res = tokio::select! {
            _ = drain_rx.changed() => {
                if *drain_rx.borrow() {
                    info!("Telegram polling paused for graceful reload.");
                    break;
                }
                continue;
            }
            res = ctx.tg.get_updates(offset, 45) => res,
        };
        match poll_res {
            Ok(updates) => {
                if *drain_rx.borrow() {
                    info!("Graceful reload active; leaving {} update(s) unacknowledged for new instance.", updates.len());
                    break;
                }
                for upd in updates {
                    offset = upd.update_id + 1;
                    let ctx_c = ctx.clone();
                    let auth_c = Arc::clone(&auth);
                    let mg_c = Arc::clone(&media_groups);
                    tokio::spawn(async move {
                        handle_update(ctx_c, auth_c, mg_c, upd).await;
                    });
                }
            }
            Err(e) => {
                warn!("Telegram getUpdates error: {e}");
                tokio::select! {
                    _ = drain_rx.changed() => {
                        if *drain_rx.borrow() {
                            info!("Telegram polling paused for graceful reload.");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
            }
        }
    }
}

async fn handle_update(
    ctx: BotContext,
    auth: Arc<TelegramAuth>,
    media_groups: Arc<Mutex<HashMap<String, MediaGroupBuffer>>>,
    upd: TgUpdate,
) {
    if let Some(q) = upd.callback_query {
        if !auth.is_authorized(Some(&q.from)) {
            auth.notify_unauthorized(&ctx.tg, Some(&q.from), q.message.as_ref())
                .await;
            ctx.tg.answer_callback_query(&q.id, Some("⛔ Unauthorized")).await;
            return;
        }
        dispatch_callback(&ctx, &q).await;
        return;
    }

    let Some(msg) = upd.message else {
        return;
    };

    if !auth.is_authorized(msg.from.as_ref()) {
        // Ignore unauthorized users in shared groups unless private or directed to us
        if msg.chat.chat_type.eq_ignore_ascii_case("private") {
            auth.notify_unauthorized(&ctx.tg, msg.from.as_ref(), Some(&msg))
                .await;
        }
        return;
    }

    let (bot_id, bot_username) = ctx.tg.bot_identity();

    // Check if slash command
    if let Some(txt) = msg.text.as_deref().map(str::trim) {
        if txt.starts_with('/') {
            let decision = evaluate_group_routing(
                &ctx.cfg,
                &ctx.sessions,
                bot_id,
                bot_username,
                &[&msg],
                true,
            );
            if !decision.should_handle {
                debug!("Dropped command due to multi-bot group routing");
                return;
            }
            let mut parts = txt.split_whitespace();
            let raw_cmd = parts.next().unwrap_or("");
            let args: Vec<String> = parts.map(|s| s.to_string()).collect();
            dispatch_command(&ctx, &msg, raw_cmd, args).await;
            return;
        }
    }

    // Handle media groups (albums) with 1.0s debounce window
    if let Some(mgid) = msg.media_group_id.clone() {
        let key = format!("{}:{mgid}", msg.chat.id);
        let should_spawn = {
            let mut map = media_groups.lock().await;
            if let Some(buf) = map.get_mut(&key) {
                buf.messages.push(msg);
                false
            } else {
                map.insert(
                    key.clone(),
                    MediaGroupBuffer {
                        messages: vec![msg],
                    },
                );
                true
            }
        };
        if should_spawn {
            let ctx_c = ctx.clone();
            let mg_c = Arc::clone(&media_groups);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                let msgs = {
                    mg_c.lock()
                        .await
                        .remove(&key)
                        .map(|b| b.messages)
                        .unwrap_or_default()
                };
                if msgs.is_empty() {
                    return;
                }
                let refs: Vec<&TgMessage> = msgs.iter().collect();
                let (bid, buname) = ctx_c.tg.bot_identity();
                let decision = evaluate_group_routing(
                    &ctx_c.cfg,
                    &ctx_c.sessions,
                    bid,
                    buname,
                    &refs,
                    false,
                );
                if decision.should_handle {
                    chat::handle_messages(&ctx_c, msgs, decision.mentioned_self, decision.bot_username)
                        .await;
                }
            });
        }
        return;
    }

    let decision = evaluate_group_routing(
        &ctx.cfg,
        &ctx.sessions,
        bot_id,
        bot_username,
        &[&msg],
        false,
    );
    if !decision.should_handle {
        return;
    }
    chat::handle_messages(&ctx, vec![msg], decision.mentioned_self, decision.bot_username).await;
}
