//! Port of senpi core/extensions/user-facing-error.ts: the user-facing part of an extension failure,
//! what happened and what the user can do about it (senpi#4990).
//!
//! Hosts render only these fields (never the stack or the raw message) wherever the failure reaches a
//! person. Recognition is structural: any `ExtensionFailure` carrying a `user_facing` value opts in, so
//! an extension does not have to build a `UserFacingError`.

use std::fmt;

use crate::types::{ExtensionError, ExtensionFailure};

const MAX_FIELD_CHARACTERS: usize = 1000;
const MAX_CODE_CHARACTERS: usize = 64;

/// The user-facing part of an extension failure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserFacingErrorInfo {
    /// Stable machine code, e.g. `COMPUTER_LAUNCH_CONTEXT_REQUIRED`: letters, digits, `_`, `.`, `-`.
    pub code: String,
    /// What happened, in one plain sentence without stack frames or internal paths.
    pub message: String,
    /// What the user can do next.
    pub action: Option<String>,
    /// An http(s) page with more help.
    pub docs_url: Option<String>,
}

/// senpi `UserFacingError`: the failure an extension throws when the user can act on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserFacingError {
    pub user_facing: UserFacingErrorInfo,
    message: String,
}

impl UserFacingError {
    pub fn new(info: UserFacingErrorInfo) -> Self {
        let text = match &info.action {
            None => info.message.clone(),
            Some(action) => format!("{} {action}", info.message),
        };
        Self {
            message: format!("{}: {text}", info.code),
            user_facing: info,
        }
    }

    /// The raw error message: `<code>: <message> <action>`.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for UserFacingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UserFacingError {}

impl From<UserFacingError> for ExtensionFailure {
    fn from(error: UserFacingError) -> Self {
        let mut failure = ExtensionFailure::new(error.message);
        failure.user_facing = Some(Box::new(error.user_facing));
        failure
    }
}

/// The `ANSI_SEQUENCES` expression of senpi error-notice.ts: OSC sequences up to BEL, ST, C1 ST or the end of
/// the text, and CSI sequences (7-bit or C1 introducer) that end in a final byte. An unfinished CSI stays.
pub fn strip_ansi_sequences(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        let next = chars.get(index + 1).copied();
        if current == '\u{1b}' && next == Some(']') {
            let mut end = chars.len();
            let mut cursor = index + 2;
            while cursor < chars.len() {
                let terminator = chars[cursor] == '\u{7}'
                    || chars[cursor] == '\u{9c}'
                    || (chars[cursor] == '\u{1b}' && chars.get(cursor + 1) == Some(&'\\'));
                if terminator {
                    end = if chars[cursor] == '\u{1b}' {
                        cursor + 2
                    } else {
                        cursor + 1
                    };
                    break;
                }
                cursor += 1;
            }
            index = end;
            continue;
        }
        if current == '\u{9b}' || (current == '\u{1b}' && next == Some('[')) {
            let mut cursor = index + if current == '\u{9b}' { 1 } else { 2 };
            while cursor < chars.len() && ('0'..='?').contains(&chars[cursor]) {
                cursor += 1;
            }
            while cursor < chars.len() && (' '..='/').contains(&chars[cursor]) {
                cursor += 1;
            }
            if cursor < chars.len() && ('@'..='~').contains(&chars[cursor]) {
                index = cursor + 1;
                continue;
            }
        }
        output.push(current);
        index += 1;
    }
    output
}

/// One display line: terminal sequences and control characters removed, whitespace collapsed, length capped.
fn one_line(value: &str) -> Option<String> {
    let spaced: String = strip_ansi_sequences(value)
        .chars()
        .map(|character| {
            if matches!(character, '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}') {
                ' '
            } else {
                character
            }
        })
        .collect();
    let line = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        None
    } else {
        Some(line.chars().take(MAX_FIELD_CHARACTERS).collect())
    }
}

/// senpi `CODE_PATTERN` = `^[A-Za-z][A-Za-z0-9_.-]{0,63}$`.
fn is_valid_code(code: &str) -> bool {
    let mut characters = code.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && code.chars().count() <= MAX_CODE_CHARACTERS
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
        })
}

/// senpi `/^https?:\/\/\S+$/i`.
fn is_http_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .is_some_and(|rest| !rest.is_empty() && !rest.chars().any(char::is_whitespace))
}

/// Reduce a contract to display-safe fields; a missing or malformed code or message counts as no contract.
pub fn sanitize_user_facing_info(info: &UserFacingErrorInfo) -> Option<UserFacingErrorInfo> {
    let code = one_line(&info.code)?;
    let message = one_line(&info.message)?;
    if !is_valid_code(&code) {
        return None;
    }
    Some(UserFacingErrorInfo {
        code,
        message,
        action: info.action.as_deref().and_then(one_line),
        docs_url: info
            .docs_url
            .as_deref()
            .and_then(one_line)
            .filter(|url| is_http_url(url)),
    })
}

/// senpi `userFacingErrorOf`: the contract a failure carries; anything malformed is an unexpected error.
pub fn user_facing_error_of(failure: &ExtensionFailure) -> Option<UserFacingErrorInfo> {
    failure
        .user_facing
        .as_deref()
        .and_then(sanitize_user_facing_info)
}

/// The `ExtensionError` fields every capture site derives from a failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionFailureFields {
    pub error: String,
    pub stack: Option<String>,
    pub user_facing: Option<UserFacingErrorInfo>,
}

/// senpi `extensionFailureFields`.
pub fn extension_failure_fields(failure: &ExtensionFailure) -> ExtensionFailureFields {
    ExtensionFailureFields {
        error: failure.message.clone(),
        stack: failure.stack.clone(),
        user_facing: user_facing_error_of(failure),
    }
}

impl ExtensionError {
    /// An extension error for `failure`: its message, its stack (for the debug log only) and its user-facing
    /// contract, so every capture site carries the same information (senpi `...extensionFailureFields(err)`).
    pub fn from_failure(
        extension_path: impl Into<String>,
        event: impl Into<String>,
        failure: &ExtensionFailure,
    ) -> Self {
        let fields = extension_failure_fields(failure);
        Self {
            extension_path: extension_path.into(),
            event: event.into(),
            error: fields.error,
            stack: fields.stack,
            user_facing: fields.user_facing,
        }
    }
}
