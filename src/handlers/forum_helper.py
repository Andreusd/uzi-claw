"""Forum topics helpers, isolation logic, and title generation for UziClaw."""

import asyncio
from dataclasses import dataclass
import functools
import inspect
import logging
import re
from datetime import datetime
from typing import Optional, Any
import httpx
from telegram import Message, Chat, MessageEntity
from telegram.error import TimedOut, NetworkError, RetryAfter

from ..config import FORUM_GROUP_ID, GROUP_DEFAULT_BOT, GROUP_PEER_BOTS, TOPIC_NAME_PREFIX
from ..session_manager import session_manager

logger = logging.getLogger(__name__)

# Telegram Forum Topic Custom Emoji IDs (from official topic icons sticker pack)
# Telegram Forum Topic Custom Emoji IDs (from official topic icons sticker pack)
FORUM_TOPIC_ICONS = {
    "chat": "5417915203100613993",     # 💬
    "voice": "5377544228505134960",    # 🎙
    "image": "5310039132297242441",    # 🎨
    "audio": "5310045076531978942",    # 🎵
    "document": "5357315181649076022", # 📁
    "terminal": "5350554349074391003", # 💻
    "command": "5312016608254762256",  # ⚡️
    "code": "5350554349074391003",     # 💻
    "ai": "5309832892262654231",       # 🤖
    "brain": "5237889595894414384",    # 🧠
    "video": "5368653135101310687",    # 🎬
    "music": "5310045076531978942",    # 🎵
    "money": "5350452584119279096",    # 💰
    "stats": "5350305691942788490",    # 📈
    "notes": "5373251851074415873",    # 📝
    "books": "5350481781306958339",    # 📚
    "check": "5237699328843200968",    # ✅
    "calendar": "5433614043006903194", # 📆
    "search": "5309965701241379366",   # 🔎
    "idea": "5312536423851630001",     # 💡
    "games": "5309950797704865693",    # 🎮
    "travel": "5348436127038579546",   # ✈️
    "food": "5350444672789519765",     # 🍕
    "health": "5350307998340226571",   # 🩺
    "question": "5377316857231450742", # ❓
    "alert": "5379748062124056162",    # ❗️
}

EMOJI_TO_TOPIC_STICKER = {
    "💻": "5350554349074391003",
    "🤖": "5309832892262654231",
    "🧠": "5237889595894414384",
    "🎬": "5368653135101310687",
    "🎵": "5310045076531978942",
    "🔎": "5309965701241379366",
    "🔍": "5309965701241379366",
    "💡": "5312536423851630001",
    "📝": "5373251851074415873",
    "✍️": "5238156910363950406",
    "✍": "5238156910363950406",
    "📚": "5350481781306958339",
    "✅": "5237699328843200968",
    "📆": "5433614043006903194",
    "📅": "5433614043006903194",
    "💰": "5350452584119279096",
    "📈": "5350305691942788490",
    "📉": "5350713563512052787",
    "🎮": "5309950797704865693",
    "✈️": "5348436127038579546",
    "✈": "5348436127038579546",
    "🚗": "5312322066328853156",
    "🏠": "5312486108309757006",
    "☕️": "5350392020785437399",
    "☕": "5350392020785437399",
    "🍕": "5350444672789519765",
    "🩺": "5350307998340226571",
    "❓": "5377316857231450742",
    "❗️": "5379748062124056162",
    "🔥": "5312241539987020022",
    "⚡️": "5312016608254762256",
    "⚡": "5312016608254762256",
    "🎨": "5310039132297242441",
    "🖼️": "5310039132297242441",
    "🖼": "5310039132297242441",
    "📁": "5357315181649076022",
    "📄": "5357315181649076022",
    "🎙️": "5377544228505134960",
    "🎙": "5377544228505134960",
    "💬": "5417915203100613993",
}

