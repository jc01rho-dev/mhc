//! Port of senpi `packages/tui/src/components/markdown.ts`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;

use crate::bounded_cache::{BoundedCache, BoundedCacheOptions, utf16_bytes};
use crate::components::latex::latex_to_unicode;
use crate::components::markdown_lexer::Lexer;
use crate::components::markdown_token::Token;
use crate::terminal_image::{get_capabilities, hyperlink, is_image_line};
use crate::utils::{
    apply_background_to_line, split_lines_with_ansi, visible_width, wrap_text_with_ansi,
};

/// OSC 8 has no base for relative destinations. A Windows drive prefix would
/// otherwise parse as a URL scheme even on a non-Windows host.
fn is_absolute_link_target(href: &str) -> bool {
    !matches!(href.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
        && url::Url::parse(href).is_ok()
}

pub type ThemeFn = Arc<dyn Fn(&str) -> String + Send + Sync>;
pub type HighlightFn = Arc<dyn Fn(&str, Option<&str>) -> Vec<String> + Send + Sync>;

#[derive(Clone, Default)]
pub struct DefaultTextStyle {
    pub color: Option<ThemeFn>,
    pub bg_color: Option<ThemeFn>,
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub underline: bool,
}

impl DefaultTextStyle {
    fn is_empty(&self) -> bool {
        self.color.is_none()
            && self.bg_color.is_none()
            && !self.bold
            && !self.italic
            && !self.strikethrough
            && !self.underline
    }
}

#[derive(Clone)]
pub struct MarkdownTheme {
    pub id: u64,
    pub heading: ThemeFn,
    pub link: ThemeFn,
    pub link_url: ThemeFn,
    pub code: ThemeFn,
    pub code_block: ThemeFn,
    pub code_block_border: ThemeFn,
    pub quote: ThemeFn,
    pub quote_border: ThemeFn,
    pub hr: ThemeFn,
    pub list_bullet: ThemeFn,
    pub bold: ThemeFn,
    pub italic: ThemeFn,
    pub strikethrough: ThemeFn,
    pub underline: ThemeFn,
    /// Inline `**strong**` text (default: `bold`).
    pub strong: Option<ThemeFn>,
    /// Inline `*emphasis*` text (default: `italic`).
    pub emphasis: Option<ThemeFn>,
    /// Inline `~~deleted~~` text (default: `strikethrough`).
    pub deleted: Option<ThemeFn>,
    pub highlight_code: Option<HighlightFn>,
    pub code_block_indent: Option<String>,
}

#[derive(Clone, Default)]
pub struct MarkdownOptions {
    pub preserve_ordered_list_markers: bool,
    pub preserve_backslash_escapes: bool,
    pub render_latex: Option<bool>,
}

const MIB: usize = 1024 * 1024;
const MAX_HIGHLIGHT_BYTES: usize = 200_000;
const MAX_HIGHLIGHT_LINES: usize = 2000;

type LruCache<T> = LazyLock<Mutex<BoundedCache<String, CacheEntry<T>>>>;

static NEXT_STYLE_ID: AtomicU64 = AtomicU64::new(0);
static RENDER_CACHE: LruCache<Arc<Vec<String>>> = LazyLock::new(|| {
    Mutex::new(BoundedCache::new(BoundedCacheOptions {
        name: "markdown.render".into(),
        max_entries: 256,
        max_bytes: 12 * MIB,
        max_entry_bytes: None,
        ttl: None,
        size_of: |key, entry: &CacheEntry<Arc<Vec<String>>>| {
            utf16_bytes(key) + entry.source_bytes() + lines_bytes(&entry.value)
        },
        same_value: |_, _| false,
        on_evict: None,
    }))
});
static PARSE_CACHE: LruCache<Arc<Vec<Token>>> = LazyLock::new(|| {
    Mutex::new(BoundedCache::new(BoundedCacheOptions {
        name: "markdown.parse".into(),
        max_entries: 128,
        max_bytes: 12 * MIB,
        max_entry_bytes: None,
        ttl: None,
        size_of: |key, entry: &CacheEntry<Arc<Vec<Token>>>| {
            utf16_bytes(key) + utf16_bytes(&entry.source) + token_tree_bytes(&entry.value)
        },
        same_value: |_, _| false,
        on_evict: None,
    }))
});
static CONTENT_KEY_CACHE: LazyLock<Mutex<BoundedCache<String, String>>> = LazyLock::new(|| {
    Mutex::new(BoundedCache::new(BoundedCacheOptions {
        name: "markdown.content-key".into(),
        max_entries: 128,
        max_bytes: MIB,
        max_entry_bytes: None,
        ttl: None,
        size_of: |key, value| utf16_bytes(key) + utf16_bytes(value),
        same_value: |_, _| false,
        on_evict: None,
    }))
});
static HIGHLIGHT_CACHE: LazyLock<Mutex<BoundedCache<String, Arc<Vec<String>>>>> =
    LazyLock::new(|| {
        Mutex::new(BoundedCache::new(BoundedCacheOptions {
            name: "markdown.highlight".into(),
            max_entries: 512,
            max_bytes: 8 * MIB,
            max_entry_bytes: Some(8 * MIB),
            ttl: None,
            size_of: |key, lines| utf16_bytes(key) + lines_bytes(lines),
            same_value: |_, _| false,
            on_evict: None,
        }))
    });
/// One block's finished lines (rendered, wrapped and padded), so a streamed message renders only
/// the blocks that changed. Keyed by `block_key_prefix` plus the block's type, the next block's
/// type and the block's raw source.
static BLOCK_RENDER_CACHE: LazyLock<Mutex<BoundedCache<String, Arc<Vec<String>>>>> =
    LazyLock::new(|| {
        Mutex::new(BoundedCache::new(BoundedCacheOptions {
            name: "markdown.block".into(),
            max_entries: 2048,
            max_bytes: 8 * MIB,
            max_entry_bytes: None,
            ttl: None,
            size_of: |key, lines| utf16_bytes(key) + lines_bytes(lines),
            same_value: |_, _| false,
            on_evict: None,
        }))
    });
static HIGHLIGHT_CALL_COUNT: LazyLock<Mutex<usize>> = LazyLock::new(|| Mutex::new(0));

fn lines_bytes(lines: &[String]) -> usize {
    lines.iter().map(|line| utf16_bytes(line)).sum()
}

/// Inline tags that switch Marked's `inLink` (`<a `) or `inRawBlock` (`<pre`, `<code`, `<kbd`,
/// `<script`) state on. The lexer keeps that state from one block's inline content into the next
/// block's, where `inLink` stops bare URLs from becoming links. A tab counts as the space because
/// the text is lexed with tabs expanded.
static LEXER_STATE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<(?:a[ \t]|(?:pre|code|kbd|script)[\s>])").expect("valid regex")
});

/// Whether a token tree holds an inline tag that left Marked's link or raw-block state on. A tag
/// that switches it on records the new state in the `html` token it adds; a link whose text it sat
/// in is either kept with that token or dropped with the state restored.
fn holds_lexer_state_tag(token: &Token) -> bool {
    match token {
        Token::Html {
            in_link,
            in_raw_block,
            ..
        } => *in_link || *in_raw_block,
        Token::Heading { tokens, .. }
        | Token::Paragraph { tokens, .. }
        | Token::Strong { tokens, .. }
        | Token::Em { tokens, .. }
        | Token::Del { tokens, .. }
        | Token::Link { tokens, .. }
        | Token::Image { tokens, .. } => tokens.tokens().iter().any(holds_lexer_state_tag),
        Token::Text { tokens, .. } => tokens
            .as_ref()
            .is_some_and(|inline| inline.tokens().iter().any(holds_lexer_state_tag)),
        Token::Blockquote { tokens, .. } | Token::ListItem { tokens, .. } => {
            tokens.iter().any(holds_lexer_state_tag)
        }
        Token::List { items, .. } => items.iter().any(holds_lexer_state_tag),
        Token::Table { header, rows, .. } => header
            .iter()
            .chain(rows.iter().flatten())
            .any(|cell| cell.tokens.tokens().iter().any(holds_lexer_state_tag)),
        _ => false,
    }
}

/// Whether any block holds a link definition (`Def`) token, which the lexer emits only for a
/// label it added to its link table. The fork returns tokens without that table. The source
/// prefilter in `block_key_prefix` also covers definitions merged into preceding paragraphs.
fn holds_link_definition(tokens: &[Token]) -> bool {
    tokens.iter().any(|token| match token {
        Token::Def { .. } => true,
        Token::Blockquote { tokens, .. } | Token::ListItem { tokens, .. } => {
            holds_link_definition(tokens)
        }
        Token::List { items, .. } => holds_link_definition(items),
        _ => false,
    })
}

