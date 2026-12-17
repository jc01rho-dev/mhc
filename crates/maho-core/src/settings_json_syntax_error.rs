//! Port of senpi packages/coding-agent/src/core/settings-json-syntax-error.ts: a settings file that is not
//! valid JSON(C), carrying the 1-based position where parsing stopped so a refusal can name `file:line:column`.

use std::fmt;

/// A settings file that is not valid JSON(C), with the 1-based position where parsing stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsJsonSyntaxError {
    message: String,
    line: usize,
    column: usize,
}

impl SettingsJsonSyntaxError {
    pub fn new(message: impl Into<String>, line: usize, column: usize) -> Self {
        Self {
            message: message.into(),
            line,
            column,
        }
    }

    pub fn line(&self) -> usize {
        self.line
    }

    pub fn column(&self) -> usize {
        self.column
    }

    /// The message alone, without the position: diagnostics that name the path and position
    /// separately print this, as senpi prints `error.message`.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SettingsJsonSyntaxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} (line {}, column {})",
            self.message, self.line, self.column
        )
    }
}

impl std::error::Error for SettingsJsonSyntaxError {}

/// Build the error for `text` stopping at `offset`; `text` must keep the source's line breaks.
pub fn settings_syntax_error_at(
    text: &str,
    offset: usize,
    message: impl Into<String>,
) -> SettingsJsonSyntaxError {
    let mut line = 1;
    let mut column = 1;
    // A CRLF pair is one line break, as the file shows it. Counting by char keeps a byte offset
    // that falls inside a multi-byte character from panicking: it counts the characters before it.
    let end = offset.min(text.len());
    let mut chars = text
        .char_indices()
        .take_while(|(index, _)| *index < end)
        .map(|(_, character)| character)
        .peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                line += 1;
                column = 1;
            }
            '\n' => {
                line += 1;
                column = 1;
            }
            _ => column += 1,
        }
    }
    SettingsJsonSyntaxError::new(message, line, column)
}

/// The positioned error for a `serde_json` failure: its line and column, and its message without
/// serde's own trailing ` at line N column M` so the position is named once.
pub fn from_serde_json(error: &serde_json::Error) -> SettingsJsonSyntaxError {
    let message = error.to_string();
    let message = match message.rfind(" at line ") {
        Some(index) => message[..index].to_owned(),
        None => message,
    };
    // serde reports column 0 when it stopped at the end of a line (end of input); the file shows the
    // position just past the last character, which is column 1 there.
    SettingsJsonSyntaxError::new(message, error.line(), error.column().max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_lines_and_columns_of_the_offset() {
        let text = "{\n  \"a\":\n}";
        let error = settings_syntax_error_at(text, 9, "boom");
        assert_eq!((error.line(), error.column()), (3, 1));
        assert_eq!(error.to_string(), "boom (line 3, column 1)");
        assert_eq!(error.message(), "boom");
    }

    #[test]
    fn crlf_breaks_count_once() {
        let error = settings_syntax_error_at("{\r\n  \"a\":\r\n}", 8, "boom");
        assert_eq!((error.line(), error.column()), (2, 6));
    }

    #[test]
    fn an_offset_inside_a_multibyte_character_counts_whole_characters() {
        // "é" is two bytes: offset 1 falls inside it.
        let error = settings_syntax_error_at("é", 1, "boom");
        assert_eq!((error.line(), error.column()), (1, 2));
    }
}