# Semantic rules for classifying prompts into topic categories
CATEGORIES_RULES = [
    # (name, emoji, sticker_id, weight, compiled_regex)
    ("code", "💻", "5350554349074391003", 2, re.compile(r"\b(código|codigo|script|programar|programação|programacao|desenvolver|função|funcao|classe|class|debug|bug|erro|error|fix|patch|git|github|commit|branch|repo|repository|terminal|bash|zsh|shell|linux|fedora|ubuntu|debian|windows|macos|python|javascript|typescript|node|npm|pnpm|yarn|docker|container|compose|kubernetes|k8s|systemd|service|processo|daemon|servidor|server|ssh|nginx|caddy|apache|api|rest|fastapi|flask|django|express|sql|sqlite|postgres|postgresql|mysql|database|banco de dados|redis|orm|sqlalchemy|alembic|html|css|tailwind|react|vue|svelte|nextjs|vite|webpack|compilar|build|deploy|ci\/cd|pipeline|teste|testes|pytest|unittest|benchmark|otimizar|otimização|otimizacao|recurso|recursos|memoria|memória|cpu|ram|swap|disco|disk|cgroup|uziclaw)\b", re.IGNORECASE)),
    ("ai", "🤖", "5309832892262654231", 2, re.compile(r"\b(ia|ai|inteligência artificial|inteligencia artificial|llm|gpt|gemini|claude|chatgpt|deepseek|llama|mistral|ollama|anthropic|openai|huggingface|prompt|antigravity|agy|subagente|subagent|agente|agent|bot|assistente|machine learning|deep learning|neural|treinamento|fine-tuning|rag|embedding|embeddings|automação|automacao)\b", re.IGNORECASE)),
    ("video", "🎬", "5368653135101310687", 2, re.compile(r"\b(vídeo|video|vídeos|videos|youtube|yt|filme|filmes|cinema|movie|movies|série|serie|séries|series|episódio|episodio|temporada|season|netflix|prime video|hbo|disney|torrent|torrents|qbittorrent|legendas|legenda|stream|streaming|assistir|trailer|dexter)\b", re.IGNORECASE)),
    ("music", "🎵", "5310045076531978942", 2, re.compile(r"\b(música|musica|músicas|musicas|som|áudio|audio|mp3|wav|flac|playlist|spotify|deezer|apple music|banda|cantor|cantora|álbum|album|faixa|track|violão|guitarra|piano|bateria|ritmo|melodia|podcast)\b", re.IGNORECASE)),
    ("money", "💰", "5350452584119279096", 2, re.compile(r"\b(dinheiro|grana|custo|custos|preço|preco|preços|precos|cotação|cotacao|valor|valores|orçamento|orcamento|gasto|gastos|despesa|despesas|comprar|compra|compras|pagar|pagamento|boleto|fatura|cartão|cartao|banco|pix|investimento|investir|ações|acoes|renda|salário|salario|bitcoin|btc|ethereum|crypto|cripto|dólar|dolar|real|reais)\b", re.IGNORECASE)),
    ("stats", "📈", "5350305691942788490", 2, re.compile(r"\b(métrica|metrica|métricas|metricas|estatística|estatistica|estatísticas|estatisticas|gráfico|grafico|gráficos|graficos|analytics|dashboard|relatório|relatorio|kpi|conversão|performance|desempenho)\b", re.IGNORECASE)),
    ("notes", "📝", "5373251851074415873", 2, re.compile(r"\b(nota|notas|anotação|anotações|anotacao|anotacoes|anotar|obsidian|resumo|resumir|resuma|escrever|escrita|redigir|redação|redacao|artigo|post|blog|texto|documentação|documentacao|documento|docs|manual|tutorial|guia|readme)\b", re.IGNORECASE)),
    ("books", "📚", "5350481781306958339", 2, re.compile(r"\b(livro|livros|ler|leitura|ebook|estudo|estudos|estudar|estude|aprender|aprendizado|aula|curso|faculdade|universidade|escola|educação|educacao|disciplina|prova|exame|concurso|paper)\b", re.IGNORECASE)),
    ("check", "✅", "5237699328843200968", 2, re.compile(r"\b(tarefa|tarefas|task|tasks|todo|to-do|checklist|planejar|planejamento|plano|meta|metas|objetivo|objetivos|organizar|organização|organizacao|concluir|concluído|concluido|feito|resolver|solucionar)\b", re.IGNORECASE)),
    ("calendar", "📆", "5433614043006903194", 1, re.compile(r"\b(agenda|agendar|agendamento|calendário|calendario|horário|horario|hora|horas|amanhã|amanha|ontem|semana|mês|mes|ano|data|prazo|deadline|lembrete|lembrar|lembre|cron|rotina|alarme)\b", re.IGNORECASE)),
    ("search", "🔎", "5309965701241379366", 2, re.compile(r"\b(pesquisa|pesquisar|pesquise|busca|buscar|busque|procura|procurar|investigar|investigação|investigacao|analisar|análise|analise|verificar|checar|descobrir|encontrar|rastrear|search|find|lookup|survey|explore)\b", re.IGNORECASE)),
    ("idea", "💡", "5312536423851630001", 2, re.compile(r"\b(ideia|ideias|sugestão|sugestao|sugestões|sugestoes|sugerir|proposta|brainstorm|criatividade|pensar|insight|insights|dica|dicas|conselho|alternativa|alternativas)\b", re.IGNORECASE)),
    ("games", "🎮", "5309950797704865693", 2, re.compile(r"\b(jogo|jogos|game|games|gaming|jogar|steam|playstation|ps5|xbox|nintendo|switch|gamer|rpg|gameplay|fase|boss)\b", re.IGNORECASE)),
    ("travel", "✈️", "5348436127038579546", 2, re.compile(r"\b(viagem|viagens|viajar|viaje|turismo|voo|voos|avião|aviao|aeroporto|passagem|passagens|hotel|hospedagem|mala|roteiro|praia|carro|veículo|veiculo|automóvel|trânsito|transito|uber|ônibus|onibus|estrada)\b", re.IGNORECASE)),
    ("food", "🍕", "5350444672789519765", 2, re.compile(r"\b(comida|comer|almoço|almoco|jantar|café|cafe|lanche|restaurante|receita|receitas|cozinhar|culinária|culinaria|pizza|hambúrguer|hamburguer|bebida|cardápio|cardapio|delivery|ifood)\b", re.IGNORECASE)),
    ("health", "🩺", "5350307998340226571", 2, re.compile(r"\b(saúde|saude|médico|medico|hospital|remédio|remedio|medicamento|doença|sintoma|sintomas|dor|exame|treino|academia|exercício|exercicio|dieta|nutrição|nutricao|peso|sono)\b", re.IGNORECASE)),
    ("question", "❓", "5377316857231450742", 2, re.compile(r"\b(dúvida|duvida|dúvidas|duvidas|ajuda|ajudar|ajude|socorro|help|como fazer|como posso|o que é|o que significa|qual a diferença|por que|porque|por quê|quem é|onde fica)\b", re.IGNORECASE)),
    ("alert", "❗️", "5379748062124056162", 2, re.compile(r"\b(urgente|urgência|urgencia|emergência|emergencia|perigo|crítico|critico|alerta|atenção|atencao|cuidado|grave|falha grave)\b", re.IGNORECASE)),
]


