"""Formatting, chunking, and rate-limited message editing for Telegram."""

import asyncio
import html
import logging
import re
import time
from datetime import datetime
from pathlib import Path
from typing import Optional, List, Any
import httpx
from telegram import Message, InlineKeyboardMarkup, InlineKeyboardButton
from telegram.error import BadRequest, RetryAfter, TimedOut, NetworkError

logger = logging.getLogger(__name__)

RETRIABLE_NETWORK_EXCEPTIONS = (
    TimedOut,
    NetworkError,
    RetryAfter,
    httpx.HTTPError,
    ConnectionError,
    asyncio.TimeoutError,
)

TELEGRAM_MAX_LENGTH = 3800
TELEGRAM_HTML_MAX_LENGTH = 4000

VALID_TELEGRAM_TAGS = {
    "b", "strong", "i", "em", "u", "ins", "s", "strike", "del",
    "code", "pre", "blockquote", "tg-spoiler", "a", "tg-emoji", "span"
}

# Precompiled regex patterns for Markdown -> Telegram HTML conversion & sanitization
_RE_HTML_TAG = re.compile(r"</?([a-zA-Z0-9_\-]+)(?:\s+[^>]*)?>")
_RE_CODE_BLOCK = re.compile(r"```([a-zA-Z0-9_\-+]*)\n?(.*?)\n?```", re.DOTALL)
_RE_INLINE_CODE = re.compile(r"`([^`\n]+)`")
_RE_VALID_TELEGRAM_TAG = re.compile(
    r"</?(?:" + "|".join(VALID_TELEGRAM_TAGS) + r")(?:\s+[a-zA-Z\-]+=\"[^\"]*\")*\s*/?>",
    re.IGNORECASE,
)
_RE_HEADER = re.compile(r"^(#{1,6})\s+(.+)$", re.MULTILINE)
_RE_HR = re.compile(r"^([-*_]){3,}\s*$", re.MULTILINE)
_RE_BULLET = re.compile(r"^(\s*)[*+-]\s+", re.MULTILINE)
_RE_BOLD_ITALIC = re.compile(r"\*\*\*([^\*\n]+?)\*\*\*")
_RE_BOLD_STAR = re.compile(r"\*\*([^\*\n]+?)\*\*")
_RE_BOLD_UNDER = re.compile(r"(?<!\w)__([^\n]+?)__(?!\w)")
_RE_STRIKE = re.compile(r"~~([^~\n]+?)~~")
_RE_LINK = re.compile(r"\[([^\]\n]+)\]\((https?://[^\s)]+)\)")
_RE_ITALIC_STAR = re.compile(r"(?<!\*)\*([^\*\s\n](?:[^\*\n]*?[^\*\s\n])?)\*(?!\*)")
_RE_ITALIC_UNDER = re.compile(r"(?<![a-zA-Z0-9_])_([^_\s\n](?:[^_\n]*?[^_\s\n])?)_(?![a-zA-Z0-9_])")
_RE_THOUGHT_CLEAN = re.compile(r"[*_`#]")
_RE_UNESCAPED_AMP = re.compile(r"&(?!(?:amp|lt|gt|quot|apos|#\d+|#x[0-9a-fA-F]+);)")


def sanitize_and_balance_html(html_text: str) -> str:
    """
    Ensure all Telegram HTML tags are properly balanced and unclosed tags are closed.
    Discards orphaned closing tags to prevent entity parsing errors in Telegram.
    """
    stack = []
    cleaned_parts = []
    last_idx = 0

    for match in _RE_HTML_TAG.finditer(html_text):
        tag_str = match.group(0)
        tag_name = match.group(1).lower()
        start, end = match.span()
        cleaned_parts.append(html_text[last_idx:start])
        last_idx = end

        if tag_str.startswith("</"):
            if tag_name in stack:
                while stack and stack[-1] != tag_name:
                    unclosed = stack.pop()
                    cleaned_parts.append(f"</{unclosed}>")
                if stack and stack[-1] == tag_name:
                    stack.pop()
                    cleaned_parts.append(f"</{tag_name}>")
            else:
                # Discard orphaned closing tag
                pass
        else:
            stack.append(tag_name)
            cleaned_parts.append(tag_str)

    cleaned_parts.append(html_text[last_idx:])
    while stack:
        unclosed = stack.pop()
        cleaned_parts.append(f"</{unclosed}>")

    return "".join(cleaned_parts)


