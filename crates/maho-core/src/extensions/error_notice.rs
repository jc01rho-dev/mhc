//! Port of senpi core/extensions/error-notice.ts (senpi#4990, #4992).
//!
//! What every surface shows for an extension failure: a coded failure is what happened and what to do;
//! anything else is a calm "Something went wrong" with a one-line reason and where the details are. The
//! stack is never shown; `record_extension_failure` writes it to the debug log.
//!
//! The Rust host has no `senpi-extension:` module URLs (extensions are statically registered), so senpi's
//! `EXTENSION_MODULE_URL` scrubbing and its `decodedModuleName` have no counterpart here.

use std::sync::LazyLock;

use maho_ext_api::ExtensionError;
use maho_ext_api::types::RUNTIME_EXTENSION_PATH;
use maho_ext_api::user_facing_error::{sanitize_user_facing_info, strip_ansi_sequences};
use regex::{Captures, Regex};
use serde_json::{Map, Value};

use crate::config::{get_debug_log_path, home_dir};
use crate::hidden_stdout_log::append_debug_log_entry;

const MAX_REASON_CHARACTERS: usize = 240;
const MAX_SOURCE_NAME_CHARACTERS: usize = 80;

/// What every surface shows for an extension failure (senpi `ExtensionErrorNotice`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionErrorNotice {
    User {
        source: String,
        title: String,
        detail: Option<String>,
        code: String,
        docs_url: Option<String>,
    },
    Unexpected {
        source: String,
        title: String,
        detail: String,
        log_path: Option<String>,
    },
}

impl ExtensionErrorNotice {
    /// The RPC `notice` record: camelCase keys, absent fields omitted, no stack.
    pub fn to_json(&self) -> Value {
        let mut record = Map::new();
        match self {
            Self::User {
                source,
                title,
                detail,
                code,
                docs_url,
            } => {
                record.insert("kind".into(), Value::from("user"));
                record.insert("source".into(), Value::from(source.as_str()));
                record.insert("title".into(), Value::from(title.as_str()));
                if let Some(detail) = detail {
                    record.insert("detail".into(), Value::from(detail.as_str()));
                }
                record.insert("code".into(), Value::from(code.as_str()));
                if let Some(docs_url) = docs_url {
                    record.insert("docsUrl".into(), Value::from(docs_url.as_str()));
                }
            }
            Self::Unexpected {
                source,
                title,
                detail,
                log_path,
            } => {
                record.insert("kind".into(), Value::from("unexpected"));
                record.insert("source".into(), Value::from(source.as_str()));
                record.insert("title".into(), Value::from(title.as_str()));
                record.insert("detail".into(), Value::from(detail.as_str()));
                if let Some(log_path) = log_path {
                    record.insert("logPath".into(), Value::from(log_path.as_str()));
                }
            }
        }
        Value::Object(record)
    }
}

// A path is two or more separator-led segments, optionally rooted at `~`, a drive, a UNC prefix or `file://`;
// the lead character (or the start of the line) keeps prose such as "and/or" from being read as a path. A
// colon or semicolon leads too (`failed:/srv/x/y.txt`); `://` never matches, so a URL stays whole.
static FILESYSTEM_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(^|[\s"'`(<\[=,:;])((?:file://)?(?:~|[A-Za-z]:|\\)?(?:[\\/][^\s\\/"'`)\]>,]+){2,}[\\/]?)"#,
    )
    .expect("filesystem path pattern")
});

// A relative path: a first segment then two or more separator-led ones (three components). Two components
// ("and/or") stay prose. The first segment excludes `:` and `/`, so a URL (`https://host/a/b`) never starts one.
static RELATIVE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(^|[\s"'`(<\[=,:;])([^\s\\/"'`)\]>,:;]+(?:[\\/][^\s\\/"'`)\]>,]+){2,}[\\/]?)"#)
        .expect("relative path pattern")
});

// senpi QUOTED_PATH backreferences its opening quote; the regex crate has no backreferences, so each quote
// character gets its own expression (the path itself excludes all three quote characters).
static QUOTED_PATHS: LazyLock<Vec<(char, Regex)>> = LazyLock::new(|| {
    ['"', '\'', '`']
        .into_iter()
        .map(|quote| {
            let escaped = regex::escape(&quote.to_string());
            let pattern = format!(
                r#"{escaped}((?:file://)?(?:~|[A-Za-z]:|\\)?[\\/][^"'`\n]*[\\/][^"'`\n]*){escaped}"#
            );
            (quote, Regex::new(&pattern).expect("quoted path pattern"))
        })
        .collect()
});