def detect_topic_icon_from_prompt(
    prompt_text: Optional[str] = None,
    topic_type: Optional[str] = None,
) -> tuple[str, str]:
    """
    Intelligently select the topic emoji and custom emoji sticker ID based on prompt content or topic type.
    Returns: (emoji_char, custom_emoji_id)
    """
    if topic_type and topic_type in FORUM_TOPIC_ICONS:
        icon_id = FORUM_TOPIC_ICONS[topic_type]
        for em, sid in EMOJI_TO_TOPIC_STICKER.items():
            if sid == icon_id:
                return em, icon_id
        return "💬", icon_id

    if not prompt_text:
        return "💬", FORUM_TOPIC_ICONS["chat"]

    cleaned = clean_prompt_for_display(prompt_text)

    # 1. Attachment inspection
    if cleaned.startswith("[Attached Voice Note:"):
        if "User's note:" in cleaned:
            note = cleaned.split("User's note:")[-1].strip()
            if note:
                return detect_topic_icon_from_prompt(note)
        return "🎙️", FORUM_TOPIC_ICONS["voice"]

    if cleaned.startswith("[Attached Image:"):
        lines = [line.strip() for line in cleaned.splitlines() if line.strip() and not line.startswith("[Attached Image:")]
        if lines:
            return detect_topic_icon_from_prompt(" ".join(lines))
        return "🎨", FORUM_TOPIC_ICONS["image"]

    if cleaned.startswith("[Attached Audio File:"):
        if "User's note:" in cleaned:
            note = cleaned.split("User's note:")[-1].strip()
            if note:
                return detect_topic_icon_from_prompt(note)
        return "🎵", FORUM_TOPIC_ICONS["audio"]

    if cleaned.startswith("[Attached Video:"):
        lines = [line.strip() for line in cleaned.splitlines() if line.strip() and not line.startswith("[Attached Video:")]
        if lines:
            return detect_topic_icon_from_prompt(" ".join(lines))
        return "🎬", FORUM_TOPIC_ICONS["video"]

    if cleaned.startswith("[Attached Document:"):
        doc_m = re.search(r"doc_\d+_(.+?)(?:\s+\(Use view_file|\n)", cleaned)
        doc_name = doc_m.group(1).lower() if doc_m else ""
        if any(doc_name.endswith(ext) for ext in [".py", ".js", ".ts", ".sh", ".json", ".yaml", ".yml", ".sql", ".c", ".cpp", ".rs", ".go"]):
            return "💻", FORUM_TOPIC_ICONS["code"]
        if any(doc_name.endswith(ext) for ext in [".pdf", ".epub", ".mobi"]):
            return "📚", FORUM_TOPIC_ICONS["books"]
        return "📁", FORUM_TOPIC_ICONS["document"]

    # 2. Check if the text starts with an explicit emoji
    for em, sid in EMOJI_TO_TOPIC_STICKER.items():
        if cleaned.startswith(em):
            return em, sid

    # 3. Match against semantic categories with scoring
    best_score = 0
    best_match = ("💬", FORUM_TOPIC_ICONS["chat"])

    for cat_name, emoji_char, sticker_id, weight, rx in CATEGORIES_RULES:
        matches = rx.findall(cleaned)
        score = len(matches) * weight
        if score > best_score:
            best_score = score
            best_match = (emoji_char, sticker_id)

    return best_match


def is_forum_general_chat(chat: Optional[Chat], msg: Optional[Message]) -> bool:
    """
    Check if a message was sent to the General topic of a Telegram forum supergroup.
    In Telegram Bot API, the General topic in a forum supergroup is identified when
    chat.is_forum is True, chat.type is 'supergroup', and message_thread_id is None or 1.
    """
    if not chat:
        return False

    chat_type = getattr(chat, "type", None)
    if chat_type and str(chat_type).lower() != "supergroup":
        return False

    is_forum = getattr(chat, "is_forum", False)
    if is_forum is not True:
        return False

    thread_id = getattr(msg, "message_thread_id", None) if msg else None
    is_topic = getattr(msg, "is_topic_message", False) if msg else False

    # A custom forum topic has is_topic=True and thread_id > 1
    if is_topic is True and thread_id is not None and thread_id > 1:
        return False

    return True