def markdown_to_telegram_html(text: str) -> str:
    """
    Convert standard Markdown (LLM-style headers, bold, bullets, code blocks, links)
    into Telegram-compatible HTML formatting.
    """
    if not text:
        return ""

    # 1. Extract and protect fenced code blocks (```lang ... ```)
    code_blocks = []
    def save_code_block(m):
        lang = (m.group(1) or "").strip()
        code = m.group(2)
        escaped_code = html.escape(code, quote=False)
        if lang:
            replacement = f'<pre><code class="language-{lang}">{escaped_code}</code></pre>'
        else:
            replacement = f'<pre>{escaped_code}</pre>'
        code_blocks.append(replacement)
        return f"\x00CB{len(code_blocks)-1}\x00"

    text = _RE_CODE_BLOCK.sub(save_code_block, text)

    # 2. Extract and protect inline code (`...`)
    inline_codes = []
    def save_inline_code(m):
        code = m.group(1)
        escaped_code = html.escape(code, quote=False)
        inline_codes.append(f"<code>{escaped_code}</code>")
        return f"\x00IC{len(inline_codes)-1}\x00"

    text = _RE_INLINE_CODE.sub(save_inline_code, text)

    # 3. Protect any existing valid Telegram HTML tags
    valid_tags = []
    def save_valid_tag(m):
        valid_tags.append(m.group(0))
        return f"\x00TAG{len(valid_tags)-1}\x00"

    text = _RE_VALID_TELEGRAM_TAG.sub(save_valid_tag, text)

    # Clean legacy backslash escapes from strings like \* or \_
    text = text.replace(r"\*", "*").replace(r"\_", "_").replace(r"\[", "[").replace(r"\]", "]").replace(r"\`", "`")

    # 4. Escape remaining raw characters (&, <, >) without double-escaping existing HTML entities
    text = _RE_UNESCAPED_AMP.sub("&amp;", text)
    text = text.replace("<", "&lt;").replace(">", "&gt;")

    # 5. Restore valid tags
    for i, tag in enumerate(valid_tags):
        text = text.replace(f"\x00TAG{i}\x00", tag)

    # 6. Headers: # Heading -> <b>Heading</b>
    text = _RE_HEADER.sub(r"<b>\2</b>", text)

    # 7. Horizontal rules: ---, ***, ___
    text = _RE_HR.sub(r"───────────────", text)

    # 8. Bullet list items: * item or - item -> • item
    text = _RE_BULLET.sub(r"\1• ", text)

    # 9. Blockquotes: merge consecutive lines starting with &gt; into <blockquote>...</blockquote>
    lines = text.split("\n")
    out_lines = []
    in_quote = False
    quote_buf = []
    for line in lines:
        if line.startswith("&gt;"):
            in_quote = True
            content = line[4:].lstrip() if line.startswith("&gt; ") else line[4:]
            quote_buf.append(content)
        else:
            if in_quote:
                out_lines.append(f"<blockquote>{chr(10).join(quote_buf)}</blockquote>")
                quote_buf = []
                in_quote = False
            out_lines.append(line)
    if in_quote:
        out_lines.append(f"<blockquote>{chr(10).join(quote_buf)}</blockquote>")
    text = "\n".join(out_lines)

    # 10. Bold & Italic: ***text***
    text = _RE_BOLD_ITALIC.sub(r"<b><i>\1</i></b>", text)

    # 11. Bold: **text** and __text__
    text = _RE_BOLD_STAR.sub(r"<b>\1</b>", text)
    text = _RE_BOLD_UNDER.sub(r"<b>\1</b>", text)

    # 12. Strikethrough: ~~text~~
    text = _RE_STRIKE.sub(r"<s>\1</s>", text)

    # 13. Links: [text](url)
    def replace_link(m):
        link_text = m.group(1)
        url = m.group(2)
        clean_url = html.escape(html.unescape(url), quote=True)
        return f'<a href="{clean_url}">{link_text}</a>'
    text = _RE_LINK.sub(replace_link, text)

    # 14. Italic: *text* and _text_
    text = _RE_ITALIC_STAR.sub(r"<i>\1</i>", text)
    text = _RE_ITALIC_UNDER.sub(r"<i>\1</i>", text)

    # 15. Restore inline code and code blocks
    for i, ic in enumerate(inline_codes):
        text = text.replace(f"\x00IC{i}\x00", ic)
    for i, cb in enumerate(code_blocks):
        text = text.replace(f"\x00CB{i}\x00", cb)

    # 16. Sanitize and balance HTML tags
    return sanitize_and_balance_html(text)