/// The prefix of this render's block cache keys, or `None` when a block's lines may depend on more
/// than its raw source, its type, the next block's type and `parameters`: when the text defines a
/// link reference (definitions resolve in every block, and a block holds a definition only when no
/// earlier block defined its label) or an inline tag left Marked's lexer state on.
fn block_key_prefix(text: &str, tokens: &[Token], parameters: &str) -> Option<String> {
    if text.contains("]:") || holds_link_definition(tokens) {
        return None;
    }
    if LEXER_STATE_TAG.is_match(text) && tokens.iter().any(holds_lexer_state_tag) {
        return None;
    }
    Some(format!("{parameters}\u{0}"))
}

/// A setext underline line: ends in `=` or `-` before trailing whitespace. Every setext underline
/// is such a line at any nesting depth (container prefixes are stripped only from line starts, and
/// the tab and `\r` normalization before lexing never moves a line's last visible character).
static SETEXT_UNDERLINE_CANDIDATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[=-][^\S\r\n]*(?:[\r\n]|$)").expect("valid regex"));

fn token_tree_bytes(tokens: &[Token]) -> usize {
    tokens
        .iter()
        .map(|token| {
            let contents = match token {
                Token::Space { .. }
                | Token::Hr { .. }
                | Token::Checkbox { .. }
                | Token::Br { .. } => 0,
                Token::Code { lang, text, .. } => {
                    utf16_bytes(text) + lang.as_deref().map_or(0, utf16_bytes)
                }
                Token::Heading { text, tokens, .. }
                | Token::Paragraph { text, tokens, .. }
                | Token::Strong { text, tokens, .. }
                | Token::Em { text, tokens, .. }
                | Token::Del { text, tokens, .. } => {
                    utf16_bytes(text) + token_tree_bytes(tokens.tokens())
                }
                Token::Link {
                    href,
                    title,
                    text,
                    tokens,
                    ..
                }
                | Token::Image {
                    href,
                    title,
                    text,
                    tokens,
                    ..
                } => {
                    utf16_bytes(href)
                        + title.as_deref().map_or(0, utf16_bytes)
                        + utf16_bytes(text)
                        + token_tree_bytes(tokens.tokens())
                }
                Token::Blockquote { text, tokens, .. } | Token::ListItem { text, tokens, .. } => {
                    utf16_bytes(text) + token_tree_bytes(tokens)
                }
                Token::List { items, .. } => token_tree_bytes(items),
                Token::Html { text, .. }
                | Token::Escape { text, .. }
                | Token::Codespan { text, .. }
                | Token::LatexBlock { text, .. }
                | Token::LatexInline { text, .. }
                | Token::LatexLiteral { text, .. } => utf16_bytes(text),
                Token::Def {
                    tag, href, title, ..
                } => utf16_bytes(tag) + utf16_bytes(href) + title.as_deref().map_or(0, utf16_bytes),
                Token::Table { header, rows, .. } => header
                    .iter()
                    .chain(rows.iter().flatten())
                    .map(|cell| utf16_bytes(&cell.text) + token_tree_bytes(cell.tokens.tokens()))
                    .sum(),
                Token::Text { text, tokens, .. } => {
                    utf16_bytes(text)
                        + tokens
                            .as_ref()
                            .map_or(0, |inline| token_tree_bytes(inline.tokens()))
                }
            };
            utf16_bytes(token.raw()) + contents
        })
        .sum()
}

struct CacheEntry<T> {
    source: Arc<str>,
    /// Rendered text when it differs from `source`; senpi counts it only then, so an identical
    /// transformed text is not counted twice.
    transformed: Option<Arc<str>>,
    value: T,
}

impl<T> CacheEntry<T> {
    fn source_bytes(&self) -> usize {
        utf16_bytes(&self.source) + self.transformed.as_deref().map_or(0, utf16_bytes)
    }
}

/// Shared-cache keys for one non-streaming render, plus the source both entries hold.
struct CacheKeys {
    content_key: String,
    render_key: String,
    source: Arc<str>,
    transformed: Option<Arc<str>>,
}

fn lex_markdown(source: &str) -> Vec<Token> {
    lex_markdown_tokens(source, SETEXT_UNDERLINE_CANDIDATE.is_match(source))
}

/// Lex `text` as [`Markdown`] renders it, skipping the setext-heading rule when no line can be an
/// underline (`setext_underline_possible` false). senpi `lexMarkdownTokens`.
fn lex_markdown_tokens(source: &str, setext_underline_possible: bool) -> Vec<Token> {
    let mut tokens = Lexer::new().lex_with_options(source, setext_underline_possible);
    trim_partial_closing_fences(&mut tokens);
    tokens
}

/// [`lex_markdown_tokens`] for the setext-prefilter differential test: `prefilter` true applies the
/// [`SETEXT_UNDERLINE_CANDIDATE`] prefilter, false keeps the setext rule for every source.
pub fn lex_markdown_tokens_for_test(source: &str, prefilter: bool) -> Vec<Token> {
    lex_markdown_tokens(
        source,
        !prefilter || SETEXT_UNDERLINE_CANDIDATE.is_match(source),
    )
}

/// One lexed state of a text that grows (senpi `LexedMarkdown`). The tokens are shared so
/// keeping the state for the next delta copies no token tree.
pub struct LexedMarkdown {
    pub text: String,
    pub tokens: Arc<Vec<Token>>,
}

/// Blocks that a blank line ends for good, whatever text follows it (senpi `BLANK_LINE_ENDS`).
const BLANK_LINE_ENDS: [&str; 5] = ["paragraph", "heading", "hr", "table", "code"];
/// Blocks that are settled once one of [`BLANK_LINE_ENDS`] follows them; HTML and math are always
/// lexed again (senpi `SETTLED_BY_NEXT`).
const SETTLED_BY_NEXT: [&str; 8] = [
    "paragraph",
    "heading",
    "hr",
    "table",
    "code",
    "space",
    "list",
    "blockquote",
];
/// Opens block math, which a later delimiter may close across blank lines (senpi
/// `BLOCK_MATH_OPENER`).
static BLOCK_MATH_OPENER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\$|\\\[").expect("valid regex"));

/// The leading blocks of `last` that no longer text can change, with where they end (senpi
/// `settledBlocks`). `None` when nothing is settled or a block may change with later text.
fn settled_blocks(text: &str, tokens: &[Token]) -> Option<(usize, usize)> {
    let mut count = 0;
    let mut end = 0;
    let mut offset = 0;
    for index in 0..tokens.len().saturating_sub(1) {
        let token = &tokens[index];
        if !SETTLED_BY_NEXT.contains(&token.type_name()) {
            break;
        }
        // The lexer rewrites tabs and carriage returns, so a block that held one cannot be
        // located in the text.
        let Some(rest) = text.get(offset..) else {
            break;
        };
        let raw = token.raw();
        if !rest.starts_with(raw) {
            break;
        }
        offset += raw.len();
        if token.type_name() == "space"
            && index > 0
            && BLANK_LINE_ENDS.contains(&tokens[index - 1].type_name())
            && is_blank_line_space(raw, tokens[index - 1].raw())
        {
            count = index + 1;
            end = offset;
        }
    }
    // A definition resolves references in every block, the settled ones included.
    if count == 0 || text.contains("]:") || holds_link_definition(tokens) {
        return None;
    }
    let settled = &text[..end];
    if BLOCK_MATH_OPENER.is_match(settled) || LEXER_STATE_TAG.is_match(settled) {
        return None;
    }
    Some((count, end))
}

/// Whether a `space` token after `previous` holds a blank line, the only space that settles the
/// block before it (senpi `BLANK_LINE_ENDS`). A single newline at the end of a line only separates
/// the next line, which later text can still join to the block.
fn is_blank_line_space(space: &str, previous: &str) -> bool {
    let newlines = space.bytes().filter(|&byte| byte == b'\n').count();
    newlines >= 2 || (previous.ends_with('\n') && newlines >= 1)
}

/// [`lex_markdown`] for a `text` that usually extends `last`: only what follows its settled blocks
/// is lexed (senpi `lexGrownMarkdown`).
pub fn lex_grown_markdown(text: &str, last: Option<LexedMarkdown>) -> Vec<Token> {
    let Some(last) = last else {
        return lex_markdown(text);
    };
    if !text.starts_with(&last.text) {
        return lex_markdown(text);
    }
    let Some((count, end)) = settled_blocks(&last.text, &last.tokens) else {
        return lex_markdown(text);
    };
    let tail_text = &text[end..];
    // A definition resolves references in every block, the settled ones included.
    if tail_text.contains("]:") {
        return lex_markdown(text);
    }
    let tail = lex_markdown(tail_text);
    if holds_link_definition(&tail) {
        return lex_markdown(text);
    }
    let mut tokens = match Arc::try_unwrap(last.tokens) {
        Ok(mut tokens) => {
            tokens.truncate(count);
            tokens
        }
        Err(shared) => shared[..count].to_vec(),
    };
    tokens.extend(tail);
    tokens
}

/// Compiles the lexer's rules on a background thread. They compile on first use, and the first
/// markdown frame (the echo of the first prompt) otherwise paid for the whole set on the render
/// thread. A render that needs a rule first waits for its one compile, so tokens are unchanged.
pub fn warm_lexer() {
    // PERF-DIVERGENCE(marked): upstream builds its rule regexes when the module loads; the port compiles them on a background thread at startup.
    // Compile only: a search here would make this thread the owner of each regex's match-state
    // pool, and the render thread would then take the pool's slow path on every search.
    let warm = std::thread::Builder::new()
        .name("markdown-warm".into())
        .spawn(|| {
            super::markdown_lexer::force_rules();
            super::markdown_lexer_inline::force_rules();
        });
    // Without the thread the first frame compiles the rules itself, as it did before.
    drop(warm);
}

fn content_key(text: &str) -> String {
    let owned = text.to_owned();
    if let Some(key) = CONTENT_KEY_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&owned)
    {
        return key.clone();
    }
    let mut hash: u32 = 2_166_136_261;
    for unit in text.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(16_777_619);
    }
    let key = format!("{}:{}", text.encode_utf16().count(), radix36(hash));
    CONTENT_KEY_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set(owned, key.clone());
    key
}