def clean_prompt_for_display(prompt_text: str) -> str:
    """Clean internal prompt prefixes, context injection tags, and metadata."""
    if not prompt_text:
        return ""
    text = prompt_text
    m = re.search(r"<USER_REQUEST>(.*?)</USER_REQUEST>", text, re.DOTALL)
    if m:
        text = m.group(1).strip()
    text = re.sub(r"^\[Context:.*?\]\s*", "", text, flags=re.DOTALL).strip()
    return text


def generate_topic_name(prompt_text: str, default_prefix: str = "Conversa") -> str:
    """
    Generate a clean, readable topic name for Telegram forum topic without emoji prefix.
    """
    cleaned = clean_prompt_for_display(prompt_text)
    now_str = datetime.now().strftime("%d/%m %H:%M")

    if not cleaned:
        return f"{default_prefix} {now_str}"

    if cleaned.startswith("[Attached Voice Note:"):
        if "User's note:" in cleaned:
            title = cleaned.split("User's note:")[-1].strip()
        else:
            title = f"Áudio {now_str}"
        return title[:128]

    if cleaned.startswith("[Attached Image:"):
        # Check if there is user text
        lines = [line.strip() for line in cleaned.splitlines() if line.strip() and not line.startswith("[Attached Image:")]
        if lines:
            title = lines[0]
        else:
            img_count = cleaned.count("[Attached Image:")
            img_desc = f"{img_count} Imagens" if img_count > 1 else "Imagem"
            title = f"{img_desc} {now_str}"
        return title[:128]

    if cleaned.startswith("[Attached Audio File:"):
        if "User's note:" in cleaned:
            title = cleaned.split("User's note:")[-1].strip()
        else:
            title = f"Áudio {now_str}"
        return title[:128]

    if cleaned.startswith("[Attached Video:"):
        # Check if there is user text
        lines = [line.strip() for line in cleaned.splitlines() if line.strip() and not line.startswith("[Attached Video:")]
        if lines:
            title = lines[0]
        else:
            vid_count = cleaned.count("[Attached Video:")
            vid_desc = f"{vid_count} Vídeos" if vid_count > 1 else "Vídeo"
            title = f"{vid_desc} {now_str}"
        return title[:128]

    if cleaned.startswith("[Attached Document:"):
        doc_m = re.search(r"doc_\d+_(.+?)(?:\s+\(Use view_file|\n)", cleaned)
        if doc_m:
            title = doc_m.group(1)
        else:
            title = f"Documento {now_str}"
        return title[:128]

    # Plain text: pick first non-empty line
    first_line = ""
    for line in cleaned.splitlines():
        line = line.strip()
        if line:
            first_line = line
            break

    # Strip markdown symbols
    first_line = re.sub(r"[*_`#~\[\]\(\)]", "", first_line).strip()
    if not first_line:
        first_line = f"{default_prefix} {now_str}"

    title = first_line

    if len(title) > 120:
        title = title[:117] + "..."
    return title[:128]


def get_topic_icon_id(prompt_text: Optional[str] = None, topic_type: Optional[str] = None) -> str:
    """
    Get the official Telegram forum topic custom emoji ID based on topic type or prompt content.
    """
    _, icon_id = detect_topic_icon_from_prompt(prompt_text=prompt_text, topic_type=topic_type)
    return icon_id


async def create_forum_topic_with_retry(
    bot: Any,
    chat_id: int | str,
    name: str,
    icon_custom_emoji_id: Optional[str] = None,
    icon_color: Optional[int] = None,
    max_retries: int = 3,
    initial_delay: float = 1.0,
) -> Optional[Any]:
    """
    Create a forum topic with automatic retries for transient network/connection errors and rate limits.
    """
    last_err: Optional[Exception] = None
    kwargs: dict[str, Any] = {"chat_id": chat_id, "name": name}
    if icon_custom_emoji_id is not None:
        kwargs["icon_custom_emoji_id"] = icon_custom_emoji_id
    if icon_color is not None:
        kwargs["icon_color"] = icon_color

    create_fn = getattr(bot, "create_forum_topic", None)
    if not create_fn or not callable(create_fn):
        logger.error("Bot instance does not have a callable create_forum_topic method")
        return None

    for attempt in range(1, max_retries + 1):
        try:
            res = create_fn(**kwargs)
            topic = await res if inspect.isawaitable(res) else res
            return topic
        except RetryAfter as e:
            last_err = e
            delay = float(e.retry_after) + 0.5
            logger.warning(
                "Rate limit hit on create_forum_topic (attempt %d/%d). Sleeping %.1fs...",
                attempt,
                max_retries,
                delay,
            )
            await asyncio.sleep(delay)
        except (TimedOut, NetworkError, httpx.HTTPError, ConnectionError, asyncio.TimeoutError) as e:
            last_err = e
            delay = initial_delay * (2 ** (attempt - 1))
            logger.warning(
                "Network error on create_forum_topic: %s (attempt %d/%d). Retrying in %.1fs...",
                e,
                attempt,
                max_retries,
                delay,
            )
            await asyncio.sleep(delay)
        except Exception as e:
            logger.error("Non-retriable error creating forum topic for chat %s: %s", chat_id, e)
            return None

    logger.error("Failed to create forum topic after %d attempts for chat %s: %s", max_retries, chat_id, last_err)
    return None