def _find_split_point(remaining: str, limit: int) -> int:
    """Choose a clean boundary at or before `limit`."""
    if len(remaining) <= limit:
        return len(remaining)
    candidate = remaining[:limit]

    fence_idx = candidate.rfind("\n```")
    if fence_idx > limit // 2:
        return fence_idx + 1

    dnl_idx = candidate.rfind("\n\n")
    if dnl_idx > limit // 2:
        return dnl_idx + 2

    nl_idx = candidate.rfind("\n")
    if nl_idx > limit // 3:
        return nl_idx + 1

    space_idx = candidate.rfind(" ")
    if space_idx > limit // 3:
        return space_idx + 1

    return limit


def split_message(
    text: str,
    max_length: int = TELEGRAM_MAX_LENGTH,
    html_max_length: int = TELEGRAM_HTML_MAX_LENGTH,
) -> List[str]:
    """
    Split text into chunks that fit within both raw `max_length` and
    rendered Telegram HTML `html_max_length`, preserving paragraph and code boundaries.
    """
    if not text:
        return []

    def _fits(piece: str) -> bool:
        return len(piece) <= max_length and len(markdown_to_telegram_html(piece)) <= html_max_length

    if _fits(text):
        return [text]

    chunks: List[str] = []
    remaining = text

    while remaining:
        if _fits(remaining):
            chunks.append(remaining)
            break

        limit = min(len(remaining), max_length)
        split_at = _find_split_point(remaining, limit)
        piece = remaining[:split_at].rstrip()

        # Shrink split point if Markdown -> HTML expansion exceeds Telegram HTML limit
        while piece and len(markdown_to_telegram_html(piece)) > html_max_length:
            html_len = len(markdown_to_telegram_html(piece))
            # Scale down proportionally (with safety margin) so we converge in 1-2 iterations
            next_limit = max(1, min(split_at - 1, int(split_at * (html_max_length / html_len) * 0.92)))
            split_at = _find_split_point(remaining, next_limit)
            piece = remaining[:split_at].rstrip()
            if split_at <= 1:
                break

        if not piece:
            # Edge case: whitespace-only prefix
            split_at = max(1, split_at)
            piece = remaining[:split_at]

        chunks.append(piece)
        remaining = remaining[split_at:].lstrip()

    return chunks


async def safe_reply(
    msg: Message,
    text: str,
    parse_mode: Optional[str] = "HTML",
    reply_markup: Optional[Any] = None,
    max_retries: int = 3,
) -> Optional[Message]:
    """Send reply text, automatically converting Markdown to Telegram HTML and falling back to plain text, with retries on network errors."""
    if not text:
        return None

    last_err: Optional[Exception] = None
    for attempt in range(1, max_retries + 1):
        try:
            if parse_mode in ("HTML", "Markdown"):
                formatted_text = markdown_to_telegram_html(text)
                if len(formatted_text) > 4000:
                    formatted_text = sanitize_and_balance_html(formatted_text[:3980] + "...")
                return await msg.reply_text(formatted_text, parse_mode="HTML", reply_markup=reply_markup)
            else:
                return await msg.reply_text(text, parse_mode=parse_mode, reply_markup=reply_markup)
        except BadRequest as e:
            err_str = str(e).lower()
            if "can't parse entities" in err_str or "tag" in err_str or "formatting" in err_str or "entity" in err_str:
                logger.debug("Formatting parse failed (%s), falling back to plain text", e)
                plain_text = text if len(text) <= 4000 else text[:3980] + "..."
                try:
                    return await msg.reply_text(plain_text, parse_mode=None, reply_markup=reply_markup)
                except Exception as inner_e:
                    logger.warning("BadRequest replying with plain text: %s", inner_e)
                    return None
            logger.warning("BadRequest replying to message: %s", e)
            return None
        except RetryAfter as e:
            last_err = e
            delay = float(e.retry_after) + 0.5
            logger.warning("RetryAfter hit on safe_reply (attempt %d/%d): waiting %.1fs", attempt, max_retries, delay)
            await asyncio.sleep(delay)
        except RETRIABLE_NETWORK_EXCEPTIONS as e:
            last_err = e
            delay = 0.5 * (2 ** (attempt - 1))
            logger.warning("Network error on safe_reply (%s, attempt %d/%d). Retrying in %.1fs...", e, attempt, max_retries, delay)
            await asyncio.sleep(delay)
        except Exception as e:
            logger.error("Failed to reply: %s", e)
            return None

    logger.error("safe_reply failed after %d attempts: %s", max_retries, last_err)
    return None


