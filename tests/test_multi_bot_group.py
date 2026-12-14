"""Unit and integration tests for multi-bot shared Telegram Forum Supergroup routing."""

import asyncio
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

PROJECT_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT_ROOT))

from telegram import MessageEntity

from src.handlers import forum_helper as fh
from src.handlers.forum_helper import (
    abbreviate_node_name,
    apply_topic_name_prefix,
    evaluate_group_routing,
    extract_command_target_bot,
    extract_mentioned_usernames,
    strip_bot_mention,
)
from src.session_manager import SessionManager


def _make_bot(bot_id: int, username: str) -> MagicMock:
    bot = MagicMock()
    bot.id = bot_id
    bot.username = username
    bot.create_forum_topic = AsyncMock()
    bot.edit_forum_topic = AsyncMock()
    bot.send_message = AsyncMock()
    return bot


def _make_chat(chat_id: int = -1004330361961, chat_type: str = "supergroup", is_forum: bool = True):
    return SimpleNamespace(id=chat_id, type=chat_type, is_forum=is_forum)


def _make_user(user_id: int = 111, username: str = "andreusd", is_bot: bool = False):
    return SimpleNamespace(id=user_id, username=username, first_name="Andreusd", full_name="Andreusd", is_bot=is_bot)


def _make_msg(
    text: str | None = None,
    caption: str | None = None,
    thread_id: int | None = None,
    is_topic_message: bool = False,
    entities=None,
    caption_entities=None,
    reply_to_message=None,
    media_group_id: str | None = None,
    photo=None,
    voice=None,
    message_id: int = 10,
):
    msg = MagicMock()
    msg.message_id = message_id
    msg.text = text
    msg.caption = caption
    msg.message_thread_id = thread_id
    msg.is_topic_message = is_topic_message
    msg.entities = entities if entities is not None else []
    msg.caption_entities = caption_entities if caption_entities is not None else []
    msg.reply_to_message = reply_to_message
    msg.media_group_id = media_group_id
    msg.photo = photo if photo is not None else []
    msg.voice = voice
    msg.audio = None
    msg.video = None
    msg.document = None
    msg.reply_text = AsyncMock()
    return msg


def _mention_entity(text: str, mention: str) -> SimpleNamespace:
    idx = text.index(mention)
    u16_offset = len(text[:idx].encode("utf-16-le")) // 2
    u16_len = len(mention.encode("utf-16-le")) // 2
    return SimpleNamespace(type=MessageEntity.MENTION, offset=u16_offset, length=u16_len)


