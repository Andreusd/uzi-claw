use crate::config::Config;
use crate::sessions::SessionManager;
use crate::telegram::api::{TgChat, TgMessage};
use chrono::Local;
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

pub const FORUM_TOPIC_ICON_CHAT: &str = "5417915203100613993";
pub const FORUM_TOPIC_ICON_VOICE: &str = "5377544228505134960";
pub const FORUM_TOPIC_ICON_IMAGE: &str = "5310039132297242441";
pub const FORUM_TOPIC_ICON_AUDIO: &str = "5310045076531978942";
pub const FORUM_TOPIC_ICON_DOCUMENT: &str = "5357315181649076022";
pub const FORUM_TOPIC_ICON_TERMINAL: &str = "5350554349074391003";
pub const FORUM_TOPIC_ICON_CODE: &str = "5350554349074391003";
pub const FORUM_TOPIC_ICON_AI: &str = "5309832892262654231";
pub const FORUM_TOPIC_ICON_VIDEO: &str = "5368653135101310687";
pub const FORUM_TOPIC_ICON_STATS: &str = "5350305691942788490";
pub const FORUM_TOPIC_ICON_BOOKS: &str = "5350481781306958339";

const EMOJI_TO_STICKER: &[(&str, &str)] = &[
    ("💻", "5350554349074391003"),
    ("🤖", "5309832892262654231"),
    ("🧠", "5237889595894414384"),
    ("🎬", "5368653135101310687"),
    ("🎵", "5310045076531978942"),
    ("🔎", "5309965701241379366"),
    ("🔍", "5309965701241379366"),
    ("💡", "5312536423851630001"),
    ("📝", "5373251851074415873"),
    ("📚", "5350481781306958339"),
    ("✅", "5237699328843200968"),
    ("📆", "5433614043006903194"),
    ("📅", "5433614043006903194"),
    ("💰", "5350452584119279096"),
    ("📈", "5350305691942788490"),
    ("🎮", "5309950797704865693"),
    ("✈️", "5348436127038579546"),
    ("🍕", "5350444672789519765"),
    ("🩺", "5350307998340226571"),
    ("❓", "5377316857231450742"),
    ("❗️", "5379748062124056162"),
    ("🔥", "5312241539987020022"),
    ("⚡️", "5312016608254762256"),
    ("🎨", "5310039132297242441"),
    ("📁", "5357315181649076022"),
    ("🎙️", "5377544228505134960"),
    ("💬", "5417915203100613993"),
];

struct CategoryRule {
    sticker_id: &'static str,
    weight: usize,
    rx: Regex,
}