async def safe_send(
    bot: Any,
    chat_id: int,
    text: str,
    thread_id: Optional[int] = None,
    parse_mode: Optional[str] = "HTML",
    reply_markup: Optional[Any] = None,
    max_retries: int = 3,
) -> Optional[Message]:
    """Send message to a chat and optional thread, converting Markdown to HTML and falling back to plain text, with retries on network errors."""
    if not text:
        return None

    last_err: Optional[Exception] = None
    kwargs = {"chat_id": chat_id, "reply_markup": reply_markup}
    if thread_id is not None:
        kwargs["message_thread_id"] = thread_id

    for attempt in range(1, max_retries + 1):
        try:
            if parse_mode in ("HTML", "Markdown"):
                formatted_text = markdown_to_telegram_html(text)
                if len(formatted_text) > 4000:
                    formatted_text = sanitize_and_balance_html(formatted_text[:3980] + "...")
                return await bot.send_message(**kwargs, text=formatted_text, parse_mode="HTML")
            else:
                send_text = text if len(text) <= 4000 else text[:3980] + "..."
                return await bot.send_message(**kwargs, text=send_text, parse_mode=parse_mode)
        except BadRequest as e:
            err_str = str(e).lower()
            if "can't parse entities" in err_str or "tag" in err_str or "formatting" in err_str or "entity" in err_str:
                logger.debug("Formatting parse failed on safe_send (%s), falling back to plain text", e)
                plain_text = text if len(text) <= 4000 else text[:3980] + "..."
                try:
                    return await bot.send_message(**kwargs, text=plain_text, parse_mode=None)
                except Exception as inner_e:
                    logger.warning("BadRequest sending message with plain text: %s", inner_e)
                    return None
            logger.warning("BadRequest sending message via safe_send: %s", e)
            return None
        except RetryAfter as e:
            last_err = e
            delay = float(e.retry_after) + 0.5
            logger.warning("RetryAfter hit on safe_send (attempt %d/%d): waiting %.1fs", attempt, max_retries, delay)
            await asyncio.sleep(delay)
        except RETRIABLE_NETWORK_EXCEPTIONS as e:
            last_err = e
            delay = 0.5 * (2 ** (attempt - 1))
            logger.warning("Network error on safe_send (%s, attempt %d/%d). Retrying in %.1fs...", e, attempt, max_retries, delay)
            await asyncio.sleep(delay)
        except Exception as e:
            logger.error("Failed to safe_send message: %s", e)
            return None

    logger.error("safe_send failed after %d attempts: %s", max_retries, last_err)
    return None


