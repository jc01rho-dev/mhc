//! Port of senpi packages/ai/src/utils/json-parse.ts, including the `partial-json` 0.1.7
//! parser it calls (with its default `Allow.ALL`).

use std::mem;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

fn is_valid_json_escape(c: char) -> bool {
    matches!(c, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't')
}

fn escape_control_character(c: char) -> String {
    match c {
        '\u{8}' => "\\b".into(),
        '\u{c}' => "\\f".into(),
        '\n' => "\\n".into(),
        '\r' => "\\r".into(),
        '\t' => "\\t".into(),
        other => format!("\\u{:04x}", other as u32),
    }
}

/// Escapes raw control characters and invalid backslashes inside JSON strings.
pub fn repair_json(json: &str) -> String {
    let chars: Vec<char> = json.chars().collect();
    let mut repaired = String::with_capacity(json.len());
    let mut in_string = false;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if !in_string {
            repaired.push(c);
            in_string = c == '"';
        } else if c == '"' {
            repaired.push(c);
            in_string = false;
        } else if c == '\\' {
            match chars.get(index + 1).copied() {
                None => repaired.push_str("\\\\"),
                Some('u')
                    if chars.len() >= index + 6
                        && chars[index + 2..index + 6]
                            .iter()
                            .all(char::is_ascii_hexdigit) =>
                {
                    repaired.push_str("\\u");
                    repaired.extend(&chars[index + 2..index + 6]);
                    index += 5;
                }
                Some(next) if is_valid_json_escape(next) => {
                    repaired.push('\\');
                    repaired.push(next);
                    index += 1;
                }
                Some(_) => repaired.push_str("\\\\"),
            }
        } else if (c as u32) <= 0x1f {
            repaired.push_str(&escape_control_character(c));
        } else {
            repaired.push(c);
        }
        index += 1;
    }
    repaired
}

pub fn parse_json_with_repair<T: DeserializeOwned>(json: &str) -> Result<T, serde_json::Error> {
    match serde_json::from_str(json) {
        Ok(value) => Ok(value),
        Err(error) => {
            let repaired = repair_json(json);
            if repaired != json {
                serde_json::from_str(&repaired)
            } else {
                Err(error)
            }
        }
    }
}

/// Buffers up to this many bytes are re-parsed on every streamed delta.
const STREAMING_REPARSE_EAGER_LEN: usize = 8192;

/// Whether a streamed argument buffer of `total_len` bytes should be re-parsed now, given the
/// length at the last parse. Small buffers re-parse every delta; large ones only after 1/8 growth,
/// which keeps total parse work linear in the final size.
pub fn should_reparse_streaming_json(total_len: usize, last_parsed_len: usize) -> bool {
    total_len <= STREAMING_REPARSE_EAGER_LEN
        || total_len.saturating_sub(last_parsed_len) >= total_len / 8
}

/// True when `json` ends inside a string or leaves more `{`/`[` open than it closes outside
/// strings. No complete JSON text does either, and `repair_json` rewrites only string contents
/// while keeping the same string boundaries, so `serde_json` fails for the text and for its repair
/// alike.
fn ends_incomplete(json: &str) -> Result<bool, PartialJsonError> {
    let bytes = json.as_bytes();
    let mut depth = 0_usize;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => match closing_quote(bytes, index) {
                Some(end) => index = end,
                None => return Ok(true),
            },
            b'{' | b'[' if depth == MAX_DEPTH => return Err(PartialJsonError::DepthExceeded),
            b'{' | b'[' => depth += 1,
            // Stray closers in a malformed prefix cannot buy extra nesting later.
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        index += 1;
    }
    Ok(depth > 0)
}

/// The quote that closes the string opened at `open`, if any. A quote after an odd run of
/// backslashes is escaped.
fn closing_quote(bytes: &[u8], open: usize) -> Option<usize> {
    let mut from = open + 1;
    while let Some(offset) = bytes[from..].iter().position(|&byte| byte == b'"') {
        let quote = from + offset;
        let backslashes = bytes[..quote]
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\\')
            .count();
        if backslashes.is_multiple_of(2) {
            return Some(quote);
        }
        from = quote + 1;
    }
    None
}

fn parse_streaming_checked(raw: &str) -> Result<Value, PartialJsonError> {
    if crate::utils::js::trim(raw).is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    if !ends_incomplete(raw)?
        && let Ok(value) = parse_json_with_repair(raw)
    {
        return Ok(value);
    }
    // Repair changes string contents, not structural depth.
    let partial = match partial_parse_scanned(raw) {
        Err(PartialJsonError::Partial(_) | PartialJsonError::Malformed(_)) => {
            partial_parse_scanned(&repair_json(raw))
        }
        result => result,
    };
    match partial {
        Ok(Value::Null) => Ok(Value::Object(Map::new())),
        result => result,
    }
}

/// Parses possibly incomplete streamed tool-call JSON; anything unparseable yields `{}`.
pub fn parse_streaming_json(partial_json: Option<&str>) -> Value {
    parse_streaming_checked(partial_json.unwrap_or_default())
        .unwrap_or_else(|_| Value::Object(Map::new()))
}

/// Finalize only the selected raw stream, never a discarded prefix of a structured result.
pub fn finalize_tool_arguments(call: &mut crate::types::ToolCall, raw: &str) {
    match parse_streaming_checked(raw) {
        Ok(Value::Object(arguments)) => call.arguments = arguments,
        Err(PartialJsonError::DepthExceeded) => {
            call.arguments.clear();
            call.incomplete = Some(true);
            call.error_message.get_or_insert_with(|| {
                format!("Tool arguments exceed JSON nesting limit of {MAX_DEPTH}")
            });
        }
        Ok(_) | Err(PartialJsonError::Partial(_) | PartialJsonError::Malformed(_)) => {
            call.arguments.clear()
        }
    }
}

/// What the innermost open container accepts next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    KeyOrClose,
    Key,
    Colon,
    MemberValue,
    AfterMember,
    ItemOrClose,
    Item,
    AfterItem,
}

/// An open container. `key` is the object member being read; while a child container is open it
/// names that child.
#[derive(Debug, Clone)]
struct Frame {
    phase: Phase,
    key: String,
    // With preserve_order, only a duplicate member can occupy a non-tail slot.
    child_slot: Option<usize>,
}

#[derive(Debug, Clone)]
enum Escape {
    None,
    Slash,
    /// The hex digits read so far.
    Unicode(String),
}

#[derive(Debug, Clone)]
struct StringToken {
    for_key: bool,
    value: String,
    escape: Escape,
    /// A `\uD800`-`\uDBFF` escape waiting for its low half.
    high_surrogate: Option<u16>,
}

impl StringToken {
    fn new(for_key: bool) -> Self {
        Self {
            for_key,
            value: String::new(),
            escape: Escape::None,
            high_surrogate: None,
        }
    }

    /// `None` when `text` would leave a lone surrogate behind, which a Rust string cannot hold.
    fn push_str(&mut self, text: &str) -> Option<()> {
        if !text.is_empty() {
            if self.high_surrogate.is_some() {
                return None;
            }
            self.value.push_str(text);
        }
        Some(())
    }

    /// Appends one `\uXXXX` code unit; `None` for a lone surrogate.
    fn push_unit(&mut self, unit: u16) -> Option<()> {
        let decoded = match self.high_surrogate.take() {
            Some(high) => char::decode_utf16([high, unit]).next()?.ok()?,
            None if (0xd800..=0xdbff).contains(&unit) => {
                self.high_surrogate = Some(unit);
                return Some(());
            }
            None => char::from_u32(u32::from(unit))?,
        };
        self.value.push(decoded);
        Some(())
    }
}