static CATEGORIES: LazyLock<Vec<CategoryRule>> = LazyLock::new(|| {
    let raw: &[(&str, usize, &str)] = &[
        ("5350554349074391003", 2, r"(?i)\b(código|codigo|script|programar|programação|rust|cargo|python|javascript|typescript|debug|bug|erro|error|fix|patch|git|github|commit|branch|repo|terminal|bash|linux|fedora|windows|docker|systemd|servidor|server|ssh|api|sql|sqlite|html|css|react|build|deploy|teste|testes|pytest|uziclaw)\b"),
        ("5309832892262654231", 2, r"(?i)\b(ia|ai|inteligência artificial|llm|gpt|gemini|claude|chatgpt|deepseek|llama|ollama|anthropic|openai|prompt|antigravity|agy|codex|harness|subagente|agente|agent|bot|assistente|automação)\b"),
        ("5368653135101310687", 2, r"(?i)\b(vídeo|video|youtube|yt|filme|filmes|cinema|movie|série|serie|episódio|episodio|temporada|season|netflix|prime video|hbo|disney|torrent|torrents|qbittorrent|legendas|stream|plex|dexter)\b"),
        ("5310045076531978942", 2, r"(?i)\b(música|musica|som|áudio|audio|mp3|wav|flac|playlist|spotify|banda|álbum|album|podcast)\b"),
        ("5350452584119279096", 2, r"(?i)\b(dinheiro|grana|custo|preço|preco|cotação|orçamento|gasto|despesa|comprar|pagar|boleto|fatura|cartão|banco|pix|investimento|salário|bitcoin|crypto|dólar|real|reais)\b"),
        ("5350305691942788490", 2, r"(?i)\b(métrica|metrica|estatística|gráfico|grafico|analytics|dashboard|relatório|relatorio|kpi|performance|desempenho)\b"),
        ("5373251851074415873", 2, r"(?i)\b(nota|notas|anotação|anotar|obsidian|resumo|resumir|escrever|artigo|post|blog|texto|documentação|documento|docs|manual|tutorial|guia|readme)\b"),
        ("5350481781306958339", 2, r"(?i)\b(livro|livros|ler|leitura|ebook|estudo|estudos|estudar|aprender|aula|curso|faculdade|universidade|prova|exame|paper)\b"),
        ("5237699328843200968", 2, r"(?i)\b(tarefa|tarefas|task|tasks|todo|checklist|planejar|planejamento|plano|meta|metas|objetivo|organizar|concluir|resolver)\b"),
        ("5433614043006903194", 1, r"(?i)\b(agenda|agendar|agendamento|calendário|calendario|horário|horario|amanhã|ontem|semana|prazo|deadline|lembrete|lembrar|cron|rotina|alarme)\b"),
        ("5309965701241379366", 2, r"(?i)\b(pesquisa|pesquisar|busca|buscar|procurar|investigar|analisar|análise|verificar|checar|descobrir|encontrar|search|find)\b"),
        ("5312536423851630001", 2, r"(?i)\b(ideia|ideias|sugestão|sugerir|proposta|brainstorm|criatividade|insight|dica|dicas|conselho|alternativa)\b"),
        ("5309950797704865693", 2, r"(?i)\b(jogo|jogos|game|games|gaming|jogar|steam|playstation|ps5|xbox|nintendo|switch|gamer|rpg|moonlight)\b"),
        ("5348436127038579546", 2, r"(?i)\b(viagem|viagens|viajar|turismo|voo|avião|aeroporto|passagem|hotel|mala|roteiro|praia|carro|trânsito|uber|estrada)\b"),
        ("5350444672789519765", 2, r"(?i)\b(comida|comer|almoço|jantar|café|lanche|restaurante|receita|cozinhar|pizza|hambúrguer|delivery|ifood)\b"),
        ("5350307998340226571", 2, r"(?i)\b(saúde|saude|médico|hospital|remédio|medicamento|doença|sintoma|dor|treino|academia|exercício|dieta|peso|sono)\b"),
        ("5377316857231450742", 2, r"(?i)\b(dúvida|duvida|ajuda|ajudar|socorro|help|como fazer|como posso|o que é|qual a diferença|por que)\b"),
        ("5379748062124056162", 2, r"(?i)\b(urgente|urgência|emergência|perigo|crítico|alerta|atenção|cuidado|grave|falha grave)\b"),
    ];
    raw.iter()
        .map(|(sid, w, pat)| CategoryRule {
            sticker_id: sid,
            weight: *w,
            rx: Regex::new(pat).unwrap(),
        })
        .collect()
});

