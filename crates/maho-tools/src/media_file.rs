//! Port of senpi `packages/coding-agent/src/core/tools/media-file.ts`: the audio and video
//! formats a prompt or the `read` tool attaches natively, their MIME types, and the block a
//! file's bytes become.
use base64::Engine;
use maho_ai::types::{AudioContent, ContentBlock, VideoContent};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The largest media file a prompt or a read attaches (senpi `100 * 1024 * 1024`).
pub const MAX_MEDIA_BYTES: usize = 100 * 1024 * 1024;

/// Suffix to MIME type (`formats` in media-file.ts).
const FORMATS: &[(&str, &str)] = &[
    ("wav", "audio/wav"),
    ("mp3", "audio/mpeg"),
    ("flac", "audio/flac"),
    ("m4a", "audio/mp4"),
    ("ogg", "audio/ogg"),
    ("opus", "audio/opus"),
    ("aac", "audio/aac"),
    ("mp4", "video/mp4"),
    ("mov", "video/quicktime"),
    ("webm", "video/webm"),
    ("mkv", "video/x-matroska"),
    ("mpeg", "video/mpeg"),
    ("mpg", "video/mpeg"),
    ("avi", "video/x-msvideo"),
    ("flv", "video/x-flv"),
    ("3gp", "video/3gpp"),
];

/// `mediaMimeType`: the MIME type of a media path by its suffix, `None` for any other file.
pub fn media_mime_type(path: &str) -> Option<&'static str> {
    let (_, suffix) = path.rsplit_once('.')?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let suffix = suffix.to_ascii_lowercase();
    FORMATS
        .iter()
        .find(|(extension, _)| *extension == suffix)
        .map(|(_, mime)| *mime)
}

/// The content block type of a media part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Audio,
    Video,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Video => "video",
        }
    }
}

/// `mediaPart`: the block type, MIME type and base64 bytes of one attached media file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPart {
    pub kind: MediaKind,
    pub mime_type: String,
    pub data: String,
}

impl MediaPart {
    pub fn into_content_block(self) -> ContentBlock {
        match self.kind {
            MediaKind::Audio => ContentBlock::Audio(AudioContent {
                data: self.data,
                mime_type: self.mime_type,
            }),
            MediaKind::Video => ContentBlock::Video(VideoContent {
                data: self.data,
                mime_type: self.mime_type,
            }),
        }
    }

    pub fn into_tool_content(self) -> crate::definition::ToolContent {
        match self.kind {
            MediaKind::Audio => crate::definition::ToolContent::Audio {
                data: self.data,
                mime_type: self.mime_type,
            },
            MediaKind::Video => crate::definition::ToolContent::Video {
                data: self.data,
                mime_type: self.mime_type,
            },
        }
    }
}