async def edit_forum_topic_with_retry(
    bot: Any,
    chat_id: int | str,
    message_thread_id: int,
    name: Optional[str] = None,
    icon_custom_emoji_id: Optional[str] = None,
    max_retries: int = 2,
    initial_delay: float = 1.0,
) -> bool:
    """
    Edit a forum topic's name and/or icon with automatic retries for rate limits and network errors.
    """
    kwargs: dict[str, Any] = {"chat_id": chat_id, "message_thread_id": message_thread_id}
    if name is not None:
        kwargs["name"] = name[:128]
    if icon_custom_emoji_id is not None:
        kwargs["icon_custom_emoji_id"] = icon_custom_emoji_id

    edit_fn = getattr(bot, "edit_forum_topic", None)
    if not edit_fn or not callable(edit_fn):
        logger.error("Bot instance does not have a callable edit_forum_topic method")
        return False

    for attempt in range(1, max_retries + 1):
        try:
            res = edit_fn(**kwargs)
            if inspect.isawaitable(res):
                await res
            return True
        except RetryAfter as e:
            delay = float(e.retry_after) + 0.5
            logger.warning("Rate limit hit on edit_forum_topic (attempt %d/%d). Sleeping %.1fs...", attempt, max_retries, delay)
            await asyncio.sleep(delay)
        except (TimedOut, NetworkError, httpx.HTTPError, ConnectionError, asyncio.TimeoutError) as e:
            delay = initial_delay * (2 ** (attempt - 1))
            logger.warning("Network error on edit_forum_topic: %s (attempt %d/%d). Retrying in %.1fs...", e, attempt, max_retries, delay)
            await asyncio.sleep(delay)
        except Exception as e:
            logger.debug("Non-retriable error editing forum topic %s:%s: %s", chat_id, message_thread_id, e)
            return False

    return False


async def unpin_topic_messages_quietly(bot: Any, chat_id: int | str, message_thread_id: int) -> None:
    """Unpin all pinned messages in a forum topic quietly without raising exceptions."""
    try:
        unpin_fn = getattr(bot, "unpin_all_forum_topic_messages", None)
        if unpin_fn and callable(unpin_fn):
            res = unpin_fn(chat_id=chat_id, message_thread_id=message_thread_id)
            if inspect.isawaitable(res):
                await res
    except Exception as e:
        logger.debug("Failed to unpin forum topic messages (%s:%s): %s", chat_id, message_thread_id, e)


def format_user_prompt_preview(msg: Optional[Message], prompt_text: str, origin: Optional[str] = None) -> str:
    """Format a clean user prompt preview to be displayed inside a forum topic."""
    cleaned = clean_prompt_for_display(prompt_text)
    user_label = f"👤 **User{f' ({origin})' if origin else ''}:**"

    if not cleaned:
        return f"{user_label} _(Sem texto)_"

    if cleaned.startswith("[Attached Voice Note:"):
        note = ""
        if "User's note:" in cleaned:
            note = f"\n_Nota: {cleaned.split('User\'s note:')[-1].strip()}_"
        return f"{user_label} 🎙️ _(Mensagem de voz){note}_"

    if cleaned.startswith("[Attached Image:"):
        img_count = cleaned.count("[Attached Image:")
        img_label = f"({img_count} Imagens)" if img_count > 1 else "(Imagem)"
        lines = [line.strip() for line in cleaned.splitlines() if line.strip() and not line.startswith("[Attached Image:")]
        extra = f"\n_{lines[0]}_" if lines else ""
        return f"{user_label} 🖼️ _{img_label}{extra}_"

    if cleaned.startswith("[Attached Document:"):
        return f"{user_label} 📄 _(Documento anexado)_"

    if cleaned.startswith("[Attached Video:"):
        lines = [line.strip() for line in cleaned.splitlines() if line.strip() and not line.startswith("[Attached Video:")]
        extra = f"\n_{lines[0]}_" if lines else ""
        return f"{user_label} 🎬 _(Vídeo anexado){extra}_"

    if cleaned.startswith("[Attached Audio File:"):
        return f"{user_label} 🎵 _(Arquivo de áudio)_"

    # Truncate text if very long for initial header
    preview = cleaned if len(cleaned) <= 1000 else cleaned[:997] + "..."
    return f"{user_label}\n{preview}"


