//! Lexical record-scope state carried across streaming context cuts
//! (senpi `process/identity-scope.ts`, senpi#7528).

use super::identity_text::{decode_string, is_word_char};

const KEPT_RAW: usize = 64;

fn is_kept_name(key: &str) -> bool {
    matches!(key, "kind" | "v" | "secretKey" | "sealedKey")
}

#[derive(Clone, Debug)]
struct Scope {
    human: bool,
    version: bool,
    clean: bool,
}

/// Lexical state of released output, advanced character by character with the same rules the
/// record parser in [`super::identity_text`] applies.
#[derive(Clone, Debug, Default)]
pub struct ScopeState {
    stack: Vec<Scope>,
    quote: Option<char>,
    escaped: bool,
    raw: String,
    overflow: bool,
    field: Option<String>,
    pending_key: Option<String>,
    after_colon: Option<String>,
    version_digit: bool,
    previous: Option<char>,
    doubt: bool,
}

impl ScopeState {
    pub fn feed(&mut self, text: &str) {
        for c in text.chars() {
            self.step(c);
        }
    }

    fn step(&mut self, c: char) {
        if let Some(quote) = self.quote {
            if c == '\n' || c == '\r' {
                self.close_string(c);
                return;
            }
            if self.escaped {
                self.escaped = false;
            } else if c == '\\' {
                self.escaped = true;
            } else if c == quote {
                self.close_string(c);
                return;
            }
            if self.raw.len() < KEPT_RAW {
                self.raw.push(c);
            } else {
                self.overflow = true;
            }
            return;
        }
        if self.version_digit {
            self.version_digit = false;
            if let Some(top) = self.stack.last_mut() {
                top.version = !matches!(c, '0'..='9' | '.' | 'e' | 'E');
            }
        }
        if let Some(field) = self.after_colon.as_deref() {
            if c.is_whitespace() {
                return;
            }
            let field = field.to_owned();
            self.after_colon = None;
            if field == "v"
                && let Some(top) = self.stack.last_mut()
            {
                top.version = false;
                if c == '1' {
                    self.version_digit = true;
                }
            }
            if c == '"' || c == '\'' {
                self.open_string(c, Some(field));
                return;
            }
        }
        if let Some(pending) = self.pending_key.take() {
            if c.is_whitespace() {
                self.pending_key = Some(pending);
                return;
            }
            if c == ':' {
                self.after_colon = Some(pending);
                return;
            }
        }
        if c == '{' {
            let clean = self.doubt && self.stack.is_empty();
            self.stack.push(Scope {
                human: false,
                version: false,
                clean,
            });
        } else if c == '}' {
            let scope = self.stack.pop();
            if self.doubt && scope.is_some_and(|s| s.clean) && self.stack.is_empty() {
                self.doubt = false;
            }
        } else if (c == '"' || c == '\'') && !(c == '\'' && self.previous.is_some_and(is_word_char))
        {
            self.open_string(c, None);
            return;
        }
        self.previous = Some(c);
    }

    fn open_string(&mut self, quote: char, field: Option<String>) {
        self.quote = Some(quote);
        self.field = field;
        self.raw.clear();
        self.overflow = false;
    }

    fn close_string(&mut self, closer: char) {
        let quote = self.quote.unwrap_or('"');
        let value = (!self.overflow).then(|| decode_string(&self.raw, quote));
        if let Some(field) = &self.field {
            if field == "kind"
                && let Some(top) = self.stack.last_mut()
            {
                top.human = value.as_deref() == Some("human");
            }
        } else {
            self.pending_key = Some(value.unwrap_or_else(|| "_".to_owned()));
        }
        self.previous = Some(closer);
        if closer != quote {
            self.doubt = true;
            for scope in &mut self.stack {
                scope.clean = false;
            }
        }
        self.quote = None;
        self.field = None;
    }

    /// Text that leaves the record parser in this state. Only the innermost `depth` objects are
    /// written: a window that closes fewer braces than that cannot reach the outer ones.
    pub fn render(&self, depth: usize) -> String {
        fn name(key: &str) -> &str {
            if is_kept_name(key) { key } else { "_" }
        }
        let keep_from = self.stack.len().saturating_sub(depth);
        let open = &self.stack[keep_from..];
        let mark_first =
            self.doubt && open.len() == self.stack.len() && open.first().is_some_and(|s| s.clean);
        let mut out = String::new();
        if mark_first {
            out.push_str("\"\n");
        }
        for scope in open {
            out.push('{');
            if scope.version {
                out.push_str("\"v\":1,");
            }
            if scope.human {
                out.push_str("\"kind\":\"human\",");
            }
        }
        if self.doubt && !mark_first {
            out.push_str("\"\n");
        }
        if let Some(quote) = self.quote {
            let kept = if self.overflow { "" } else { self.raw.as_str() };
            match &self.field {
                None => {
                    out.push(quote);
                    out.push_str(kept);
                }
                Some(field) => {
                    out.push('"');
                    out.push_str(name(field));
                    out.push_str("\":");
                    out.push(quote);
                    if field == "kind" {
                        out.push_str(kept);
                    }
                }
            }
            if self.escaped && !kept.ends_with('\\') {
                out.push('\\');
            }
        } else if self.version_digit {
            out.push_str("\"v\":1");
        } else if let Some(field) = &self.after_colon {
            out.push('"');
            out.push_str(name(field));
            out.push_str("\":");
        } else if let Some(pending) = &self.pending_key {
            out.push('"');
            out.push_str(name(pending));
            out.push('"');
        } else if self.previous.is_some_and(is_word_char) {
            out.push('_');
        }
        out
    }
}
