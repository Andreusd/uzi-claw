use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

static RE_MEDIA_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\[(send_file|attach):\s*([^\]]+)\]").unwrap());
static RE_CAP_PAREN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\(caption:\s*(.*?)\)\s*$").unwrap());
static RE_CAP_PLAIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:,\s*)?caption:\s*(.+)$").unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaTag {
    pub raw_tag: String,
    pub path: String,
    pub caption: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Audio,
    Video,
    Document,
}

pub fn detect_media_kind(path: &Path, override_kind: &str) -> MediaKind {
    match override_kind.trim().to_lowercase().as_str() {
        "photo" | "image" => return MediaKind::Photo,
        "audio" | "voice" => return MediaKind::Audio,
        "video" => return MediaKind::Video,
        "document" | "file" | "doc" => return MediaKind::Document,
        _ => {}
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" => MediaKind::Photo,
        "mp3" | "m4a" | "wav" | "ogg" | "flac" | "aac" | "opus" | "wma" => MediaKind::Audio,
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "m4v" => MediaKind::Video,
        _ => MediaKind::Document,
    }
}

pub fn parse_media_tags(text: &str) -> Vec<MediaTag> {
    let mut results = Vec::new();
    for cap in RE_MEDIA_TAG.captures_iter(text) {
        let raw_tag = cap[0].to_string();
        let content = cap[2].trim();

        let (path_part, caption) = if let Some(c) = RE_CAP_PAREN.captures(content) {
            let m = c.get(0).unwrap();
            (&content[..m.start()], Some(c[1].trim().to_string()))
        } else if let Some(c) = RE_CAP_PLAIN.captures(content) {
            let m = c.get(0).unwrap();
            (&content[..m.start()], Some(c[1].trim().to_string()))
        } else {
            (content, None)
        };

        let clean_path = path_part.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
        let clean_caption = caption
            .map(|s| s.trim_matches(|c| c == '"' || c == '\'').to_string())
            .filter(|s| !s.is_empty());

        results.push(MediaTag {
            raw_tag,
            path: clean_path,
            caption: clean_caption,
        });
    }
    results
}

pub fn cleanup_old_media(media_dir: &Path, max_age_hours: u64) {
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(max_age_hours * 3600))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let Ok(entries) = std::fs::read_dir(media_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if modified < cutoff {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_media_tags() {
        let tags = parse_media_tags(
            "Done [send_file: /tmp/app.apk (caption: Release build)] and [attach: /tmp/pic.png]",
        );
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].path, "/tmp/app.apk");
        assert_eq!(tags[0].caption.as_deref(), Some("Release build"));
        assert_eq!(tags[1].path, "/tmp/pic.png");
        assert_eq!(tags[1].caption, None);
    }
}