/// `mediaPart`: a non-empty file of at most 100 MiB, base64 encoded as an audio or video block by
/// its MIME type.
pub fn media_part(mime_type: &str, bytes: &[u8]) -> Result<MediaPart, String> {
    if bytes.is_empty() || bytes.len() > MAX_MEDIA_BYTES {
        return Err("Expected a non-empty media file up to 100 MiB.".into());
    }
    Ok(MediaPart {
        kind: if mime_type.starts_with("audio/") {
            MediaKind::Audio
        } else {
            MediaKind::Video
        },
        mime_type: mime_type.to_owned(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

/// Whether a wire `content` part is one audio/video part the RPC prompt schema admits: `type` is
/// `audio` or `video`, `mimeType` is `<type>/<chars>`, and `data` is a non-empty base64 string.
pub fn is_valid_media_part(part: &Value) -> bool {
    let Some(kind) = part.get("type").and_then(Value::as_str) else {
        return false;
    };
    let Some(mime_type) = part.get("mimeType").and_then(Value::as_str) else {
        return false;
    };
    let Some(data) = part.get("data").and_then(Value::as_str) else {
        return false;
    };
    if data.is_empty() || !matches!(kind, "audio" | "video") {
        return false;
    }
    let Some(rest) = mime_type
        .strip_prefix(kind)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
}

/// `mentionedMedia`: the `@file` media mentions of a local editor submission. Only local
/// submissions can attach workspace files, never RPC or replayed text; a mention that names a
/// media file must stay inside `cwd` and hold at most 100 MiB.
pub fn mentioned_media(text: &str, cwd: &Path) -> Result<Vec<ContentBlock>, String> {
    let mentions: Vec<(String, &'static str)> = media_mentions(text)
        .into_iter()
        .filter_map(|name| media_mime_type(&name).map(|mime_type| (name, mime_type)))
        .collect();
    // Text that names no media never touches `cwd`, which may not exist here (a session on another machine).
    if mentions.is_empty() {
        return Ok(Vec::new());
    }
    let mut parts = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let workspace = std::fs::canonicalize(cwd).map_err(|error| error.to_string())?;
    for (name, mime_type) in mentions {
        let path = std::fs::canonicalize(workspace.join(&name))
            .map_err(|error| format!("{name}: {error}"))?;
        if path.strip_prefix(&workspace).is_err() {
            return Err("Media mention outside the workspace".into());
        }
        if seen.contains(&path) {
            continue;
        }
        seen.push(path.clone());
        let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.len() > MAX_MEDIA_BYTES as u64 {
            return Err("Expected a media file up to 100 MiB.".into());
        }
        let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
        parts.push(media_part(mime_type, &bytes)?.into_content_block());
    }
    Ok(parts)
}

fn media_mentions(text: &str) -> Vec<String> {
    if !text.contains('@') {
        return Vec::new();
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut names = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        let (start, ch) = chars[index];
        let preceded = start == 0 || chars[index - 1].1.is_whitespace();
        if ch != '@' || !preceded {
            index += 1;
            continue;
        }
        let Some(&(_, next)) = chars.get(index + 1) else {
            break;
        };
        if next == '"' {
            let mut cursor = index + 2;
            let mut quoted = String::new();
            let mut closed = false;
            while let Some(&(_, c)) = chars.get(cursor) {
                if c == '\n' || c == '"' {
                    closed = c == '"';
                    break;
                }
                quoted.push(c);
                cursor += 1;
            }
            if closed && !quoted.is_empty() {
                let after = chars.get(cursor + 1).map(|&(_, c)| c);
                if after.is_none_or(char::is_whitespace) {
                    names.push(quoted);
                    index = cursor + 1;
                    continue;
                }
            }
            index += 1;
            continue;
        }
        let mut cursor = index + 1;
        let mut plain = String::new();
        while let Some(&(_, c)) = chars.get(cursor) {
            if c.is_whitespace() || c == '"' {
                break;
            }
            plain.push(c);
            cursor += 1;
        }
        let after = chars.get(cursor).map(|&(_, c)| c);
        if !plain.is_empty() && after.is_none_or(char::is_whitespace) {
            names.push(plain);
            index = cursor;
        } else {
            index += 1;
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mime_types_come_from_the_suffix_case_insensitively() {
        assert_eq!(media_mime_type("/tmp/tone.WAV"), Some("audio/wav"));
        assert_eq!(media_mime_type("clip.mp4"), Some("video/mp4"));
        assert_eq!(media_mime_type("song.opus"), Some("audio/opus"));
        assert_eq!(media_mime_type("notes.txt"), None);
        assert_eq!(media_mime_type("no-extension"), None);
        assert_eq!(media_mime_type("trailing."), None);
    }

    #[test]
    fn a_media_part_is_audio_or_video_by_its_mime_type() {
        let audio = media_part("audio/wav", &[0, 255, 128, 1]).expect("audio part");
        assert_eq!(audio.kind, MediaKind::Audio);
        assert_eq!(audio.mime_type, "audio/wav");
        assert_eq!(audio.data, "AP+AAQ==");
        assert_eq!(
            audio.into_content_block(),
            ContentBlock::Audio(AudioContent {
                data: "AP+AAQ==".into(),
                mime_type: "audio/wav".into(),
            })
        );
        let video = media_part("video/mp4", &[4, 5, 6]).expect("video part");
        assert_eq!(video.kind, MediaKind::Video);
        assert_eq!(
            video.into_tool_content(),
            crate::definition::ToolContent::Video {
                data: "BAUG".into(),
                mime_type: "video/mp4".into(),
            }
        );
    }

    #[test]
    fn text_without_a_media_mention_needs_no_working_directory() {
        let directory = tempfile::tempdir().expect("tempdir");
        let gone = directory.path().join("gone");
        assert_eq!(mentioned_media("hello", &gone), Ok(Vec::new()));
        assert_eq!(mentioned_media("read @notes.txt", &gone), Ok(Vec::new()));
        assert!(mentioned_media("play @tone.wav", &gone).is_err());
    }

    #[test]
    fn an_empty_or_oversized_media_file_is_refused() {
        assert!(media_part("audio/wav", &[]).is_err());
        let oversized = vec![0u8; MAX_MEDIA_BYTES + 1];
        assert!(media_part("audio/wav", &oversized).is_err());
    }

    #[test]
    fn the_wire_part_check_matches_the_prompt_schema() {
        assert!(is_valid_media_part(
            &json!({"type":"audio","mimeType":"audio/wav","data":"AQID"})
        ));
        assert!(is_valid_media_part(
            &json!({"type":"video","mimeType":"video/x-matroska","data":"BAUG"})
        ));
        assert!(!is_valid_media_part(
            &json!({"type":"audio","mimeType":"video/mp4","data":"AQID"})
        ));
        assert!(!is_valid_media_part(
            &json!({"type":"image","mimeType":"image/png","data":"AQID"})
        ));
        assert!(!is_valid_media_part(
            &json!({"type":"audio","mimeType":"audio/wav","data":""})
        ));
        assert!(!is_valid_media_part(
            &json!({"type":"audio","mimeType":"audio/","data":"AQID"})
        ));
        assert!(!is_valid_media_part(
            &json!({"type":"audio","mimeType":"audio/wav;x","data":"AQID"})
        ));
        assert!(!is_valid_media_part(&json!("audio/wav")));
    }
}