async def safe_edit(
    msg: Message,
    text: str,
    parse_mode: Optional[str] = "HTML",
    reply_markup: Optional[Any] = None,
    max_retries: int = 2,
) -> bool:
    """Edit message text, automatically converting Markdown to Telegram HTML and falling back to plain text, with retries on network blips."""
    for attempt in range(1, max_retries + 1):
        try:
            if parse_mode in ("HTML", "Markdown"):
                formatted_text = markdown_to_telegram_html(text)
                edit_text = (
                    formatted_text
                    if len(formatted_text) <= TELEGRAM_HTML_MAX_LENGTH
                    else formatted_text[: TELEGRAM_HTML_MAX_LENGTH - 20] + "..."
                )
                edit_text = sanitize_and_balance_html(edit_text)
                await msg.edit_text(edit_text, parse_mode="HTML", reply_markup=reply_markup)
                return True
            else:
                edit_text = text if len(text) <= TELEGRAM_HTML_MAX_LENGTH else text[:TELEGRAM_HTML_MAX_LENGTH - 20] + "..."
                await msg.edit_text(edit_text, parse_mode=parse_mode, reply_markup=reply_markup)
                return True
        except BadRequest as e:
            err_str = str(e).lower()
            if "message is not modified" in err_str:
                return True
            if "can't parse entities" in err_str or "tag" in err_str or "formatting" in err_str or "entity" in err_str:
                logger.debug("Formatting parse failed on edit (%s), falling back to plain text", e)
                try:
                    plain_text = text if len(text) <= TELEGRAM_HTML_MAX_LENGTH else text[:TELEGRAM_HTML_MAX_LENGTH - 20] + "..."
                    await msg.edit_text(plain_text, parse_mode=None, reply_markup=reply_markup)
                    return True
                except Exception:
                    return False
            logger.warning("BadRequest editing message: %s", e)
            return False
        except RetryAfter as e:
            delay = float(e.retry_after) + 0.5
            await asyncio.sleep(delay)
        except RETRIABLE_NETWORK_EXCEPTIONS as e:
            if attempt < max_retries:
                await asyncio.sleep(0.5)
            else:
                logger.warning("Network error editing message after %d attempts: %s", max_retries, e)
                return False
        except Exception as e:
            logger.error("Failed to edit message: %s", e)
            return False
    return False


def format_usage_data(usage_data: dict) -> str:
    """Format structured usage/quota data into a clean, mobile-friendly Telegram Markdown message."""
    lines = ["📊 *UziClaw Quota Usage*\n"]
    groups = usage_data.get("groups", [])
    if not groups:
        return "📊 *UziClaw Quota Usage*\n\n_No quota groups found._"

    for group in groups:
        gname = group.get("name", "Model Group")
        gdesc = group.get("description", "")
        # Sanitize markdown characters in dynamic names
        clean_gname = gname.replace("_", "\\_").replace("*", "\\*")
        lines.append(f"🔹 *{clean_gname}*")

        if gdesc:
            models_info = gdesc.replace("Models within this group: ", "")
            clean_models_info = models_info.replace("_", "\\_").replace("*", "\\*")
            lines.append(f"_{clean_models_info}_")

        for bucket in group.get("buckets", []):
            bname = bucket.get("name", "Limit")
            bname = bname.replace(" Remaining", "")
            clean_bname = bname.replace("_", "\\_").replace("*", "\\*")

            fraction = bucket.get("remaining_fraction", 1.0)
            try:
                fraction = max(0.0, min(1.0, float(fraction)))
            except (ValueError, TypeError):
                fraction = 1.0
            pct = round(fraction * 100)

            filled = round(fraction * 10)
            bar = "█" * filled + "░" * (10 - filled)

            status_icon = "🟢" if pct > 50 else ("🟡" if pct > 20 else "🔴")
            lines.append(f"• {status_icon} *{clean_bname}:* `{pct}%` `[{bar}]`")

            # Reset and refresh time
            reset_time = bucket.get("reset_time", "")
            time_str = ""
            if reset_time:
                try:
                    dt = datetime.fromisoformat(reset_time.replace("Z", "+00:00")).astimezone()
                    time_str = dt.strftime("%Y-%m-%d %H:%M %Z")
                except Exception:
                    time_str = reset_time

            desc = bucket.get("description", "")
            refresh_note = ""
            if "fully refresh in " in desc:
                refresh_note = desc.split("fully refresh in ")[-1].rstrip(".")

            if refresh_note:
                time_part = f" (`{time_str}`)" if time_str else ""
                lines.append(f"  ⏳ Refreshes in {refresh_note}{time_part}")
            elif time_str and pct < 100:
                lines.append(f"  ⏳ Resets at `{time_str}`")

        lines.append("")

    return "\n".join(lines).strip()



def get_interrupt_markup() -> InlineKeyboardMarkup:
    """Return inline keyboard markup with an interrupt button."""
    return InlineKeyboardMarkup([
        [InlineKeyboardButton("⏹️ Interromper Tarefa", callback_data="interrupt_task")]
    ])