# ---------------------------------------------------------------------------
# Multi-bot shared supergroup routing & topic naming prefix
# ---------------------------------------------------------------------------

@dataclass
class GroupRoutingDecision:
    """Routing decision for an incoming update in a Telegram chat/group."""

    should_handle: bool
    mentioned_self: bool = False
    mentioned_other_bot: bool = False
    is_general: bool = False
    bot_username: Optional[str] = None


def apply_topic_name_prefix(title: str, prefix: Optional[str] = None) -> str:
    """
    Prepend the configured TOPIC_NAME_PREFIX (e.g. '[F]', '[D]', '[Y]') to a forum topic title.
    Avoids double-prefixing and enforces Telegram's 128-character topic title limit.
    """
    raw_prefix = TOPIC_NAME_PREFIX if prefix is None else prefix
    clean_prefix = raw_prefix.strip() if isinstance(raw_prefix, str) else ""
    clean_title = (title or "").strip()

    if not clean_prefix:
        return clean_title[:128]
    if not clean_title:
        return clean_prefix[:128]
    if clean_title == clean_prefix or clean_title.startswith(f"{clean_prefix} "):
        return clean_title[:128]

    combined = f"{clean_prefix} {clean_title}"
    if len(combined) > 128:
        combined = combined[:125] + "..."
    return combined[:128]


def abbreviate_node_name(node_name: Optional[str], topic_prefix: Optional[str] = None) -> str:
    """
    Produce a concise node label (e.g. 'F', 'D', 'Y') for compact UziMesh topic headers like '[D->F]'.

    If topic_prefix is provided (e.g. '[F]'), strips surrounding brackets/whitespace and uses it directly.
    Otherwise extracts the first letter of the last '-'/'_'/space-separated token of node_name
    (e.g. 'andreusd-desktop' -> 'D', 'andreusd-fedora' -> 'F', 'yoga' -> 'Y').
    """
    if isinstance(topic_prefix, str):
        clean_pref = topic_prefix.strip().strip("[]()<> ").strip()
        if clean_pref:
            return clean_pref

    raw = (node_name or "").strip()
    if not raw:
        return "?"
    tokens = [t for t in re.split(r"[-_\s]+", raw) if t]
    chosen = tokens[-1] if tokens else raw
    for ch in chosen:
        if ch.isalnum():
            return ch.upper()
    return chosen[0].upper()


def _get_bot_identity(bot: Any) -> tuple[Optional[int], Optional[str]]:
    """Safely extract (bot_id, lowercase_bot_username) without tripping over MagicMock attributes."""
    if bot is None:
        return None, None
    raw_id = getattr(bot, "id", None)
    bot_id = raw_id if isinstance(raw_id, int) and not isinstance(raw_id, bool) else None
    raw_uname = getattr(bot, "username", None)
    bot_username = (
        raw_uname.strip().lstrip("@").lower()
        if isinstance(raw_uname, str) and raw_uname.strip().lstrip("@")
        else None
    )
    return bot_id, bot_username


def _slice_utf16(text: str, offset: int, length: int) -> str:
    """Slice text using Telegram Bot API UTF-16 code unit offsets."""
    try:
        raw = text.encode("utf-16-le")
        return raw[offset * 2 : (offset + length) * 2].decode("utf-16-le", errors="ignore")
    except Exception:
        return text[offset : offset + length]


def extract_mentioned_usernames(messages: list[Any]) -> list[str]:
    """
    Extract lowercase @mentioned usernames (without '@') from message texts and captions.
    Uses Telegram MessageEntity.MENTION when entities are provided as a list/tuple,
    falling back to regex parsing when entities are unavailable.
    """
    found: list[str] = []
    seen: set[str] = set()

    def _add(raw_uname: str) -> None:
        u = raw_uname.strip().lstrip("@").lower()
        if u and u not in seen:
            seen.add(u)
            found.append(u)

    for m in messages:
        if m is None:
            continue
        for text_attr, ent_attr in (("text", "entities"), ("caption", "caption_entities")):
            text = getattr(m, text_attr, None)
            if not isinstance(text, str) or not text:
                continue
            entities = getattr(m, ent_attr, None)
            if isinstance(entities, (list, tuple)):
                for ent in entities:
                    etype = getattr(ent, "type", None)
                    if etype in ("mention", MessageEntity.MENTION):
                        off = getattr(ent, "offset", None)
                        ln = getattr(ent, "length", None)
                        if (
                            isinstance(off, int)
                            and not isinstance(off, bool)
                            and isinstance(ln, int)
                            and not isinstance(ln, bool)
                            and off >= 0
                            and ln > 1
                        ):
                            _add(_slice_utf16(text, off, ln))
            else:
                for match in re.findall(r"(?<![\w.])@([A-Za-z0-9_]{3,})", text):
                    _add(match)

    return found


