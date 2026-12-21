use chrono::{DateTime, Local};
use regex::Regex;
use serde_json::Value;
use std::path::Path;
use std::sync::LazyLock;

pub const TELEGRAM_MAX_LENGTH: usize = 3500;

static RE_HTML_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?([a-zA-Z0-9_\-]+)(?:\s+[^>]*)?>").unwrap());
static RE_CODE_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```([a-zA-Z0-9_\-+]*)\n?(.*?)\n?```").unwrap());
static RE_INLINE_CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`\n]+)`").unwrap());
static RE_VALID_TG_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)</?(?:b|strong|i|em|u|ins|s|strike|del|code|pre|blockquote|tg-spoiler|a|tg-emoji|span)(?:\s+[a-zA-Z\-]+="[^"]*")*\s*/?>"#).unwrap()
});
static RE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^#{1,6}\s+(.+)$").unwrap());
static RE_HR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^([-*_]){3,}\s*$").unwrap());
static RE_BULLET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(\s*)[*+-]\s+").unwrap());
static RE_BOLD_ITALIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\*\*\*([^\*\n]+?)\*\*\*").unwrap());
static RE_BOLD_STAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\*\*([^\*\n]+?)\*\*").unwrap());
static RE_STRIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~~([^~\n]+?)~~").unwrap());
static RE_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]\n]+)\]\((https?://[^\s)]+)\)").unwrap());
static RE_ITALIC_STAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\*([^\*\s\n](?:[^\*\n]*?[^\*\s\n])?)\*").unwrap());
static RE_ITALIC_UNDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)(^|[\s(\[—\-])_([^_\s\n](?:[^_\n]*?[^_\s\n])?)_($|[\s)\].,!?;:—\-])").unwrap()
});
static RE_THOUGHT_CLEAN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[*_`#]").unwrap());
static RE_HTML_ENTITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&(?:amp|lt|gt|quot|apos|#\d+|#x[0-9a-fA-F]+);").unwrap());

pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_unescaped_amp(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for m in RE_HTML_ENTITY.find_iter(s) {
        let before = &s[last..m.start()];
        out.push_str(&before.replace('&', "&amp;"));
        out.push_str(m.as_str());
        last = m.end();
    }
    out.push_str(&s[last..].replace('&', "&amp;"));
    out
}

pub fn sanitize_and_balance_html(html_text: &str) -> String {
    let mut stack: Vec<String> = Vec::new();
    let mut out = String::with_capacity(html_text.len());
    let mut last_idx = 0;

    for cap in RE_HTML_TAG.captures_iter(html_text) {
        let m = cap.get(0).unwrap();
        let tag_str = m.as_str();
        let tag_name = cap[1].to_lowercase();
        out.push_str(&html_text[last_idx..m.start()]);
        last_idx = m.end();

        if tag_str.starts_with("</") {
            if let Some(pos) = stack.iter().rposition(|t| t == &tag_name) {
                while stack.len() > pos + 1 {
                    if let Some(unclosed) = stack.pop() {
                        out.push_str(&format!("</{unclosed}>"));
                    }
                }
                stack.pop();
                out.push_str(&format!("</{tag_name}>"));
            }
        } else {
            stack.push(tag_name);
            out.push_str(tag_str);
        }
    }
    out.push_str(&html_text[last_idx..]);
    while let Some(unclosed) = stack.pop() {
        out.push_str(&format!("</{unclosed}>"));
    }
    out
}

pub fn markdown_to_telegram_html(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }

    // 1. Protect fenced code blocks
    let mut code_blocks: Vec<String> = Vec::new();
    let text = RE_CODE_BLOCK
        .replace_all(input, |caps: &regex::Captures| {
            let lang = caps[1].trim();
            let code = html_escape(&caps[2]);
            let repl = if lang.is_empty() {
                format!("<pre>{code}</pre>")
            } else {
                format!("<pre><code class=\"language-{lang}\">{code}</code></pre>")
            };
            let idx = code_blocks.len();
            code_blocks.push(repl);
            format!("\x00CB{idx}\x00")
        })
        .into_owned();

    // 2. Protect inline code
    let mut inline_codes: Vec<String> = Vec::new();
    let text = RE_INLINE_CODE
        .replace_all(&text, |caps: &regex::Captures| {
            let code = html_escape(&caps[1]);
            let idx = inline_codes.len();
            inline_codes.push(format!("<code>{code}</code>"));
            format!("\x00IC{idx}\x00")
        })
        .into_owned();

    // 3. Protect valid Telegram HTML tags
    let mut valid_tags: Vec<String> = Vec::new();
    let text = RE_VALID_TG_TAG
        .replace_all(&text, |caps: &regex::Captures| {
            let idx = valid_tags.len();
            valid_tags.push(caps[0].to_string());
            format!("\x00TAG{idx}\x00")
        })
        .into_owned();

    let text = text
        .replace(r"\*", "*")
        .replace(r"\_", "_")
        .replace(r"\[", "[")
        .replace(r"\]", "]")
        .replace(r"\`", "`");

    // 4. Escape &, <, >
    let mut text = escape_unescaped_amp(&text)
        .replace('<', "&lt;")
        .replace('>', "&gt;");

    // 5. Restore valid tags
    for (i, tag) in valid_tags.iter().enumerate() {
        text = text.replace(&format!("\x00TAG{i}\x00"), tag);
    }

    // 6-8. Headers, HR, bullets
    text = RE_HEADER.replace_all(&text, "<b>$1</b>").into_owned();
    text = RE_HR.replace_all(&text, "───────────────").into_owned();
    text = RE_BULLET.replace_all(&text, "$1• ").into_owned();

    // 9. Blockquotes
    let mut out_lines: Vec<String> = Vec::new();
    let mut quote_buf: Vec<String> = Vec::new();
    for line in text.split('\n') {
        if let Some(rest) = line.strip_prefix("&gt;") {
            quote_buf.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else {
            if !quote_buf.is_empty() {
                out_lines.push(format!("<blockquote>{}</blockquote>", quote_buf.join("\n")));
                quote_buf.clear();
            }
            out_lines.push(line.to_string());
        }
    }
    if !quote_buf.is_empty() {
        out_lines.push(format!("<blockquote>{}</blockquote>", quote_buf.join("\n")));
    }
    text = out_lines.join("\n");

    // 10-14. Formatting
    text = RE_BOLD_ITALIC
        .replace_all(&text, "<b><i>$1</i></b>")
        .into_owned();
    text = RE_BOLD_STAR.replace_all(&text, "<b>$1</b>").into_owned();
    text = RE_STRIKE.replace_all(&text, "<s>$1</s>").into_owned();
    text = RE_LINK
        .replace_all(&text, |caps: &regex::Captures| {
            let link_text = &caps[1];
            let url = caps[2].replace('"', "&quot;");
            format!("<a href=\"{url}\">{link_text}</a>")
        })
        .into_owned();
    text = RE_ITALIC_STAR.replace_all(&text, "<i>$1</i>").into_owned();
    // Apply underscore italic twice so adjacent `_a_ _b_` spans both match cleanly
    // without touching snake_case identifiers like `foo_bar_baz`.
    for _ in 0..2 {
        let next = RE_ITALIC_UNDER
            .replace_all(&text, "${1}<i>${2}</i>${3}")
            .into_owned();
        if next == text {
            break;
        }
        text = next;
    }

    // 15. Restore inline code & code blocks
    for (i, ic) in inline_codes.iter().enumerate() {
        text = text.replace(&format!("\x00IC{i}\x00"), ic);
    }
    for (i, cb) in code_blocks.iter().enumerate() {
        text = text.replace(&format!("\x00CB{i}\x00"), cb);
    }

    sanitize_and_balance_html(&text)
}

pub fn safe_truncate_html(html_text: &str, max_chars: usize) -> String {
    if html_text.chars().count() <= max_chars {
        return html_text.to_string();
    }
    let budget = max_chars.saturating_sub(3);
    let mut cut: String = html_text.chars().take(budget).collect();

    // Avoid cutting inside an open HTML tag like `<code class="...`
    if let Some(lt) = cut.rfind('<') {
        let gt = cut.rfind('>');
        if gt.map(|g| lt > g).unwrap_or(true) {
            cut.truncate(lt);
        }
    }

    // Avoid cutting inside an HTML entity like `&amp;` -> `&am`
    if let Some(amp) = cut.rfind('&') {
        let tail = &cut[amp..];
        if !tail.contains(';') && tail.len() <= 10 && !tail.contains(char::is_whitespace) {
            cut.truncate(amp);
        }
    }

    cut.push_str("...");
    sanitize_and_balance_html(&cut)
}

pub fn split_message(text: &str, max_length: usize) -> Vec<String> {
    let raw_chunks = split_raw_chunks(text, max_length);
    const HTML_CHUNK_LIMIT: usize = 3900;
    let mut final_chunks = Vec::with_capacity(raw_chunks.len());

    for chunk in raw_chunks {
        split_if_html_too_long(chunk, HTML_CHUNK_LIMIT, &mut final_chunks);
    }
    final_chunks
}

fn split_if_html_too_long(chunk: String, html_limit: usize, out: &mut Vec<String>) {
    let html_len = markdown_to_telegram_html(&chunk).chars().count();
    let char_len = chunk.chars().count();
    if html_len <= html_limit || char_len <= 200 {
        out.push(chunk);
        return;
    }
    let target = (char_len * html_limit / html_len).saturating_sub(80).max(char_len / 2);
    let sub = split_raw_chunks(&chunk, target);
    if sub.len() <= 1 {
        out.push(chunk);
        return;
    }
    for s in sub {
        split_if_html_too_long(s, html_limit, out);
    }
}

fn split_raw_chunks(text: &str, max_length: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    if text.chars().count() <= max_length {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = text;

    while !remaining.is_empty() {
        if remaining.chars().count() <= max_length {
            chunks.push(remaining.to_string());
            break;
        }
        let byte_limit = remaining
            .char_indices()
            .nth(max_length)
            .map(|(idx, _)| idx)
            .unwrap_or(remaining.len());
        let candidate = &remaining[..byte_limit];

        let split_at = if let Some(idx) = candidate.rfind("\n```") {
            if idx > byte_limit / 2 {
                idx + 1
            } else {
                find_split_point(candidate, byte_limit)
            }
        } else {
            find_split_point(candidate, byte_limit)
        };

        chunks.push(remaining[..split_at].trim_end().to_string());
        remaining = remaining[split_at..].trim_start();
    }

    chunks
}

fn find_split_point(candidate: &str, byte_limit: usize) -> usize {
    if let Some(idx) = candidate.rfind("\n\n") {
        if idx > byte_limit / 2 {
            return idx + 2;
        }
    }
    if let Some(idx) = candidate.rfind('\n') {
        if idx > byte_limit / 3 {
            return idx + 1;
        }
    }
    if let Some(idx) = candidate.rfind(' ') {
        if idx > byte_limit / 3 {
            return idx + 1;
        }
    }
    byte_limit
}

pub fn format_usage_data(usage_data: &Value) -> String {
    let mut lines = vec!["📊 *UziClaw Quota Usage*\n".to_string()];
    let Some(groups) = usage_data.get("groups").and_then(|v| v.as_array()) else {
        return "📊 *UziClaw Quota Usage*\n\n_No quota groups found._".to_string();
    };
    if groups.is_empty() {
        return "📊 *UziClaw Quota Usage*\n\n_No quota groups found._".to_string();
    }

    for group in groups {
        let gname = group
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("Model Group");
        let gdesc = group
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        lines.push(format!("🔹 *{}*", gname.replace('_', "\\_")));
        if !gdesc.is_empty() {
            let models_info = gdesc.replace("Models within this group: ", "");
            lines.push(format!("_{}_", models_info.replace('_', "\\_")));
        }

        if let Some(buckets) = group.get("buckets").and_then(|v| v.as_array()) {
            for bucket in buckets {
                let bname = bucket
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Limit")
                    .replace(" Remaining", "");
                let frac = bucket
                    .get("remaining_fraction")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1.0)
                    .clamp(0.0, 1.0);
                let pct = (frac * 100.0).round() as i32;
                let filled = (frac * 10.0).round() as usize;
                let bar = format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled));
                let icon = if pct > 50 {
                    "🟢"
                } else if pct > 20 {
                    "🟡"
                } else {
                    "🔴"
                };
                lines.push(format!("• {icon} *{bname}:* `{pct}%` `[{bar}]`"));

                let reset_raw = bucket
                    .get("reset_time")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let time_str = if !reset_raw.is_empty() {
                    DateTime::parse_from_rfc3339(reset_raw)
                        .map(|dt| {
                            dt.with_timezone(&Local)
                                .format("%Y-%m-%d %H:%M %Z")
                                .to_string()
                        })
                        .unwrap_or_else(|_| reset_raw.to_string())
                } else {
                    String::new()
                };

                let desc = bucket
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if let Some((_, note)) = desc.split_once("fully refresh in ") {
                    let note = note.trim_end_matches('.');
                    let tp = if time_str.is_empty() {
                        String::new()
                    } else {
                        format!(" (`{time_str}`)")
                    };
                    lines.push(format!("  ⏳ Refreshes in {note}{tp}"));
                } else if !time_str.is_empty() && pct < 100 {
                    lines.push(format!("  ⏳ Resets at `{time_str}`"));
                }
            }
        }
        lines.push(String::new());
    }

    lines.join("\n").trim().to_string()
}