class TestPrefixAndMentionHelpers(unittest.TestCase):
    def test_apply_topic_name_prefix(self):
        self.assertEqual(apply_topic_name_prefix("Verificar disco", "[F]"), "[F] Verificar disco")
        self.assertEqual(apply_topic_name_prefix("Verificar disco", "[D]"), "[D] Verificar disco")
        self.assertEqual(apply_topic_name_prefix("Verificar disco", "[Y]"), "[Y] Verificar disco")
        self.assertEqual(apply_topic_name_prefix("Verificar disco", ""), "Verificar disco")
        # Avoids double-prefixing
        self.assertEqual(apply_topic_name_prefix("[F] Verificar disco", "[F]"), "[F] Verificar disco")
        # Truncates cleanly within Telegram 128-char limit
        long_title = "X" * 140
        prefixed = apply_topic_name_prefix(long_title, "[D]")
        self.assertTrue(prefixed.startswith("[D] "))
        self.assertLessEqual(len(prefixed), 128)
        self.assertTrue(prefixed.endswith("..."))

    def test_abbreviate_node_name_and_mesh_topic_format(self):
        from src.mesh_server import MeshJob, MeshService

        self.assertEqual(abbreviate_node_name("andreusd-desktop"), "D")
        self.assertEqual(abbreviate_node_name("andreusd-fedora"), "F")
        self.assertEqual(abbreviate_node_name("andreusd-yoga"), "Y")
        self.assertEqual(abbreviate_node_name("desktop"), "D")
        self.assertEqual(abbreviate_node_name("some-node", topic_prefix="[F]"), "F")
        self.assertEqual(abbreviate_node_name(""), "?")

        svc = MeshService(enabled=False, node_name="andreusd-fedora")
        job = MeshJob(job_id="j1", from_node="andreusd-desktop", prompt="Verificar logs do systemd", hop=1, max_hops=3)
        with patch.object(fh, "TOPIC_NAME_PREFIX", "[F]"):
            self.assertEqual(svc._build_mesh_topic_name(job), "[D->F] Verificar logs do systemd")

        svc_y = MeshService(enabled=False, node_name="andreusd-yoga")
        job_fy = MeshJob(job_id="j2", from_node="andreusd-fedora", prompt="Checar bateria", hop=1, max_hops=3)
        with patch.object(fh, "TOPIC_NAME_PREFIX", "[Y]"):
            self.assertEqual(svc_y._build_mesh_topic_name(job_fy), "[F->Y] Checar bateria")

    def test_strip_bot_mention(self):
        self.assertEqual(strip_bot_mention("@desktop_bot verifica disco", "desktop_bot"), "verifica disco")
        self.assertEqual(strip_bot_mention("@DESKTOP_BOT, verifica disco", "desktop_bot"), "verifica disco")
        self.assertEqual(strip_bot_mention("@desktop_bot: verifica disco", "desktop_bot"), "verifica disco")
        self.assertEqual(strip_bot_mention("@desktop_bot - verifica disco", "desktop_bot"), "verifica disco")
        self.assertEqual(strip_bot_mention("verifica disco @desktop_bot", "desktop_bot"), "verifica disco")
        self.assertEqual(strip_bot_mention("@desktop_bot", "desktop_bot"), "")
        self.assertEqual(
            strip_bot_mention("@desktop_bot\nlinha 1\nlinha 2", "desktop_bot"),
            "linha 1\nlinha 2",
        )
        # Email should not be mangled
        self.assertEqual(
            strip_bot_mention("mande para user@desktop_bot.com", "desktop_bot"),
            "mande para user@desktop_bot.com",
        )

    def test_extract_mentioned_usernames_utf16_emoji(self):
        text = "🚀🔥 @UziClaw_Desktop_Bot checa isso"
        ent = _mention_entity(text, "@UziClaw_Desktop_Bot")
        msg = _make_msg(text=text, entities=[ent])
        self.assertEqual(extract_mentioned_usernames([msg]), ["uziclaw_desktop_bot"])

    def test_extract_command_target_bot(self):
        self.assertEqual(extract_command_target_bot(_make_msg(text="/device@Desktop_Bot")), "desktop_bot")
        self.assertEqual(extract_command_target_bot(_make_msg(text="/new@yoga_bot extra")), "yoga_bot")
        self.assertIsNone(extract_command_target_bot(_make_msg(text="/device")))
        self.assertIsNone(extract_command_target_bot(_make_msg(text="hello @desktop_bot")))


