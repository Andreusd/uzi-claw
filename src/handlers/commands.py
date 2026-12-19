import asyncio
import functools
import logging
import subprocess
import sys
from datetime import datetime
from pathlib import Path
from typing import Optional
from telegram import Update, BotCommand, BotCommandScopeChat, MessageEntity, InlineKeyboardMarkup, InlineKeyboardButton
from telegram.ext import CommandHandler, ContextTypes

from ..config import AGY_BIN_PATH, FORUM_GROUP_ID, PROJECT_ROOT
from ..auth import restricted
from ..session_manager import session_manager, SessionState
from ..formatters import safe_reply, safe_send, safe_edit, format_usage_data, split_message
from ..antigravity_runner import get_usage, list_models
from ..device_stats import format_device_stats
from ..scheduler import scheduler_service
from ..mesh_server import (
    mesh_service,
    get_primary_lan_ip,
    build_hmac_headers,
    verify_response_hmac_headers,
)
from .forum_helper import (
    is_forum_general_chat,
    FORUM_TOPIC_ICONS,
    create_forum_topic_with_retry,
    generate_topic_name,
    apply_topic_name_prefix,
    get_topic_icon_id,
    group_routed,
)

logger = logging.getLogger(__name__)


def general_topic_redirect(func):
    """
    Legacy no-op decorator. Commands executed in the General topic are replied to directly in General.
    """
    return func


def get_session_from_update(update: Update) -> SessionState:
    """Retrieve SessionState taking effective_chat.id and message_thread_id into account."""
    chat = update.effective_chat
    chat_id = chat.id if chat else 0
    msg = update.effective_message
    if is_forum_general_chat(chat, msg):
        thread_id = None
    else:
        raw_thread_id = getattr(msg, "message_thread_id", None) if msg else None
        thread_id = raw_thread_id if isinstance(raw_thread_id, int) else None
    return session_manager.get_session(chat_id, thread_id)


BOT_COMMANDS = [
    BotCommand("status", "Show session status & working directory"),
    BotCommand("schedules", "View & manage scheduled tasks (no LLM)"),
    BotCommand("schedule", "Directly create a scheduled task"),
    BotCommand("device", "Check device stats (battery, CPU, RAM, disk)"),
    BotCommand("mesh", "Show LAN mesh peers & active remote jobs"),
    BotCommand("terminal", "Toggle direct terminal mode (no LLM)"),
    BotCommand("interrupt", "Interrupt current prompt (Esc in agy CLI)"),
    BotCommand("cancel", "Cancel currently running turn"),
    BotCommand("usage", "Show model quotas & limits remaining"),
    BotCommand("new", "Start a fresh conversation turn"),
    BotCommand("recent", "View recent CLI conversations"),
    BotCommand("resume", "Resume a previous conversation (ID or number)"),
    BotCommand("cd", "Change working directory"),
    BotCommand("autopilot", "Toggle tool auto-approval (on/off)"),
    BotCommand("mode", "Set execution mode (plan/accept-edits/auto/clear)"),
    BotCommand("model", "Select AI model for this session"),
    BotCommand("effort", "Set reasoning effort (none/low/medium/high/xhigh/max)"),
    BotCommand("restart", "Restart UziClaw service"),
    BotCommand("shutdown", "Stop/shutdown UziClaw service completely"),
    BotCommand("id", "Show numeric Telegram User ID"),
    BotCommand("help", "Show help and command guide"),
]