def extract_command_target_bot(msg: Any) -> Optional[str]:
    """Extract target bot username from '/command@bot_username', or None if unqualified."""
    if msg is None:
        return None
    text = getattr(msg, "text", None)
    if not isinstance(text, str):
        return None
    stripped = text.strip()
    if not stripped.startswith("/"):
        return None
    first_token = stripped.split()[0]
    if "@" not in first_token:
        return None
    target = first_token.split("@", 1)[1].strip().lower()
    if target and re.fullmatch(r"[a-z0-9_]+", target):
        return target
    return None


def is_bot_username(username: str, peer_bots: Optional[list[str]] = None) -> bool:
    """
    Determine whether a Telegram username refers to a bot.
    Telegram requires every bot username to end with 'bot'; also honors explicit GROUP_PEER_BOTS.
    """
    clean = (username or "").strip().lstrip("@").lower()
    if not clean:
        return False
    peers = GROUP_PEER_BOTS if peer_bots is None else peer_bots
    if clean in peers:
        return True
    return clean.endswith("bot")


def strip_bot_mention(text: str, bot_username: Optional[str]) -> str:
    """Remove @bot_username mentions from prompt text/caption cleanly while preserving line breaks."""
    if not text:
        return ""
    if not bot_username or not isinstance(bot_username, str):
        return text.strip()
    uname = bot_username.strip().lstrip("@")
    if not uname:
        return text.strip()

    pattern = re.compile(rf"(?<![\w.])@{re.escape(uname)}(?!\w)", re.IGNORECASE)
    if not pattern.search(text):
        return text.strip()

    cleaned = re.sub(
        rf"^\s*@{re.escape(uname)}(?!\w)\s*[,:\-–—]?\s*",
        "",
        text,
        count=1,
        flags=re.IGNORECASE,
    )
    cleaned = pattern.sub("", cleaned)
    lines = [re.sub(r"[ \t]{2,}", " ", ln).strip() for ln in cleaned.splitlines()]
    return "\n".join(lines).strip()


