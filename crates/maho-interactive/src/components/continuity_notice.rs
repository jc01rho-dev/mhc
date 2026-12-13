//! Port of components/continuity-notice.ts.
use crate::theme::{Theme, ThemeColor};
use serde_json::Value;

pub const CONTINUITY_DIAGNOSTIC_TYPE: &str = "claude_sdk_oauth_session_continuity";
pub const RESUME_FALLBACK_DIAGNOSTIC_TYPE: &str = "claude_sdk_oauth_resume_fallback";

/// A flatten the session asked for (compaction, model switch, tree navigation, a config-dir account move) is an
/// expected rebuild, not lost continuity; the observation marks it `expectedRebuild` (senpi#1976).
fn rebuild_label(reason: &str) -> Option<&'static str> {
    match reason {
        "tainted_compaction" => Some("Session context rebuilt after compaction"),
        "model_changed" => Some("Session context rebuilt after the model change"),
        "branch_diverged" | "tainted_fork" => Some("Session context rebuilt after tree navigation"),
        "cross_root_unsupported" => {
            Some("Session context rebuilt for another account's config directory")
        }
        _ => None,
    }
}

/// `Number#toFixed(1)` rounds an exact tie (x.25) up where `{:.1}` may round it to even.
fn to_fixed_one(value: f64) -> String {
    let quarters = value * 4.0;
    if quarters.fract() == 0.0 && quarters % 2.0 == 1.0 {
        let tenths = (value * 10.0 + 0.5).floor() as u64;
        return format!("{}.{}", tenths / 10, tenths % 10);
    }
    format!("{value:.1}")
}

fn format_tokens(tokens: f64) -> String {
    if tokens < 1_000. {
        format!("{tokens}")
    } else if tokens < 1_000_000. {
        format!("{}K", to_fixed_one(tokens / 1_000.))
    } else {
        format!("{}M", to_fixed_one(tokens / 1_000_000.))
    }
}

/// The turn's prompt-cache bill when the SDK result reported it: a cold re-send reads nothing and writes everything.
fn cache_suffix(details: &Value) -> String {
    let read = details["cacheRead"].as_f64();
    let write = details["cacheWrite"].as_f64();
    if read.is_none() && write.is_none() {
        return String::new();
    }
    format!(
        " - cache read {} / write {} tokens",
        format_tokens(read.unwrap_or(0.)),
        format_tokens(write.unwrap_or(0.))
    )
}

#[derive(Default)]
pub struct ContinuityNoticeTracker {
    rendered_disabled: bool,
}
impl ContinuityNoticeTracker {
    pub fn reset(&mut self) {
        self.rendered_disabled = false;
    }
    pub fn notice_for(&mut self, message: &Value, theme: &Theme) -> Option<String> {
        for diagnostic in message
            .get("diagnostics")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let diagnostic_type = diagnostic.get("type").and_then(Value::as_str);
            if diagnostic_type == Some(RESUME_FALLBACK_DIAGNOSTIC_TYPE) {
                return Some(theme.fg(
                    ThemeColor::Muted,
                    "Session continuity lost - resume failed, resent the full conversation",
                ));
            }
            if diagnostic_type != Some(CONTINUITY_DIAGNOSTIC_TYPE) {
                continue;
            }
            let details = &diagnostic["details"];
            let label = match details["kind"].as_str() {
                Some("flatten") => "Session continuity lost - resent the full conversation",
                Some("disabled") if !self.rendered_disabled => {
                    self.rendered_disabled = true;
                    "Session continuity disabled (resumeMode: off) - resending the conversation each turn"
                }
                _ => continue,
            };
            let rebuilt = (details["kind"] == "flatten" && details["expectedRebuild"] == true)
                .then(|| details["reason"].as_str().and_then(rebuild_label))
                .flatten();
            let mut text = rebuilt.unwrap_or(label).to_owned();
            if rebuilt.is_none()
                && let Some(reason) = details["reason"]
                    .as_str()
                    .filter(|reason| !reason.is_empty())
            {
                text.push_str(&format!(" ({reason})"));
            }
            if let Some(bytes) = details["payloadBytes"].as_f64() {
                let size = if bytes < 1024. {
                    format!("{bytes}B")
                } else if bytes < 1024. * 1024. {
                    format!("{:.1}KB", bytes / 1024.)
                } else {
                    format!("{:.1}MB", bytes / (1024. * 1024.))
                };
                text.push_str(&format!(" - sent {size}"));
                if let Some(collapsed) = details["collapsedDirectives"]
                    .as_f64()
                    .filter(|count| *count > 0.)
                {
                    text.push_str(&format!(
                        ", {collapsed} duplicate directive blocks collapsed"
                    ));
                }
            }
            text.push_str(&cache_suffix(details));
            return Some(theme.fg(ThemeColor::Muted, &text));
        }
        None
    }
}