static RE_DOC_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"doc_\d+_(.+?)(?:\s+\(Use (?:read_file|view_file)|\n)").unwrap());
static RE_STRIP_MD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[*_`#~\[\]\(\)]").unwrap());
static RE_MENTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@([A-Za-z0-9_]{3,})").unwrap());

pub fn clean_prompt_for_display(prompt_text: &str) -> String {
    let mut text = prompt_text.trim();
    if let Some(s) = text.find("<USER_REQUEST>") {
        let after = &text[s + "<USER_REQUEST>".len()..];
        if let Some(e) = after.find("</USER_REQUEST>") {
            text = after[..e].trim();
        }
    }
    if text.starts_with("[Context:") {
        if let Some(end) = text.find(']') {
            text = text[end + 1..].trim();
        }
    }
    text.to_string()
}

pub fn get_topic_icon_id(prompt_text: Option<&str>, topic_type: Option<&str>) -> &'static str {
    if let Some(tt) = topic_type {
        return match tt {
            "terminal" | "code" => FORUM_TOPIC_ICON_TERMINAL,
            "ai" => FORUM_TOPIC_ICON_AI,
            "voice" => FORUM_TOPIC_ICON_VOICE,
            "image" => FORUM_TOPIC_ICON_IMAGE,
            "audio" => FORUM_TOPIC_ICON_AUDIO,
            "video" => FORUM_TOPIC_ICON_VIDEO,
            "document" => FORUM_TOPIC_ICON_DOCUMENT,
            "stats" => FORUM_TOPIC_ICON_STATS,
            "books" => FORUM_TOPIC_ICON_BOOKS,
            _ => FORUM_TOPIC_ICON_CHAT,
        };
    }

    let Some(raw) = prompt_text.filter(|s| !s.trim().is_empty()) else {
        return FORUM_TOPIC_ICON_CHAT;
    };
    let cleaned = clean_prompt_for_display(raw);

    if cleaned.starts_with("[Attached Voice Note:") {
        if let Some((_, note)) = cleaned.rsplit_once("User's note:") {
            let n = note.trim();
            if !n.is_empty() {
                return get_topic_icon_id(Some(n), None);
            }
        }
        return FORUM_TOPIC_ICON_VOICE;
    }
    if cleaned.starts_with("[Attached Image:") {
        let extra: Vec<&str> = cleaned
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("[Attached Image:"))
            .collect();
        if !extra.is_empty() {
            return get_topic_icon_id(Some(&extra.join(" ")), None);
        }
        return FORUM_TOPIC_ICON_IMAGE;
    }
    if cleaned.starts_with("[Attached Audio File:") {
        if let Some((_, note)) = cleaned.rsplit_once("User's note:") {
            let n = note.trim();
            if !n.is_empty() {
                return get_topic_icon_id(Some(n), None);
            }
        }
        return FORUM_TOPIC_ICON_AUDIO;
    }
    if cleaned.starts_with("[Attached Video:") {
        let extra: Vec<&str> = cleaned
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("[Attached Video:"))
            .collect();
        if !extra.is_empty() {
            return get_topic_icon_id(Some(&extra.join(" ")), None);
        }
        return FORUM_TOPIC_ICON_VIDEO;
    }
    if cleaned.starts_with("[Attached Document:") {
        let doc_name = RE_DOC_NAME
            .captures(&cleaned)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_lowercase())
            .unwrap_or_default();
        if [".py", ".js", ".ts", ".rs", ".go", ".sh", ".json", ".yaml", ".yml", ".sql", ".c", ".cpp", ".toml"]
            .iter()
            .any(|ext| doc_name.ends_with(ext))
        {
            return FORUM_TOPIC_ICON_CODE;
        }
        if [".pdf", ".epub", ".mobi"]
            .iter()
            .any(|ext| doc_name.ends_with(ext))
        {
            return FORUM_TOPIC_ICON_BOOKS;
        }
        if [".xlsx", ".xls", ".ods"]
            .iter()
            .any(|ext| doc_name.ends_with(ext))
        {
            return FORUM_TOPIC_ICON_STATS;
        }
        return FORUM_TOPIC_ICON_DOCUMENT;
    }

    for (em, sid) in EMOJI_TO_STICKER {
        if cleaned.starts_with(em) {
            return sid;
        }
    }

    let mut best_score = 0usize;
    let mut best_id = FORUM_TOPIC_ICON_CHAT;
    for cat in CATEGORIES.iter() {
        let count = cat.rx.find_iter(&cleaned).count();
        let score = count * cat.weight;
        if score > best_score {
            best_score = score;
            best_id = cat.sticker_id;
        }
    }
    best_id
}

pub fn is_forum_general_chat(chat: &TgChat, msg: Option<&TgMessage>) -> bool {
    if !chat.chat_type.eq_ignore_ascii_case("supergroup") || !chat.is_forum {
        return false;
    }
    if let Some(m) = msg {
        if m.is_topic_message {
            if let Some(tid) = m.message_thread_id {
                if tid > 1 {
                    return false;
                }
            }
        }
    }
    true
}

pub fn generate_topic_name(prompt_text: &str, default_prefix: &str) -> String {
    let cleaned = clean_prompt_for_display(prompt_text);
    let now_str = Local::now().format("%d/%m %H:%M").to_string();

    if cleaned.is_empty() {
        return format!("{default_prefix} {now_str}");
    }
    if cleaned.starts_with("[Attached Voice Note:") {
        if let Some((_, note)) = cleaned.rsplit_once("User's note:") {
            let n = note.trim();
            if !n.is_empty() {
                return crate::formatters::truncate_chars(n, 120);
            }
        }
        return format!("Áudio {now_str}");
    }
    if cleaned.starts_with("[Attached Image:") {
        if let Some(line) = cleaned
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("[Attached Image:"))
        {
            return crate::formatters::truncate_chars(line, 120);
        }
        let n = cleaned.matches("[Attached Image:").count();
        let desc = if n > 1 {
            format!("{n} Imagens")
        } else {
            "Imagem".to_string()
        };
        return format!("{desc} {now_str}");
    }
    if cleaned.starts_with("[Attached Audio File:") {
        if let Some((_, note)) = cleaned.rsplit_once("User's note:") {
            let n = note.trim();
            if !n.is_empty() {
                return crate::formatters::truncate_chars(n, 120);
            }
        }
        return format!("Áudio {now_str}");
    }
    if cleaned.starts_with("[Attached Video:") {
        if let Some(line) = cleaned
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("[Attached Video:"))
        {
            return crate::formatters::truncate_chars(line, 120);
        }
        return format!("Vídeo {now_str}");
    }
    if cleaned.starts_with("[Attached Document:") {
        if let Some(cap) = RE_DOC_NAME.captures(&cleaned) {
            return crate::formatters::truncate_chars(cap[1].trim(), 120);
        }
        return format!("Documento {now_str}");
    }

    let first_line = cleaned
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let stripped = RE_STRIP_MD.replace_all(first_line, "").trim().to_string();
    let title = if stripped.is_empty() {
        format!("{default_prefix} {now_str}")
    } else {
        stripped
    };
    crate::formatters::truncate_chars(&title, 120)
}

pub fn apply_topic_name_prefix(title: &str, prefix: &str) -> String {
    let p = prefix.trim();
    let t = title.trim();
    if p.is_empty() {
        return crate::formatters::truncate_chars(t, 128);
    }
    if t.is_empty() {
        return crate::formatters::truncate_chars(p, 128);
    }
    if t == p || t.starts_with(&format!("{p} ")) {
        return crate::formatters::truncate_chars(t, 128);
    }
    crate::formatters::truncate_chars(&format!("{p} {t}"), 128)
}

pub fn abbreviate_node_name(node_name: &str, topic_prefix: Option<&str>) -> String {
    if let Some(pref) = topic_prefix {
        let c = pref.trim().trim_matches(|ch: char| "[]()<> ".contains(ch));
        if !c.is_empty() {
            return c.to_string();
        }
    }
    let raw = node_name.trim();
    if raw.is_empty() {
        return "?".to_string();
    }
    let token = raw
        .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .next_back()
        .unwrap_or(raw);
    token
        .chars()
        .find(|c| c.is_alphanumeric())
        .or_else(|| token.chars().next())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

pub fn format_user_prompt_preview(prompt_text: &str) -> String {
    let cleaned = clean_prompt_for_display(prompt_text);
    let label = "👤 **User:**";
    if cleaned.is_empty() {
        return format!("{label} _(Sem texto)_");
    }
    if cleaned.starts_with("[Attached Voice Note:") {
        let note = cleaned
            .rsplit_once("User's note:")
            .map(|(_, n)| format!("\n_Nota: {}_", n.trim()))
            .unwrap_or_default();
        return format!("{label} 🎙️ _(Mensagem de voz){note}_");
    }
    if cleaned.starts_with("[Attached Image:") {
        let n = cleaned.matches("[Attached Image:").count();
        let lbl = if n > 1 {
            format!("({n} Imagens)")
        } else {
            "(Imagem)".to_string()
        };
        let extra = cleaned
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("[Attached Image:"))
            .map(|l| format!("\n_{l}_"))
            .unwrap_or_default();
        return format!("{label} 🖼️ _{lbl}{extra}_");
    }
    if cleaned.starts_with("[Attached Document:") {
        return format!("{label} 📄 _(Documento anexado)_");
    }
    if cleaned.starts_with("[Attached Video:") {
        return format!("{label} 🎬 _(Vídeo anexado)_");
    }
    if cleaned.starts_with("[Attached Audio File:") {
        return format!("{label} 🎵 _(Arquivo de áudio)_");
    }
    let preview = crate::formatters::truncate_chars(&cleaned, 1000);
    format!("{label}\n{preview}")
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct GroupRoutingDecision {
    pub should_handle: bool,
    pub mentioned_self: bool,
    pub is_general: bool,
    pub bot_username: Option<String>,
}

fn slice_utf16(text: &str, offset: usize, length: usize) -> String {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if offset >= utf16.len() {
        return String::new();
    }
    let end = (offset + length).min(utf16.len());
    String::from_utf16_lossy(&utf16[offset..end])
}

pub fn extract_mentioned_usernames(messages: &[&TgMessage]) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |raw: &str| {
        let u = raw.trim().trim_start_matches('@').to_lowercase();
        if !u.is_empty() && seen.insert(u.clone()) {
            found.push(u);
        }
    };

    for m in messages {
        for (txt, ents) in [
            (m.text.as_deref(), &m.entities),
            (m.caption.as_deref(), &m.caption_entities),
        ] {
            let Some(t) = txt else {
                continue;
            };
            if !ents.is_empty() {
                for ent in ents {
                    if ent.entity_type == "mention" && ent.length > 1 {
                        push(&slice_utf16(t, ent.offset, ent.length));
                    }
                }
            } else {
                for cap in RE_MENTION.captures_iter(t) {
                    push(&cap[1]);
                }
            }
        }
    }
    found
}

pub fn extract_command_target_bot(msg: &TgMessage) -> Option<String> {
    let text = msg.text.as_deref()?.trim();
    if !text.starts_with('/') {
        return None;
    }
    let first = text.split_whitespace().next()?;
    let (_, target) = first.split_once('@')?;
    let clean = target.trim().to_lowercase();
    if !clean.is_empty() {
        Some(clean)
    } else {
        None
    }
}

pub fn is_bot_username(username: &str, peer_bots: &[String]) -> bool {
    let c = username.trim().trim_start_matches('@').to_lowercase();
    !c.is_empty() && (peer_bots.iter().any(|p| p == &c) || c.ends_with("bot"))
}

pub fn strip_bot_mention(text: &str, bot_username: Option<&str>) -> String {
    let Some(uname) = bot_username
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty())
    else {
        return text.trim().to_string();
    };
    let escaped = regex::escape(uname);
    let Ok(lead_rx) = Regex::new(&format!(r"(?i)^\s*@{escaped}\b\s*[,:\-–—]?\s*")) else {
        return text.trim().to_string();
    };
    let Ok(all_rx) = Regex::new(&format!(r"(?i)@{escaped}\b")) else {
        return text.trim().to_string();
    };
    let s1 = lead_rx.replace(text, "");
    let s2 = all_rx.replace_all(&s1, "");
    s2.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

pub fn evaluate_group_routing(
    cfg: &Config,
    sessions: &SessionManager,
    bot_id: Option<i64>,
    bot_username: Option<String>,
    messages: &[&TgMessage],
    is_command: bool,
) -> GroupRoutingDecision {
    let Some(target_msg) = messages.last().copied() else {
        return GroupRoutingDecision {
            should_handle: false,
            mentioned_self: false,
            is_general: false,
            bot_username,
        };
    };

    if target_msg.chat.chat_type.eq_ignore_ascii_case("private") {
        return GroupRoutingDecision {
            should_handle: true,
            mentioned_self: false,
            is_general: false,
            bot_username,
        };
    }

    let is_forum = target_msg.chat.is_forum;
    let is_general = is_forum_general_chat(&target_msg.chat, Some(target_msg));
    let thread_id = target_msg.message_thread_id;
    let is_specific_topic = is_forum && !is_general && thread_id.unwrap_or(0) > 1;

    let cmd_target = if is_command {
        extract_command_target_bot(target_msg)
    } else {
        None
    };
    let mentions = extract_mentioned_usernames(messages);
    let mentioned_self = bot_username
        .as_deref()
        .map(|me| mentions.iter().any(|u| u == me) || cmd_target.as_deref() == Some(me))
        .unwrap_or(false);

    let mentioned_other = if let (Some(ct), Some(me)) = (&cmd_target, &bot_username) {
        ct != me
    } else {
        mentions.iter().any(|u| {
            bot_username.as_deref() != Some(u.as_str()) && is_bot_username(u, &cfg.group_peer_bots)
        })
    };

    if let (Some(ct), Some(me)) = (&cmd_target, &bot_username) {
        if ct != me {
            return GroupRoutingDecision {
                should_handle: false,
                mentioned_self: false,
                is_general,
                bot_username,
            };
        }
    }

    // General topic or regular group
    if !is_specific_topic {
        let handle = if mentioned_self {
            true
        } else if mentioned_other {
            false
        } else {
            cfg.group_default_bot
        };
        return GroupRoutingDecision {
            should_handle: handle,
            mentioned_self,
            is_general,
            bot_username,
        };
    }

    // Specific forum topic: strict 1-topic = 1-bot ownership
    let tid = thread_id.unwrap();
    if let Some(owner) = sessions.get_topic_owner(target_msg.chat.id, tid) {
        return GroupRoutingDecision {
            should_handle: owner == "self",
            mentioned_self,
            is_general: false,
            bot_username,
        };
    }

    if let Some(reply) = target_msg.reply_to_message.as_deref() {
        if let Some(from) = &reply.from {
            if reply.forum_topic_created.is_some() {
                if bot_id == Some(from.id) {
                    sessions.mark_topic_owner(target_msg.chat.id, tid, "self");
                    return GroupRoutingDecision {
                        should_handle: true,
                        mentioned_self,
                        is_general: false,
                        bot_username,
                    };
                }
                if from.is_bot {
                    sessions.mark_topic_owner(target_msg.chat.id, tid, "other");
                    return GroupRoutingDecision {
                        should_handle: false,
                        mentioned_self,
                        is_general: false,
                        bot_username,
                    };
                }
                let mine = if mentioned_self {
                    true
                } else if mentioned_other {
                    false
                } else {
                    cfg.group_default_bot
                };
                sessions.mark_topic_owner(
                    target_msg.chat.id,
                    tid,
                    if mine { "self" } else { "other" },
                );
                return GroupRoutingDecision {
                    should_handle: mine,
                    mentioned_self,
                    is_general: false,
                    bot_username,
                };
            } else if bot_id == Some(from.id) {
                sessions.mark_topic_owner(target_msg.chat.id, tid, "self");
                return GroupRoutingDecision {
                    should_handle: true,
                    mentioned_self,
                    is_general: false,
                    bot_username,
                };
            }
        }
    }

    GroupRoutingDecision {
        should_handle: false,
        mentioned_self,
        is_general: false,
        bot_username,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_topic_icons_and_prefixes() {
        assert_eq!(get_topic_icon_id(Some("debug rust code"), None), FORUM_TOPIC_ICON_CODE);
        assert_eq!(
            get_topic_icon_id(Some("[Attached Document: /p/doc_1_budget.xlsx (Use read_file to inspect)]"), None),
            FORUM_TOPIC_ICON_STATS
        );
        assert_eq!(apply_topic_name_prefix("Hello", "[D]"), "[D] Hello");
        assert_eq!(abbreviate_node_name("andreusd-fedora", None), "F");
        assert_eq!(strip_bot_mention("@my_bot, run ls", Some("my_bot")), "run ls");
    }
}