_KEEP_MARKUP = object()


class RateLimitedMessageUpdater:
    """Helper to update a Telegram status message without exceeding rate limits."""

    def __init__(self, message: Message, min_interval: float = 1.5, reply_markup: Optional[Any] = None):
        self.message = message
        self.min_interval = min_interval
        self.reply_markup = reply_markup
        self.last_update_time = time.time()
        self.last_text = message.text or ""
        self._lock = asyncio.Lock()

    def can_update(self) -> bool:
        """Cheap non-blocking check whether min_interval has elapsed since the last edit."""
        return (time.time() - self.last_update_time) >= self.min_interval

    async def update(
        self,
        text: str,
        force: bool = False,
        parse_mode: Optional[str] = "HTML",
        reply_markup: Any = _KEEP_MARKUP,
    ) -> bool:
        """Update the message text if interval passed or force is True."""
        if not text:
            return False

        markup_changed = (reply_markup is not _KEEP_MARKUP and reply_markup != self.reply_markup)
        if reply_markup is not _KEEP_MARKUP:
            self.reply_markup = reply_markup

        if not markup_changed and text == self.last_text:
            return False

        now = time.time()
        if not force and not markup_changed and (now - self.last_update_time < self.min_interval):
            return False

        async with self._lock:
            # Recheck inside lock
            if not force and not markup_changed and (time.time() - self.last_update_time < self.min_interval):
                return False

            try:
                if parse_mode in ("HTML", "Markdown"):
                    formatted_text = markdown_to_telegram_html(text)
                    edit_text = (
                        formatted_text
                        if len(formatted_text) <= TELEGRAM_HTML_MAX_LENGTH
                        else formatted_text[: TELEGRAM_HTML_MAX_LENGTH - 20] + "..."
                    )
                    edit_text = sanitize_and_balance_html(edit_text)
                    await self.message.edit_text(edit_text, parse_mode="HTML", reply_markup=self.reply_markup)
                else:
                    edit_text = (
                        text
                        if len(text) <= TELEGRAM_HTML_MAX_LENGTH
                        else text[: TELEGRAM_HTML_MAX_LENGTH - 20] + "..."
                    )
                    await self.message.edit_text(edit_text, parse_mode=parse_mode, reply_markup=self.reply_markup)

                self.last_text = text
                self.last_update_time = time.time()
                return True
            except BadRequest as e:
                err_str = str(e).lower()
                if "message is not modified" in err_str:
                    return False
                if "can't parse entities" in err_str or "formatting" in err_str or "tag" in err_str or "entity" in err_str:
                    try:
                        plain_text = (
                            text
                            if len(text) <= TELEGRAM_HTML_MAX_LENGTH
                            else text[: TELEGRAM_HTML_MAX_LENGTH - 20] + "..."
                        )
                        await self.message.edit_text(plain_text, parse_mode=None, reply_markup=self.reply_markup)
                        self.last_text = text
                        self.last_update_time = time.time()
                        return True
                    except Exception:
                        pass
                logger.debug("BadRequest on message edit: %s", e)
                return False
            except RetryAfter as e:
                logger.warning("Telegram RetryAfter hit: sleep %s seconds", e.retry_after)
                await asyncio.sleep(e.retry_after)
                return False
            except Exception as e:
                logger.warning("Error editing status message: %s", e)
                return False