// A path under the home directory (already `~`) that may contain spaces: it runs to the first file-like
// segment. senpi ends it with a lookahead; the terminator is captured here instead and put back.
static HOME_FILE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(~[\\/][^"'`\n]*?[^\s"'`\\/]+\.[A-Za-z0-9]{1,8})([\s:;,)"'`]|$)"#)
        .expect("home file path pattern")
});

// What is left of a home path (already `~`) once `HOME_FILE_PATH` has taken the ones that end in a file name:
// a spaced directory without an extension (`~/My Docs/secret`). It runs to a colon, semicolon, comma or
// parenthesis followed by a space, or to the end; only the last segment stays, so nothing after it is lost.
static HOME_PATH_REST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(~[\\/][^"'`\n]*?)([:;,)]\s|[:;,)]$|$)"#).expect("home path rest pattern")
});

static SCRIPT_EXTENSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.[cm]?[jt]sx?$").expect("script extension pattern"));

static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("whitespace"));

fn strip_control_characters(text: &str) -> String {
    text.chars()
        .filter(|character| {
            !matches!(
                character,
                '\0'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{7f}'..='\u{9f}'
            )
        })
        .collect()
}

/// One line, no ANSI or control characters, runs of whitespace (tabs and newlines included) collapsed to one
/// space, and a length cap: a source name lands in a title and a `source` line on every surface.
fn tidy_source_name(text: &str) -> String {
    let cleaned = strip_control_characters(&strip_ansi_sequences(text));
    let collapsed = WHITESPACE.replace_all(&cleaned, " ");
    cut_to_length(collapsed.trim(), MAX_SOURCE_NAME_CHARACTERS)
}

fn last_segment(value: &str) -> String {
    value
        .split(['\\', '/'])
        .rfind(|segment| !segment.is_empty())
        .unwrap_or(value)
        .to_owned()
}

fn cut_to_length(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        format!("{}\u{2026}", text.chars().take(max - 1).collect::<String>())
    }
}

/// The user's home directory, written with either separator, so a path under it never shows the account name.
/// It only counts where a path can begin: `/srv/home/tester/x` is not under the home `/home/tester`, and
/// rewriting it to `/srv~/x` would let `HOME_FILE_PATH` eat the `~/x.txt` half and glue the rest together.
fn replace_home_prefix(text: &str, home: &str) -> String {
    if home.chars().count() < 2 {
        return text.to_owned();
    }
    let segments = home
        .split(['\\', '/'])
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(r"[\\/]");
    match Regex::new(&format!(
        r"(?i)(^|[^\w.~\\/-])(?:file://)?{segments}([\\/]|$)"
    )) {
        Ok(pattern) => pattern
            .replace_all(text, |captures: &Captures<'_>| {
                format!("{}~{}", &captures[1], &captures[2])
            })
            .into_owned(),
        Err(_) => text.to_owned(),
    }
}

/// senpi `extensionSourceName`: the extension's name as a person knows it, never its path.
pub fn extension_source_name(extension_path: &str) -> String {
    if extension_path == RUNTIME_EXTENSION_PATH || extension_path == "runtime" {
        return "the session runtime".to_owned();
    }
    if let Some(command) = extension_path.strip_prefix("command:") {
        let command = tidy_source_name(command);
        return if command.is_empty() {
            "a command".to_owned()
        } else {
            format!("/{command}")
        };
    }
    let segments: Vec<&str> = extension_path
        .split(['\\', '/'])
        .filter(|segment| !segment.is_empty())
        .collect();
    let file = segments.last().copied().unwrap_or(extension_path);
    let stem = SCRIPT_EXTENSION.replace(file, "").into_owned();
    let name = if stem == "index" && segments.len() > 1 {
        segments[segments.len() - 2]
    } else {
        stem.as_str()
    };
    let name = tidy_source_name(name);
    if name.is_empty() {
        "an extension".to_owned()
    } else {
        name
    }
}