class TestMultiBotRoutingAndOwnership(unittest.TestCase):
    def setUp(self):
        self._tmpdir = tempfile.TemporaryDirectory()
        self.fedora_sm = SessionManager(db_path=Path(self._tmpdir.name) / "fedora.db")
        self.desktop_sm = SessionManager(db_path=Path(self._tmpdir.name) / "desktop.db")
        self.yoga_sm = SessionManager(db_path=Path(self._tmpdir.name) / "yoga.db")

        self.fedora_bot = _make_bot(1001, "uziclaw_fedora_bot")
        self.desktop_bot = _make_bot(1002, "uziclaw_desktop_bot")
        self.yoga_bot = _make_bot(1003, "uziclaw_yoga_bot")

        self.chat = _make_chat(-1004330361961, "supergroup", True)
        self.human = _make_user(555, "andreusd", is_bot=False)

    def tearDown(self):
        self._tmpdir.cleanup()

    def _eval(self, msg, bot, sm, default_bot: bool, is_command: bool = False, messages=None):
        update = SimpleNamespace(effective_chat=self.chat, effective_message=msg, effective_user=self.human)
        ctx = SimpleNamespace(bot=bot)
        with patch.object(fh, "GROUP_DEFAULT_BOT", default_bot), patch.object(fh, "GROUP_PEER_BOTS", []):
            return evaluate_group_routing(update, ctx, messages=messages, is_command=is_command, session_mgr=sm)

    def test_general_untagged_only_default_bot_responds(self):
        msg = _make_msg(text="Oi, tudo bem?", thread_id=None, is_topic_message=False)
        self.assertTrue(self._eval(msg, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)
        self.assertFalse(self._eval(msg, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)
        self.assertFalse(self._eval(msg, self.yoga_bot, self.yoga_sm, default_bot=False).should_handle)

    def test_general_mention_routes_only_to_tagged_bot(self):
        text = "@uziclaw_desktop_bot verifica o espaço em disco"
        msg = _make_msg(text=text, entities=[_mention_entity(text, "@uziclaw_desktop_bot")])

        d_fed = self._eval(msg, self.fedora_bot, self.fedora_sm, default_bot=True)
        d_desk = self._eval(msg, self.desktop_bot, self.desktop_sm, default_bot=False)
        d_yoga = self._eval(msg, self.yoga_bot, self.yoga_sm, default_bot=False)

        self.assertFalse(d_fed.should_handle)
        self.assertTrue(d_desk.should_handle)
        self.assertTrue(d_desk.mentioned_self)
        self.assertFalse(d_yoga.should_handle)

    def test_general_mention_non_bot_username_still_goes_to_default(self):
        text = "fala @andreusd sobre o @restricted decorator"
        msg = _make_msg(
            text=text,
            entities=[_mention_entity(text, "@andreusd"), _mention_entity(text, "@restricted")],
        )
        self.assertTrue(self._eval(msg, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)
        self.assertFalse(self._eval(msg, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)

    def test_general_multi_bot_mention_activates_both_tagged_bots(self):
        text = "@uziclaw_desktop_bot @uziclaw_yoga_bot chequem bateria"
        msg = _make_msg(
            text=text,
            entities=[
                _mention_entity(text, "@uziclaw_desktop_bot"),
                _mention_entity(text, "@uziclaw_yoga_bot"),
            ],
        )
        self.assertFalse(self._eval(msg, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)
        self.assertTrue(self._eval(msg, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)
        self.assertTrue(self._eval(msg, self.yoga_bot, self.yoga_sm, default_bot=False).should_handle)

    def test_specific_topic_strict_ownership(self):
        # Desktop created topic 500
        self.desktop_sm.claim_topic(self.chat.id, 500)
        reply_created = SimpleNamespace(
            forum_topic_created=SimpleNamespace(name="[D] Disco"),
            from_user=SimpleNamespace(id=self.desktop_bot.id, is_bot=True, username=self.desktop_bot.username),
        )
        msg = _make_msg(text="mostra os maiores arquivos", thread_id=500, is_topic_message=True, reply_to_message=reply_created)

        self.assertTrue(self._eval(msg, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)
        self.assertFalse(self._eval(msg, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)
        self.assertFalse(self._eval(msg, self.yoga_bot, self.yoga_sm, default_bot=False).should_handle)
        self.assertEqual(self.fedora_sm.get_topic_owner(self.chat.id, 500), "other")

        # Even if user mentions @uziclaw_fedora_bot inside Desktop's topic, ONLY Desktop responds (strict isolation)
        text2 = "compara com o @uziclaw_fedora_bot"
        msg2 = _make_msg(
            text=text2,
            entities=[_mention_entity(text2, "@uziclaw_fedora_bot")],
            thread_id=500,
            is_topic_message=True,
            reply_to_message=reply_created,
        )
        self.assertTrue(self._eval(msg2, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)
        self.assertFalse(self._eval(msg2, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)

    def test_legacy_fedora_topic_in_sessions_table_recognized_as_self(self):
        # Simulate pre-existing topic stored ONLY in sessions table (no topic_ownership row)
        conn = sqlite3.connect(self.fedora_sm.db_path)
        with conn:
            conn.execute(
                """
                INSERT INTO sessions (session_key, chat_id, thread_id, conversation_id, cwd, autopilot, updated_at)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                """,
                (f"{self.chat.id}:2268", self.chat.id, 2268, "conv-old", "/home/andreusd", 1, 1000.0),
            )
        conn.close()

        self.assertEqual(self.fedora_sm.get_topic_owner(self.chat.id, 2268), "self")
        msg = _make_msg(text="continua aqui", thread_id=2268, is_topic_message=True, reply_to_message=None)
        self.assertTrue(self._eval(msg, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)
        self.assertFalse(self._eval(msg, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)

    def test_db_recovery_via_forum_topic_created_from_user(self):
        # Empty DB on Desktop, but Telegram says Desktop created topic 600
        reply_created = SimpleNamespace(
            forum_topic_created=SimpleNamespace(name="[D] Recovery"),
            from_user=SimpleNamespace(id=self.desktop_bot.id, is_bot=True),
        )
        msg = _make_msg(text="oi", thread_id=600, is_topic_message=True, reply_to_message=reply_created)
        self.assertTrue(self._eval(msg, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)
        self.assertEqual(self.desktop_sm.get_topic_owner(self.chat.id, 600), "self")
        self.assertFalse(self._eval(msg, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)

    def test_human_manual_topic_tagged_persists_across_followup_messages(self):
        reply_human = SimpleNamespace(
            forum_topic_created=SimpleNamespace(name="Manual Yoga"),
            from_user=self.human,
        )
        # Turn 1: user mentions @uziclaw_yoga_bot
        t1 = "@uziclaw_yoga_bot oi"
        msg1 = _make_msg(
            text=t1,
            entities=[_mention_entity(t1, "@uziclaw_yoga_bot")],
            thread_id=700,
            is_topic_message=True,
            reply_to_message=reply_human,
        )
        self.assertFalse(self._eval(msg1, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)
        self.assertFalse(self._eval(msg1, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)
        self.assertTrue(self._eval(msg1, self.yoga_bot, self.yoga_sm, default_bot=False).should_handle)

        # Turn 2: user sends follow-up WITHOUT any mention -> Yoga STILL owns it, Fedora STILL ignores!
        msg2 = _make_msg(
            text="agora verifica a bateria",
            thread_id=700,
            is_topic_message=True,
            reply_to_message=reply_human,
        )
        self.assertFalse(self._eval(msg2, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)
        self.assertFalse(self._eval(msg2, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)
        self.assertTrue(self._eval(msg2, self.yoga_bot, self.yoga_sm, default_bot=False).should_handle)

    def test_human_manual_topic_untagged_claimed_by_default_bot(self):
        reply_human = SimpleNamespace(
            forum_topic_created=SimpleNamespace(name="Manual Fedora"),
            from_user=self.human,
        )
        msg = _make_msg(text="oi", thread_id=701, is_topic_message=True, reply_to_message=reply_human)
        self.assertTrue(self._eval(msg, self.fedora_bot, self.fedora_sm, default_bot=True).should_handle)
        self.assertFalse(self._eval(msg, self.desktop_bot, self.desktop_sm, default_bot=False).should_handle)
        self.assertEqual(self.fedora_sm.get_topic_owner(self.chat.id, 701), "self")
        self.assertEqual(self.desktop_sm.get_topic_owner(self.chat.id, 701), "other")

    def test_commands_in_general_and_topics(self):
        # /device in General -> only Fedora
        cmd_plain = _make_msg(text="/device")
        self.assertTrue(self._eval(cmd_plain, self.fedora_bot, self.fedora_sm, default_bot=True, is_command=True).should_handle)
        self.assertFalse(self._eval(cmd_plain, self.desktop_bot, self.desktop_sm, default_bot=False, is_command=True).should_handle)

        # /device@uziclaw_desktop_bot in General -> only Desktop
        cmd_targeted = _make_msg(text="/device@uziclaw_desktop_bot")
        self.assertFalse(self._eval(cmd_targeted, self.fedora_bot, self.fedora_sm, default_bot=True, is_command=True).should_handle)
        self.assertTrue(self._eval(cmd_targeted, self.desktop_bot, self.desktop_sm, default_bot=False, is_command=True).should_handle)
        self.assertFalse(self._eval(cmd_targeted, self.yoga_bot, self.yoga_sm, default_bot=False, is_command=True).should_handle)

        # /status inside Desktop's topic -> only Desktop
        self.desktop_sm.claim_topic(self.chat.id, 505)
        cmd_in_topic = _make_msg(text="/status", thread_id=505, is_topic_message=True)
        self.assertFalse(self._eval(cmd_in_topic, self.fedora_bot, self.fedora_sm, default_bot=True, is_command=True).should_handle)
        self.assertTrue(self._eval(cmd_in_topic, self.desktop_bot, self.desktop_sm, default_bot=False, is_command=True).should_handle)

    def test_private_dm_always_handled_even_when_not_default(self):
        priv_chat = _make_chat(555, "private", False)
        msg = _make_msg(text="oi no privado")
        update = SimpleNamespace(effective_chat=priv_chat, effective_message=msg, effective_user=self.human)
        ctx = SimpleNamespace(bot=self.desktop_bot)
        with patch.object(fh, "GROUP_DEFAULT_BOT", False):
            decision = evaluate_group_routing(update, ctx, session_mgr=self.desktop_sm)
        self.assertTrue(decision.should_handle)


class TestMultiBotEndToEndHandlers(unittest.TestCase):
    def setUp(self):
        self._tmpdir = tempfile.TemporaryDirectory()
        self.sm = SessionManager(db_path=Path(self._tmpdir.name) / "sessions.db")
        self.chat = _make_chat(-1004330361961, "supergroup", True)
        self.human = _make_user(555, "andreusd", is_bot=False)

    def tearDown(self):
        self._tmpdir.cleanup()

    def test_mention_only_in_general_opens_empty_ready_topic_with_prefix(self):
        from src.handlers import chat as chat_mod

        text = "@uziclaw_desktop_bot"
        msg = _make_msg(text=text, entities=[_mention_entity(text, "@uziclaw_desktop_bot")])
        bot = _make_bot(1002, "uziclaw_desktop_bot")
        bot.create_forum_topic = AsyncMock(return_value=SimpleNamespace(message_thread_id=901, name="[D] Nova Conversa"))
        update = SimpleNamespace(effective_chat=self.chat, effective_message=msg, effective_user=self.human)
        ctx = SimpleNamespace(bot=bot)

        with patch("src.auth.is_user_authorized", return_value=True), \
             patch.object(fh, "GROUP_DEFAULT_BOT", False), \
             patch.object(fh, "TOPIC_NAME_PREFIX", "[D]"), \
             patch.object(fh, "session_manager", self.sm), \
             patch.object(chat_mod, "session_manager", self.sm), \
             patch("src.antigravity_runner.AntigravityRunner.run", new_callable=AsyncMock) as mock_run:
            asyncio.run(chat_mod.handle_message(update, ctx))

        # Opens topic with [D] prefix, claims ownership, sends welcome, does NOT invoke LLM
        bot.create_forum_topic.assert_called_once()
        created_name = bot.create_forum_topic.call_args[1]["name"]
        self.assertTrue(created_name.startswith("[D] Nova Conversa"))
        mock_run.assert_not_called()
        msg.reply_text.assert_not_called()
        self.assertEqual(self.sm.get_topic_owner(self.chat.id, 901), "self")
        self.assertTrue(
            any(c[1].get("message_thread_id") == 901 for c in bot.send_message.call_args_list)
        )

    def test_tagged_prompt_in_general_strips_mention_and_prefixes_topic(self):
        from src.handlers import chat as chat_mod

        text = "@uziclaw_yoga_bot verifica a bateria"
        msg = _make_msg(text=text, entities=[_mention_entity(text, "@uziclaw_yoga_bot")])
        bot = _make_bot(1003, "uziclaw_yoga_bot")
        bot.create_forum_topic = AsyncMock(return_value=SimpleNamespace(message_thread_id=902, name="[Y] verifica a bateria"))
        status_msg = MagicMock()
        status_msg.edit_text = AsyncMock()
        bot.send_message = AsyncMock(return_value=status_msg)
        update = SimpleNamespace(effective_chat=self.chat, effective_message=msg, effective_user=self.human)
        ctx = SimpleNamespace(bot=bot)

        with patch("src.auth.is_user_authorized", return_value=True), \
             patch.object(fh, "GROUP_DEFAULT_BOT", False), \
             patch.object(fh, "TOPIC_NAME_PREFIX", "[Y]"), \
             patch.object(fh, "session_manager", self.sm), \
             patch.object(chat_mod, "session_manager", self.sm), \
             patch("src.antigravity_runner.AntigravityRunner.run", new_callable=AsyncMock) as mock_run:
            mock_run.return_value = {"status": "SUCCESS", "response": "Bateria em 85%", "conversation_id": "conv-y1"}
            asyncio.run(chat_mod.handle_message(update, ctx))

        created_name = bot.create_forum_topic.call_args[1]["name"]
        self.assertEqual(created_name, "[Y] verifica a bateria")
        sent_prompt = mock_run.call_args[1]["prompt"]
        self.assertIn("verifica a bateria", sent_prompt)
        self.assertNotIn("@uziclaw_yoga_bot", sent_prompt)
        self.assertEqual(self.sm.get_topic_owner(self.chat.id, 902), "self")

    def test_album_with_caption_mention_routes_only_to_mentioned_bot(self):
        from src.handlers import chat as chat_mod

        cap = "@uziclaw_desktop_bot compara essas telas"
        p1 = _make_msg(
            caption=None,
            media_group_id="alb-1",
            photo=[SimpleNamespace(file_id="file_img_1")],
            message_id=21,
        )
        p2 = _make_msg(
            caption=cap,
            caption_entities=[_mention_entity(cap, "@uziclaw_desktop_bot")],
            media_group_id="alb-1",
            photo=[SimpleNamespace(file_id="file_img_2")],
            message_id=22,
        )

        # Secondary bot (Desktop) should handle the album; Default bot (Fedora) should ignore it
        desktop_bot = _make_bot(1002, "uziclaw_desktop_bot")
        desktop_bot.create_forum_topic = AsyncMock(return_value=SimpleNamespace(message_thread_id=910, name="[D] compara"))
        status_msg = MagicMock()
        status_msg.edit_text = AsyncMock()
        desktop_bot.send_message = AsyncMock(return_value=status_msg)

        fedora_bot = _make_bot(1001, "uziclaw_fedora_bot")

        async def _run_album(bot, default_flag, prefix):
            u1 = SimpleNamespace(effective_chat=self.chat, effective_message=p1, effective_user=self.human)
            u2 = SimpleNamespace(effective_chat=self.chat, effective_message=p2, effective_user=self.human)
            ctx = SimpleNamespace(bot=bot)
            with patch("src.auth.is_user_authorized", return_value=True), \
                 patch.object(chat_mod, "MEDIA_GROUP_DEBOUNCE_SECONDS", 0.02), \
                 patch.object(chat_mod, "download_telegram_file_with_retry", new_callable=AsyncMock), \
                 patch.object(fh, "GROUP_DEFAULT_BOT", default_flag), \
                 patch.object(fh, "TOPIC_NAME_PREFIX", prefix), \
                 patch.object(fh, "session_manager", self.sm), \
                 patch.object(chat_mod, "session_manager", self.sm), \
                 patch("src.antigravity_runner.AntigravityRunner.run", new_callable=AsyncMock) as mock_run:
                mock_run.return_value = {"status": "SUCCESS", "response": "Comparado!", "conversation_id": "conv-alb"}
                await asyncio.gather(
                    chat_mod.handle_message(u1, ctx),
                    chat_mod.handle_message(u2, ctx),
                )
                return mock_run

        fed_run = asyncio.run(_run_album(fedora_bot, True, "[F]"))
        fedora_bot.create_forum_topic.assert_not_called()
        fed_run.assert_not_called()

        desk_run = asyncio.run(_run_album(desktop_bot, False, "[D]"))
        desktop_bot.create_forum_topic.assert_called_once()
        self.assertEqual(desktop_bot.create_forum_topic.call_args[1]["name"], "[D] compara essas telas")
        desk_run.assert_called_once()
        self.assertNotIn("@uziclaw_desktop_bot", desk_run.call_args[1]["prompt"])

    def test_unknown_command_for_other_bot_is_silently_ignored(self):
        from src.handlers import commands as cmd_mod

        msg = _make_msg(text="/device@uziclaw_desktop_bot")
        fedora_bot = _make_bot(1001, "uziclaw_fedora_bot")
        update = SimpleNamespace(effective_chat=self.chat, effective_message=msg, effective_user=self.human)
        ctx = SimpleNamespace(bot=fedora_bot)

        with patch("src.auth.is_user_authorized", return_value=True), \
             patch.object(fh, "GROUP_DEFAULT_BOT", True), \
             patch.object(fh, "session_manager", self.sm):
            asyncio.run(cmd_mod.handle_unknown_command(update, ctx))

        msg.reply_text.assert_not_called()

    def test_voice_auto_refinement_preserves_topic_prefix(self):
        from src.handlers import chat as chat_mod

        msg = _make_msg(voice=SimpleNamespace(file_id="voice_12345678"), message_id=30)
        bot = _make_bot(1001, "uziclaw_fedora_bot")
        bot.create_forum_topic = AsyncMock(return_value=SimpleNamespace(message_thread_id=920, name="[F] Áudio"))
        status_msg = MagicMock()
        status_msg.edit_text = AsyncMock()
        bot.send_message = AsyncMock(return_value=status_msg)
        update = SimpleNamespace(effective_chat=self.chat, effective_message=msg, effective_user=self.human)
        ctx = SimpleNamespace(bot=bot)

        with patch("src.auth.is_user_authorized", return_value=True), \
             patch.object(chat_mod, "download_telegram_file_with_retry", new_callable=AsyncMock), \
             patch.object(fh, "GROUP_DEFAULT_BOT", True), \
             patch.object(fh, "TOPIC_NAME_PREFIX", "[F]"), \
             patch.object(fh, "session_manager", self.sm), \
             patch.object(chat_mod, "session_manager", self.sm), \
             patch("src.antigravity_runner.AntigravityRunner.run", new_callable=AsyncMock) as mock_run:
            mock_run.return_value = {
                "status": "SUCCESS",
                "response": "Resumo da reunião de planejamento concluído.",
                "conversation_id": "conv-v1",
            }
            asyncio.run(chat_mod.handle_message(update, ctx))

        self.assertTrue(bot.create_forum_topic.call_args[1]["name"].startswith("[F] Áudio"))
        bot.edit_forum_topic.assert_called_once()
        refined = bot.edit_forum_topic.call_args[1]["name"]
        self.assertTrue(refined.startswith("[F] Resumo da reunião"))

    def test_post_init_registers_commands_for_forum_group_id(self):
        from src import bot as bot_mod

        fake_app = MagicMock()
        fake_app.bot = MagicMock()
        fake_app.bot.delete_my_commands = AsyncMock()
        fake_app.bot.set_my_commands = AsyncMock()

        with patch.object(bot_mod, "FORUM_GROUP_ID", -1004330361961), \
             patch.object(bot_mod, "load_authorized_users", return_value={"555"}), \
             patch.object(bot_mod.scheduler_service, "start"), \
             patch.object(bot_mod.mesh_service, "start", new_callable=AsyncMock), \
             patch.object(bot_mod, "cleanup_old_media"):
            asyncio.run(bot_mod.post_init(fake_app))

        registered_chats = {
            call.kwargs["scope"].chat_id
            for call in fake_app.bot.set_my_commands.call_args_list
        }
        self.assertEqual(registered_chats, {555, -1004330361961})


if __name__ == "__main__":
    unittest.main()