@restricted
@group_routed
async def cmd_start(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Send welcome and overview message."""
    user = update.effective_user
    msg = update.effective_message
    if not msg:
        return

    try:
        await context.bot.set_my_commands(BOT_COMMANDS, scope=BotCommandScopeChat(chat_id=update.effective_chat.id))
    except Exception:
        pass

    text = (
        f"👋 Hello {user.first_name if user else 'there'}!\n\n"
        "I am **UziClaw**, your AI agent bridge on this computer.\n"
        "Send me any message, photo, voice note, or prompt, and I will forward it to `agy`.\n\n"
        "🛠 **Available Commands:**\n"
        "• `/status` - Check current session, directory & settings\n"
        "• `/schedules` - View and manage scheduled tasks (no LLM)\n"
        "• `/device` - Device stats & battery level (or `/battery`)\n"
        "• `/mesh` - View LAN mesh peers & remote agent jobs\n"
        "• `/terminal` - Toggle direct terminal mode (shell commands, no LLM)\n"
        "• `/interrupt` - Interrupt active prompt (Esc in agy CLI)\n"
        "• `/cancel` - Stop / cancel currently running turn\n"
        "• `/usage` - View model quotas & limits remaining\n"
        "• `/new` - Start a fresh conversation turn\n"
        "• `/recent` - View recent CLI conversations to resume\n"
        "• `/resume <id|number>` - Resume a past conversation (e.g. `/resume_1`)\n"
        "• `/cd <path>` - Change working directory\n"
        "• `/autopilot <on|off>` - Toggle tool auto-approvals\n"
        "• `/mode <plan|accept-edits|auto|clear>` - Set agent execution mode\n"
        "• `/model [id|clear]` - Select or reset AI model\n"
        "• `/effort [none|low|medium|high|xhigh|max|clear]` - Set reasoning effort\n"
        "• `/help` - Show this help message"
    )
    await safe_reply(msg, text)


@restricted
@group_routed
async def cmd_help(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Show detailed help message."""
    await cmd_start(update, context)


@restricted
@group_routed
async def cmd_status(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Display active session status and environment."""
    msg = update.effective_message
    if not msg:
        return

    user = update.effective_user
    session = get_session_from_update(update)
    cid = session.conversation_id or "*(None - will create new)*"

    if session.terminal_runner.is_running:
        status_emoji = "🟢 Running (terminal)"
    elif session.runner.is_running or session.is_busy:
        status_emoji = "🟢 Running (agent)"
    else:
        status_emoji = "⚪ Idle"

    if session.queued_count > 0:
        status_emoji += f" ({session.queued_count} queued)"

    autopilot_str = "Enabled (`--dangerously-skip-permissions`)" if session.autopilot else "Disabled (safe/ask)"
    terminal_str = "🟢 Active (shell)" if session.terminal_mode else "⚪ Inactive (LLM mode)"

    text = (
        "📊 **UziClaw Session Status**\n\n"
        f"• **Status:** {status_emoji}\n"
        f"• **Telegram User ID:** `{user.id if user else 'unknown'}`\n"
        f"• **Conversation ID:** `{cid}`\n"
        f"• **Working Directory:** `{session.cwd}`\n"
        f"• **Terminal Mode:** {terminal_str}\n"
        f"• **Autopilot:** {autopilot_str}\n"
        f"• **Mode:** `{session.mode or 'default'}`\n"
        f"• **Model:** `{session.model or 'default'}`\n"
        f"• **Effort:** `{session.effort or 'default'}`\n"
        f"• **CLI Binary:** `{AGY_BIN_PATH}`"
    )
    await safe_reply(msg, text)


def _get_usage_func():
    import sys
    bot_mod = sys.modules.get("src.bot")
    if bot_mod and hasattr(bot_mod, "get_usage"):
        return getattr(bot_mod, "get_usage")
    return get_usage


@restricted
@group_routed
async def cmd_usage(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Show quota and usage limits equivalent to agy /usage."""
    msg = update.effective_message
    if not msg:
        return

    status_msg = await safe_reply(msg, "⏳ Fetching quota usage from `agy`...")
    try:
        usage_fn = _get_usage_func()
        usage_data, raw_text = await usage_fn()
        if usage_data:
            formatted = format_usage_data(usage_data)
        elif raw_text:
            formatted = f"📊 *UziClaw Quota Usage*\n\n```\n{raw_text}\n```"
        else:
            formatted = "❌ Could not retrieve usage quota from `agy`. Please try again."

        if status_msg:
            edited = await safe_edit(status_msg, formatted)
            if not edited:
                await safe_reply(msg, formatted)
        else:
            await safe_reply(msg, formatted)
    except Exception as e:
        logger.error("Error in cmd_usage: %s", e, exc_info=True)
        err_msg = f"❌ Error retrieving usage: `{e}`"
        if status_msg:
            edited = await safe_edit(status_msg, err_msg)
            if not edited:
                await safe_reply(msg, err_msg)
        else:
            await safe_reply(msg, err_msg)


@restricted
@group_routed
async def cmd_id(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Show the sender's numeric Telegram User ID."""
    user = update.effective_user
    msg = update.effective_message
    if not msg:
        return
    user_id = user.id if user else "unknown"
    await safe_reply(msg, f"🆔 Your numeric Telegram User ID is:\n`{user_id}`")


@restricted
@group_routed
async def cmd_new(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Start a new conversation turn with topic isolation."""
    msg = update.effective_message
    chat = update.effective_chat
    if not msg or not chat:
        return

    is_general = is_forum_general_chat(chat, msg)
    is_private = (chat.type == "private")
    now_str = datetime.now().strftime("%d/%m %H:%M")

    # 1. In General topic of a forum supergroup:
    if is_general:
        topic_name = apply_topic_name_prefix(f"Nova Conversa {now_str}")
        topic = await create_forum_topic_with_retry(
            bot=context.bot,
            chat_id=chat.id,
            name=topic_name,
            icon_custom_emoji_id=FORUM_TOPIC_ICONS["chat"],
        )
        target_thread_id = getattr(topic, "message_thread_id", None)
        if target_thread_id is None:
            logger.error("Failed to create topic for /new in General after retries")
            return

        session = session_manager.get_session(chat.id, target_thread_id)
        session.reset_conversation()
        session_manager.save_session(session)

        welcome_text = (
            "✨ **Nova conversa iniciada!**\n"
            "Envie sua mensagem ou prompt diretamente aqui neste tópico."
        )
        await safe_send(context.bot, chat.id, welcome_text, thread_id=target_thread_id)
        return

    # 2. In Private DM:
    if is_private:
        session = get_session_from_update(update)
        if session.terminal_runner.is_running:
            await safe_reply(msg, "⚠️ A terminal command is currently running. Please /cancel it first.")
            return

        is_running_turn = session.runner.is_running or session.is_busy
        if is_running_turn:
            session.detach_running_turn()
        else:
            session.reset_conversation()

        session.forum_topic_id = None
        session_manager.save_session(session)

        if is_running_turn:
            reply_text = (
                "✨ **Nova conversa iniciada!**\n"
                "O processamento anterior continua executando em segundo plano e entregará a resposta assim que terminar.\n"
                "Sua próxima mensagem já começará em um contexto novo e independente."
            )
        else:
            reply_text = "✨ **Nova conversa iniciada!**\nSua próxima mensagem começará em um contexto novo."

        await safe_reply(msg, reply_text)
        return

    # 3. Inside an existing forum topic (not General):
    session = get_session_from_update(update)
    if session.terminal_runner.is_running:
        await safe_reply(msg, "⚠️ A terminal command is currently running. Please /cancel it first.")
        return

    topic_name = apply_topic_name_prefix(f"Nova Conversa {now_str}")
    topic = await create_forum_topic_with_retry(
        bot=context.bot,
        chat_id=chat.id,
        name=topic_name,
        icon_custom_emoji_id=FORUM_TOPIC_ICONS["chat"],
    )
    new_thread_id = getattr(topic, "message_thread_id", None)
    if new_thread_id is None:
        logger.error("Failed to create topic in forum group for /new after retries")
        session.reset_conversation()
        session_manager.save_session(session)
        await safe_reply(msg, "✨ Nova conversa iniciada!")
        return

    new_session = session_manager.get_session(chat.id, new_thread_id)
    new_session.reset_conversation()
    session_manager.save_session(new_session)

    await safe_reply(msg, f"✨ Nova conversa iniciada no tópico **{topic.name}**.")
    await safe_send(
        context.bot,
        chat.id,
        "✨ **Nova conversa iniciada!** Envie sua mensagem ou prompt diretamente aqui neste tópico.",
        thread_id=new_thread_id,
    )


@restricted
@group_routed
async def cmd_cancel(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Cancel currently executing command/turn."""
    msg = update.effective_message
    if not msg:
        return

    session = get_session_from_update(update)
    chat_id = update.effective_chat.id if update.effective_chat else None
    raw_thread_id = getattr(msg, "message_thread_id", None) if msg else None

    had_queued = session.queued_count > 0
    if had_queued:
        session.clear_queue()

    cancelled_any = False
    if session.terminal_runner.is_running:
        success = await session.terminal_runner.cancel()
        if success:
            extra = " and cleared queued commands." if had_queued else "."
            await safe_reply(msg, f"⏹️ Sent cancellation (SIGTERM) to running terminal command{extra}")
            return

    if session.runner.is_running:
        success = await session.runner.cancel()
        if success:
            cancelled_any = True

    for bg_runner in list(session.background_runners):
        if bg_runner.is_running:
            await bg_runner.cancel()
            cancelled_any = True
    session.background_runners.clear()

    # Also check and cancel active scheduled tasks for this chat / thread
    if chat_id:
        cancelled_scheds = await scheduler_service.cancel_active_jobs_for_chat(chat_id, raw_thread_id)
        if cancelled_scheds:
            cancelled_any = True

    if cancelled_any:
        extra = " and cleared queued messages." if had_queued else "."
        await safe_reply(msg, f"⏹️ Sent cancellation request to active agent process{extra}")
        return

    if session.is_busy:
        session.cancel_requested = True
        extra = " and cleared queued messages." if had_queued else "."
        await safe_reply(msg, f"⏹️ Cancelled pending turn before startup{extra}")
        return

    if had_queued:
        await safe_reply(msg, "⏹️ Cleared queued messages.")
        return

    await safe_reply(msg, "⚪ No task is currently running.")


async def interrupt_session(
    session: SessionState,
    chat_id: Optional[int] = None,
    thread_id: Optional[int] = None,
) -> tuple[bool, str]:
    """Interrupt active runner, terminal, background runner, or scheduled tasks for this session."""
    if session.terminal_runner.is_running:
        success = await session.terminal_runner.interrupt()
        if success:
            return True, "⏹️ Sent interrupt (Ctrl+C / SIGINT) to running terminal command."

    if session.runner.is_running:
        success = await session.runner.interrupt()
        if success:
            return True, "⏹️ Interrupted active prompt (Esc / SIGINT sent to `agy`)."

    for bg_runner in list(session.background_runners):
        if bg_runner.is_running:
            await bg_runner.interrupt()
            return True, "⏹️ Interrupted active prompt (Esc / SIGINT sent to `agy`)."

    if chat_id:
        cancelled_scheds = await scheduler_service.cancel_active_jobs_for_chat(chat_id, thread_id)
        if cancelled_scheds:
            return True, f"⏹️ Interrupted active scheduled task(s) (#{', #'.join(map(str, cancelled_scheds))})."

    if session.is_busy:
        session.cancel_requested = True
        return True, "⏹️ Interrupted pending prompt before startup."

    return False, "⚪ No task or prompt is currently running."


@restricted
@group_routed
async def cmd_interrupt(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Interrupt currently executing prompt (equivalent to pressing Esc in agy CLI / sending SIGINT)."""
    msg = update.effective_message
    if not msg:
        return

    session = get_session_from_update(update)
    chat_id = update.effective_chat.id if update.effective_chat else None
    raw_thread_id = getattr(msg, "message_thread_id", None) if msg else None
    thread_id = raw_thread_id if isinstance(raw_thread_id, int) else None

    _, reply_text = await interrupt_session(session, chat_id, thread_id)
    await safe_reply(msg, reply_text)


@restricted
async def handle_interrupt_callback(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Handle click on the inline 'Interrupt' button."""
    query = update.callback_query
    if not query:
        return

    session = get_session_from_update(update)
    chat_id = update.effective_chat.id if update.effective_chat else None
    msg = query.message
    raw_thread_id = getattr(msg, "message_thread_id", None) if msg else None
    thread_id = raw_thread_id if isinstance(raw_thread_id, int) else None

    # Remove the button immediately to give instant visual feedback and avoid multi-clicks
    if msg:
        try:
            await msg.edit_reply_markup(reply_markup=None)
        except Exception:
            pass

    success, _ = await interrupt_session(session, chat_id, thread_id)
    if success:
        await query.answer("⏹️ Interrompendo tarefa...")
        if msg:
            await safe_edit(msg, "⏹️ <i>Interrompendo tarefa pelo usuário...</i>", parse_mode="HTML", reply_markup=None)
    else:
        await query.answer("⚪ Nenhuma tarefa em execução.")


@restricted
@group_routed
async def cmd_device(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Display host device statistics including battery, CPU, RAM, disk, and uptime."""
    msg = update.effective_message
    if not msg:
        return

    stats_text = format_device_stats()
    await safe_reply(msg, stats_text)


# Backward-compatibility alias
cmd_stats = cmd_device


@restricted
@group_routed
async def cmd_cd(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Change the working directory."""
    msg = update.effective_message
    if not msg:
        return

    if not context.args:
        await safe_reply(msg, "Usage: `/cd <directory_path>`")
        return

    raw_path = " ".join(context.args)
    target = Path(raw_path).expanduser().resolve()

    if not target.exists() or not target.is_dir():
        await safe_reply(msg, f"❌ Directory does not exist:\n`{target}`")
        return

    session = get_session_from_update(update)
    session.cwd = str(target)
    session_manager.save_session(session)
    await safe_reply(msg, f"📁 Working directory changed to:\n`{session.cwd}`")


@restricted
@group_routed
async def cmd_autopilot(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Toggle tool auto-approval (--dangerously-skip-permissions)."""
    msg = update.effective_message
    if not msg:
        return

    session = get_session_from_update(update)
    if not context.args:
        curr = "ON" if session.autopilot else "OFF"
        await safe_reply(msg, f"Autopilot is currently **{curr}**.\nUse `/autopilot on` or `/autopilot off`.")
        return

    arg = context.args[0].lower()
    if arg in ("on", "true", "1", "enable"):
        session.autopilot = True
        session_manager.save_session(session)
        await safe_reply(msg, "🚀 Autopilot turned **ON** (`--dangerously-skip-permissions` enabled).")
    elif arg in ("off", "false", "0", "disable"):
        session.autopilot = False
        session_manager.save_session(session)
        await safe_reply(msg, "🛡️ Autopilot turned **OFF**.")
    else:
        await safe_reply(msg, "Usage: `/autopilot <on|off>`")


VALID_MODES = ("plan", "accept-edits", "auto")
VALID_EFFORTS = ("none", "low", "medium", "high", "xhigh", "max")


def _get_list_models_func():
    import sys
    bot_mod = sys.modules.get("src.bot")
    if bot_mod and hasattr(bot_mod, "list_models"):
        return getattr(bot_mod, "list_models")
    return list_models


@restricted
@group_routed
async def cmd_mode(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Set execution mode: plan, accept-edits, auto, or clear."""
    msg = update.effective_message
    if not msg:
        return

    session = get_session_from_update(update)
    if not context.args:
        await safe_reply(
            msg,
            f"Current mode: `{session.mode or 'default'}`\nUsage: `/mode <plan|accept-edits|auto|clear>`",
        )
        return

    mode_arg = context.args[0].lower()
    if mode_arg in ("clear", "none", "reset", "default"):
        session.mode = None
        session_manager.save_session(session)
        await safe_reply(msg, "🔄 Mode reset to default.")
    elif mode_arg in VALID_MODES:
        session.mode = mode_arg
        session_manager.save_session(session)
        await safe_reply(msg, f"⚙️ Mode set to: `{session.mode}`")
    else:
        await safe_reply(msg, "Invalid mode. Choose `plan`, `accept-edits`, `auto`, or `clear`.")


@restricted
@group_routed
async def cmd_model(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Select or view the AI model for the current session."""
    msg = update.effective_message
    if not msg:
        return

    session = get_session_from_update(update)
    if context.args:
        arg = context.args[0].strip()
        if arg.lower() in ("clear", "none", "reset", "default"):
            session.model = None
            session_manager.save_session(session)
            await safe_reply(msg, "🔄 Model reset to default.")
            return

        session.model = arg
        session_manager.save_session(session)
        await safe_reply(msg, f"🤖 Model set to: `{session.model}`")
        return

    status_msg = await safe_reply(msg, "⏳ Fetching available models from `agy`...")
    list_fn = _get_list_models_func()
    models = await list_fn()

    current = session.model or "default"
    header = (
        f"🤖 **Model Selection**\n\n"
        f"• **Current:** `{current}`\n"
        f"Use `/model <id>`, `/model clear`, or tap a model below:"
    )

    rows: list[list[InlineKeyboardButton]] = []
    row: list[InlineKeyboardButton] = []
    for model_id, display_name in models:
        cb_data = f"model_set:{model_id}"
        if len(cb_data.encode("utf-8")) > 64:
            continue
        prefix = "✅ " if session.model == model_id else ""
        label = f"{prefix}{display_name}"
        row.append(InlineKeyboardButton(label, callback_data=cb_data))
        if len(row) == 2:
            rows.append(row)
            row = []
    if row:
        rows.append(row)

    clear_prefix = "✅ " if not session.model else ""
    rows.append([InlineKeyboardButton(f"{clear_prefix}🔄 Default (clear)", callback_data="model_set:__clear__")])
    markup = InlineKeyboardMarkup(rows)

    if not models:
        header = (
            f"🤖 **Model Selection**\n\n"
            f"• **Current:** `{current}`\n"
            f"⚠️ Could not fetch model list from `agy`. You can still set one directly with `/model <id>` or `/model clear`."
        )

    if status_msg:
        edited = await safe_edit(status_msg, header, reply_markup=markup)
        if not edited:
            await safe_reply(msg, header, reply_markup=markup)
    else:
        await safe_reply(msg, header, reply_markup=markup)


@restricted
async def handle_model_callback(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Handle inline button selection for /model."""
    query = update.callback_query
    if not query or not query.data or not query.data.startswith("model_set:"):
        return

    chosen = query.data.split(":", 1)[1].strip()
    session = get_session_from_update(update)

    if chosen == "__clear__":
        session.model = None
        session_manager.save_session(session)
        await query.answer("🔄 Model reset to default")
        if query.message:
            await safe_edit(query.message, "🔄 **Model reset to default.**", reply_markup=None)
    else:
        session.model = chosen
        session_manager.save_session(session)
        await query.answer(f"🤖 Model: {chosen}")
        if query.message:
            await safe_edit(query.message, f"🤖 **Model set to:** `{chosen}`", reply_markup=None)


@restricted
@group_routed
async def cmd_effort(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Set or view the reasoning effort level for the current session."""
    msg = update.effective_message
    if not msg:
        return

    session = get_session_from_update(update)
    if context.args:
        arg = context.args[0].strip().lower()
        if arg in ("clear", "reset", "default"):
            session.effort = None
            session_manager.save_session(session)
            await safe_reply(msg, "🔄 Reasoning effort reset to default.")
            return
        if arg in VALID_EFFORTS:
            session.effort = arg
            session_manager.save_session(session)
            await safe_reply(msg, f"🧠 Reasoning effort set to: `{session.effort}`")
            return
        await safe_reply(
            msg,
            "Invalid effort level. Choose `none`, `low`, `medium`, `high`, `xhigh`, `max`, or `clear`.",
        )
        return

    current = session.effort or "default"
    rows: list[list[InlineKeyboardButton]] = []
    row: list[InlineKeyboardButton] = []
    for level in VALID_EFFORTS:
        prefix = "✅ " if session.effort == level else ""
        row.append(InlineKeyboardButton(f"{prefix}{level}", callback_data=f"effort_set:{level}"))
        if len(row) == 3:
            rows.append(row)
            row = []
    if row:
        rows.append(row)
    clear_prefix = "✅ " if not session.effort else ""
    rows.append([InlineKeyboardButton(f"{clear_prefix}🔄 Default (clear)", callback_data="effort_set:__clear__")])

    text = (
        f"🧠 **Reasoning Effort**\n\n"
        f"• **Current:** `{current}`\n"
        f"Use `/effort <none|low|medium|high|xhigh|max|clear>` or tap below:"
    )
    await safe_reply(msg, text, reply_markup=InlineKeyboardMarkup(rows))


@restricted
async def handle_effort_callback(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Handle inline button selection for /effort."""
    query = update.callback_query
    if not query or not query.data or not query.data.startswith("effort_set:"):
        return

    chosen = query.data.split(":", 1)[1].strip().lower()
    session = get_session_from_update(update)

    if chosen == "__clear__":
        session.effort = None
        session_manager.save_session(session)
        await query.answer("🔄 Effort reset to default")
        if query.message:
            await safe_edit(query.message, "🔄 **Reasoning effort reset to default.**", reply_markup=None)
    elif chosen in VALID_EFFORTS:
        session.effort = chosen
        session_manager.save_session(session)
        await query.answer(f"🧠 Effort: {chosen}")
        if query.message:
            await safe_edit(query.message, f"🧠 **Reasoning effort set to:** `{chosen}`", reply_markup=None)
    else:
        await query.answer("❌ Invalid effort level")


@restricted
@group_routed
async def cmd_recent(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """List recent Antigravity CLI conversations."""
    msg = update.effective_message
    if not msg:
        return

    convs = await asyncio.to_thread(session_manager.list_recent_conversations, 7)
    if not convs:
        await safe_reply(msg, "No recent conversations found in history.")
        return

    session = get_session_from_update(update)
    session.recent_conversations = [c["id"] for c in convs]

    lines = ["🕒 **Recent Conversations:**\n"]
    for i, c in enumerate(convs, 1):
        cid = c["id"]
        preview = c["preview"]
        time_str = c.get("time_str", "")
        is_running = c.get("is_running", False) or session_manager.is_conversation_running(cid)
        status_tag = " 🟢 *[Running]*" if is_running else ""
        lines.append(f"{i}. `{cid[:8]}...` ({time_str}){status_tag}\n   _{preview}_\n   👉 /resume_{i}\n")

    await safe_reply(msg, "\n".join(lines))


@restricted
@group_routed
async def cmd_resume(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Resume a specific conversation ID or recent conversation index with history dump and topic reuse."""
    msg = update.effective_message
    chat = update.effective_chat
    if not msg or not chat:
        return

    is_general = is_forum_general_chat(chat, msg)
    is_private = (chat.type == "private")

    if not context.args:
        # Listing chats when /resume is called without an argument
        await cmd_recent(update, context)
        return

    raw_arg = context.args[0].strip()
    session = get_session_from_update(update)
    if session.runner.is_running:
        await safe_reply(msg, "⚠️ A turn is currently running. Please cancel or wait.")
        return

    cid = None
    # Check if user provided an index (e.g. /resume_1 or /resume 1)
    if raw_arg.isdigit():
        idx = int(raw_arg)
        recent_list = session.recent_conversations
        if not recent_list:
            convs = await asyncio.to_thread(session_manager.list_recent_conversations, 7)
            recent_list = [c["id"] for c in convs]
            session.recent_conversations = recent_list

        if 1 <= idx <= len(recent_list):
            cid = recent_list[idx - 1]
        else:
            await safe_reply(
                msg,
                f"⚠️ Invalid conversation number `{idx}`. Please choose 1 to {max(1, len(recent_list))} from /recent.",
            )
            return
    else:
        # Check if underscores were used in place of hyphens in a UUID (e.g. /resume_<uuid_with_underscores>)
        clean_arg = raw_arg
        if "_" in clean_arg and "-" not in clean_arg:
            clean_arg = clean_arg.replace("_", "-")

        # Check for prefix match in recent conversations if short ID was passed
        if len(clean_arg) >= 6 and len(clean_arg) < 36:
            convs = await asyncio.to_thread(session_manager.list_recent_conversations, 20)
            for c in convs:
                if c["id"].lower().startswith(clean_arg.lower()):
                    cid = c["id"]
                    break

        if not cid:
            cid = clean_arg

    # Determine topic target and whether a new topic is needed
    raw_thread_id = getattr(msg, "message_thread_id", None)
    current_thread_id = raw_thread_id if isinstance(raw_thread_id, int) else None

    target_topic_id = None
    created_new_topic = False
    topic_name = ""

    # Case 1: Called inside an existing topic in the forum supergroup (not General)
    if not is_private and not is_general and current_thread_id and current_thread_id > 1:
        target_topic_id = current_thread_id
        session.conversation_id = cid
        session_manager.save_session(session)

    # Case 2: Called in Private DM
    elif is_private:
        session.conversation_id = cid
        session.forum_topic_id = None
        session_manager.save_session(session)

    # Case 3: Called in General topic of forum supergroup
    elif is_general:
        # Check if a forum topic ALREADY exists for this conversation
        existing_topic_id = session_manager.find_topic_for_conversation(cid)

        if existing_topic_id:
            # Topic already exists! DO NOT create a new topic.
            target_topic_id = existing_topic_id
        else:
            # Topic does NOT exist yet. Only create one if FORUM_GROUP_ID is configured.
            if FORUM_GROUP_ID and context and getattr(context, "bot", None):
                first_prompt = session_manager.get_conversation_first_prompt(cid)
                topic_name = apply_topic_name_prefix(
                    generate_topic_name(first_prompt or f"Conversa {cid[:8]}", default_prefix="PC CLI")
                )
                icon_id = get_topic_icon_id(first_prompt)
                topic = await create_forum_topic_with_retry(
                    bot=context.bot,
                    chat_id=FORUM_GROUP_ID,
                    name=topic_name,
                    icon_custom_emoji_id=icon_id,
                )
                new_tid = getattr(topic, "message_thread_id", None)
                if new_tid:
                    target_topic_id = new_tid
                    created_new_topic = True
                    topic_session = session_manager.get_session(FORUM_GROUP_ID, new_tid)
                    topic_session.conversation_id = cid
                    session_manager.save_session(topic_session)

    # Retrieve conversation turns for Option A history dump
    turns = await asyncio.to_thread(session_manager.get_conversation_turns, cid, 2)
    running_tag = "\n⚡ *Nota:* Esta conversa está ativa/executando no PC." if session_manager.is_conversation_running(cid) else ""
    topic_mention = f"\n📌 *Tópico no grupo:* `{target_topic_id}`" if target_topic_id and not is_private else ""
    confirm_text = f"🔄 **Conversa conectada com sucesso!**\n`{cid}`{running_tag}{topic_mention}\nSua próxima mensagem continuará este contexto."

    # Format history blocks
    history_messages = []
    if turns:
        history_header = f"📜 *Histórico recente da conversa retomada ({len(turns)} turno{'s' if len(turns) > 1 else ''}):*"
        history_messages.append(history_header)
        for i, turn in enumerate(turns, 1):
            u_text = turn["user"]
            a_text = turn["assistant"]
            tools_line = f"\n_🔧 Ferramentas: {', '.join(turn['tools'])}_" if turn.get("tools") else ""
            block = f"👤 **Você:**\n{u_text}\n\n🤖 **Antigravity:**\n{a_text}{tools_line}"
            for piece in split_message(block):
                history_messages.append(piece)

    # Send messages based on origin
    if is_general:
        # In General topic: post history & confirmation to target topic, reply briefly in General
        if target_topic_id and FORUM_GROUP_ID:
            for h_msg in history_messages:
                await safe_send(context.bot, FORUM_GROUP_ID, h_msg, thread_id=target_topic_id)
            await safe_send(context.bot, FORUM_GROUP_ID, confirm_text, thread_id=target_topic_id)

            if created_new_topic:
                await safe_reply(msg, f"🔄 Conversa do PC conectada no novo tópico **{topic_name}**!\nEnvie suas mensagens por lá.")
            else:
                await safe_reply(msg, f"🔄 Conversa conectada no tópico dedicado existente (ID: `{target_topic_id}`)!\nEnvie suas mensagens por lá.")
        else:
            await safe_reply(msg, confirm_text)

    elif is_private:
        # In Private DM: send confirmation and history directly to user
        await safe_reply(msg, confirm_text)
        for h_msg in history_messages:
            await safe_reply(msg, h_msg)

    else:
        # Inside existing topic: reply right here
        await safe_reply(msg, confirm_text)
        for h_msg in history_messages:
            await safe_reply(msg, h_msg)


class SuffixCommandHandler(CommandHandler):
    """
    Handles /<base_cmd>, /<base_cmd> <arg>, and clickable /<base_cmd>_<arg> commands.
    """

    def __init__(self, command: str, callback):
        super().__init__(command, callback)
        self.base_name = command.lower()

    def check_update(self, update: object):
        if isinstance(update, Update) and update.effective_message:
            message = update.effective_message
            if (
                message.entities
                and message.entities[0].type == MessageEntity.BOT_COMMAND
                and message.entities[0].offset == 0
                and message.text
            ):
                command = message.text[1 : message.entities[0].length]
                args = message.text.split()[1:]
                command_parts = command.split("@")

                try:
                    bot = message.get_bot()
                    bot_username = bot.username if bot else None
                except Exception:
                    bot_username = None

                if bot_username:
                    command_parts.append(bot_username)

                base_cmd = command_parts[0].lower()
                prefix = f"{self.base_name}_"
                if not (base_cmd == self.base_name or base_cmd.startswith(prefix)):
                    return None

                if bot_username and len(command_parts) > 2 and command_parts[1].lower() != bot_username.lower():
                    return None

                if base_cmd.startswith(prefix) and not args:
                    extracted = base_cmd[len(prefix) :]
                    args = [extracted]

                if not self._check_correct_args(args):
                    return None

                filter_result = self.filters.check_update(update) if self.filters else True
                if filter_result:
                    return args, filter_result
                return False
        return None


class ResumeCommandHandler(SuffixCommandHandler):
    """Handles /resume, /resume <arg>, and clickable /resume_<arg> commands (e.g. /resume_1)."""

    def __init__(self, callback):
        super().__init__("resume", callback)


@restricted
@group_routed
async def handle_unknown_command(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Fallback handler for commands starting with /."""
    msg = update.effective_message
    if not msg or not msg.text:
        return

    session = get_session_from_update(update)
    if session.terminal_mode:
        from .chat import execute_terminal_command
        # Forward direct binary invocations (e.g. /bin/ls) to terminal execution
        await execute_terminal_command(update, context, msg.text.strip())
    else:
        await safe_reply(msg, "❓ Unknown command. Send /help for available commands.")


@restricted
@group_routed
async def cmd_restart(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Restart the UziClaw service."""
    msg = update.effective_message
    if not msg:
        return

    user = update.effective_user
    user_str = f"id={user.id} (@{user.username})" if user else "unknown"
    logger.info("Restart requested by authorized user %s", user_str)
    await safe_reply(msg, "🔄 **Reiniciando UziClaw...**\nO serviço está sendo reiniciado e voltará em instantes.")

    async def _do_restart():
        await asyncio.sleep(1.0)
        if sys.platform != "win32":
            subprocess.Popen(["systemctl", "--user", "restart", "uziclaw.service"])
        else:
            from ..tray import spawn_windows_delayed_restart, stop_tray, request_main_shutdown
            stop_tray()
            spawn_windows_delayed_restart(delay_seconds=2.0)
            app = getattr(context, "application", None)
            stop_running = getattr(app, "stop_running", None)
            if callable(stop_running):
                stop_running()
            else:
                request_main_shutdown()

    asyncio.create_task(_do_restart())


@restricted
@group_routed
async def cmd_shutdown(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Completely stop/shutdown the UziClaw service."""
    msg = update.effective_message
    if not msg:
        return

    user = update.effective_user
    user_str = f"id={user.id} (@{user.username})" if user else "unknown"
    logger.info("Shutdown requested by authorized user %s", user_str)
    if sys.platform == "win32":
        restart_hint = (
            "Para iniciá-lo novamente, execute `start_bridge.bat` na máquina física:\n"
            "```bat\n"
            f"{PROJECT_ROOT / 'start_bridge.bat'}\n"
            "```"
        )
    else:
        restart_hint = (
            "Para iniciá-lo novamente, execute manualmente no terminal da máquina física:\n"
            "```bash\n"
            "systemctl --user start uziclaw.service\n"
            "```"
        )
    await safe_reply(
        msg,
        "🛑 **Desligando UziClaw...**\n\n"
        "O serviço foi parado completamente e não responderá mais no Telegram.\n"
        f"{restart_hint}",
    )

    async def _do_shutdown():
        await asyncio.sleep(1.0)
        if sys.platform != "win32":
            subprocess.Popen(["systemctl", "--user", "stop", "uziclaw.service"])
        else:
            from ..tray import stop_tray, request_main_shutdown
            stop_tray()
            app = getattr(context, "application", None)
            stop_running = getattr(app, "stop_running", None)
            if callable(stop_running):
                stop_running()
            else:
                request_main_shutdown()

    asyncio.create_task(_do_shutdown())


@restricted
@group_routed
async def cmd_mesh(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Show UziMesh LAN status, discovered/static peers, and active remote jobs."""
    msg = update.effective_message
    if not msg:
        return

    import httpx

    if not mesh_service.enabled:
        await safe_reply(
            msg,
            "🔗 **UziMesh (LAN)**\n\n"
            "• **Status:** ⚪ Desativado (`MESH_ENABLED=false`)\n"
            "Defina `MESH_ENABLED=true`, `MESH_NODE_NAME` e `MESH_TOKEN` no `.env` para ativar.",
        )
        return

    if not mesh_service.is_running:
        await safe_reply(
            msg,
            "🔗 **UziMesh (LAN)**\n\n"
            f"• **Nó local:** `{mesh_service.node_name}`\n"
            "• **Status:** 🔴 Não iniciado (verifique se `MESH_TOKEN` está definido no `.env` e consulte `bot.log`).",
        )
        return

    # Broadcast a fresh probe so newly started LAN peers reply quickly
    if mesh_service.discovery_enabled:
        try:
            mesh_service._broadcast_packet(mesh_service._build_probe_packet())
            await asyncio.sleep(0.4)
        except Exception:
            pass

    lan_ip = get_primary_lan_ip() or mesh_service.bind_host
    peers = mesh_service.get_peers()
    active_jobs = mesh_service.get_active_jobs()

    async def _probe_peer(name: str, peer):
        try:
            req_headers = build_hmac_headers("GET", "/v1/health", b"", mesh_service.token)
            async with httpx.AsyncClient(timeout=2.0) as client:
                r = await client.get(
                    f"{peer.url.rstrip('/')}/v1/health",
                    headers=req_headers,
                )
                if r.status_code == 200:
                    if not verify_response_hmac_headers(
                        method="GET",
                        path_qs="/v1/health",
                        req_nonce=req_headers["X-Mesh-Nonce"],
                        status_code=r.status_code,
                        body=r.content,
                        headers=r.headers,
                        expected_token=mesh_service.token,
                    ):
                        return name, peer, False, {"error": "invalid response signature"}
                    data = r.json()
                    return name, peer, True, data
                return name, peer, False, {"error": f"HTTP {r.status_code}"}
        except Exception as e:
            return name, peer, False, {"error": str(e)}

    checked = await asyncio.gather(*(_probe_peer(n, p) for n, p in sorted(peers.items()))) if peers else []

    lines = [
        "🔗 **UziMesh (LAN)**\n",
        f"• **Nó local:** `{mesh_service.node_name}` ({mesh_service.os_name})",
        f"• **Endereço:** `http://{lan_ip}:{mesh_service.port}`",
        f"• **Auto-descoberta UDP:** {'🟢 Ativa' if mesh_service.discovery_enabled else '⚪ Desativada'} (porta `{mesh_service.discovery_port}`)",
        f"• **Jobs remotos ativos:** `{len(active_jobs)}`",
    ]
    if mesh_service.node_desc:
        lines.append(f"• **Descrição:** {mesh_service.node_desc}")

    lines.append("\n**Peers na LAN:**")
    if not checked:
        lines.append("• _Nenhum outro nó encontrado na rede local._")
    else:
        for name, peer, is_online, info in checked:
            if is_online:
                os_label = info.get("os") or peer.os or "?"
                desc = info.get("desc") or peer.desc
                jobs_n = info.get("active_jobs", 0)
                line = f"• 🟢 `{name}` [{os_label}] (`{peer.url}`) — {jobs_n} job(s)"
                if desc:
                    line += f"\n   _{desc}_"
            else:
                os_label = peer.os or "?"
                line = f"• ⚪ `{name}` [{os_label}] (`{peer.url}`) — offline"
            lines.append(line)

    if active_jobs:
        lines.append("\n**Em execução agora:**")
        for j in active_jobs:
            lines.append(f"• `{j.job_id}` de `{j.from_node}` (hop {j.hop}/{j.max_hops})")

    await safe_reply(msg, "\n".join(lines))


@restricted
async def handle_mesh_callback(update: Update, context: ContextTypes.DEFAULT_TYPE) -> None:
    """Handle inline cancel button callbacks for running UziMesh jobs."""
    query = update.callback_query
    if not query or not query.data:
        return

    data = query.data
    if not data.startswith("mesh_cancel_job:"):
        return

    job_id = data.split(":", 1)[1].strip()
    result = await mesh_service.cancel_job(job_id)
    if result is True:
        await query.answer(f"⏹️ Cancelando job {job_id}...", show_alert=False)
    elif result is False:
        await query.answer(f"ℹ️ Job {job_id} já foi finalizado.", show_alert=False)
    else:
        await query.answer(f"❌ Job {job_id} não encontrado.", show_alert=False)