#[derive(Debug, Clone)]
enum ActiveToken {
    String(StringToken),
    Primitive(PrimitiveToken),
}

/// Work done by a [`StreamingJsonAccumulator`], counted in UTF-8 bytes like `raw().len()`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamingJsonStats {
    pub scanned_chars: usize,
    /// Additional bytes decoded by serde for primitive previews and completed tokens.
    pub primitive_chars: usize,
    /// Object key bytes copied into the result tree.
    pub key_chars: usize,
    pub fallback_calls: usize,
    pub fallback_chars: usize,
}

// Keep small previews exact; beyond this fixed window, double the work threshold.
fn next_preview(len: usize) -> usize {
    if len < 64 {
        len + 1
    } else {
        len.saturating_mul(2)
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum PrimitivePhase {
    #[default]
    Start,
    Literal(&'static str),
    Minus,
    Zero,
    Integer,
    Point,
    Fraction,
    Exponent,
    ExponentSign,
    ExponentDigits,
}

#[derive(Debug, Clone, Default)]
struct PrimitiveToken {
    raw: String,
    phase: PrimitivePhase,
    preview_at: usize,
}

impl PrimitiveToken {
    fn push(&mut self, byte: u8) -> Option<()> {
        use PrimitivePhase::*;
        self.phase = match (self.phase, byte) {
            (Start, b't') => Literal("true"),
            (Start, b'f') => Literal("false"),
            (Start, b'n') => Literal("null"),
            (Literal(word), b) if word.as_bytes().get(self.raw.len()) == Some(&b) => Literal(word),
            (Start, b'-') => Minus,
            (Start | Minus, b'0') => Zero,
            (Start | Minus, b'1'..=b'9') | (Integer, b'0'..=b'9') => Integer,
            (Zero | Integer, b'.') => Point,
            (Point | Fraction, b'0'..=b'9') => Fraction,
            (Zero | Integer | Fraction, b'e' | b'E') => Exponent,
            (Exponent, b'+' | b'-') => ExponentSign,
            (Exponent | ExponentSign | ExponentDigits, b'0'..=b'9') => ExponentDigits,
            _ => return None,
        };
        self.raw.push(char::from(byte));
        Some(())
    }

    fn preview(&mut self, stats: &mut StreamingJsonStats) -> Option<Value> {
        use PrimitivePhase::*;
        self.preview_at = next_preview(self.raw.len());
        let text = match self.phase {
            Start | Minus | Point => return None,
            Literal(word) => word,
            Exponent => &self.raw[..self.raw.len() - 1],
            ExponentSign => &self.raw[..self.raw.len() - 2],
            Zero | Integer | Fraction | ExponentDigits => self.raw.as_str(),
        };
        stats.primitive_chars += text.len();
        serde_json::from_str(text).ok()
    }
}

/// The container of the innermost frame, reached through the open child of each of its
/// `ancestors`.
fn open_container<'a>(root: &'a mut Value, ancestors: &[Frame]) -> Option<&'a mut Value> {
    let mut container = root;
    for frame in ancestors {
        container = match container {
            Value::Object(object) => match frame.child_slot {
                Some(slot) => object.values_mut().nth(slot)?,
                None => object.values_mut().next_back()?,
            },
            Value::Array(items) => items.last_mut()?,
            _ => return None,
        };
    }
    Some(container)
}

/// Incrementally parses streamed JSON tool-call arguments, scanning each incoming byte once
/// instead of reparsing the accumulated prefix.
///
/// Handles general JSON: multiple keys, nested containers, every string escape (also when split
/// across deltas), raw control characters, numbers, booleans and `null`. Only malformed syntax
/// and lone surrogate escapes fall back to [`parse_streaming_json`] over the whole buffer.
///
/// senpi publishes a new snapshot per delta that shares its finished children. A [`Value`] cannot
/// share them, so the tree is updated in place and lent out; clone it to keep a snapshot.
#[derive(Debug, Clone)]
pub struct StreamingJsonAccumulator {
    raw: String,
    value: Value,
    stack: Vec<Frame>,
    token: Option<ActiveToken>,
    /// Whether `value` holds the active token's partial value.
    leaf_shown: bool,
    /// The earlier value of a duplicate key that the last placed member replaced.
    displaced: Option<Value>,
    done: bool,
    fallback_at: Option<usize>,
    stats: StreamingJsonStats,
}

impl Default for StreamingJsonAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingJsonAccumulator {
    pub fn new() -> Self {
        Self {
            raw: String::new(),
            value: Value::Object(Map::new()),
            stack: Vec::new(),
            token: None,
            leaf_shown: false,
            displaced: None,
            done: false,
            fallback_at: None,
            stats: StreamingJsonStats::default(),
        }
    }

    /// All text received since the last [`replace`](Self::replace).
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// The latest preview from [`Self::append`]; `{}` before any input.
    pub fn value(&self) -> &Value {
        &self.value
    }

    pub fn stats(&self) -> StreamingJsonStats {
        self.stats
    }

    /// Returns a preview. Long unfinished numbers and malformed streams refresh geometrically;
    /// finalize tool arguments from `raw()` rather than from this snapshot.
    pub fn append(&mut self, delta: &str) -> &Value {
        if !delta.is_empty() {
            self.raw.push_str(delta);
            let reparse = match self.fallback_at {
                Some(at) => self.raw.len() >= at,
                None => self.consume(delta).is_none(),
            };
            if reparse {
                self.run_fallback();
            }
        }
        &self.value
    }

    /// Discards everything received so far and starts over from `raw`.
    pub fn replace(&mut self, raw: &str) -> &Value {
        *self = Self::new();
        self.append(raw)
    }

    fn run_fallback(&mut self) {
        self.fallback_at = Some(next_preview(self.raw.len()));
        self.stats.fallback_calls += 1;
        self.stats.fallback_chars += self.raw.len();
        self.stats.scanned_chars += self.raw.len();
        self.value = parse_streaming_json(Some(&self.raw));
    }

    /// `None`, here and in the methods below, means the input needs the fallback parser.
    fn consume(&mut self, delta: &str) -> Option<()> {
        if self.leaf_shown && matches!(self.token, Some(ActiveToken::String(_))) {
            let Value::String(text) = self.shown_leaf()?.take() else {
                return None;
            };
            if let Some(ActiveToken::String(token)) = &mut self.token {
                token.value = text;
            }
        }
        let mut rest = delta;
        while !rest.is_empty() {
            let used = self.step(rest)?;
            self.stats.scanned_chars += used;
            rest = &rest[used..];
        }
        self.publish_leaf()
    }

    /// Advances by one token part and returns how many bytes of `rest` it used.
    fn step(&mut self, rest: &str) -> Option<usize> {
        match self.token.take() {
            Some(ActiveToken::String(token)) => self.step_string(token, rest),
            Some(ActiveToken::Primitive(token)) => self.step_primitive(token, rest),
            None => self.step_structure(*rest.as_bytes().first()?),
        }
    }

    fn step_string(&mut self, mut token: StringToken, rest: &str) -> Option<usize> {
        let used = match mem::replace(&mut token.escape, Escape::None) {
            Escape::None => {
                let run = rest.find(['"', '\\']).unwrap_or(rest.len());
                token.push_str(&rest[..run])?;
                match rest.as_bytes().get(run) {
                    None => run,
                    Some(b'\\') => {
                        token.escape = Escape::Slash;
                        run + 1
                    }
                    Some(_) => {
                        self.finish_string(token)?;
                        return Some(run + 1);
                    }
                }
            }
            Escape::Slash => {
                let c = rest.chars().next()?;
                match c {
                    'u' => token.escape = Escape::Unicode(String::new()),
                    '"' => token.push_str("\"")?,
                    '\\' => token.push_str("\\")?,
                    '/' => token.push_str("/")?,
                    'b' => token.push_str("\u{8}")?,
                    'f' => token.push_str("\u{c}")?,
                    'n' => token.push_str("\n")?,
                    'r' => token.push_str("\r")?,
                    't' => token.push_str("\t")?,
                    other => token.push_str(&format!("\\{other}"))?,
                }
                c.len_utf8()
            }
            Escape::Unicode(mut hex) => {
                let c = rest.chars().next()?;
                if c.is_ascii_hexdigit() {
                    hex.push(c);
                    if hex.len() == 4 {
                        token.push_unit(u16::from_str_radix(&hex, 16).ok()?)?;
                    } else {
                        token.escape = Escape::Unicode(hex);
                    }
                    1
                } else {
                    // Not a unicode escape: keep it as text, like `repair_json`, and read `c` again.
                    token.push_str(&format!("\\u{hex}"))?;
                    0
                }
            }
        };
        self.token = Some(ActiveToken::String(token));
        Some(used)
    }

    fn finish_string(&mut self, token: StringToken) -> Option<()> {
        if token.high_surrogate.is_some() {
            return None;
        }
        if token.for_key {
            let top = self.stack.last_mut()?;
            top.key = token.value;
            top.phase = Phase::Colon;
            return Some(());
        }
        self.attach_completed(Value::String(token.value))
    }

    fn step_primitive(&mut self, mut token: PrimitiveToken, rest: &str) -> Option<usize> {
        for (index, byte) in rest.bytes().enumerate() {
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b',' | b'}' | b']') {
                self.stats.primitive_chars += token.raw.len();
                self.attach_completed(serde_json::from_str(&token.raw).ok()?)?;
                return Some(index);
            }
            token.push(byte)?;
        }
        self.token = Some(ActiveToken::Primitive(token));
        Some(rest.len())
    }

    fn step_structure(&mut self, byte: u8) -> Option<usize> {
        if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
            return Some(1);
        }
        if self.done {
            return None;
        }
        let Some(top) = self.stack.last_mut() else {
            return self.start_value(byte);
        };
        match (top.phase, byte) {
            (Phase::KeyOrClose | Phase::AfterMember, b'}')
            | (Phase::ItemOrClose | Phase::AfterItem, b']') => {
                self.stack.pop();
                self.done = self.stack.is_empty();
            }
            (Phase::KeyOrClose | Phase::Key, b'"') => {
                self.token = Some(ActiveToken::String(StringToken::new(true)));
            }
            (Phase::Colon, b':') => top.phase = Phase::MemberValue,
            (Phase::AfterMember, b',') => top.phase = Phase::Key,
            (Phase::AfterItem, b',') => top.phase = Phase::Item,
            (Phase::MemberValue | Phase::ItemOrClose | Phase::Item, _) => {
                return self.start_value(byte);
            }
            _ => return None,
        }
        Some(1)
    }

    fn start_value(&mut self, byte: u8) -> Option<usize> {
        match byte {
            b'"' => self.token = Some(ActiveToken::String(StringToken::new(false))),
            b'{' => self.open(Value::Object(Map::new()), Phase::KeyOrClose)?,
            b'[' => self.open(Value::Array(Vec::new()), Phase::ItemOrClose)?,
            b't' | b'f' | b'n' | b'-' | b'0'..=b'9' => {
                self.token = Some(ActiveToken::Primitive(PrimitiveToken::default()));
                return Some(0);
            }
            _ => return None,
        }
        Some(1)
    }

    fn open(&mut self, container: Value, phase: Phase) -> Option<()> {
        if self.stack.len() >= MAX_DEPTH {
            return None;
        }
        self.attach(container)?;
        self.stack.push(Frame {
            phase,
            key: String::new(),
            child_slot: None,
        });
        Some(())
    }

    fn attach_completed(&mut self, value: Value) -> Option<()> {
        self.attach(value)?;
        self.done = self.stack.is_empty();
        Some(())
    }

    fn attach(&mut self, value: Value) -> Option<()> {
        let opening = value.is_object() || value.is_array();
        self.place(value)?;
        self.leaf_shown = false;
        // While a child is open its parent does not change. Resolve a duplicate's
        // insertion position once, not by hashing the parent key for every child.
        if opening && let Some((top, ancestors)) = self.stack.split_last_mut() {
            top.child_slot = if self.displaced.is_some() {
                let object = open_container(&mut self.value, ancestors)?.as_object()?;
                Some(object.keys().position(|key| key == &top.key)?)
            } else {
                None
            };
            top.key.clear();
        }
        self.displaced = None;
        if let Some(top) = self.stack.last_mut() {
            top.phase = if top.phase == Phase::MemberValue {
                Phase::AfterMember
            } else {
                Phase::AfterItem
            };
        }
        Some(())
    }

    fn shown_leaf(&mut self) -> Option<&mut Value> {
        let Some((top, ancestors)) = self.stack.split_last() else {
            return Some(&mut self.value);
        };
        match open_container(&mut self.value, ancestors)? {
            // With preserve_order a fresh key is always last; duplicates keep their old slot.
            Value::Object(object) => {
                if self.displaced.is_none() {
                    object.values_mut().next_back()
                } else {
                    object.get_mut(&top.key)
                }
            }
            Value::Array(items) => items.last_mut(),
            _ => None,
        }
    }

    /// Writes `value` where the innermost container expects its next value.
    fn place(&mut self, value: Value) -> Option<()> {
        if self.leaf_shown {
            *self.shown_leaf()? = value;
            return Some(());
        }
        let Some((top, ancestors)) = self.stack.split_last() else {
            self.value = value;
            return Some(());
        };
        match open_container(&mut self.value, ancestors)? {
            Value::Object(object) => {
                self.stats.key_chars += top.key.len();
                self.displaced = object.insert(top.key.clone(), value);
            }
            Value::Array(items) => items.push(value),
            _ => return None,
        }
        Some(())
    }

    /// Shows the active token's partial value in `value` until the next delta. String text is
    /// moved, not copied, so a long string costs nothing extra per delta.
    fn publish_leaf(&mut self) -> Option<()> {
        let leaf = match &mut self.token {
            Some(ActiveToken::String(token)) if !token.for_key => {
                Some(Value::String(mem::take(&mut token.value)))
            }
            Some(ActiveToken::Primitive(token)) => {
                if token.raw.len() < token.preview_at {
                    return Some(());
                }
                token.preview(&mut self.stats)
            }
            _ => None,
        };
        if let Some(leaf) = leaf {
            self.place(leaf)?;
            self.leaf_shown = true;
        } else if self.leaf_shown {
            // A dangling decimal point hides the current number, restoring any duplicate.
            if let Some(earlier) = self.displaced.take() {
                let (top, ancestors) = self.stack.split_last()?;
                *open_container(&mut self.value, ancestors)?.get_mut(top.key.as_str())? = earlier;
            } else if let Some((top, ancestors)) = self.stack.split_last() {
                match open_container(&mut self.value, ancestors)? {
                    Value::Object(object) => {
                        object.remove(&top.key)?;
                    }
                    Value::Array(items) => {
                        items.pop()?;
                    }
                    _ => return None,
                }
            } else {
                self.value = Value::Object(Map::new());
            }
            self.leaf_shown = false;
        }
        Some(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartialJsonError {
    Partial(String),
    Malformed(String),
    DepthExceeded,
}

/// `partial-json` `parse(text)` with `Allow.ALL`. JS-only values (`NaN`, `Infinity`) become
/// `null`, which is what they serialize to.
pub fn partial_parse(json: &str) -> Result<Value, PartialJsonError> {
    ends_incomplete(json)?;
    partial_parse_scanned(json)
}

fn partial_parse_scanned(json: &str) -> Result<Value, PartialJsonError> {
    let trimmed = crate::utils::js::trim(json);
    if trimmed.is_empty() {
        return Err(PartialJsonError::Malformed(format!("{json} is empty")));
    }
    let mut parser = PartialParser {
        s: trimmed.chars().collect(),
        index: 0,
        depth: 0,
    };
    parser.parse_any()
}

/// `serde_json` refuses deeper documents, so a complete one never parses past this either; the limit
/// keeps a run of opening brackets from exhausting the stack.
const MAX_DEPTH: usize = 128;

struct PartialParser {
    s: Vec<char>,
    index: usize,
    depth: usize,
}

impl PartialParser {
    fn len(&self) -> usize {
        self.s.len()
    }

    fn at(&self, index: usize) -> Option<char> {
        self.s.get(index).copied()
    }

    /// JS `substring(a, b)`: clamped and swapped.
    fn substring(&self, a: isize, b: isize) -> String {
        let clamp = |v: isize| v.clamp(0, self.len() as isize) as usize;
        let (a, b) = (clamp(a), clamp(b));
        let (a, b) = if a > b { (b, a) } else { (a, b) };
        self.s[a..b].iter().collect()
    }

    fn last_index_of(&self, c: char) -> isize {
        self.s
            .iter()
            .rposition(|&x| x == c)
            .map_or(-1, |i| i as isize)
    }

    fn partial(&self, message: &str) -> PartialJsonError {
        PartialJsonError::Partial(format!("{message} at position {}", self.index))
    }

    fn malformed(&self, message: &str) -> PartialJsonError {
        PartialJsonError::Malformed(format!("{message} at position {}", self.index))
    }

    fn json(&self, text: &str) -> Result<Value, String> {
        serde_json::from_str(text).map_err(|e| e.to_string())
    }

    fn literal(&mut self, word: &str) -> bool {
        let word_len = word.chars().count();
        let remaining = self.len() - self.index;
        let full = self.substring(self.index as isize, (self.index + word_len) as isize) == word;
        let min_remaining = if word == "-Infinity" { 2 } else { 0 };
        if full
            || (remaining < word_len
                && remaining >= min_remaining
                && word.starts_with(
                    self.substring(self.index as isize, self.len() as isize)
                        .as_str(),
                ))
        {
            self.index += word_len;
            return true;
        }
        false
    }

    fn parse_any(&mut self) -> Result<Value, PartialJsonError> {
        self.skip_blank();
        match self.at(self.index) {
            None => Err(self.partial("Unexpected end of input")),
            Some('"') => self.parse_str(),
            Some('{' | '[') if self.depth >= MAX_DEPTH => Err(PartialJsonError::DepthExceeded),
            Some(open @ ('{' | '[')) => {
                self.depth += 1;
                let container = if open == '{' {
                    self.parse_obj()
                } else {
                    self.parse_arr()
                };
                self.depth -= 1;
                container
            }
            Some(_) => {
                if self.literal("null") {
                    return Ok(Value::Null);
                }
                if self.literal("true") {
                    return Ok(Value::Bool(true));
                }
                if self.literal("false") {
                    return Ok(Value::Bool(false));
                }
                if self.literal("Infinity") || self.literal("-Infinity") || self.literal("NaN") {
                    return Ok(Value::Null);
                }
                self.parse_num()
            }
        }
    }

    fn parse_str(&mut self) -> Result<Value, PartialJsonError> {
        let start = self.index;
        let mut escape = false;
        self.index += 1;
        while self.index < self.len()
            && (self.s[self.index] != '"' || (escape && self.s[self.index - 1] == '\\'))
        {
            escape = if self.s[self.index] == '\\' {
                !escape
            } else {
                false
            };
            self.index += 1;
        }
        let escape_offset = isize::from(escape);
        if self.at(self.index) == Some('"') {
            self.index += 1;
            let text = self.substring(start as isize, self.index as isize - escape_offset);
            return self.json(&text).map_err(|e| self.malformed(&e));
        }
        let text = self.substring(start as isize, self.index as isize - escape_offset) + "\"";
        match self.json(&text) {
            Ok(value) => Ok(value),
            Err(_) => {
                let text = self.substring(start as isize, self.last_index_of('\\')) + "\"";
                self.json(&text).map_err(|e| self.malformed(&e))
            }
        }
    }

    fn parse_obj(&mut self) -> Result<Value, PartialJsonError> {
        self.index += 1;
        self.skip_blank();
        let mut object = Map::new();
        while self.at(self.index) != Some('}') {
            self.skip_blank();
            if self.index >= self.len() {
                return Ok(Value::Object(object));
            }
            let Ok(key) = self.parse_str() else {
                return Ok(Value::Object(object));
            };
            let key = match key {
                Value::String(key) => key,
                other => other.to_string(),
            };
            self.skip_blank();
            self.index += 1;
            match self.parse_any() {
                Ok(value) => {
                    object.insert(key, value);
                }
                Err(PartialJsonError::DepthExceeded) => {
                    return Err(PartialJsonError::DepthExceeded);
                }
                Err(_) => return Ok(Value::Object(object)),
            }
            self.skip_blank();
            if self.at(self.index) == Some(',') {
                self.index += 1;
            }
        }
        self.index += 1;
        Ok(Value::Object(object))
    }

    fn parse_arr(&mut self) -> Result<Value, PartialJsonError> {
        self.index += 1;
        let mut array = Vec::new();
        while self.at(self.index) != Some(']') {
            match self.parse_any() {
                Ok(value) => array.push(value),
                Err(PartialJsonError::DepthExceeded) => {
                    return Err(PartialJsonError::DepthExceeded);
                }
                Err(_) => return Ok(Value::Array(array)),
            }
            self.skip_blank();
            if self.at(self.index) == Some(',') {
                self.index += 1;
            }
        }
        self.index += 1;
        Ok(Value::Array(array))
    }

    fn parse_num(&mut self) -> Result<Value, PartialJsonError> {
        if self.index == 0 {
            let whole: String = self.s.iter().collect();
            if whole == "-" {
                return Err(self.malformed("Not sure what '-' is"));
            }
            return match self.json(&whole) {
                Ok(value) => Ok(value),
                Err(error) => {
                    let head = self.substring(0, self.last_index_of('e'));
                    self.json(&head).map_err(|_| self.malformed(&error))
                }
            };
        }
        let start = self.index;
        if self.at(self.index) == Some('-') {
            self.index += 1;
        }
        while self.at(self.index).is_some_and(|c| !",]}".contains(c)) {
            self.index += 1;
        }
        let text = self.substring(start as isize, self.index as isize);
        match self.json(&text) {
            Ok(value) => Ok(value),
            Err(_) if text == "-" => Err(self.partial("Not sure what '-' is")),
            Err(_) => {
                let head = self.substring(start as isize, self.last_index_of('e'));
                self.json(&head).map_err(|e| self.malformed(&e))
            }
        }
    }

    fn skip_blank(&mut self) {
        while self
            .at(self.index)
            .is_some_and(|c| matches!(c, ' ' | '\n' | '\r' | '\t'))
        {
            self.index += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn endless_nesting_stops_at_the_depth_limit() {
        fn depth(mut value: &Value) -> usize {
            let mut depth = 0;
            while let Value::Array(items) = value {
                depth += 1;
                let Some(first) = items.first() else { break };
                value = first;
            }
            depth
        }
        let open = "[".repeat(MAX_DEPTH);
        assert_eq!(depth(&parse_streaming_json(Some(&open))), MAX_DEPTH);
        let mut accumulator = StreamingJsonAccumulator::new();
        assert_eq!(depth(accumulator.append(&open)), MAX_DEPTH);

        let excess = "[".repeat(200_000);
        assert_eq!(partial_parse(&excess), Err(PartialJsonError::DepthExceeded));
        assert_eq!(parse_streaming_json(Some(&excess)), json!({}));
        assert_eq!(*accumulator.replace(&excess), json!({}));
    }

    #[test]
    fn depth_errors_survive_malformed_prefixes_and_nested_partial_recovery() {
        let raw = format!(
            r#"{{"items":{}0{},"dryRun":true}}"#,
            "[".repeat(160),
            "]".repeat(160)
        );
        assert_eq!(
            partial_parse_scanned(&raw),
            Err(PartialJsonError::DepthExceeded)
        );
        for prefix in [
            String::new(),
            "]}".repeat(160),
            r#"{"broken":?,"next":"#.to_owned(),
        ] {
            let mut call = crate::types::ToolCall::default();
            call.arguments.insert("stale".into(), json!(true));
            finalize_tool_arguments(&mut call, &format!("{prefix}{raw}"));
            assert!(call.arguments.is_empty());
            assert_eq!(call.incomplete, Some(true));
            assert!(call.error_message.is_some());
        }
    }

    #[test]
    fn finalization_ignores_quoted_brackets_and_preserves_unrelated_flags() {
        let expected = json!({"text": format!("\\\"{}\\", "[{".repeat(160)), "dryRun": true});
        let mut call = crate::types::ToolCall::default();
        finalize_tool_arguments(&mut call, &expected.to_string());
        assert_eq!(Value::Object(call.arguments.clone()), expected);
        assert_eq!(
            (call.incomplete, call.error_message.as_deref()),
            (None, None)
        );
        call.incomplete = Some(true);
        call.error_message = Some("provider".into());
        finalize_tool_arguments(&mut call, r#"{"u":"cut\u12"#);
        assert_eq!(call.arguments.get("u"), Some(&json!("cut")));
        assert_eq!(
            (call.incomplete, call.error_message.as_deref()),
            (Some(true), Some("provider"))
        );
        finalize_tool_arguments(&mut call, "[1]");
        assert!(call.arguments.is_empty());
    }

    #[test]
    fn responses_rejects_excessive_stream_depth_unless_final_arguments_supersede_it() {
        use crate::api::openai_responses_shared::process_responses_events;
        use crate::types::{AssistantMessage, AssistantMessageEvent, Model, Usage};
        use crate::utils::event_stream::AssistantMessageEventStream;

        let model: Model = serde_json::from_value(json!({
            "id":"test", "name":"test", "api":"openai-responses", "provider":"custom",
            "baseUrl":"", "reasoning":true, "input":["text"],
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
            "contextWindow":1000, "maxTokens":100
        }))
        .expect("model");
        let raw = format!(
            r#"{{"items":{}0{},"dryRun":true}}"#,
            "[".repeat(160),
            "]".repeat(160)
        );
        for final_args in ["", r#"{"dryRun":true}"#] {
            let mut output: AssistantMessage = serde_json::from_value(json!({
                "content":[],"api":model.api,"provider":model.provider,"model":model.id,
                "usage":Usage::default(),"stopReason":"pending","timestamp":0
            }))
            .expect("output");
            let stream = AssistantMessageEventStream::assistant();
            let mut item = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"edit","arguments":""});
            let added = json!({"type":"response.output_item.added","output_index":0,"item":item});
            item["arguments"] = json!(final_args);
            let events = [
                added,
                json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":raw}),
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
                json!({"type":"response.completed","response":{"id":"resp_1","status":"completed"}}),
            ];
            process_responses_events(events, &mut output, &stream, &model, &Default::default())
                .expect("stream");
            let call = stream
                .queue()
                .into_iter()
                .find_map(|event| match event {
                    AssistantMessageEvent::ToolcallEnd { tool_call, .. } => Some(tool_call),
                    _ => None,
                })
                .expect("tool call end");
            if final_args.is_empty() {
                assert!(call.arguments.is_empty());
                assert_eq!(call.incomplete, Some(true));
                assert!(call.error_message.is_some());
            } else {
                assert_eq!(Value::Object(call.arguments), json!({"dryRun": true}));
                assert_ne!(call.incomplete, Some(true));
                assert!(call.error_message.is_none());
            }
        }
    }

    #[test]
    fn repairs_control_characters_and_bad_escapes() {
        assert_eq!(
            repair_json("{\"a\":\"x\ny\\q\\u00e9\"}"),
            "{\"a\":\"x\\ny\\\\q\\u00e9\"}"
        );
        let value: Value = parse_json_with_repair("{\"path\":\"C:\\dir\ttab\"}").expect("repaired");
        assert_eq!(value, json!({"path": "C:\\dir\ttab"}));
        assert!(parse_json_with_repair::<Value>("{").is_err());
    }

    #[test]
    fn repair_json_escapes_backslash_before_non_hex_u() {
        assert_eq!(repair_json(r#"{"p": "C:\users"}"#), r#"{"p": "C:\\users"}"#);
        let value: Value = parse_json_with_repair(r#"{"p": "C:\users"}"#).expect("repaired");
        assert_eq!(value, json!({"p": "C:\\users"}));
    }

    #[test]
    fn streaming_json_parses_partial_prefixes() {
        assert_eq!(parse_streaming_json(None), json!({}));
        assert_eq!(parse_streaming_json(Some("  ")), json!({}));
        assert_eq!(
            parse_streaming_json(Some(r#"{"a": 1, "b": "hel"#)),
            json!({"a": 1, "b": "hel"})
        );
        assert_eq!(
            parse_streaming_json(Some(r#"{"a": [1, 2, {"c": tr"#)),
            json!({"a": [1, 2, {"c": true}]})
        );
        assert_eq!(parse_streaming_json(Some(r#"{"a": 12"#)), json!({"a": 12}));
        assert_eq!(
            parse_streaming_json(Some(r#"{"a": "x\u12"#)),
            json!({"a": "x"})
        );
        // senpi fe8c564b: an unterminated string with a raw newline yields {}; the closed one repairs.
        assert_eq!(
            parse_streaming_json(Some("{\"a\": \"line\nbreak")),
            json!({})
        );
        assert_eq!(
            parse_streaming_json(Some("{\"a\": \"line\nbreak\"}")),
            json!({"a": "line\nbreak"})
        );
        assert_eq!(parse_streaming_json(Some(r#"{"k"#)), json!({}));
        // senpi fe8c564b: `parseJsonWithRepair` succeeds on "null" and its result is returned
        // as-is (only the partial-json fallback path defaults nullish results to {}).
        assert_eq!(parse_streaming_json(Some("null")), Value::Null);
    }

    #[test]
    fn reparse_throttle_is_eager_for_small_buffers_and_geometric_for_large() {
        assert!(should_reparse_streaming_json(1, 0));
        assert!(should_reparse_streaming_json(8192, 8191));
        assert!(!should_reparse_streaming_json(8193, 8192));
        assert!(!should_reparse_streaming_json(80_000, 79_000));
        assert!(should_reparse_streaming_json(80_000, 70_000));
    }

    #[test]
    fn partial_parse_errors() {
        assert!(matches!(
            partial_parse("-"),
            Err(PartialJsonError::Malformed(_))
        ));
        assert!(matches!(partial_parse("\"abc"), Ok(Value::String(s)) if s == "abc"));
        assert_eq!(partial_parse("[1, -"), Ok(json!([1])));
    }

    /// The parse chain before the completeness scan: `parse_streaming_json` may skip only attempts
    /// that could only fail, so on every prefix it must answer exactly like this chain.
    fn parse_through_every_attempt(json: &str) -> Value {
        if crate::utils::js::trim(json).is_empty() {
            return Value::Object(Map::new());
        }
        let or_empty = |value: Value| {
            if value.is_null() {
                Value::Object(Map::new())
            } else {
                value
            }
        };
        parse_json_with_repair::<Value>(json)
            .ok()
            .or_else(|| partial_parse(json).ok().map(or_empty))
            .or_else(|| partial_parse(&repair_json(json)).ok().map(or_empty))
            .unwrap_or_else(|| Value::Object(Map::new()))
    }

    /// Exact shape of a parsed value: `preserve_order` keeps key order and `-0.0` versus `0.0`.
    fn outcome(parse: impl Fn(&str) -> Value, json: &str) -> String {
        parse(json).to_string()
    }

    fn prefixes(json: &str) -> impl Iterator<Item = &str> {
        json.char_indices()
            .map(|(index, _)| index)
            .chain(std::iter::once(json.len()))
            .map(move |end| &json[..end])
    }

    #[test]
    fn parse_streaming_json_answers_like_the_full_parse_chain_on_every_prefix() {
        for (label, json) in streams() {
            let mut mismatches: Vec<(String, String, String)> = Vec::new();
            for prefix in prefixes(&json) {
                let expected = outcome(parse_through_every_attempt, prefix);
                let actual = outcome(|text| parse_streaming_json(Some(text)), prefix);
                if expected != actual {
                    mismatches.push((prefix.to_owned(), expected, actual));
                }
            }
            assert!(mismatches.is_empty(), "{label}: {mismatches:#?}");
        }
    }

    #[test]
    fn returns_an_empty_object_for_missing_and_blank_input() {
        assert_eq!(parse_streaming_json(None), json!({}));
        assert_eq!(parse_streaming_json(Some("")), json!({}));
        assert_eq!(parse_streaming_json(Some(" \n\t")), json!({}));
    }

    /// Splits `json` into fragments of `size` characters.
    fn deltas(json: &str, size: usize) -> Vec<String> {
        let chars: Vec<char> = json.chars().collect();
        chars
            .chunks(size)
            .map(|chunk| chunk.iter().collect())
            .collect()
    }

    fn scanned_once(accumulator: &StreamingJsonAccumulator) -> bool {
        let stats = accumulator.stats();
        stats.scanned_chars == accumulator.raw().len()
            && stats.fallback_calls == 0
            && stats.fallback_chars == 0
    }

    #[test]
    fn accumulator_publishes_plain_string_prefixes_without_reparsing() {
        let mut accumulator = StreamingJsonAccumulator::new();
        assert_eq!(*accumulator.value(), json!({}));
        for (fragment, expected) in [
            ("{\"input\":\"", ""),
            ("hel", "hel"),
            ("lo", "hello"),
            ("\"", "hello"),
            ("}", "hello"),
        ] {
            assert_eq!(*accumulator.append(fragment), json!({ "input": expected }));
        }
        assert_eq!(accumulator.raw(), r#"{"input":"hello"}"#);
        assert!(scanned_once(&accumulator), "{:?}", accumulator.stats());
    }

    #[test]
    fn accumulator_supports_whitespace_and_an_initial_partial_seed() {
        let mut accumulator = StreamingJsonAccumulator::new();
        assert_eq!(
            *accumulator.replace(r#"  { "message" : "hi"#),
            json!({"message": "hi"})
        );
        assert_eq!(
            *accumulator.append(r#" there" }"#),
            json!({"message": "hi there"})
        );
        assert_eq!(accumulator.stats().fallback_calls, 0);
    }

    #[test]
    fn accumulator_parses_escapes_split_across_deltas_without_fallback() {
        let mut accumulator = StreamingJsonAccumulator::new();
        for (fragment, expected) in [
            (r#"{"message":"line\"#, "line"),
            (r"ntwo\u00", "line\ntwo"),
            (r#"41\"ok\""#, "line\ntwoA\"ok\""),
            (r"\ud83d", "line\ntwoA\"ok\""),
            (r"\ude", "line\ntwoA\"ok\""),
            (r#"00"}"#, "line\ntwoA\"ok\"😀"),
        ] {
            assert_eq!(
                *accumulator.append(fragment),
                json!({ "message": expected })
            );
        }
        assert!(scanned_once(&accumulator), "{:?}", accumulator.stats());
    }

    #[test]
    fn accumulator_repairs_control_characters_and_bad_escapes_without_fallback() {
        let mut accumulator = StreamingJsonAccumulator::new();
        assert_eq!(
            *accumulator.append("{\"p\":\"C:\\Users\\"),
            json!({"p": "C:\\Users"})
        );
        assert_eq!(
            *accumulator.append("u12zz\nnext\"}"),
            json!({"p": "C:\\Users\\u12zz\nnext"})
        );
        assert!(scanned_once(&accumulator), "{:?}", accumulator.stats());
    }

    #[test]
    fn accumulator_parses_multi_key_and_nested_payloads_in_order_without_fallback() {
        let payload = json!({
            "path": "src/app.ts",
            "oldText": "const a = \"x\";\nreturn a;",
            "newText": "const a = \"y\";\nreturn a + 1;",
            "meta": { "count": 42, "ok": true, "tags": ["a", "b"] },
        })
        .to_string();
        let mut accumulator = StreamingJsonAccumulator::new();
        for delta in deltas(&payload, 5) {
            accumulator.append(&delta);
        }
        // Compared as text: `Value` equality ignores key order.
        assert_eq!(accumulator.append("").to_string(), payload);
        assert!(scanned_once(&accumulator), "{:?}", accumulator.stats());
    }

    #[test]
    fn accumulator_matches_parse_streaming_json_for_nested_numeric_and_array_prefixes() {
        for raw in [r#"{"nested":{"ok":true"#, r#"{"count":42"#, "[1,2"] {
            let mut accumulator = StreamingJsonAccumulator::new();
            assert_eq!(*accumulator.append(raw), parse_streaming_json(Some(raw)));
            let closed = format!("{raw}}}");
            assert_eq!(
                *accumulator.append("}"),
                parse_streaming_json(Some(&closed))
            );
        }
    }

    #[test]
    fn accumulator_updates_nested_values_under_integer_like_and_duplicate_keys() {
        for (first, first_value, second, second_value) in [
            (
                r#"{"path":"a.ts","0":{"x":"hel"#,
                r#"{"path":"a.ts","0":{"x":"hel"}}"#,
                r#"lo"}}"#,
                r#"{"path":"a.ts","0":{"x":"hello"}}"#,
            ),
            (
                r#"{"10":{"a":1},"2":{"b":"hi"#,
                r#"{"10":{"a":1},"2":{"b":"hi"}}"#,
                r#"!"}}"#,
                r#"{"10":{"a":1},"2":{"b":"hi!"}}"#,
            ),
            (
                r#"{"a":1,"b":2,"a":{"y":"hi"#,
                r#"{"a":{"y":"hi"},"b":2}"#,
                r#" there"}}"#,
                r#"{"a":{"y":"hi there"},"b":2}"#,
            ),
        ] {
            let mut accumulator = StreamingJsonAccumulator::new();
            assert_eq!(accumulator.append(first).to_string(), first_value);
            assert_eq!(accumulator.append(second).to_string(), second_value);
            assert_eq!(accumulator.stats().fallback_calls, 0);
        }
    }

    #[test]
    fn accumulator_hides_an_undecodable_number_until_it_parses_again() {
        let mut accumulator = StreamingJsonAccumulator::new();
        for (fragment, expected) in [
            (r#"{"a":5,"b":[tr"#, r#"{"a":5,"b":[true]}"#),
            (r#"ue,-"#, r#"{"a":5,"b":[true]}"#),
            (r#"1e+"#, r#"{"a":5,"b":[true,-1]}"#),
            (r#"2],"a":1"#, r#"{"a":1,"b":[true,-100.0]}"#),
            // `1.` has no value yet, so the earlier value of the duplicate key shows again.
            (".", r#"{"a":5,"b":[true,-100.0]}"#),
            ("5}", r#"{"a":1.5,"b":[true,-100.0]}"#),
        ] {
            assert_eq!(accumulator.append(fragment).to_string(), expected);
        }
        assert!(scanned_once(&accumulator), "{:?}", accumulator.stats());
    }

    #[test]
    fn accumulator_replaces_corrections_and_falls_back_on_trailing_malformed_syntax() {
        let mut accumulator = StreamingJsonAccumulator::new();
        accumulator.append(r#"{"input":"old""#);
        assert_eq!(
            *accumulator.replace(r#"{"input":"new"}"#),
            json!({"input": "new"})
        );
        assert_eq!(*accumulator.append(""), json!({"input": "new"}));
        assert_eq!(*accumulator.replace(r#"{"count":1}"#), json!({"count": 1}));
        assert_eq!(
            *accumulator.append("{"),
            parse_streaming_json(Some(r#"{"count":1}{"#))
        );
        assert_eq!(accumulator.stats().fallback_calls, 1);
        assert_eq!(*accumulator.replace(""), json!({}));
        assert_eq!(accumulator.raw(), "");
        assert_eq!(accumulator.stats(), StreamingJsonStats::default());
    }

    #[test]
    fn malformed_streams_bound_full_reparses_and_replace_refreshes_immediately() {
        let mut accumulator = StreamingJsonAccumulator::new();
        accumulator.append(r#"{"bad":NaN,"s":""#);
        for _ in 0..16_384 {
            accumulator.append("x");
        }
        let stats = accumulator.stats();
        assert!((2..=80).contains(&stats.fallback_calls), "{stats:?}");
        assert!(
            stats.fallback_chars <= 3 * accumulator.raw().len(),
            "{stats:?}"
        );
        let raw = format!(r#"{{"bad":NaN,"s":"{}"}}"#, "x".repeat(16_384));
        assert_eq!(
            *accumulator.replace(&raw),
            json!({"bad":null,"s":"x".repeat(16_384)})
        );
        assert_eq!(accumulator.stats().fallback_chars, raw.len());
    }

    #[test]
    fn split_long_decimals_and_exponents_have_linear_conversion_work() {
        for number in [
            format!("0.{}1", "0".repeat(16_384)),
            format!("1e-{}2", "0".repeat(16_384)),
        ] {
            let raw = format!(r#"{{"n":{number}}}"#);
            let mut accumulator = StreamingJsonAccumulator::new();
            for delta in deltas(&raw, 1) {
                accumulator.append(&delta);
            }
            assert_eq!(
                *accumulator.value(),
                serde_json::from_str::<Value>(&raw).expect("number")
            );
            let stats = accumulator.stats();
            assert!(scanned_once(&accumulator), "{stats:?}");
            assert!(
                (number.len()..=4 * number.len()).contains(&stats.primitive_chars),
                "{stats:?}"
            );
        }
    }

    #[test]
    fn child_arrays_do_not_revisit_a_long_parent_key() {
        let key = "parent".repeat(4096);
        for prefix in [String::new(), format!(r#""{key}":false,"other":7,"#)] {
            let mut accumulator = StreamingJsonAccumulator::new();
            accumulator.append(&format!(r#"{{{prefix}"{key}":["#));
            let copied = accumulator.stats().key_chars;
            for _ in 0..4096 {
                accumulator.append("1,");
            }
            accumulator.append("2],\"tail\":true}");
            let value = accumulator.value();
            assert_eq!(value[&key][4096], 2);
            assert_eq!(value["tail"], true);
            assert_eq!(accumulator.stats().key_chars, copied + 4);
            assert!(scanned_once(&accumulator));
            assert_eq!(
                value.to_string(),
                parse_streaming_json(Some(accumulator.raw())).to_string()
            );
        }
    }

    #[test]
    fn split_string_copies_its_long_object_key_only_once() {
        let mut accumulator = StreamingJsonAccumulator::new();
        let key = "key".repeat(8192);
        accumulator.append(&format!(r#"{{"{key}":""#));
        for _ in 0..8192 {
            accumulator.append("x");
        }
        accumulator.append("\"}");
        assert_eq!(
            accumulator.value().get(key.as_str()),
            Some(&json!("x".repeat(8192)))
        );
        assert_eq!(accumulator.stats().key_chars, key.len());
        assert!(scanned_once(&accumulator));
    }

    #[test]
    fn accumulator_matches_independent_parser_at_each_partial_object_prefix() {
        for raw in [
            r#"{"n":-12.5e-3,"u":"abc\u0061","tags":[true,{"open":[1,2"#,
            r#"{"x":5,"b":2,"x":1.5,"x":"overwritten"}"#,
            r#"{"a":[{"s":"a\"b\\c","n":-4.3e+"#,
        ] {
            let mut accumulator = StreamingJsonAccumulator::new();
            for prefix in prefixes(raw) {
                let delta = &prefix[accumulator.raw().len()..];
                assert_eq!(
                    accumulator.append(delta).to_string(),
                    parse_streaming_json(Some(prefix)).to_string(),
                    "{prefix}"
                );
            }
        }
    }

    #[test]
    fn previews_can_retain_more_than_partial_json_but_finalization_uses_raw() {
        for (raw, preview, final_value) in [
            (
                r#"{"s":"export  "#,
                json!({"s":"export  "}),
                json!({"s":"export"}),
            ),
            (r#"{"n":1E+"#, json!({"n":1}), json!({})),
            (r#"{"u":"x\ud83d\ude"#, json!({"u":"x"}), json!({})),
            ("{\"s\":\"raw\nline", json!({"s":"raw\nline"}), json!({})),
        ] {
            let mut accumulator = StreamingJsonAccumulator::new();
            assert_eq!(*accumulator.append(raw), preview);
            assert_eq!(parse_streaming_json(Some(raw)), final_value);
            let mut call = crate::types::ToolCall::default();
            finalize_tool_arguments(&mut call, accumulator.raw());
            assert_eq!(Value::Object(call.arguments), final_value);
        }
    }

    #[test]
    fn accumulator_answers_the_same_for_any_split_and_ends_like_parse_streaming_json() {
        for (label, json) in streams() {
            let valid = serde_json::from_str::<Value>(&json).is_ok();
            let mut incremental = StreamingJsonAccumulator::new();
            let mut whole = StreamingJsonAccumulator::new();
            for prefix in prefixes(&json) {
                let delta = &prefix[incremental.raw().len()..];
                assert_eq!(
                    incremental.append(delta).to_string(),
                    whole.replace(prefix).to_string(),
                    "{label}: {prefix}"
                );
                let parsed = parse_streaming_json(Some(prefix));
                if valid {
                    // The upstream preview keeps whitespace in an open string. For these
                    // prefixes use the independent partial parser before its input trim.
                    let expected = match prefix {
                        p if p.ends_with(crate::utils::js::is_js_whitespace)
                            && !crate::utils::js::trim(p).is_empty() =>
                        {
                            PartialParser {
                                s: p.chars().collect(),
                                index: 0,
                                depth: 0,
                            }
                            .parse_any()
                            .expect("valid prefix ending in whitespace")
                        }
                        "n" | "nu" | "nul" => Value::Null,
                        r#"{"neg":-0,"exp":1E"# | r#"{"neg":-0,"exp":1E+"# => {
                            json!({"neg":-0.0,"exp":1})
                        }
                        p if p.starts_with(r#"{"u":"\u00e9\ud83d\"#) && !p.contains(r"\ude00") => {
                            json!({"u":"é"})
                        }
                        _ => parsed,
                    };
                    assert_eq!(
                        incremental.value().to_string(),
                        expected.to_string(),
                        "{label}: {prefix}"
                    );
                } else {
                    let mut call = crate::types::ToolCall::default();
                    finalize_tool_arguments(&mut call, incremental.raw());
                    assert_eq!(
                        call.arguments,
                        parsed.as_object().cloned().unwrap_or_default(),
                        "{label}: {prefix}"
                    );
                }
            }
            assert_eq!(
                incremental.value().to_string(),
                parse_streaming_json(Some(&json)).to_string(),
                "{label}"
            );
        }
    }

    #[test]
    fn accumulator_scans_large_payloads_once() {
        for payload in [
            json!({ "content": "const x = \"hi\";\n".repeat(1024) }),
            json!({
                "path": "packages/ai/src/utils/json-parse.ts",
                "oldText": "function oldLine() {\n\treturn 1;\n}\n".repeat(256),
                "newText": "function newLine() {\n\treturn 2;\n}\n".repeat(256),
            }),
            json!({ "input": "x".repeat(16_384) }),
        ] {
            let mut accumulator = StreamingJsonAccumulator::new();
            for delta in deltas(&payload.to_string(), 32) {
                accumulator.append(&delta);
            }
            assert_eq!(*accumulator.value(), payload);
            assert!(scanned_once(&accumulator), "{:?}", accumulator.stats());
        }
    }

    fn streams() -> Vec<(&'static str, String)> {
        let mut all = streams_a();
        all.extend(streams_b());
        all.extend(streams_c());
        all
    }

    fn streams_a() -> Vec<(&'static str, String)> {
        let long_edit = json!({
            "path": "/repo/packages/tui/src/components/markdown.ts",
            "edits": (0..8)
                .map(|index: i32| {
                    json!({
                        "oldText": format!(
                            "export function render{index}(lines: string[]): string {{\n\treturn lines.join(\"\\n\"); // 한글 ✓ 😀\n}}"
                        ),
                        "newText": format!(
                            "export const render{index} = (rows: string[]) => rows.map((row) => `${{row}}\\t`).join(\"\\r\\n\");"
                        ),
                        "replaceAll": index % 2 == 0,
                        "line": -12.5e3 + f64::from(index),
                        "note": null,
                    })
                })
                .collect::<Vec<_>>(),
        });
        vec![
            (
                "edit tool arguments with code, escapes and unicode",
                long_edit.to_string(),
            ),
            (
                "shell command with nested quotes",
                json!({
                    "command": "printf \"%s\\n\" \"$HOME\" | grep -E '^/Users/[a-z]+$' && echo \"ok\"",
                    "timeout": 120000,
                })
                .to_string(),
            ),
            (
                "escaped control characters, separators and numbers",
                json!({
                    "content": "a\nb\u{0000}c\u{001f}d\u{2028}e",
                    "numbers": [0.0, 1e-7, -12.5e10, 3.25, 9007199254740991_i64],
                })
                .to_string(),
            ),
            (
                "nested containers and literals",
                json!({
                    "deep": [[1, [2, [3, { "k": "v" }]]], [], {}],
                    "flags": [true, false, null],
                })
                .to_string(),
            ),
            (
                "negative zero and exponent tokens",
                r#"{"neg":-0,"exp":1E+2,"frac":-0.5e-1,"list":[-0,0]}"#.to_string(),
            ),
            (
                "backslash runs before quotes",
                r#"{"a":"x\\","b":"y\\\"z","c":"\\\\","d":"\"","e":"\/"}"#.to_string(),
            ),
            (
                "even backslash run closing a string before a repairable one",
                "{\"a\":\"x\\\\\",\"b\":\"raw\nline\"}".to_string(),
            ),
            (
                "even backslash run closing a string before a prototype-named key",
                r#"{"p":"\\","__proto__":{"x":1}}"#.to_string(),
            ),
            (
                "unicode escapes and surrogate pairs",
                r#"{"u":"\u00e9\ud83d\ude00","raw":"😀한"}"#.to_string(),
            ),
            (
                "prototype-named keys",
                r#"{"__proto__":{"polluted":true},"constructor":"x","a":1}"#.to_string(),
            ),
        ]
    }

    fn streams_b() -> Vec<(&'static str, String)> {
        vec![
            (
                "padding around the value",
                r#"  {"padded": [ 1 , 2 ] }  "#.to_string(),
            ),
            (
                "top-level array",
                r#"[1, -2.5e-3, true, false, null, "s"]"#.to_string(),
            ),
            ("top-level string", r#""say \"hi\"""#.to_string()),
            ("top-level number", "-12.75e+3".to_string()),
            ("top-level null", "null".to_string()),
            ("top-level boolean", "false".to_string()),
            (
                "deep nesting",
                format!("{}{}", "[".repeat(48), "]".repeat(48)),
            ),
            (
                "raw control characters inside strings",
                "{\"cmd\":\"echo a\nb\tc\",\"d\":1}".to_string(),
            ),
            (
                "invalid escapes in a Windows path",
                r#"{"path":"C:\Users\me\file.txt","q":"bad \q"}"#.to_string(),
            ),
            (
                "truncated unicode escapes",
                r#"{"a":"\u12","b":"\u12zz"}"#.to_string(),
            ),
        ]
    }

    fn streams_c() -> Vec<(&'static str, String)> {
        vec![
            (
                "single quotes and unquoted keys",
                "{'single': 1, unquoted: 2}".to_string(),
            ),
            ("trailing commas", r#"{"a": [1, 2,], "b": 1,}"#.to_string()),
            ("extra and mismatched closers", r#"{"a": [1}}]"#.to_string()),
            ("closers before openers", r#"]}{"a": 1"#.to_string()),
            (
                "trailing garbage and a second value",
                r#"{"a": 1} x {"b": 2}"#.to_string(),
            ),
            (
                "NaN and Infinity tokens",
                r#"{"a": NaN, "b": Infinity, "c": -Infinity}"#.to_string(),
            ),
            (
                "non-JSON whitespace around the value",
                "\u{00a0}{\"nbsp\": 1}\u{2028}".to_string(),
            ),
            // A Rust `str` cannot hold a lone UTF-16 surrogate, so this row carries the escape text.
            (
                "lone surrogates inside a string",
                r#"{"lone":"\ud800 x \udc00"}"#.to_string(),
            ),
            (
                "string ending in an escaped quote",
                r#"{"a":"x\""#.to_string(),
            ),
            ("bare minus and partial literals", "-tru".to_string()),
        ]
    }
}