fn extension_error_reason_under(message: &str, home: &str) -> String {
    let stripped = strip_ansi_sequences(message);
    let first_line = stripped
        .split(['\r', '\n'])
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut reason = strip_control_characters(&replace_home_prefix(first_line, home));
    reason = HOME_FILE_PATH
        .replace_all(&reason, |captures: &Captures<'_>| {
            format!("{}{}", last_segment(&captures[1]), &captures[2])
        })
        .into_owned();
    reason = HOME_PATH_REST
        .replace_all(&reason, |captures: &Captures<'_>| {
            format!("{}{}", last_segment(&captures[1]), &captures[2])
        })
        .into_owned();
    for (quote, pattern) in QUOTED_PATHS.iter() {
        reason = pattern
            .replace_all(&reason, |captures: &Captures<'_>| {
                format!("{quote}{}{quote}", last_segment(&captures[1]))
            })
            .into_owned();
    }
    reason = FILESYSTEM_PATH
        .replace_all(&reason, |captures: &Captures<'_>| {
            format!("{}{}", &captures[1], last_segment(&captures[2]))
        })
        .into_owned();
    reason = RELATIVE_PATH
        .replace_all(&reason, |captures: &Captures<'_>| {
            format!("{}{}", &captures[1], last_segment(&captures[2]))
        })
        .into_owned();
    let reason = WHITESPACE.replace_all(&reason, " ");
    if reason.is_empty() {
        return "No reason was given.".to_owned();
    }
    cut_to_length(&reason, MAX_REASON_CHARACTERS)
}

/// The first line of a raw error message, with control bytes stripped and paths cut to file names.
pub fn extension_error_reason(message: &str) -> String {
    extension_error_reason_under(message, &home_dir())
}

fn display_path_under(log_path: &str, home: &str) -> String {
    match log_path.strip_prefix(home) {
        Some(rest) if !home.is_empty() && rest.starts_with(['\\', '/']) => format!("~{rest}"),
        _ => log_path.to_owned(),
    }
}

/// senpi `displayDebugLogPath`: the debug log with the home directory shortened to `~`.
pub fn display_debug_log_path() -> String {
    display_path_under(&get_debug_log_path(), &home_dir())
}

/// senpi `describeExtensionError`. An empty `event` means the failure names no event.
pub fn describe_extension_error(
    failure: &ExtensionError,
    log_path: Option<&str>,
) -> ExtensionErrorNotice {
    let source = extension_source_name(&failure.extension_path);
    if let Some(info) = failure
        .user_facing
        .as_ref()
        .and_then(sanitize_user_facing_info)
    {
        return ExtensionErrorNotice::User {
            source,
            title: info.message,
            detail: info.action,
            code: info.code,
            docs_url: info.docs_url,
        };
    }
    let during = if failure.event.is_empty() {
        String::new()
    } else {
        format!(" (during {})", extension_error_reason(&failure.event))
    };
    ExtensionErrorNotice::Unexpected {
        title: format!("Something went wrong in {source}"),
        detail: format!("{}{during}", extension_error_reason(&failure.error)),
        log_path: log_path.map(str::to_owned),
        source,
    }
}

/// senpi `extensionErrorNoticeLines`: the notice as the lines a surface prints.
pub fn extension_error_notice_lines(notice: &ExtensionErrorNotice) -> Vec<String> {
    match notice {
        ExtensionErrorNotice::User {
            source,
            title,
            detail,
            code,
            docs_url,
        } => {
            let mut lines = vec![title.clone()];
            lines.extend(detail.clone());
            if let Some(docs_url) = docs_url {
                lines.push(format!("More help: {docs_url}"));
            }
            lines.push(format!("{source} \u{b7} {code}"));
            lines
        }
        ExtensionErrorNotice::Unexpected {
            title,
            detail,
            log_path,
            ..
        } => {
            let mut lines = vec![title.clone(), detail.clone()];
            if let Some(log_path) = log_path {
                lines.push(format!("Details: {log_path}"));
            }
            lines
        }
    }
}

fn debug_log_entry(failure: &ExtensionError) -> (String, String) {
    let body = match &failure.stack {
        Some(stack) if stack.contains(failure.error.as_str()) => stack.clone(),
        stack => std::iter::once(failure.error.as_str())
            .chain(stack.as_deref())
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let event = if failure.event.is_empty() {
        "no event"
    } else {
        failure.event.as_str()
    };
    let header = format!(
        "extension error in {} ({event}) from {}",
        extension_source_name(&failure.extension_path),
        failure.extension_path
    );
    (header, body)
}

/// senpi `recordExtensionFailure`: the failure's message and stack go to the debug log, never to a screen.
pub fn record_extension_failure(failure: &ExtensionError) {
    let (header, body) = debug_log_entry(failure);
    append_debug_log_entry(&header, &body);
}

/// Record the failure's details in the debug log and return its notice as one line, for diagnostics lists.
pub fn report_extension_failure_line(failure: &ExtensionError) -> String {
    record_extension_failure(failure);
    extension_error_notice_lines(&describe_extension_error(
        failure,
        Some(&display_debug_log_path()),
    ))
    .join(" ")
}

#[cfg(test)]
#[path = "error_notice_tests.rs"]
mod tests;