pub fn format_tool_description(name: &str, params: &Value) -> String {
    let action = params.get("toolAction").and_then(|v| v.as_str());
    let summary = params.get("toolSummary").and_then(|v| v.as_str());

    // Shell / command execution across agy, Claude Code, Codex, Gemini
    if matches!(
        name,
        "run_command" | "Bash" | "bash" | "command_execution" | "run_shell_command"
    ) {
        let cmd = params
            .get("CommandLine")
            .or_else(|| params.get("command"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !cmd.is_empty() {
            let first_line = cmd.lines().next().unwrap_or(cmd);
            let preview = truncate_chars(first_line, 40);
            if let Some(lbl) = action.or(summary) {
                return format!("{lbl} (`$ {preview}`)");
            }
            return format!("`$ {preview}`");
        }
        return action
            .or(summary)
            .unwrap_or("Executando comando no terminal")
            .to_string();
    }

    // File read / edit / write across harnesses
    if matches!(
        name,
        "read_file"
            | "view_file"
            | "Read"
            | "edit_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "Edit"
            | "MultiEdit"
            | "file_change"
            | "write_file"
            | "write_to_file"
            | "Write"
    ) {
        let path_val = params
            .get("Path")
            .or_else(|| params.get("file_path"))
            .or_else(|| params.get("path"))
            .or_else(|| params.get("TargetFile"))
            .or_else(|| params.get("AbsolutePath"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some(fname) = Path::new(path_val).file_name().and_then(|n| n.to_str()) {
            let verb = match name {
                "read_file" | "view_file" | "Read" => "Lendo",
                "edit_file"
                | "replace_file_content"
                | "multi_replace_file_content"
                | "Edit"
                | "MultiEdit"
                | "file_change" => "Editando",
                _ => "Criando",
            };
            return format!("{verb} `{fname}`");
        }
        return action.or(summary).unwrap_or("Acessando arquivo").to_string();
    }

    if matches!(name, "search_web" | "WebSearch" | "google_web_search") {
        let q = params
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !q.is_empty() {
            return format!("Buscando na web: \"{}\"", truncate_chars(q, 35));
        }
        return "Buscando na web".to_string();
    }

    if matches!(name, "read_url_content" | "WebFetch") {
        let u = params
            .get("Url")
            .or_else(|| params.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        return format!("Lendo página: `{}`", truncate_chars(u, 35));
    }

    if matches!(name, "Grep" | "grep_search" | "Glob" | "find_by_name") {
        let pat = params
            .get("pattern")
            .or_else(|| params.get("Query"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !pat.is_empty() {
            return format!("Buscando `{}`", truncate_chars(pat, 30));
        }
        return "Buscando arquivos".to_string();
    }

    if name == "run_workflow" {
        if let Some(desc) = params
            .get("Description")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!("Executando workflow: {}", truncate_chars(desc, 40));
        }
        return "Executando workflow".to_string();
    }

    if name == "schedule" {
        return action.or(summary).unwrap_or("Agendando tarefa").to_string();
    }
    if name == "update_steps" || name == "TodoWrite" {
        return action
            .or(summary)
            .unwrap_or("Atualizando checklist")
            .to_string();
    }
    if name == "swarm" {
        return action
            .or(summary)
            .unwrap_or("Coordenando swarm")
            .to_string();
    }
    if name == "generate_image" {
        return action.or(summary).unwrap_or("Gerando imagem").to_string();
    }
    if matches!(
        name,
        "invoke_subagent" | "define_subagent" | "manage_subagents" | "Agent" | "Task"
    ) {
        if let Some(role) = params
            .get("Role")
            .or_else(|| params.get("description"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!("Subagente: {}", truncate_chars(role, 35));
        }
        return action
            .or(summary)
            .unwrap_or("Gerenciando subagente")
            .to_string();
    }

    if let Some(a) = action {
        return a.to_string();
    }
    if let Some(s) = summary {
        return s.to_string();
    }
    format!("Executando `{name}`")
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars > 3 {
        let mut out: String = s.chars().take(max_chars - 3).collect();
        out.push_str("...");
        out
    } else {
        s.chars().take(max_chars).collect()
    }
}

pub fn format_terminal_output(
    command: &str,
    status: &str,
    exit_code: i32,
    output: &str,
    new_cwd: Option<&str>,
    timeout_secs: u64,
) -> Vec<String> {
    let cmd_header = format!("`$ {command}`");
    if status == "CANCELLED" {
        return vec![format!("{cmd_header}\n\n⏹️ *Command cancelled by user.*")];
    }
    if status == "TIMEOUT" {
        return vec![format!(
            "{cmd_header}\n\n⏱️ *Command timed out after {timeout_secs}s.*"
        )];
    }

    let mut raw_output = output.trim().to_string();
    let cwd_note = new_cwd
        .filter(|s| !s.is_empty())
        .map(|c| format!("\n📁 `{c}`"))
        .unwrap_or_default();

    if raw_output.chars().count() > 8000 {
        let tail: String = raw_output
            .chars()
            .rev()
            .take(4000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        raw_output = format!("[... output truncated, showing last 4000 characters ...]\n{tail}");
    }
    let clean_output = raw_output.replace("```", "'''");

    let footer = if exit_code == 0 {
        if clean_output.is_empty() {
            return vec![format!("{cmd_header}\n\n✅ *Done (exit code 0)*{cwd_note}")];
        }
        cwd_note
    } else {
        let status_line = format!("❌ *Exit code {exit_code}*");
        if clean_output.is_empty() {
            return vec![format!("{cmd_header}\n\n{status_line}{cwd_note}")];
        }
        format!("\n{status_line}{cwd_note}")
    };

    if clean_output.chars().count() <= 3400 {
        return vec![format!("{cmd_header}\n```\n{clean_output}\n```{footer}")];
    }

    let pieces = split_message(&clean_output, 3400);
    let total = pieces.len();
    pieces
        .into_iter()
        .enumerate()
        .map(|(i, piece)| {
            let h = if i == 0 {
                format!("{cmd_header}\n")
            } else {
                String::new()
            };
            let f = if i + 1 == total { footer.as_str() } else { "" };
            format!("{h}```\n{piece}\n```{f}")
        })
        .collect()
}

pub struct LiveStatusTracker {
    pub header: Option<String>,
    pub max_history: usize,
    pub history: Vec<String>,
    pub current_tool_desc: Option<String>,
    pub thought_buf: String,
    pub text_buf: String,
}

impl LiveStatusTracker {
    pub fn new(header: Option<String>, max_history: usize) -> Self {
        Self {
            header,
            max_history,
            history: Vec::new(),
            current_tool_desc: None,
            thought_buf: String::new(),
            text_buf: String::new(),
        }
    }

    pub fn on_tool_start(&mut self, name: &str, params: &Value) {
        self.current_tool_desc = Some(format_tool_description(name, params));
    }

    pub fn on_tool_done(&mut self) {
        if let Some(desc) = self.current_tool_desc.take() {
            if self.history.last() != Some(&desc) {
                self.history.push(desc);
                if self.history.len() > self.max_history {
                    self.history.remove(0);
                }
            }
        }
    }

    pub fn on_thought(&mut self, chunk: &str) {
        self.thought_buf.push_str(chunk);
        if self.thought_buf.len() > 4000 {
            let start = self.thought_buf.len() - 2000;
            let boundary = self.thought_buf.ceil_char_boundary(start);
            self.thought_buf = self.thought_buf[boundary..].to_string();
        }
    }

    pub fn on_text_delta(&mut self, chunk: &str) {
        self.text_buf.push_str(chunk);
        if self.text_buf.len() > 4800 {
            let start = self.text_buf.len() - 2400;
            let boundary = self.text_buf.ceil_char_boundary(start);
            self.text_buf = self.text_buf[boundary..].to_string();
        }
    }

    pub fn build_dashboard_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        parts.push(
            self.header
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("⏳ *Executando tarefa...*")
                .to_string(),
        );

        if self.text_buf.is_empty() {
            if let Some(last_line) = self
                .thought_buf
                .lines()
                .map(str::trim)
                .rfind(|l| !l.is_empty())
            {
                let cleaned = RE_THOUGHT_CLEAN.replace_all(last_line, "").trim().to_string();
                if !cleaned.is_empty() {
                    let snippet = if cleaned.chars().count() > 140 {
                        let tail: String = cleaned
                            .chars()
                            .rev()
                            .take(140)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        format!("...{tail}")
                    } else {
                        cleaned
                    };
                    parts.push(format!("\n💭 _{snippet}_"));
                }
            }
        }

        if !self.history.is_empty() {
            let lines: Vec<String> = self
                .history
                .iter()
                .rev()
                .take(self.max_history)
                .rev()
                .map(|s| format!("✅ {s}"))
                .collect();
            parts.push(format!("\n{}", lines.join("\n")));
        }

        if let Some(curr) = &self.current_tool_desc {
            parts.push(format!("⚙️ *Agora:* {curr}..."));
        } else if self.text_buf.is_empty() && self.history.is_empty() {
            parts.push("\n🤖 _Processando..._".to_string());
        }

        if self.current_tool_desc.is_none() && self.text_buf.chars().count() > 10 {
            let preview = if self.text_buf.chars().count() < 1200 {
                self.text_buf.clone()
            } else {
                let tail: String = self
                    .text_buf
                    .chars()
                    .rev()
                    .take(1200)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("...{tail}")
            };
            parts.push(format!("\n💬 {preview}"));
        }

        parts.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn converts_markdown_and_balances_html() {
        let html = markdown_to_telegram_html("# Title\n**bold** and `code <x>`\n```rs\nfn main() {}\n```");
        assert!(html.contains("<b>Title</b>"));
        assert!(html.contains("<b>bold</b>"));
        assert!(html.contains("<code>code &lt;x&gt;</code>"));
        assert!(html.contains("<pre><code class=\"language-rs\">fn main() {}</code></pre>"));
    }

    #[test]
    fn converts_underscore_italics_without_breaking_snake_case() {
        let html = markdown_to_telegram_html(
            "⏳ _Aguardando turno anterior finalizar..._\nStatus _(Rust v2.0)_ — _um_ _dois_\nvar foo_bar_baz stays intact",
        );
        assert!(html.contains("⏳ <i>Aguardando turno anterior finalizar...</i>"));
        assert!(html.contains("<i>(Rust v2.0)</i>"));
        assert!(html.contains("<i>um</i> <i>dois</i>"));
        assert!(html.contains("foo_bar_baz"));
        assert!(!html.contains("<i>bar</i>"));
    }

    #[test]
    fn formats_tools_across_harnesses() {
        assert_eq!(
            format_tool_description("read_file", &json!({"Path": "/a/b/main.rs"})),
            "Lendo `main.rs`"
        );
        assert_eq!(
            format_tool_description("Edit", &json!({"file_path": "/a/b/lib.rs"})),
            "Editando `lib.rs`"
        );
        assert_eq!(
            format_tool_description("Bash", &json!({"command": "cargo test"})),
            "`$ cargo test`"
        );
    }

    #[test]
    fn splits_heavy_markdown_before_html_overflow_and_truncates_entities_safely() {
        // Build ~3200 chars of dense bold + ampersands that expand well past 3900 HTML chars
        let line = "- **Battery & Health Monitor** (`status & power`)\n";
        let big = line.repeat(68);
        assert!(big.chars().count() < TELEGRAM_MAX_LENGTH);
        assert!(markdown_to_telegram_html(&big).chars().count() > 3900);

        let chunks = split_message(&big, TELEGRAM_MAX_LENGTH);
        assert!(chunks.len() >= 2, "Expected HTML-aware split into multiple chunks");
        for c in &chunks {
            assert!(markdown_to_telegram_html(c).chars().count() <= 3950);
        }

        // Entity-safe truncation never outputs broken `&am...`
        let trunc = safe_truncate_html("<b>Battery &amp; Health</b>", 17);
        assert!(!trunc.contains("&am..."), "Broken entity in: {trunc}");
        assert!(trunc.ends_with("...</b>"), "Unbalanced tag in: {trunc}");
    }
}