def format_tool_description(name: str, params: Optional[dict[str, Any]] = None) -> str:
    """Format a human-readable, concise description for a tool invocation."""
    if not params:
        params = {}

    action = params.get("toolAction")
    summary = params.get("toolSummary")

    if name == "run_command":
        cmd = params.get("CommandLine", "").strip()
        if cmd:
            first_line = cmd.splitlines()[0]
            cmd_preview = first_line if len(first_line) <= 40 else first_line[:37] + "..."
            label = action or summary
            if label:
                return f"{label} (`$ {cmd_preview}`)"
            return f"`$ {cmd_preview}`"
        return action or summary or "Executando comando no terminal"

    if name in (
        "read_file",
        "view_file",
        "edit_file",
        "replace_file_content",
        "multi_replace_file_content",
        "write_file",
        "write_to_file",
    ):
        path_val = params.get("Path") or params.get("TargetFile") or params.get("AbsolutePath") or ""
        fname = Path(path_val).name if path_val else ""
        if fname:
            if name in ("read_file", "view_file"):
                verb = "Lendo"
            elif name in ("edit_file", "replace_file_content", "multi_replace_file_content"):
                verb = "Editando"
            else:
                verb = "Criando"
            return f"{verb} `{fname}`"
        return action or summary or "Acessando arquivo"

    if name == "search_web":
        query = params.get("query", "").strip()
        query_preview = query if len(query) <= 35 else query[:32] + "..."
        if query_preview:
            return f'Buscando na web: "{query_preview}"'
        return "Buscando na web"

    if name == "read_url_content":
        url = params.get("Url", "").strip()
        url_preview = url if len(url) <= 35 else url[:32] + "..."
        return f"Lendo página: `{url_preview}`"

    if name == "run_workflow":
        desc = (params.get("Description") or "").strip()
        if desc:
            desc_preview = desc if len(desc) <= 40 else desc[:37] + "..."
            return f"Executando workflow: {desc_preview}"
        return action or summary or "Executando workflow"

    if name == "schedule":
        return action or summary or "Agendando tarefa"

    if name == "update_steps":
        return action or summary or "Atualizando checklist"

    if name == "swarm":
        return action or summary or "Coordenando swarm"

    if name == "generate_image":
        return action or summary or "Gerando imagem"

    if name in ("invoke_subagent", "define_subagent", "manage_subagents"):
        role = (params.get("Role") or "").strip()
        if name == "invoke_subagent" and role:
            return f"Subagente: {role}"
        return action or summary or "Gerenciando subagente"

    if action:
        return action
    if summary:
        return summary
    return f"Executando `{name}`"


class LiveStatusTracker:
    """
    Tracks and formats live progress of an Antigravity turn for Telegram.
    Maintains:
    - Recent completed steps (checklist with checkmarks)
    - Current active tool and human description
    - Thought / reasoning snippet
    - Text preview when final response starts streaming
    """

    _MAX_THOUGHT_CHARS = 2000
    _MAX_TEXT_PREVIEW_CHARS = 2400

    def __init__(self, updater: RateLimitedMessageUpdater, max_history: int = 3, header: Optional[str] = None):
        self.updater = updater
        self.max_history = max_history
        self.header = header
        self.history: list[str] = []
        self.current_tool_desc: Optional[str] = None
        self.current_tool_name: Optional[str] = None
        self.accumulated_thought: list[str] = []
        self._thought_len: int = 0
        self.accumulated_text: list[str] = []
        self._text_len: int = 0

    def _append_bounded(self, buf: list[str], cur_len: int, chunk: str, max_chars: int) -> int:
        buf.append(chunk)
        cur_len += len(chunk)
        if cur_len > max_chars * 2:
            tail = "".join(buf)[-max_chars:]
            buf.clear()
            buf.append(tail)
            cur_len = len(tail)
        return cur_len

    def _can_push_update(self) -> bool:
        fn = getattr(self.updater, "can_update", None)
        return bool(fn()) if callable(fn) else True

    def _get_thought_snippet(self, max_chars: int = 140) -> str:
        """Extract the most recent thought snippet."""
        if not self.accumulated_thought:
            return ""
        full = "".join(self.accumulated_thought).strip()
        if not full:
            return ""
        lines = [line.strip() for line in full.splitlines() if line.strip()]
        if not lines:
            return ""
        last_line = lines[-1]
        last_line = _RE_THOUGHT_CLEAN.sub("", last_line).strip()
        if len(last_line) > max_chars:
            last_line = "..." + last_line[-max_chars:]
        return last_line

    def build_dashboard_text(self) -> str:
        """Compose the live status dashboard text."""
        parts = []

        if self.header:
            parts.append(self.header.strip())
        else:
            parts.append("⏳ *Executando tarefa...*")

        thought_snippet = self._get_thought_snippet()
        if thought_snippet and not self.accumulated_text:
            parts.append(f"\n💭 _{thought_snippet}_")

        if self.history:
            history_lines = [f"✅ {step}" for step in self.history[-self.max_history:]]
            parts.append("\n" + "\n".join(history_lines))

        if self.current_tool_desc:
            parts.append(f"⚙️ *Agora:* {self.current_tool_desc}...")
        elif not self.accumulated_text and not self.history:
            parts.append("\n🤖 _Processando..._")

        if self.accumulated_text and not self.current_tool_desc:
            resp_accum = "".join(self.accumulated_text)
            if len(resp_accum) > 10:
                preview = resp_accum if len(resp_accum) < 1200 else "..." + resp_accum[-1200:]
                parts.append(f"\n💬 {preview}")

        return "\n".join(parts)

    async def on_event(self, event_type: str, data: Any) -> None:
        """Process an event from the Antigravity runner stream."""
        if event_type == "tool_start":
            tname = data.get("name", "tool") if isinstance(data, dict) else "tool"
            params = data.get("parameters", {}) if isinstance(data, dict) else {}
            self.current_tool_name = tname
            self.current_tool_desc = format_tool_description(tname, params)
            if self._can_push_update():
                await self.updater.update(self.build_dashboard_text())

        elif event_type == "tool_done":
            if self.current_tool_desc:
                desc = self.current_tool_desc
                if not self.history or self.history[-1] != desc:
                    self.history.append(desc)
                    if len(self.history) > self.max_history:
                        self.history.pop(0)
            self.current_tool_name = None
            self.current_tool_desc = None
            if self._can_push_update():
                await self.updater.update(self.build_dashboard_text())

        elif event_type == "thought":
            if isinstance(data, str) and data:
                self._thought_len = self._append_bounded(
                    self.accumulated_thought, self._thought_len, data, self._MAX_THOUGHT_CHARS
                )
                if not self.current_tool_desc and self._can_push_update():
                    await self.updater.update(self.build_dashboard_text())

        elif event_type == "text_delta":
            if isinstance(data, str) and data:
                self._text_len = self._append_bounded(
                    self.accumulated_text, self._text_len, data, self._MAX_TEXT_PREVIEW_CHARS
                )
                if not self.current_tool_desc and self._can_push_update():
                    await self.updater.update(self.build_dashboard_text())