def evaluate_group_routing(
    update: Any,
    context: Any,
    messages: Optional[list[Any]] = None,
    *,
    is_command: bool = False,
    session_mgr: Any = None,
) -> GroupRoutingDecision:
    """
    Evaluate whether this bot instance should process an incoming Telegram update in a shared group.

    Rules:
    - Private DM: always handle.
    - Command explicitly addressed to another bot (/cmd@other_bot): always ignore.
    - Forum General topic (or non-forum group):
      * Mentioned self (or /cmd@self) -> handle.
      * Mentioned another bot -> ignore.
      * No bot mentioned -> handle iff GROUP_DEFAULT_BOT is True.
    - Forum Specific topic (thread_id > 1):
      * Strict 1-topic = 1-bot ownership via local SQLite (topic_ownership / sessions).
      * Fallback via reply_to_message.forum_topic_created.from_user for DB recovery or
        human-created manual topics.
    """
    chat = getattr(update, "effective_chat", None)
    msg = getattr(update, "effective_message", None)
    bot = getattr(context, "bot", None) if context is not None else None
    bot_id, bot_username = _get_bot_identity(bot)

    if not chat:
        return GroupRoutingDecision(should_handle=True, bot_username=bot_username)

    chat_type = str(getattr(chat, "type", "") or "").lower()
    if chat_type == "private":
        return GroupRoutingDecision(should_handle=True, is_general=False, bot_username=bot_username)

    sm = session_mgr if session_mgr is not None else session_manager
    msgs = list(messages) if messages else ([msg] if msg is not None else [])
    target_msg = next(
        (m for m in reversed(msgs) if isinstance(getattr(m, "caption", None), str) and m.caption),
        msgs[-1] if msgs else msg,
    )

    is_forum = getattr(chat, "is_forum", False) is True
    is_general = is_forum_general_chat(chat, target_msg)
    raw_tid = getattr(target_msg, "message_thread_id", None) if target_msg is not None else None
    thread_id = raw_tid if isinstance(raw_tid, int) and not isinstance(raw_tid, bool) else None
    is_specific_topic = is_forum and not is_general and thread_id is not None and thread_id > 1

    cmd_target = extract_command_target_bot(target_msg) if is_command else None
    mentions = extract_mentioned_usernames(msgs)
    mentioned_self = bool(bot_username and (bot_username in mentions or cmd_target == bot_username))

    mentioned_other_bot = False
    if cmd_target and bot_username and cmd_target != bot_username:
        mentioned_other_bot = True
    else:
        for u in mentions:
            if bot_username and u == bot_username:
                continue
            if is_bot_username(u):
                mentioned_other_bot = True
                break

    # 1. Explicit /cmd@other_bot is never handled by this bot
    if cmd_target and bot_username and cmd_target != bot_username:
        return GroupRoutingDecision(
            should_handle=False,
            mentioned_self=False,
            mentioned_other_bot=True,
            is_general=is_general,
            bot_username=bot_username,
        )

    # 2. General topic or non-forum group
    if not is_specific_topic:
        if mentioned_self:
            return GroupRoutingDecision(
                should_handle=True,
                mentioned_self=True,
                mentioned_other_bot=mentioned_other_bot,
                is_general=is_general,
                bot_username=bot_username,
            )
        if mentioned_other_bot:
            return GroupRoutingDecision(
                should_handle=False,
                mentioned_self=False,
                mentioned_other_bot=True,
                is_general=is_general,
                bot_username=bot_username,
            )
        return GroupRoutingDecision(
            should_handle=bool(GROUP_DEFAULT_BOT),
            mentioned_self=False,
            mentioned_other_bot=False,
            is_general=is_general,
            bot_username=bot_username,
        )

    # 3. Specific Forum Topic (thread_id > 1): strict 1-topic = 1-bot ownership
    owner = sm.get_topic_owner(chat.id, thread_id)
    if owner == "self":
        return GroupRoutingDecision(
            should_handle=True,
            mentioned_self=mentioned_self,
            mentioned_other_bot=mentioned_other_bot,
            is_general=False,
            bot_username=bot_username,
        )
    if owner == "other":
        return GroupRoutingDecision(
            should_handle=False,
            mentioned_self=mentioned_self,
            mentioned_other_bot=mentioned_other_bot,
            is_general=False,
            bot_username=bot_username,
        )

    # Unknown topic in local DB -> inspect reply_to_message metadata
    reply = getattr(target_msg, "reply_to_message", None)
    reply_from = getattr(reply, "from_user", None) if reply is not None else None
    reply_from_id = getattr(reply_from, "id", None)
    has_valid_reply_from_id = isinstance(reply_from_id, int) and not isinstance(reply_from_id, bool)
    reply_from_is_bot = getattr(reply_from, "is_bot", None)
    has_valid_reply_is_bot = isinstance(reply_from_is_bot, bool)
    has_topic_created = (
        reply is not None
        and getattr(reply, "forum_topic_created", None) is not None
        and has_valid_reply_from_id
        and has_valid_reply_is_bot
    )

    if has_topic_created:
        if bot_id is not None and reply_from_id == bot_id:
            sm.mark_topic_owner(chat.id, thread_id, "self")
            return GroupRoutingDecision(
                should_handle=True,
                mentioned_self=mentioned_self,
                mentioned_other_bot=mentioned_other_bot,
                is_general=False,
                bot_username=bot_username,
            )
        if reply_from_is_bot is True:
            sm.mark_topic_owner(chat.id, thread_id, "other")
            return GroupRoutingDecision(
                should_handle=False,
                mentioned_self=mentioned_self,
                mentioned_other_bot=True,
                is_general=False,
                bot_username=bot_username,
            )
        # Human manually created the topic via Telegram UI
        if mentioned_self:
            sm.mark_topic_owner(chat.id, thread_id, "self")
            return GroupRoutingDecision(
                should_handle=True,
                mentioned_self=True,
                mentioned_other_bot=mentioned_other_bot,
                is_general=False,
                bot_username=bot_username,
            )
        if mentioned_other_bot:
            sm.mark_topic_owner(chat.id, thread_id, "other")
            return GroupRoutingDecision(
                should_handle=False,
                mentioned_self=False,
                mentioned_other_bot=True,
                is_general=False,
                bot_username=bot_username,
            )
        if GROUP_DEFAULT_BOT:
            sm.mark_topic_owner(chat.id, thread_id, "self")
            return GroupRoutingDecision(
                should_handle=True,
                mentioned_self=False,
                mentioned_other_bot=False,
                is_general=False,
                bot_username=bot_username,
            )
        sm.mark_topic_owner(chat.id, thread_id, "other")
        return GroupRoutingDecision(
            should_handle=False,
            mentioned_self=False,
            mentioned_other_bot=False,
            is_general=False,
            bot_username=bot_username,
        )

    # Not a forum_topic_created service message (e.g. user replied directly to a message inside a topic)
    if has_valid_reply_from_id and bot_id is not None and reply_from_id == bot_id:
        sm.mark_topic_owner(chat.id, thread_id, "self")
        return GroupRoutingDecision(
            should_handle=True,
            mentioned_self=mentioned_self,
            mentioned_other_bot=mentioned_other_bot,
            is_general=False,
            bot_username=bot_username,
        )

    return GroupRoutingDecision(
        should_handle=False,
        mentioned_self=mentioned_self,
        mentioned_other_bot=mentioned_other_bot,
        is_general=False,
        bot_username=bot_username,
    )


def group_routed(func):
    """Decorator to apply multi-bot shared supergroup routing to Telegram command handlers."""
    @functools.wraps(func)
    async def wrapper(update: Any, context: Any, *args, **kwargs):
        decision = evaluate_group_routing(update, context, is_command=True)
        if not decision.should_handle:
            logger.debug(
                "Dropped command %s due to shared group routing (chat=%s)",
                getattr(func, "__name__", "unknown"),
                getattr(getattr(update, "effective_chat", None), "id", None),
            )
            return
        return await func(update, context, *args, **kwargs)

    return wrapper