fn radix36(mut value: u32) -> String {
    if value == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while value > 0 {
        out.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

pub fn clear_render_cache() {
    RENDER_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    PARSE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    HIGHLIGHT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    CONTENT_KEY_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    BLOCK_RENDER_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

pub fn get_markdown_highlight_call_count() -> usize {
    *HIGHLIGHT_CALL_COUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn reset_markdown_highlight_call_count() {
    *HIGHLIGHT_CALL_COUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
}

#[derive(Clone)]
struct InlineStyleContext {
    apply_text: Arc<dyn Fn(&str) -> String>,
    style_prefix: String,
}

/// The last block's lines as one render finished them, under the key of every other input a
/// finished line depends on. senpi `FinishedRows`.
struct FinishedRows {
    key: String,
    lines: HashMap<String, Vec<String>>,
}

struct BlockRenderContext<'a> {
    width: usize,
    content_width: usize,
    margin: String,
    background: Option<ThemeFn>,
    growing_code: Option<&'a Token>,
}

pub struct Markdown {
    text: String,
    padding_x: usize,
    padding_y: usize,
    default_text_style: Option<DefaultTextStyle>,
    theme: MarkdownTheme,
    options: MarkdownOptions,
    default_style_prefix: Option<String>,
    style_id: u64,
    cached_text: Option<String>,
    cached_width: Option<usize>,
    cached_lines: Option<Vec<String>>,
    streaming: bool,
    /// The last render's last block, the one a stream grows and the block cache never holds: each
    /// line the wrap took on its own (after the ANSI codes still active before it) mapped to its
    /// finished lines. A new text keeps them, since each is keyed by its own text; `invalidate`
    /// drops them.
    finished_rows: Option<FinishedRows>,
    /// The last stream state's tokens, for the longer text that follows it (senpi `lastLexed`).
    last_lexed: Option<LexedMarkdown>,
}

impl Markdown {
    pub fn new(
        text: &str,
        padding_x: usize,
        padding_y: usize,
        theme: MarkdownTheme,
        default_text_style: Option<DefaultTextStyle>,
        options: MarkdownOptions,
    ) -> Self {
        Self {
            text: text.to_string(),
            padding_x,
            padding_y,
            default_text_style: default_text_style.filter(|style| !style.is_empty()),
            theme,
            options,
            default_style_prefix: None,
            style_id: NEXT_STYLE_ID.fetch_add(1, Ordering::Relaxed),
            cached_text: None,
            cached_width: None,
            cached_lines: None,
            streaming: false,
            finished_rows: None,
            last_lexed: None,
        }
    }

    /// Marks the text as a streaming intermediate state: renders skip the shared parse and
    /// render caches, whose entries would never be hit again once the next delta arrives.
    pub fn set_streaming(&mut self, streaming: bool) {
        if self.streaming != streaming {
            let finished_rows = self.finished_rows.take();
            self.streaming = streaming;
            if !streaming {
                // The finished text is rendered whole, so the last stream state is not kept.
                self.last_lexed = None;
            }
            self.invalidate();
            // A finished row depends on its own text, never on the rest of the message.
            self.finished_rows = finished_rows;
        }
    }

    pub fn set_text(&mut self, text: &str) {
        let finished_rows = self.finished_rows.take();
        self.text = text.to_string();
        self.invalidate();
        // A finished row depends on its own text, never on the rest of the message.
        self.finished_rows = finished_rows;
    }

    pub fn invalidate(&mut self) {
        self.cached_text = None;
        self.cached_width = None;
        self.cached_lines = None;
        // A theme switch can change what the same background function draws.
        self.finished_rows = None;
    }

    fn theme_id(&self) -> u64 {
        self.theme.id
    }

    fn style_id(&self) -> u64 {
        match &self.default_text_style {
            Some(_) => self.style_id,
            None => u64::MAX,
        }
    }

    pub fn render(&mut self, width: usize) -> Vec<String> {
        if let (Some(lines), Some(text), Some(cached_width)) =
            (&self.cached_lines, &self.cached_text, self.cached_width)
            && *text == self.text
            && cached_width == width
        {
            return lines.clone();
        }

        let content_width = 1.max(width.saturating_sub(self.padding_x * 2));

        if self.text.trim().is_empty() {
            let result: Vec<String> = Vec::new();
            self.cached_text = Some(self.text.clone());
            self.cached_width = Some(width);
            self.cached_lines = Some(result.clone());
            return result;
        }

        let normalized_text = self.text.replace('\t', "   ");
        // PERF-DIVERGENCE(senpi markdown.ts): upstream looks up and inserts every rendered text in
        // renderCache/parseCache; a streaming intermediate state is never rendered again once the
        // next delta lands, so it skips the content hash, both lookups and both inserts (and the
        // source and line copies they hold). The lexed tokens and rendered lines are the same.
        let cache_keys = if self.streaming {
            None
        } else {
            match self.cached_render(&normalized_text, width, content_width) {
                Ok(keys) => Some(keys),
                Err(lines) => return lines,
            }
        };

        let tokens: Arc<Vec<Token>> = match &cache_keys {
            None => Arc::new(if self.streaming {
                lex_grown_markdown(&normalized_text, self.last_lexed.take())
            } else {
                lex_markdown(&normalized_text)
            }),
            Some(keys) => {
                let cached = {
                    let mut cache = PARSE_CACHE
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    cache
                        .get(&keys.content_key)
                        .filter(|entry| *entry.source == *normalized_text)
                        .map(|entry| Arc::clone(&entry.value))
                };
                match cached {
                    Some(tokens) => tokens,
                    None => {
                        let tokens = Arc::new(lex_markdown(&normalized_text));
                        let mut cache = PARSE_CACHE
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        cache.set(
                            keys.content_key.clone(),
                            CacheEntry {
                                source: Arc::clone(&keys.source),
                                transformed: None,
                                value: Arc::clone(&tokens),
                            },
                        );
                        tokens
                    }
                }
            }
        };

        self.last_lexed = self.streaming.then(|| LexedMarkdown {
            text: normalized_text.clone(),
            tokens: Arc::clone(&tokens),
        });

        let growing_code = self
            .streaming
            .then(|| trailing_code_block(&tokens))
            .flatten();

        let bg_fn = self
            .default_text_style
            .as_ref()
            .and_then(|style| style.bg_color.clone());

        // Everything a finished block's lines depend on besides its raw source, its type and the
        // next block's type. The code block's indentation reaches the block itself, the flags the
        // inline render, and the capabilities images and links.
        let capabilities = get_capabilities();
        let images_key = match capabilities.images {
            Some(crate::terminal_capabilities::ImageProtocol::Kitty) => "kitty",
            Some(crate::terminal_capabilities::ImageProtocol::Iterm2) => "iterm2",
            None => "",
        };
        let flags = u8::from(self.options.preserve_ordered_list_markers)
            | (u8::from(self.options.preserve_backslash_escapes) << 1)
            | (u8::from(self.options.render_latex == Some(false)) << 2);
        let parameters = [
            width.to_string(),
            content_width.to_string(),
            self.padding_x.to_string(),
            self.theme
                .code_block_indent
                .clone()
                .unwrap_or_else(|| "  ".to_string()),
            flags.to_string(),
            self.theme_id().to_string(),
            self.style_id().to_string(),
            images_key.to_string(),
            u8::from(capabilities.hyperlinks).to_string(),
        ]
        .join("\u{0}");
        let key_prefix = block_key_prefix(&normalized_text, &tokens, &parameters);
        let block_context = BlockRenderContext {
            width,
            content_width,
            margin: " ".repeat(self.padding_x),
            background: bg_fn.clone(),
            growing_code,
        };

        // Every input of the last block's finished lines besides each line itself. A themed
        // background function is folded in by `style_id`, which a background change replaces.
        let rows_key = format!(
            "{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}",
            width,
            content_width,
            self.padding_x,
            self.theme_id(),
            self.style_id(),
            bg_fn.is_some()
        );

        // The block a stream still grows: the last one. It is the only block rendered with the
        // finished-row reuse and the only one never stored in the block cache, which would hold a
        // miss for every prefix of it.
        let growing_index = tokens.len().saturating_sub(1);
        let mut content_lines: Vec<String> = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            let next_type = tokens.get(index + 1).map(Token::type_name);
            if index == growing_index {
                content_lines.extend(self.render_block(
                    token,
                    next_type,
                    &block_context,
                    Some(&rows_key),
                ));
                continue;
            }
            // A block whose raw source holds an inline tag that may leave the lexer's link or
            // raw-block state on is never cached nor served from the cache: it could render
            // differently on its own than in the whole message. (`block_key_prefix` already
            // dropped every block key of a text whose tokens hold such a state.)
            let block_key = key_prefix
                .as_ref()
                .filter(|_| !LEXER_STATE_TAG.is_match(token.raw()))
                .map(|prefix| {
                    format!(
                        "{prefix}{}\u{0}{}\u{0}{}",
                        token.type_name(),
                        next_type.unwrap_or(""),
                        token.raw()
                    )
                });
            let mut cached = None;
            if let Some(key) = &block_key {
                cached = BLOCK_RENDER_CACHE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(key)
                    .map(|entry| entry.to_vec());
            }
            if let Some(lines) = cached {
                content_lines.extend(lines);
                continue;
            }
            let lines = self.render_block(token, next_type, &block_context, None);
            if let Some(key) = block_key {
                BLOCK_RENDER_CACHE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set(key, Arc::new(lines.clone()));
            }
            content_lines.extend(lines);
        }

        let empty_line = " ".repeat(width);
        let mut empty_lines: Vec<String> = Vec::new();
        for _ in 0..self.padding_y {
            let line = match &bg_fn {
                Some(bg_fn) => {
                    apply_background_to_line(&empty_line, width, &|text: &str| bg_fn(text))
                }
                None => empty_line.clone(),
            };
            empty_lines.push(line);
        }

        let mut result = empty_lines.clone();
        result.extend(content_lines);
        result.extend(empty_lines);

        self.cached_text = Some(self.text.clone());
        self.cached_width = Some(width);
        self.cached_lines = Some(result.clone());
        if let Some(keys) = cache_keys {
            let mut cache = RENDER_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.set(
                keys.render_key,
                CacheEntry {
                    source: keys.source,
                    transformed: keys.transformed,
                    value: Arc::new(result.clone()),
                },
            );
        }

        if result.is_empty() {
            vec![String::new()]
        } else {
            result
        }
    }

    /// Render, wrap and pad one block. Only the last block retains finished rows for the next delta.
    fn render_block(
        &mut self,
        token: &Token,
        next_type: Option<&str>,
        context: &BlockRenderContext<'_>,
        rows_key: Option<&str>,
    ) -> Vec<String> {
        let content_width = context.content_width;
        let rendered_lines =
            self.render_token(token, content_width, next_type, None, context.growing_code);
        let finish = |line: &str| {
            Self::finish_line(
                line,
                context.width,
                &context.margin,
                &context.margin,
                context
                    .background
                    .as_ref()
                    .map(|f| &**f as &dyn Fn(&str) -> String),
            )
        };
        let mut content_lines: Vec<String> = Vec::new();

        if let Some(key) = rows_key {
            let previous_rows = self.finished_rows.take().filter(|rows| rows.key == key);
            let mut finished_rows = HashMap::new();
            for row in &rendered_lines {
                if is_image_line(row) {
                    content_lines.push(row.clone());
                    continue;
                }
                for line in split_lines_with_ansi(row) {
                    let finished = match previous_rows
                        .as_ref()
                        .and_then(|rows| rows.lines.get(&line))
                    {
                        Some(finished) => finished.clone(),
                        None => wrap_text_with_ansi(&line, content_width)
                            .iter()
                            .map(|wrapped| finish(wrapped))
                            .collect(),
                    };
                    finished_rows.insert(line, finished.clone());
                    content_lines.extend(finished);
                }
            }
            self.finished_rows = Some(FinishedRows {
                key: key.to_owned(),
                lines: finished_rows,
            });
            return content_lines;
        }

        // Wrap lines (NO padding, NO background yet)
        let mut wrapped_lines: Vec<String> = Vec::new();
        for line in &rendered_lines {
            if is_image_line(line) {
                wrapped_lines.push(line.clone());
            } else {
                wrapped_lines.extend(wrap_text_with_ansi(line, content_width));
            }
        }
        for line in &wrapped_lines {
            content_lines.push(finish(line));
        }
        content_lines
    }

    /// One wrapped line with the block's margins, background and right padding.
    fn finish_line(
        line: &str,
        width: usize,
        left_margin: &str,
        right_margin: &str,
        bg_fn: Option<&dyn Fn(&str) -> String>,
    ) -> String {
        if is_image_line(line) {
            return line.to_string();
        }
        let line_with_margins = format!("{left_margin}{line}{right_margin}");
        match bg_fn {
            Some(bg_fn) => {
                apply_background_to_line(&line_with_margins, width, &|text: &str| bg_fn(text))
            }
            None => {
                let visible_len = visible_width(&line_with_margins);
                let padding_needed = width.saturating_sub(visible_len);
                format!("{line_with_margins}{}", " ".repeat(padding_needed))
            }
        }
    }

    /// Looks the normalized text up in the shared render cache. A hit fills this component's
    /// cache and comes back as `Err(lines)`; a miss returns the keys the caller stores under.
    fn cached_render(
        &mut self,
        normalized_text: &str,
        width: usize,
        content_width: usize,
    ) -> Result<CacheKeys, Vec<String>> {
        let normalized_content_key = content_key(normalized_text);
        let capabilities = get_capabilities();
        let images_key = match capabilities.images {
            Some(crate::terminal_capabilities::ImageProtocol::Kitty) => "kitty",
            Some(crate::terminal_capabilities::ImageProtocol::Iterm2) => "iterm2",
            None => "",
        };
        let flags = u8::from(self.options.preserve_ordered_list_markers)
            | (u8::from(self.options.preserve_backslash_escapes) << 1)
            | (u8::from(self.options.render_latex == Some(false)) << 2);
        let render_key = [
            normalized_content_key.clone(),
            width.to_string(),
            content_width.to_string(),
            self.padding_x.to_string(),
            self.padding_y.to_string(),
            self.theme
                .code_block_indent
                .clone()
                .unwrap_or_else(|| "  ".to_string()),
            flags.to_string(),
            self.theme_id().to_string(),
            self.style_id().to_string(),
            images_key.to_string(),
            u8::from(capabilities.hyperlinks).to_string(),
        ]
        .join("\u{0}");

        {
            let mut cache = RENDER_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = cache.get(&render_key)
                && *entry.source == *normalized_text
            {
                let lines = entry.value.to_vec();
                drop(cache);
                self.cached_text = Some(self.text.clone());
                self.cached_width = Some(width);
                self.cached_lines = Some(lines.clone());
                return Err(lines);
            }
        }

        Ok(CacheKeys {
            content_key: normalized_content_key,
            render_key,
            source: Arc::from(normalized_text),
            transformed: (normalized_text != self.text).then(|| Arc::from(self.text.as_str())),
        })
    }

    fn apply_default_style(&self, text: &str) -> String {
        let Some(style) = &self.default_text_style else {
            return text.to_string();
        };
        let mut styled = text.to_string();
        if let Some(color) = &style.color {
            styled = color(&styled);
        }
        if style.bold {
            styled = (self.theme.bold)(&styled);
        }
        if style.italic {
            styled = (self.theme.italic)(&styled);
        }
        if style.strikethrough {
            styled = (self.theme.strikethrough)(&styled);
        }
        if style.underline {
            styled = (self.theme.underline)(&styled);
        }
        styled
    }

    fn get_default_style_prefix(&mut self) -> String {
        if self.default_text_style.is_none() {
            return String::new();
        }
        if let Some(prefix) = &self.default_style_prefix {
            return prefix.clone();
        }
        let sentinel = "\u{0}";
        let mut styled = sentinel.to_string();
        if let Some(style) = self.default_text_style.clone() {
            if let Some(color) = &style.color {
                styled = color(&styled);
            }
            if style.bold {
                styled = (self.theme.bold)(&styled);
            }
            if style.italic {
                styled = (self.theme.italic)(&styled);
            }
            if style.strikethrough {
                styled = (self.theme.strikethrough)(&styled);
            }
            if style.underline {
                styled = (self.theme.underline)(&styled);
            }
        }
        let prefix = styled
            .find(sentinel)
            .map(|index| styled[..index].to_string())
            .unwrap_or_default();
        self.default_style_prefix = Some(prefix.clone());
        prefix
    }

    fn get_style_prefix(style_fn: &ThemeFn) -> String {
        let sentinel = "\u{0}";
        let styled = style_fn(sentinel);
        styled
            .find(sentinel)
            .map(|index| styled[..index].to_string())
            .unwrap_or_default()
    }

    /// Inline `strong`/`em`/`del` through a theme hook. The hook applies inside the surrounding
    /// style context, so a color it sets wins over the heading or default text color instead of
    /// being overridden by it.
    // The composed hook holds the surrounding context's `apply_text`, which is not `Send`/`Sync`:
    // rendering is single-threaded and `InlineStyleContext` is a per-call value, never shared.
    #[allow(clippy::arc_with_non_send_sync)]
    fn render_emphasis_hook(
        &mut self,
        tokens: &[Token],
        style_context: &InlineStyleContext,
        style_fn: &ThemeFn,
    ) -> String {
        let inner = InlineStyleContext {
            apply_text: {
                let apply = style_context.apply_text.clone();
                let style = style_fn.clone();
                Arc::new(move |text: &str| apply(&style(text)))
            },
            style_prefix: format!(
                "{}{}",
                style_context.style_prefix,
                Self::get_style_prefix(style_fn)
            ),
        };
        format!(
            "{}{}",
            style_fn(&self.render_inline_tokens(tokens, Some(&inner))),
            style_context.style_prefix
        )
    }

    fn default_inline_style_context(&mut self) -> InlineStyleContext {
        let prefix = self.get_default_style_prefix();
        let style = self.default_text_style.clone();
        let theme = self.theme.clone();
        InlineStyleContext {
            apply_text: Arc::new(move |text: &str| {
                let Some(style) = &style else {
                    return text.to_string();
                };
                let mut styled = text.to_string();
                if let Some(color) = &style.color {
                    styled = color(&styled);
                }
                if style.bold {
                    styled = (theme.bold)(&styled);
                }
                if style.italic {
                    styled = (theme.italic)(&styled);
                }
                if style.strikethrough {
                    styled = (theme.strikethrough)(&styled);
                }
                if style.underline {
                    styled = (theme.underline)(&styled);
                }
                styled
            }),
            style_prefix: prefix,
        }
    }

    fn exceeds_highlight_cap(&self, code: &str) -> bool {
        let mut newline_count = 0usize;
        for character in code.chars() {
            if character == '\n' {
                newline_count += 1;
            }
            if newline_count + 1 > MAX_HIGHLIGHT_LINES {
                return true;
            }
        }
        code.len() > MAX_HIGHLIGHT_BYTES
    }

    fn highlight_code_block(
        &self,
        code: &str,
        lang: Option<&str>,
        cacheable: bool,
    ) -> Option<Arc<Vec<String>>> {
        let highlight = self.theme.highlight_code.clone()?;
        if self.exceeds_highlight_cap(code) {
            return None;
        }
        if !cacheable {
            *HIGHLIGHT_CALL_COUNT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            return Some(Arc::new(highlight(code, lang)));
        }
        let key = format!("{}\u{0}{}\u{0}{code}", self.theme_id(), lang.unwrap_or(""));
        {
            let mut cache = HIGHLIGHT_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cached) = cache.get(&key) {
                return Some(Arc::clone(cached));
            }
        }
        *HIGHLIGHT_CALL_COUNT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        let highlighted = Arc::new(highlight(code, lang));
        let mut cache = HIGHLIGHT_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.set(key, Arc::clone(&highlighted));
        Some(highlighted)
    }

    fn render_code_block(
        &self,
        lines: &mut Vec<String>,
        code: &str,
        lang: Option<&str>,
        indent: &str,
        cacheable: bool,
    ) {
        lines.push((self.theme.code_block_border)(&format!(
            "```{}",
            lang.unwrap_or("")
        )));
        match self.highlight_code_block(code, lang, cacheable) {
            Some(highlighted) => {
                for line in highlighted.iter() {
                    lines.push(format!("{indent}{line}"));
                }
            }
            None => {
                if self.theme.highlight_code.is_some() && self.exceeds_highlight_cap(code) {
                    lines.push(format!(
                        "{indent}{}",
                        (self.theme.code_block)(
                            "[syntax highlighting skipped: code block too large]"
                        )
                    ));
                }
                for code_line in code.split('\n') {
                    lines.push(format!("{indent}{}", (self.theme.code_block)(code_line)));
                }
            }
        }
        lines.push((self.theme.code_block_border)("```"));
    }

    fn render_token(
        &mut self,
        token: &Token,
        width: usize,
        next_token_type: Option<&str>,
        style_context: Option<InlineStyleContext>,
        growing_code: Option<&Token>,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();

        match token {
            Token::Heading { depth, tokens, .. } => {
                let heading_prefix = format!("{} ", "#".repeat(*depth as usize));
                let theme = self.theme.clone();
                let heading_style_fn: ThemeFn = if *depth == 1 {
                    Arc::new(move |text: &str| {
                        (theme.heading)(&(theme.bold)(&(theme.underline)(text)))
                    })
                } else {
                    Arc::new(move |text: &str| (theme.heading)(&(theme.bold)(text)))
                };
                let heading_style_context = InlineStyleContext {
                    apply_text: {
                        let style_fn = heading_style_fn.clone();
                        Arc::new(move |text: &str| style_fn(text))
                    },
                    style_prefix: Self::get_style_prefix(&heading_style_fn),
                };
                let heading_text =
                    self.render_inline_tokens(tokens.tokens(), Some(&heading_style_context));
                let styled_heading = if *depth >= 3 {
                    format!("{}{}", heading_style_fn(&heading_prefix), heading_text)
                } else {
                    heading_text
                };
                lines.push(styled_heading);
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::Paragraph { tokens, .. } => {
                let paragraph_text =
                    self.render_inline_tokens(tokens.tokens(), style_context.as_ref());
                lines.push(paragraph_text);
                if next_token_type.is_some_and(|value| value != "list" && value != "space") {
                    lines.push(String::new());
                }
            }

            Token::LatexBlock { raw, text } => {
                let formula = if self.options.render_latex == Some(false) {
                    raw.trim().to_string()
                } else {
                    latex_to_unicode(text)
                };
                lines.push(match &style_context {
                    Some(context) => (context.apply_text)(&formula),
                    None => self.apply_default_style(&formula),
                });
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::Text { tokens, .. } => {
                let resolved = style_context
                    .clone()
                    .unwrap_or_else(|| self.default_inline_style_context());
                let inner: &[Token] = match tokens {
                    Some(inline) => inline.tokens(),
                    None => std::slice::from_ref(token),
                };
                lines.push(self.render_inline_tokens(inner, Some(&resolved)));
            }

            Token::Code { text, lang, .. } => {
                let indent = self
                    .theme
                    .code_block_indent
                    .clone()
                    .unwrap_or_else(|| "  ".to_string());
                let cacheable = !growing_code.is_some_and(|growing| std::ptr::eq(growing, token));
                self.render_code_block(&mut lines, text, lang.as_deref(), &indent, cacheable);
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::List { .. } => {
                let list_lines =
                    self.render_list(token, 0, width, style_context.as_ref(), growing_code);
                lines.extend(list_lines);
            }

            Token::Table { .. } => {
                let table_lines =
                    self.render_table(token, width, next_token_type, style_context.as_ref());
                lines.extend(table_lines);
            }

            Token::Blockquote { tokens, .. } => {
                let theme = self.theme.clone();
                let quote_style: ThemeFn =
                    Arc::new(move |text: &str| (theme.quote)(&(theme.italic)(text)));
                let quote_style_prefix = Self::get_style_prefix(&quote_style);
                let apply_quote_style = {
                    let prefix = quote_style_prefix.clone();
                    let style = quote_style.clone();
                    move |line: &str| {
                        if prefix.is_empty() {
                            return style(line);
                        }
                        let with_style = line.replace("\u{1b}[0m", &format!("\u{1b}[0m{prefix}"));
                        style(&with_style)
                    }
                };

                let quote_content_width = 1.max(width.saturating_sub(2));
                let quote_inline_style_context = InlineStyleContext {
                    apply_text: Arc::new(|text: &str| text.to_string()),
                    style_prefix: quote_style_prefix.clone(),
                };
                let mut rendered_quote_lines: Vec<String> = Vec::new();
                for index in 0..tokens.len() {
                    let next = tokens.get(index + 1).map(Token::type_name);
                    rendered_quote_lines.extend(self.render_token(
                        &tokens[index],
                        quote_content_width,
                        next,
                        Some(InlineStyleContext {
                            apply_text: quote_inline_style_context.apply_text.clone(),
                            style_prefix: quote_inline_style_context.style_prefix.clone(),
                        }),
                        growing_code,
                    ));
                }

                while rendered_quote_lines
                    .last()
                    .is_some_and(|line| line.is_empty())
                {
                    rendered_quote_lines.pop();
                }

                for quote_line in &rendered_quote_lines {
                    let styled_line = apply_quote_style(quote_line);
                    for wrapped_line in wrap_text_with_ansi(&styled_line, quote_content_width) {
                        lines.push(format!(
                            "{}{wrapped_line}",
                            (self.theme.quote_border)("\u{2502} ")
                        ));
                    }
                }
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::Hr { .. } => {
                lines.push((self.theme.hr)(&"\u{2500}".repeat(width.min(80))));
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::Html { raw, .. } => {
                lines.push(self.apply_default_style(raw.trim()));
            }

            Token::Space { .. } => {
                lines.push(String::new());
            }

            Token::Escape { text, .. }
            | Token::Link { text, .. }
            | Token::Image { text, .. }
            | Token::Strong { text, .. }
            | Token::Em { text, .. }
            | Token::Codespan { text, .. }
            | Token::Del { text, .. }
            | Token::LatexInline { text, .. }
            | Token::LatexLiteral { text, .. }
            | Token::ListItem { text, .. } => lines.push(text.clone()),
            Token::Checkbox { .. } | Token::Def { .. } | Token::Br { .. } => {}
        }

        lines
    }

    fn render_inline_tokens(
        &mut self,
        tokens: &[Token],
        style_context: Option<&InlineStyleContext>,
    ) -> String {
        let resolved = match style_context {
            Some(context) => context.clone(),
            None => self.default_inline_style_context(),
        };
        let apply_text = resolved.apply_text.clone();
        let style_prefix = resolved.style_prefix.clone();
        let apply_text_with_newlines = |text: &str| {
            text.split('\n')
                .map(|segment| apply_text(segment))
                .collect::<Vec<String>>()
                .join("\n")
        };

        let mut result = String::new();
        for token in tokens {
            match token {
                Token::Escape { raw, text } => {
                    let value = if self.options.preserve_backslash_escapes {
                        raw
                    } else {
                        text
                    };
                    result.push_str(&apply_text_with_newlines(value));
                }
                Token::Text { text, tokens, .. } => match tokens {
                    Some(inline) if !inline.tokens().is_empty() => {
                        result
                            .push_str(&self.render_inline_tokens(inline.tokens(), Some(&resolved)));
                    }
                    _ => result.push_str(&apply_text_with_newlines(text)),
                },
                Token::Paragraph { tokens, .. } => {
                    result.push_str(&self.render_inline_tokens(tokens.tokens(), Some(&resolved)));
                }
                Token::Strong { tokens, .. } => {
                    if let Some(strong) = self.theme.strong.clone() {
                        result.push_str(&self.render_emphasis_hook(
                            tokens.tokens(),
                            &resolved,
                            &strong,
                        ));
                    } else {
                        let content = self.render_inline_tokens(tokens.tokens(), Some(&resolved));
                        result.push_str(&(self.theme.bold)(&content));
                        result.push_str(&style_prefix);
                    }
                }
                Token::Em { tokens, .. } => {
                    if let Some(emphasis) = self.theme.emphasis.clone() {
                        result.push_str(&self.render_emphasis_hook(
                            tokens.tokens(),
                            &resolved,
                            &emphasis,
                        ));
                    } else {
                        let content = self.render_inline_tokens(tokens.tokens(), Some(&resolved));
                        result.push_str(&(self.theme.italic)(&content));
                        result.push_str(&style_prefix);
                    }
                }
                Token::Codespan { text, .. } => {
                    result.push_str(&(self.theme.code)(text));
                    result.push_str(&style_prefix);
                }
                Token::LatexInline { raw, text } => {
                    let value = if self.options.render_latex == Some(false) {
                        raw.clone()
                    } else {
                        latex_to_unicode(text)
                    };
                    result.push_str(&apply_text_with_newlines(&value));
                }
                Token::LatexLiteral { text, .. } => {
                    result.push_str(&apply_text_with_newlines(text));
                }
                Token::Link {
                    tokens, href, text, ..
                } => {
                    let link_text = self.render_inline_tokens(tokens.tokens(), Some(&resolved));
                    let styled_link = (self.theme.link)(&(self.theme.underline)(&link_text));
                    if get_capabilities().hyperlinks && is_absolute_link_target(href) {
                        result.push_str(&hyperlink(&styled_link, href));
                        result.push_str(&style_prefix);
                    } else {
                        let href_for_comparison = href.strip_prefix("mailto:").unwrap_or(href);
                        if text == href || text == href_for_comparison {
                            result.push_str(&styled_link);
                            result.push_str(&style_prefix);
                        } else {
                            result.push_str(&styled_link);
                            result.push_str(&(self.theme.link_url)(&format!(" ({href})")));
                            result.push_str(&style_prefix);
                        }
                    }
                }
                Token::Br { .. } => result.push('\n'),
                Token::Del { tokens, .. } => {
                    if let Some(deleted) = self.theme.deleted.clone() {
                        result.push_str(&self.render_emphasis_hook(
                            tokens.tokens(),
                            &resolved,
                            &deleted,
                        ));
                    } else {
                        let content = self.render_inline_tokens(tokens.tokens(), Some(&resolved));
                        result.push_str(&(self.theme.strikethrough)(&content));
                        result.push_str(&style_prefix);
                    }
                }
                Token::Html { raw, .. } => result.push_str(&apply_text_with_newlines(raw)),
                other => {
                    let raw = other.raw().to_string();
                    result.push_str(&apply_text_with_newlines(&raw));
                }
            }
        }

        while !style_prefix.is_empty() && result.ends_with(&style_prefix) {
            result.truncate(result.len() - style_prefix.len());
        }
        result
    }

    fn ordered_list_marker(&self, item: &Token) -> Option<String> {
        let raw = item.raw();
        ORDERED_LIST_MARKER
            .exec(raw)
            .map(|captures| format!("{} ", captures.group_or(1, "")))
    }

    fn unordered_list_marker(&self, item: &Token) -> Option<String> {
        let raw = item.raw();
        UNORDERED_LIST_MARKER
            .exec(raw)
            .map(|captures| format!("{} ", captures.group_or(1, "")))
    }

    fn render_list(
        &mut self,
        token: &Token,
        depth: usize,
        width: usize,
        style_context: Option<&InlineStyleContext>,
        growing_code: Option<&Token>,
    ) -> Vec<String> {
        let Token::List {
            items,
            ordered,
            start,
            loose,
            ..
        } = token
        else {
            return Vec::new();
        };
        let mut lines: Vec<String> = Vec::new();
        let indent = "    ".repeat(depth);
        let start_number = *start;

        for (index, item) in items.iter().enumerate() {
            let is_last_item = index == items.len() - 1;
            let bullet = if *ordered {
                if self.options.preserve_ordered_list_markers {
                    self.ordered_list_marker(item)
                        .unwrap_or_else(|| format!("{}. ", start_number + index as u32))
                } else {
                    format!("{}. ", start_number + index as u32)
                }
            } else if self.options.preserve_ordered_list_markers {
                self.unordered_list_marker(item)
                    .unwrap_or_else(|| "- ".to_string())
            } else {
                "- ".to_string()
            };
            let (task, checked, item_tokens) = match item {
                Token::ListItem {
                    task,
                    checked,
                    tokens,
                    ..
                } => (*task, *checked, tokens.as_slice()),
                _ => (false, false, &[][..]),
            };
            let task_marker = if task {
                format!("[{}] ", if checked { "x" } else { " " })
            } else {
                String::new()
            };
            let marker = format!("{bullet}{task_marker}");
            let first_prefix = format!("{indent}{}", (self.theme.list_bullet)(&marker));
            let continuation_prefix = format!("{indent}{}", " ".repeat(visible_width(&marker)));
            let item_width = 1.max(width.saturating_sub(visible_width(&first_prefix)));
            let mut rendered_any_line = false;

            for item_token in item_tokens {
                if let Token::List { .. } = item_token {
                    lines.extend(self.render_list(
                        item_token,
                        depth + 1,
                        width,
                        style_context,
                        growing_code,
                    ));
                    rendered_any_line = true;
                    continue;
                }
                let item_lines = self.render_token(
                    item_token,
                    item_width,
                    None,
                    style_context.cloned(),
                    growing_code,
                );
                for line in item_lines {
                    for wrapped_line in wrap_text_with_ansi(&line, item_width) {
                        let line_prefix = if rendered_any_line {
                            continuation_prefix.clone()
                        } else {
                            first_prefix.clone()
                        };
                        lines.push(format!("{line_prefix}{wrapped_line}"));
                        rendered_any_line = true;
                    }
                }
            }

            if !rendered_any_line {
                lines.push(first_prefix);
            }

            if *loose && !is_last_item {
                lines.push(String::new());
            }
        }

        lines
    }

    fn get_longest_word_width(&self, text: &str, max_width: Option<usize>) -> usize {
        let mut longest = 0usize;
        for word in text.split_whitespace() {
            if !word.is_empty() {
                longest = longest.max(visible_width(word));
            }
        }
        match max_width {
            Some(max_width) => longest.min(max_width),
            None => longest,
        }
    }

    fn wrap_cell_text(&self, text: &str, max_width: usize, style_prefix: &str) -> Vec<String> {
        let lines = wrap_text_with_ansi(text, 1.max(max_width));
        let count = lines.len();
        lines
            .into_iter()
            .enumerate()
            .map(|(index, line)| {
                let style_reset = if index < count - 1 {
                    "\u{1b}[22;23;24;25;27;28;29;39m"
                } else {
                    ""
                };
                format!("{line}{style_reset}{style_prefix}")
            })
            .collect()
    }

    fn render_table(
        &mut self,
        token: &Token,
        available_width: usize,
        next_token_type: Option<&str>,
        style_context: Option<&InlineStyleContext>,
    ) -> Vec<String> {
        let Token::Table {
            header, rows, raw, ..
        } = token
        else {
            return Vec::new();
        };
        let mut lines: Vec<String> = Vec::new();
        let num_cols = header.len();
        if num_cols == 0 {
            return lines;
        }

        let border_overhead = 3 * num_cols + 1;
        let available_for_cells = available_width as i64 - border_overhead as i64;
        if available_for_cells < num_cols as i64 {
            let mut fallback_lines = if raw.is_empty() {
                Vec::new()
            } else {
                wrap_text_with_ansi(raw, available_width)
            };
            if next_token_type.is_some_and(|value| value != "space") {
                fallback_lines.push(String::new());
            }
            return fallback_lines;
        }
        let available_for_cells = available_for_cells as usize;

        let max_unbroken_word_width = 30usize;
        let mut natural_widths: Vec<usize> = vec![0; num_cols];
        let mut min_word_widths: Vec<usize> = vec![0; num_cols];
        let mut header_texts: Vec<String> = Vec::with_capacity(num_cols);
        for (index, cell) in header.iter().enumerate() {
            let header_text = self.render_cell_tokens(&cell.tokens, style_context);
            natural_widths[index] = visible_width(&header_text);
            min_word_widths[index] =
                1.max(self.get_longest_word_width(&header_text, Some(max_unbroken_word_width)));
            header_texts.push(header_text);
        }
        let mut row_texts: Vec<Vec<String>> = Vec::with_capacity(rows.len());
        for row in rows {
            let mut cell_texts: Vec<String> = Vec::with_capacity(row.len());
            for (index, cell) in row.iter().enumerate() {
                let cell_text = self.render_cell_tokens(&cell.tokens, style_context);
                natural_widths[index] = natural_widths[index].max(visible_width(&cell_text));
                min_word_widths[index] = min_word_widths[index]
                    .max(self.get_longest_word_width(&cell_text, Some(max_unbroken_word_width)));
                cell_texts.push(cell_text);
            }
            row_texts.push(cell_texts);
        }

        let mut min_column_widths = min_word_widths.clone();
        let mut min_cells_width: usize = min_column_widths.iter().sum();

        if min_cells_width > available_for_cells {
            min_column_widths = vec![1; num_cols];
            let remaining = available_for_cells.saturating_sub(num_cols);
            if remaining > 0 {
                let total_weight: usize = min_word_widths
                    .iter()
                    .map(|width| width.saturating_sub(1))
                    .sum();
                let growth: Vec<usize> = min_word_widths
                    .iter()
                    .map(|width| {
                        let weight = width.saturating_sub(1);
                        (weight * remaining).checked_div(total_weight).unwrap_or(0)
                    })
                    .collect();
                for index in 0..num_cols {
                    min_column_widths[index] += growth[index];
                }
                let allocated: usize = growth.iter().sum();
                let mut leftover = remaining - allocated;
                let mut index = 0;
                while leftover > 0 && index < num_cols {
                    min_column_widths[index] += 1;
                    leftover -= 1;
                    index += 1;
                }
            }
            min_cells_width = min_column_widths.iter().sum();
        }

        let total_natural_width: usize = natural_widths.iter().sum::<usize>() + border_overhead;
        let column_widths: Vec<usize>;
        if total_natural_width <= available_width {
            column_widths = natural_widths
                .iter()
                .enumerate()
                .map(|(index, width)| (*width).max(min_column_widths[index]))
                .collect();
        } else {
            let total_grow_potential: usize = natural_widths
                .iter()
                .enumerate()
                .map(|(index, width)| width.saturating_sub(min_column_widths[index]))
                .sum();
            let extra_width = available_for_cells.saturating_sub(min_cells_width);
            let mut widths: Vec<usize> = min_column_widths
                .iter()
                .enumerate()
                .map(|(index, min_width)| {
                    let natural_width = natural_widths[index];
                    let min_width_delta = natural_width.saturating_sub(*min_width);
                    let grow = (min_width_delta * extra_width)
                        .checked_div(total_grow_potential)
                        .unwrap_or(0);
                    min_width + grow
                })
                .collect();
            let allocated: usize = widths.iter().sum();
            let mut remaining = available_for_cells.saturating_sub(allocated);
            while remaining > 0 {
                let mut grew = false;
                for index in 0..num_cols {
                    if remaining == 0 {
                        break;
                    }
                    if widths[index] < natural_widths[index] {
                        widths[index] += 1;
                        remaining -= 1;
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
            column_widths = widths;
        }

        let top_border_cells: Vec<String> = column_widths
            .iter()
            .map(|width| "\u{2500}".repeat(*width))
            .collect();
        lines.push(format!(
            "\u{250c}\u{2500}{}\u{2500}\u{2510}",
            top_border_cells.join("\u{2500}\u{252c}\u{2500}")
        ));

        let style_prefix = style_context
            .map(|context| context.style_prefix.clone())
            .unwrap_or_default();
        let header_cell_lines: Vec<Vec<String>> = header_texts
            .iter()
            .enumerate()
            .map(|(index, text)| self.wrap_cell_text(text, column_widths[index], &style_prefix))
            .collect();
        let header_line_count = header_cell_lines.iter().map(Vec::len).max().unwrap_or(0);

        for line_index in 0..header_line_count {
            let row_parts: Vec<String> = header_cell_lines
                .iter()
                .enumerate()
                .map(|(column_index, cell_lines)| {
                    let text = cell_lines.get(line_index).cloned().unwrap_or_default();
                    let padded = format!(
                        "{text}{}",
                        " ".repeat(
                            column_widths[column_index].saturating_sub(visible_width(&text))
                        )
                    );
                    (self.theme.bold)(&padded)
                })
                .collect();
            lines.push(format!(
                "\u{2502} {} \u{2502}",
                row_parts.join(" \u{2502} ")
            ));
        }

        let separator_cells: Vec<String> = column_widths
            .iter()
            .map(|width| "\u{2500}".repeat(*width))
            .collect();
        let separator_line = format!(
            "\u{251c}\u{2500}{}\u{2500}\u{2524}",
            separator_cells.join("\u{2500}\u{253c}\u{2500}")
        );
        lines.push(separator_line.clone());

        for (row_index, row) in row_texts.iter().enumerate() {
            let row_cell_lines: Vec<Vec<String>> = row
                .iter()
                .enumerate()
                .map(|(index, text)| self.wrap_cell_text(text, column_widths[index], &style_prefix))
                .collect();
            let row_line_count = row_cell_lines.iter().map(Vec::len).max().unwrap_or(0);
            for line_index in 0..row_line_count {
                let row_parts: Vec<String> = row_cell_lines
                    .iter()
                    .enumerate()
                    .map(|(column_index, cell_lines)| {
                        let text = cell_lines.get(line_index).cloned().unwrap_or_default();
                        format!(
                            "{text}{}",
                            " ".repeat(
                                column_widths[column_index].saturating_sub(visible_width(&text))
                            )
                        )
                    })
                    .collect();
                lines.push(format!(
                    "\u{2502} {} \u{2502}",
                    row_parts.join(" \u{2502} ")
                ));
            }
            if row_index < rows.len() - 1 {
                lines.push(separator_line.clone());
            }
        }

        let bottom_border_cells: Vec<String> = column_widths
            .iter()
            .map(|width| "\u{2500}".repeat(*width))
            .collect();
        lines.push(format!(
            "\u{2514}\u{2500}{}\u{2500}\u{2518}",
            bottom_border_cells.join("\u{2500}\u{2534}\u{2500}")
        ));

        if next_token_type.is_some_and(|value| value != "space") {
            lines.push(String::new());
        }
        lines
    }

    fn render_cell_tokens(
        &mut self,
        inline: &crate::components::markdown_token::Inline,
        style_context: Option<&InlineStyleContext>,
    ) -> String {
        self.render_inline_tokens(inline.tokens(), style_context)
    }
}

static ORDERED_LIST_MARKER: LazyLock<crate::components::markdown_helpers::Rule> =
    LazyLock::new(|| {
        crate::components::markdown_helpers::Rule::new(r"^(?: {0,3})(\d{1,9}[.)])[ \t]+", "")
    });
static UNORDERED_LIST_MARKER: LazyLock<crate::components::markdown_helpers::Rule> =
    LazyLock::new(|| {
        crate::components::markdown_helpers::Rule::new(
            r"^(?: {0,3})([-+*])(?:[ \t]+|(?=\r?\n|$))",
            "",
        )
    });

fn trailing_code_block(tokens: &[Token]) -> Option<&Token> {
    match tokens.last()? {
        Token::List { items, .. } => match items.last()? {
            Token::ListItem { tokens, .. } => trailing_code_block(tokens),
            _ => None,
        },
        Token::Blockquote { tokens, .. } => trailing_code_block(tokens),
        token @ Token::Code { .. } => Some(token),
        _ => None,
    }
}

fn trim_partial_closing_fences(tokens: &mut [Token]) {
    let Some(last) = tokens.last_mut() else {
        return;
    };
    match last {
        Token::List { items, .. } => {
            if let Some(Token::ListItem { tokens, .. }) = items.last_mut() {
                trim_partial_closing_fences(tokens);
            }
            return;
        }
        Token::Blockquote { tokens, .. } => {
            trim_partial_closing_fences(tokens);
            return;
        }
        Token::Code { .. } => {}
        _ => return,
    }
    let raw = last.raw().to_string();
    let marker = FENCE_MARKER
        .exec(&raw)
        .map(|captures| captures.group_or(1, "").to_string());
    let Some(marker) = marker else {
        return;
    };
    let last_line = raw.split('\n').next_back().unwrap_or("").to_string();
    if last_line.is_empty() || last_line.len() >= marker.len() {
        return;
    }
    let first = marker.chars().next().unwrap_or('`');
    if last_line != first.to_string().repeat(last_line.chars().count()) {
        return;
    }
    if let Token::Code { text, .. } = last {
        let trimmed = text
            .get(..text.len().saturating_sub(last_line.len()))
            .unwrap_or("")
            .to_string();
        let trimmed = trimmed.strip_suffix('\n').unwrap_or(&trimmed).to_string();
        *text = trimmed;
    }
}

static FENCE_MARKER: LazyLock<crate::components::markdown_helpers::Rule> =
    LazyLock::new(|| crate::components::markdown_helpers::Rule::new(r"^(`{3,}|~{3,})", ""));

#[cfg(test)]
mod cache_tests {
    use super::{
        Markdown, MarkdownOptions, MarkdownTheme, ThemeFn, lex_markdown, settled_blocks,
        token_tree_bytes,
    };
    use crate::components::markdown_token::{Align, Inline, TableCell, Token};
    use std::sync::Arc;

    fn plain_theme() -> MarkdownTheme {
        let style: ThemeFn = Arc::new(|text: &str| text.to_string());
        MarkdownTheme {
            id: 9_202,
            heading: Arc::clone(&style),
            link: Arc::clone(&style),
            link_url: Arc::clone(&style),
            code: Arc::clone(&style),
            code_block: Arc::clone(&style),
            code_block_border: Arc::clone(&style),
            quote: Arc::clone(&style),
            quote_border: Arc::clone(&style),
            hr: Arc::clone(&style),
            list_bullet: Arc::clone(&style),
            bold: Arc::clone(&style),
            italic: Arc::clone(&style),
            strikethrough: Arc::clone(&style),
            underline: Arc::clone(&style),
            strong: None,
            emphasis: None,
            deleted: None,
            highlight_code: None,
            code_block_indent: None,
        }
    }

    #[test]
    fn drops_the_last_lexed_state_when_streaming_ends() {
        let mut markdown = Markdown::new("", 0, 0, plain_theme(), None, MarkdownOptions::default());
        markdown.set_streaming(true);
        markdown.set_text("# Title\n\nbody");
        let _ = markdown.render(40);
        assert!(markdown.last_lexed.is_some());
        markdown.set_streaming(false);
        assert!(markdown.last_lexed.is_none());
    }

    #[test]
    fn settled_blocks_reports_the_leading_blocks_and_refuses_definitions() {
        let text = "# Title\n\nfirst\n\n- a\n- b\n\nsecond [ref]\n\nthird";
        let tokens = lex_markdown(text);
        let (count, end) = settled_blocks(text, &tokens).expect("leading blocks are settled");
        assert_eq!(count, tokens.len() - 1);
        assert_eq!(end, text.find("third").expect("last block"));
        assert!(text[..end].starts_with("# Title\n\nfirst"));
        assert!(!text[..end].contains("third"));

        let with_definition = format!("{text}\n\n[ref]: https://example.com");
        let tokens = lex_markdown(&with_definition);
        assert!(settled_blocks(&with_definition, &tokens).is_none());
    }

    #[test]
    fn counts_nested_table_and_link_strings_in_utf16_bytes() {
        let link = Token::Link {
            raw: "R".into(),
            href: "ab".into(),
            title: Some("t".into()),
            text: "x".into(),
            tokens: Inline::Resolved(vec![Token::Text {
                raw: "界".into(),
                text: "z".into(),
                tokens: None,
                escaped: false,
            }]),
            autolink: false,
        };
        let table = Token::Table {
            raw: "table".into(),
            header: vec![TableCell {
                text: "😀".into(),
                tokens: Inline::Resolved(vec![link]),
                header: true,
                align: Align::None,
            }],
            align: vec![Align::None],
            rows: vec![vec![TableCell {
                text: "q".into(),
                tokens: Inline::Resolved(Vec::new()),
                header: false,
                align: Align::None,
            }]],
        };
        assert_eq!(token_tree_bytes(&[table]), 30);
    }
}