def format_terminal_output(command: str, result: dict) -> List[str]:
    """Format shell command execution results into Telegram message chunks."""
    status = result.get("status", "SUCCESS")
    cmd_header = f"`$ {command}`"

    if status == "CANCELLED":
        return [f"{cmd_header}\n\n⏹️ *Command cancelled by user.*"]

    if status == "TIMEOUT":
        timeout_val = int(result.get("timeout", 120))
        return [f"{cmd_header}\n\n⏱️ *Command timed out after {timeout_val}s.*"]

    raw_output = (result.get("output") or "").strip()
    exit_code = result.get("exit_code", 0)
    new_cwd = result.get("new_cwd")
    cwd_note = f"\n📁 `{new_cwd}`" if new_cwd else ""

    # Truncate if excessively long (e.g. over 8000 characters) to avoid flooding chat
    if len(raw_output) > 8000:
        raw_output = f"[... output truncated, showing last 4000 characters ...]\n" + raw_output[-4000:]

    clean_output = raw_output.replace("```", "'''")

    if exit_code == 0:
        if not clean_output:
            return [f"{cmd_header}\n\n✅ *Done (exit code 0)*{cwd_note}"]
        footer = cwd_note
    else:
        status_line = f"❌ *Exit code {exit_code}*"
        footer = f"\n{status_line}{cwd_note}" if cwd_note else f"\n{status_line}"
        if not clean_output:
            return [f"{cmd_header}\n\n{status_line}{cwd_note}"]

    max_chunk_len = 3400
    if len(clean_output) <= max_chunk_len:
        msg_text = f"{cmd_header}\n```\n{clean_output}\n```{footer}"
        return [msg_text]

    # Split into chunks, wrapping each chunk in its own code block
    chunks = []
    raw_pieces = split_message(clean_output, max_length=max_chunk_len)
    total_pieces = len(raw_pieces)

    for i, piece in enumerate(raw_pieces):
        header_part = f"{cmd_header}\n" if i == 0 else ""
        footer_part = footer if i == total_pieces - 1 else ""
        chunk_text = f"{header_part}```\n{piece}\n```{footer_part}"
        chunks.append(chunk_text)

    return chunks
