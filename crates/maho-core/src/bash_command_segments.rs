//! Port of `permission-system/bash-command-segments.ts` (senpi v2026.11.19-5, senpi#4309, senpi#5349, senpi#9638).
//!
//! Splits a shell command into the simple commands it would run, so the `bash` permission decision
//! and the kill guard can judge every one of them, not only the first.
//!
//! The lexer follows bash's word and operator rules closely enough to find each simple command:
//! `;`, `&&`, `||`, `|`, `|&`, `&` and line breaks end one; subshells `( … )`, command substitution
//! `$( … )` and backticks, process substitution `<( … )` / `>( … )`, `${ … }` and `$(( … ))` and the
//! bodies of unquoted here-documents are searched for the commands they run; redirections and their
//! targets are dropped. Every command name is then normalized: leading assignments and reserved
//! words are skipped, a path is reduced to its basename, and a wrapper (`env`, `sudo`, `xargs`,
//! `bash -c`, `find -exec`, …) yields both its own name and the command it runs.
//!
//! Anything the lexer does not understand (an unterminated quote, a `case`, a function definition,
//! a command name built by an expansion, an unknown wrapper option) makes the whole command
//! `unparsed`, and the caller must not let any command-specific rule allow it.
//!
//! The TS module throws `Unparsed` and keeps the step counter in module state; here every scan
//! returns `Result<_, Unparsed>` and the counter lives in the per-call [`State`]. Indices are over
//! `char`s instead of UTF-16 code units; every delimiter the lexer inspects is ASCII.

use std::{cell::Cell, collections::BTreeMap, rc::Rc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BashCommandAnalysis {
    Parsed { segments: Vec<Vec<String>> },
    Unparsed,
}

/// One word of a simple command after quote removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BashCommandWord {
    pub text: String,
    /// Part of the word comes from an expansion or a glob, so its runtime value is unknown.
    pub dynamic: bool,
    /// Part of the word was quoted or escaped.
    pub quoted: bool,
    /// The text before the word's first expansion (all of `text` for a literal word): `-$G` has `-`.
    pub literal_prefix: String,
}

/// A wrapper (`sudo`, `env -i`, `bash -c`, `xargs`, ...) around a simple command, with its own words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BashCommandWrapper {
    pub name: String,
    pub words: Vec<BashCommandWord>,
}

/// One simple command a bash call would run, with the words the permission lines are made of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BashCommandSegment {
    /// Basename of the command word.
    pub name: String,
    /// The command word as written (`/usr/bin/pkill`, `./kill`, `kill`).
    pub name_spelling: String,
    pub name_is_path: bool,
    /// The words after the name; empty for a wrapper's own entry, whose wrapped command is its own segment.
    pub words: Vec<BashCommandWord>,
    /// Wrappers around this command, outermost first.
    pub wrappers: Vec<BashCommandWrapper>,
    /// Commands in the same shell pipeline share this number.
    pub pipeline: usize,
    /// Pipelines containing a shell wrapper that runs this command.
    pub pipeline_ancestors: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BashCommandWordsAnalysis {
    Parsed { segments: Vec<BashCommandSegment> },
    Unparsed,
}

#[derive(Clone, Debug, Default)]
struct Word {
    text: String,
    /// Part of the word comes from an expansion or a glob, so its runtime value is unknown.
    dynamic: bool,
    /// Part of the word was quoted or escaped, so it is never a reserved word or an operator.
    quoted: bool,
    /// Length (in chars) of the leading text that is plain: only it can name an assignment.
    plain_prefix: usize,
    plain_ended: bool,
    /// An unquoted `{` that brace expansion may turn into several words.
    brace: bool,
    /// An unquoted `*`, `?` or `[` that pathname expansion may replace.
    glob: bool,
    /// Byte offset in `text` before the first expansion; `None` while the word has none.
    dynamic_at: Option<usize>,
    /// The word as the shell builds it, with each expansion kept apart.
    parts: Vec<BashWordPart>,
}

/// Plain text of a word, or an expansion as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BashWordPart {
    Text(String),
    /// `$X` has a name, `${X:-word}` a name and the `rest` `:-word`.
    Expansion {
        raw: String,
        name: Option<String>,
        rest: Option<String>,
    },
}
impl BashWordPart {
    /// The part as the command spells it.
    pub fn as_written(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Expansion { raw, .. } => raw,
        }
    }
}

/// What brace expansion reads: an unquoted `{`, `,` or `}` stands in [`BashWordPart::Text`] as one of these.
pub const BRACE_OPEN: char = '\u{E002}';
pub const BRACE_COMMA: char = '\u{E003}';
pub const BRACE_CLOSE: char = '\u{E004}';

/// `text` with the brace signs as written.
pub fn plain_braces(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            BRACE_OPEN => '{',
            BRACE_COMMA => ',',
            BRACE_CLOSE => '}',
            other => other,
        })
        .collect()
}

/// One word the shell reads anywhere in a command: an argument, a redirection target, a value, a loop item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BashReadWord {
    pub parts: Vec<BashWordPart>,
    /// The name of its simple command, empty for the name itself and what stands before it.
    pub program: String,
    /// It stands in a text no shell is seen to run, so it may be prose.
    pub guess: bool,
}

/// What [`read_bash_words`] answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BashReadWords {
    pub words: Vec<BashReadWord>,
    /// False when some of the command could not be read to its end, so `words` may lack some.
    pub complete: bool,
}

struct LexedSegment {
    words: Vec<Word>,
    pipeline: usize,
}

/// What one pipeline shows the reader: whether a shell runs in it, and the texts it may be given to run.
#[derive(Default)]
struct PipelineScripts {
    shell: bool,
    scripts: Vec<String>,
}

/// Every word one command reads, for [`read_bash_words`].
struct WordReader {
    words: Vec<BashReadWord>,
    /// The texts read words come from now are a guess.
    guess: bool,
    complete: bool,
    pipelines: BTreeMap<usize, PipelineScripts>,
}
impl WordReader {
    fn add(&mut self, parts: Vec<BashWordPart>, program: &str) {
        self.words.push(BashReadWord {
            parts,
            program: program.to_owned(),
            guess: self.guess,
        });
    }

    fn add_word(&mut self, word: &Word, pipeline: usize, program: &str) {
        self.add(word.parts.clone(), program);
        let written: String = word.parts.iter().map(BashWordPart::as_written).collect();
        let text = plain_braces(&written);
        let expands = word
            .parts
            .iter()
            .any(|part| matches!(part, BashWordPart::Expansion { .. }));
        // A command whose name only the shell will know can be a shell.
        if runs_scripts(&text) || (expands && program.is_empty()) {
            self.pipelines.entry(pipeline).or_default().shell = true;
        }
        if word.quoted
            && text
                .chars()
                .any(|ch| ch.is_whitespace() || ";&|<>()$`'\"\\=".contains(ch))
        {
            self.script(text, pipeline);
        }
    }

    fn script(&mut self, text: String, pipeline: usize) {
        self.pipelines
            .entry(pipeline)
            .or_default()
            .scripts
            .push(text);
    }

    /// The words of a text that cannot be split into commands, each on its own.
    fn add_loose(&mut self, text: &str) {
        for word in text.split(|ch: char| ch.is_whitespace() || ";&|<>(){}'\"`".contains(ch)) {
            if !word.is_empty() {
                self.words.push(BashReadWord {
                    parts: vec![BashWordPart::Text(word.to_owned())],
                    program: String::new(),
                    guess: true,
                });
            }
        }
    }

    /// The texts found since the last call. Without a shell in its pipeline, a text is only a guess.
    fn take_scripts(&mut self) -> Vec<(String, bool)> {
        let outer_guess = self.guess;
        std::mem::take(&mut self.pipelines)
            .into_values()
            .flat_map(|pipeline| {
                let guess = outer_guess || !pipeline.shell;
                pipeline.scripts.into_iter().map(move |text| (text, guess))
            })
            .collect()
    }
}

/// Collects the simple commands of one command, in source order. With a `reader`, the lexer reads on where it
/// would otherwise refuse the command, because the reader needs each word and not which command has it.
#[derive(Default)]
struct SegmentSink {
    segments: Vec<LexedSegment>,
    reader: Option<WordReader>,
}

#[derive(Debug)]
struct Unparsed;
type Lex<T> = Result<T, Unparsed>;

const MAX_DEPTH: usize = 12;
/// Longer commands are not lexed at all: they are `unparsed`, so only a `*` rule can decide them.
pub const MAX_COMMAND_LENGTH: usize = 64 * 1024;
/// Total characters the lexer may visit across every nested scan of one command before giving up.
const MAX_STEPS: usize = 4_000_000;
/// Characters the word reader may visit for one command: a longer read is not `complete`.
const MAX_READ_STEPS: usize = 400_000;
/// Quotes, substitutions and `${…}` one scan may stand inside of. Upstream recurses until the JS stack
/// overflows and catches the RangeError; Rust cannot, so the nesting is bounded explicitly.
const MAX_SCAN_NESTING: usize = 128;
/// Commands a command may nest through wrappers (`env`, `nice`, `timeout`, `xargs`, `find -exec`)
/// and inline scripts (`eval`, `sh -c`, `su -c`, `trap`). Upstream recurses until the JS stack
/// overflows and catches the RangeError as `unparsed`; Rust cannot catch a stack overflow, so the
/// nesting is bounded explicitly and a deeper chain is `unparsed` too.
const MAX_WRAPPER_DEPTH: usize = 64;
/// Words a best-effort candidate needs: the longest `BashArity` prefix is three words.
const CANDIDATE_WORDS: usize = 3;
/// Words all entries of one command may materialize across their lines and wrapper lists. Every
/// entry clones its own words and the words of the wrappers around it, so a deeply wrapped command
/// would clone megabytes and still be `unparsed` — only slowly. A real command stays far below
/// this bound; a pathological wrapper chain fails closed here instead.
const MAX_EXPANSION_WORDS: usize = 1 << 18;

thread_local! {
    static LAST_STEPS: Cell<usize> = const { Cell::new(0) };
}

/// Lexer work shared by every nested scan of one command.
struct State {
    steps: usize,
    /// Words materialized so far, bounded by [`MAX_EXPANSION_WORDS`].
    expansion_words: usize,
    /// Current nesting of `expand_simple_command`.
    wrapper_depth: usize,
    /// Current nesting of the scans bounded by [`MAX_SCAN_NESTING`].
    scan_nesting: usize,
    pipelines: usize,
}
impl State {
    fn new(steps: usize) -> Self {
        Self {
            steps,
            expansion_words: 0,
            wrapper_depth: 0,
            scan_nesting: 0,
            pipelines: 0,
        }
    }

    /// Enters one more nested scan; the caller leaves it when the scan succeeds (a failed one ends the read).
    fn enter_scan(&mut self) -> Lex<()> {
        self.scan_nesting += 1;
        if self.scan_nesting > MAX_SCAN_NESTING {
            Err(Unparsed)
        } else {
            Ok(())
        }
    }

    fn new_pipeline(&mut self) -> usize {
        self.pipelines += 1;
        self.pipelines
    }

    /// Counts lexer work; overrunning the budget makes the command `unparsed`, never slow.
    fn step(&mut self) -> Lex<()> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            Err(Unparsed)
        } else {
            Ok(())
        }
    }

    /// Counts the words one entry is about to clone; overrunning the bound makes the command
    /// `unparsed` before the copy happens, so the cost of a pathological command stays bounded.
    fn charge_expansion(&mut self, words: usize) -> Lex<()> {
        self.expansion_words = self.expansion_words.saturating_add(words);
        if self.expansion_words > MAX_EXPANSION_WORDS {
            Err(Unparsed)
        } else {
            Ok(())
        }
    }
}

fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}
fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Length of a leading `NAME=`, `NAME[...]=` or `NAME+=` (the TS `ASSIGNMENT` regex), in chars.
fn assignment_len(text: &str) -> Option<usize> {
    let chars: Vec<char> = text.chars().collect();
    let first = *chars.first()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut index = 1;
    while index < chars.len() && is_name_char(chars[index]) {
        index += 1;
    }
    if chars.get(index) == Some(&'[') {
        let close = chars[index + 1..].iter().position(|ch| *ch == ']')?;
        index += close + 2;
    }
    if chars.get(index) == Some(&'+') {
        index += 1;
    }
    (chars.get(index) == Some(&'=')).then_some(index + 1)
}

/// A leading `NAME=value` word, decided on its plain prefix as bash decides it before expansion.
fn is_assignment(word: &Word) -> bool {
    assignment_len(&word.text).is_some_and(|len| len <= word.plain_prefix)
}

fn find_char(source: &[char], from: usize, needle: char) -> Option<usize> {
    source
        .get(from..)?
        .iter()
        .position(|ch| *ch == needle)
        .map(|offset| from + offset)
}

/// Index just past the `)` that closes a `(` opened right before `start`, skipping quoted text.
fn match_paren(state: &mut State, source: &[char], start: usize) -> Lex<usize> {
    state.enter_scan()?;
    let mut depth = 1;
    let mut index = start;
    while index < source.len() {
        state.step()?;
        match source[index] {
            '\\' => {
                index += 2;
                continue;
            }
            '$' if source.get(index + 1) == Some(&'\'') => {
                index = skip_ansi_c(source, index + 2)?;
                continue;
            }
            '\'' => {
                index = find_char(source, index + 1, '\'').ok_or(Unparsed)? + 1;
                continue;
            }
            '"' => {
                index = skip_double_quoted(state, source, index + 1)?;
                continue;
            }
            '`' => {
                index = skip_backticks(state, source, index + 1)?;
                continue;
            }
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    state.scan_nesting -= 1;
                    return Ok(index + 1);
                }
            }
            _ => {}
        }
        index += 1;
    }
    Err(Unparsed)
}

/// Index just past the closing `"` of a double-quoted string that starts at `start`.
fn skip_double_quoted(state: &mut State, source: &[char], start: usize) -> Lex<usize> {
    let mut index = start;
    while index < source.len() {
        state.step()?;
        match source[index] {
            '\\' => {
                index += 2;
                continue;
            }
            '"' => return Ok(index + 1),
            '`' => {
                index = skip_backticks(state, source, index + 1)?;
                continue;
            }
            '$' if source.get(index + 1) == Some(&'(') => {
                index = match_paren(state, source, index + 2)?;
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    Err(Unparsed)
}

/// Index just past the closing backtick of a backtick substitution that starts at `start`.
fn skip_backticks(state: &mut State, source: &[char], start: usize) -> Lex<usize> {
    let mut index = start;
    while index < source.len() {
        state.step()?;
        match source[index] {
            '\\' => {
                index += 2;
                continue;
            }
            '`' => return Ok(index + 1),
            _ => {}
        }
        index += 1;
    }
    Err(Unparsed)
}

/// Index just past the `'` closing a `$'` string whose body starts at `start`.
fn skip_ansi_c(source: &[char], start: usize) -> Lex<usize> {
    let mut index = start;
    while let Some(&ch) = source.get(index) {
        match ch {
            '\'' => return Ok(index + 1),
            '\\' => index += 2,
            _ => index += 1,
        }
    }
    Err(Unparsed)
}

/// Whether the `((` whose first `(` is at `open` is arithmetic: its inner `(` must close right
/// before the outer one. Otherwise bash reads it as a substitution or subshell starting with a subshell.
fn is_arithmetic(state: &mut State, source: &[char], open: usize) -> Lex<bool> {
    let outer_end = match_paren(state, source, open + 1)?;
    let inner_end = match_paren(state, source, open + 2)?;
    Ok(inner_end + 1 == outer_end)
}

/// The unescaped body of a backtick substitution: bash removes `\` before `$`, `` ` `` and `\`, and in double
/// quotes before `"`.
fn unescape_backticks(body: &[char], in_double_quotes: bool) -> Vec<char> {
    let mut out = Vec::with_capacity(body.len());
    let mut index = 0;
    while index < body.len() {
        let escaped = match body.get(index + 1) {
            Some('$' | '`' | '\\') => true,
            Some('"') => in_double_quotes,
            _ => false,
        };
        if body[index] == '\\' && escaped {
            out.push(body[index + 1]);
            index += 2;
        } else {
            out.push(body[index]);
            index += 1;
        }
    }
    out
}

/// The text of a `$'…'` string.
fn decode_ansi_c(body: &[char]) -> String {
    let digits = |from: usize, most: usize, radix: u32| {
        body.iter()
            .skip(from)
            .take(most)
            .take_while(|ch| ch.is_digit(radix))
            .count()
    };
    let value = |from: usize, count: usize, radix: u32| {
        let text: String = body[from..from + count].iter().collect();
        u32::from_str_radix(&text, radix).unwrap_or(u32::MAX)
    };
    let mut out = String::new();
    let mut index = 0;
    while index < body.len() {
        let escape = body.get(index + 1).copied();
        let (Some(escape), '\\') = (escape, body[index]) else {
            out.push(body[index]);
            index += 1;
            continue;
        };
        let after = index + 2;
        // The code of a numeric escape, and the index just past it.
        let code = match escape {
            'x' => {
                let from = after + usize::from(body.get(after) == Some(&'{'));
                let count = digits(from, 2, 16);
                let end = from + count;
                (count > 0).then(|| {
                    (
                        value(from, count, 16),
                        end + usize::from(body.get(end) == Some(&'}')),
                    )
                })
            }
            'u' | 'U' => {
                let count = digits(after, if escape == 'u' { 4 } else { 8 }, 16);
                (count > 0).then(|| (value(after, count, 16), after + count))
            }
            '0'..='7' => {
                let count = digits(index + 1, 3, 8);
                Some((value(index + 1, count, 8) & 0xff, index + 1 + count))
            }
            'c' => body
                .get(after)
                .map(|control| (u32::from(*control) & 0x1f, after + 1)),
            _ => None,
        };
        if let Some((code, end)) = code {
            if code > 0x10_ffff {
                out.extend(&body[index..end]);
            } else {
                out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            index = end;
            continue;
        }
        match escape {
            'a' => out.push('\u{7}'),
            'b' => out.push('\u{8}'),
            'e' | 'E' => out.push('\u{1b}'),
            'f' => out.push('\u{c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\u{b}'),
            '\\' | '\'' | '"' | '?' => out.push(escape),
            _ => out.extend(['\\', escape]),
        }
        index = after;
    }
    // A NUL ends the string.
    out.split('\0').next().unwrap_or_default().to_owned()
}

/// Whether shells differ on an escape of this `$'…'` body: `\u`, `\U`, `\c` and `\x{`.
fn has_shell_specific_escape(body: &[char]) -> bool {
    body.windows(2)
        .any(|pair| pair[0] == '\\' && matches!(pair[1], 'u' | 'U' | 'c'))
        || body.windows(3).any(|triple| triple == ['\\', 'x', '{'])
}

/// Whether the shell may run a command in the word's own text: a subscript in arithmetic (`a[$(…)]`) is evaluated
/// once more, and so is a prompt, `PS4` of `set -x` included.
fn runs_when_evaluated(word: &Word) -> bool {
    let substitutes = |text: &str| text.contains("$(") || text.contains('`');
    let in_subscript = word.text.split(']').any(|piece| {
        piece
            .find('[')
            .is_some_and(|open| substitutes(&piece[open..]))
    });
    if in_subscript {
        return true;
    }
    let assigns = |rest: &str| rest.starts_with('=') || rest.starts_with("+=");
    if let Some(rest) = word.text.strip_prefix("PROMPT_COMMAND") {
        return assigns(rest)
            || (rest.starts_with('[') && (rest.contains("]=") || rest.contains("]+=")));
    }
    word.text
        .strip_prefix("PS")
        .and_then(|rest| rest.strip_prefix(['0', '1', '2', '3', '4']))
        .is_some_and(|rest| assigns(rest) && (word.dynamic || substitutes(&word.text)))
}

/// Digits or a `{name}`: where the file descriptor of the redirection right after it goes.
fn is_descriptor(text: &str) -> bool {
    if is_digits(text) {
        return true;
    }
    let Some(inner) = text
        .strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'))
    else {
        return false;
    };
    let name = inner.find('[').map_or(inner, |open| &inner[..open]);
    is_variable_name(name)
        && (name.len() == inner.len() || (inner.len() > name.len() + 1 && inner.ends_with(']')))
}

/// `/^[A-Za-z_][A-Za-z0-9_]*$/`.
fn is_variable_name(text: &str) -> bool {
    text.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
        && text.chars().all(is_name_char)
}

/// Whether the line ends in a `\` that no other `\` escapes.
fn ends_in_backslash(line: &str) -> bool {
    line.chars().rev().take_while(|ch| *ch == '\\').count() % 2 == 1
}

struct PendingHeredoc {
    delimiter: String,
    expands: bool,
    strip_tabs: bool,
    pipeline: usize,
}

#[derive(Clone, Copy, Default)]
struct Flags {
    dynamic: bool,
    quoted: bool,
}
const PLAIN: Flags = Flags {
    dynamic: false,
    quoted: false,
};
const DYNAMIC: Flags = Flags {
    dynamic: true,
    quoted: false,
};
const QUOTED: Flags = Flags {
    dynamic: false,
    quoted: true,
};

/// What the `)` at the end of a lexer's text closes: commands, or the items of `name=( … )`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Inside {
    Commands,
    Items,
}

const RESERVED_LEADERS: &[&str] = &[
    "!", "{", "}", "if", "then", "else", "elif", "fi", "do", "done", "while", "until",
];
const UNSUPPORTED_LEADERS: &[&str] = &["case", "esac", "function", "coproc"];
const LOOP_HEADERS: &[&str] = &["for", "select"];
const SHELLS: &[&str] = &[
    "bash", "sh", "zsh", "dash", "ksh", "mksh", "ash", "yash", "posh", "fish", "csh", "tcsh",
];

const DIRECTORY_CHANGES: &[&str] = &["cd", "chdir", "pushd"];
/// Programs besides the shells that split a text they are given into a command or its words.
const SCRIPT_RUNNERS: &[&str] = &[
    "eval", "su", "runuser", "trap", "alias", "watch", "env", "script", "parallel", "xargs",
];

/// Whether the word after `word` can still be the name of the command.
fn leads_command(word: &Word) -> bool {
    RESERVED_LEADERS.contains(&word.text.as_str())
        || is_assignment(word)
        || word.text == "builtin"
        || word.text == "command"
}

fn runs_scripts(text: &str) -> bool {
    let base = path_basename(text);
    let extension = base.len().saturating_sub(".exe".len());
    let name = if base
        .get(extension..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(".exe"))
    {
        &base[..extension]
    } else {
        base.trim_end_matches(|ch: char| ch.is_ascii_digit() || ch == '.' || ch == '-')
    };
    SHELLS.contains(&name) || SCRIPT_RUNNERS.contains(&name) || name == "rbash" || text == "$SHELL"
}

/// What the next word is the target of: a plain redirection, or a here-document (with `<<-`).
#[derive(Clone, Copy)]
enum RedirectNext {
    Plain,
    Heredoc { strip_tabs: bool },
}

/// The lexer for one command list. `sink` collects every simple command found, in source
/// order, including the ones found inside substitutions.
struct Lexer<'a> {
    source: Rc<[char]>,
    index: usize,
    word: Option<Word>,
    words: Vec<Word>,
    /// Where in `words` the name of the command stands.
    program: Option<usize>,
    redirect_next: Option<RedirectNext>,
    pending_heredocs: Vec<PendingHeredoc>,
    in_double_bracket: bool,
    /// A redirection stands before the command name, so no keyword can follow.
    redirected: bool,
    /// `case` without its `esac` yet: a `)` ends a pattern.
    cases: usize,
    inside: Option<Inside>,
    closed: bool,
    depth: usize,
    text_depth: usize,
    sink: &'a mut SegmentSink,
    pipeline: usize,
    state: &'a mut State,
}

impl<'a> Lexer<'a> {
    fn new(
        source: Rc<[char]>,
        depth: usize,
        sink: &'a mut SegmentSink,
        state: &'a mut State,
    ) -> Lex<Self> {
        if depth > MAX_DEPTH {
            return Err(Unparsed);
        }
        let pipeline = state.new_pipeline();
        Ok(Self {
            source,
            index: 0,
            word: None,
            words: Vec::new(),
            program: None,
            redirect_next: None,
            pending_heredocs: Vec::new(),
            in_double_bracket: false,
            redirected: false,
            cases: 0,
            inside: None,
            closed: false,
            depth,
            text_depth: 0,
            sink,
            pipeline,
            state,
        })
    }

    fn at(&self, index: usize) -> Option<char> {
        self.source.get(index).copied()
    }

    fn run(&mut self) -> Lex<()> {
        while self.index < self.source.len() && !self.closed {
            self.state.step()?;
            let ch = self.source[self.index];
            let next = self.at(self.index + 1);
            if self.word.is_none() && ch == '#' {
                let start = self.index + 1;
                self.index = find_char(&self.source, start, '\n').unwrap_or(self.source.len());
                // An interactive shell may run what follows a `#`.
                if let Some(reader) = self.sink.reader.as_mut() {
                    reader.add_loose(&self.source[start..self.index].iter().collect::<String>());
                }
                continue;
            }
            match ch {
                ' ' | '\t' => {
                    self.end_word()?;
                    self.index += 1;
                    continue;
                }
                '\n' => {
                    self.end_segment(false)?;
                    self.index += 1;
                    self.read_heredoc_bodies()?;
                    continue;
                }
                '\\' => {
                    if next == Some('\n') {
                        self.index += 2;
                        continue;
                    }
                    let Some(next) = next else {
                        return Err(Unparsed);
                    };
                    self.append(&next.to_string(), QUOTED);
                    self.index += 2;
                    continue;
                }
                '\'' => {
                    let end = find_char(&self.source, self.index + 1, '\'').ok_or(Unparsed)?;
                    let text: String = self.source[self.index + 1..end].iter().collect();
                    self.append(&text, QUOTED);
                    self.index = end + 1;
                    continue;
                }
                '"' => {
                    self.read_double_quoted()?;
                    continue;
                }
                '`' => {
                    self.read_backticks(false)?;
                    continue;
                }
                '$' => {
                    self.read_dollar(false)?;
                    continue;
                }
                _ => {}
            }
            if self.in_double_bracket
                && !self
                    .word
                    .as_ref()
                    .is_some_and(|word| !word.quoted && word.text == "]]")
            {
                self.append(&ch.to_string(), PLAIN);
                self.index += 1;
                continue;
            }
            if (ch == '<' || ch == '>') && next == Some('(') && self.word.is_none() {
                let end = self.read_to_paren(self.index + 2, Inside::Commands)?;
                self.append_expansion(end, None, None);
                continue;
            }
            match ch {
                '<' | '>' => {
                    self.read_redirection()?;
                    continue;
                }
                '&' => {
                    if next == Some('>') {
                        self.end_word()?;
                        self.index += if self.at(self.index + 2) == Some('>') {
                            3
                        } else {
                            2
                        };
                        self.redirect_next = Some(RedirectNext::Plain);
                        self.redirected = true;
                        continue;
                    }
                    self.end_segment(false)?;
                    self.index += if next == Some('&') { 2 } else { 1 };
                    continue;
                }
                '|' => {
                    // `|` and `|&` pipe into the next command; `||` starts a new pipeline.
                    let or_list = next == Some('|');
                    self.end_segment(!or_list)?;
                    self.index += if or_list || next == Some('&') { 2 } else { 1 };
                    continue;
                }
                ';' => {
                    if matches!(next, Some(';' | '&')) {
                        self.refuse()?;
                    }
                    self.end_segment(false)?;
                    self.index += 1;
                    continue;
                }
                '(' => {
                    self.read_open_paren()?;
                    continue;
                }
                ')' => {
                    if self.inside.is_some() && self.cases == 0 {
                        self.closed = true;
                    } else {
                        self.refuse()?;
                    }
                    self.end_segment(false)?;
                    self.index += 1;
                    continue;
                }
                _ => {}
            }
            let part = match ch {
                '{' => BRACE_OPEN,
                ',' => BRACE_COMMA,
                '}' => BRACE_CLOSE,
                other => other,
            };
            self.append_part(&ch.to_string(), PLAIN, BashWordPart::Text(part.into()));
            if let Some(word) = self.word.as_mut() {
                if ch == '{' {
                    word.brace = true;
                }
                if matches!(ch, '*' | '?' | '[') {
                    word.glob = true;
                }
            }
            self.index += 1;
        }
        if !self.closed {
            if self.inside.is_some() {
                return Err(Unparsed);
            }
            self.end_segment(false)?;
        }
        // A here-document with no line after it has an empty body; there is nothing left to run.
        self.pending_heredocs.clear();
        Ok(())
    }

    fn append(&mut self, text: &str, flags: Flags) {
        self.append_part(text, flags, BashWordPart::Text(text.to_owned()));
    }

    /// Adds the expansion that ends right before `end` to the word, and reads on from there.
    fn append_expansion(&mut self, end: usize, name: Option<String>, rest: Option<String>) {
        let raw = self.source[self.index..end].iter().collect();
        self.append_part("", DYNAMIC, BashWordPart::Expansion { raw, name, rest });
        self.index = end;
    }

    /// Adds `text` to the word the command rules see, and `part` to the one the word reader sees.
    fn append_part(&mut self, text: &str, flags: Flags, part: BashWordPart) {
        let word = self.word.get_or_insert_with(Word::default);
        if let BashWordPart::Text(added) = &part
            && let Some(BashWordPart::Text(last)) = word.parts.last_mut()
        {
            last.push_str(added);
        } else {
            word.parts.push(part);
        }
        if flags.dynamic && word.dynamic_at.is_none() {
            word.dynamic_at = Some(word.text.len());
        }
        word.text.push_str(text);
        if flags.dynamic {
            word.dynamic = true;
        }
        if flags.quoted {
            word.quoted = true;
        }
        if flags.dynamic || flags.quoted {
            word.plain_ended = true;
        }
        if !word.plain_ended {
            word.plain_prefix += text.chars().count();
        }
    }

    fn nested(&mut self, source: Vec<char>) -> Lex<()> {
        let depth = self.depth + self.text_depth + 1;
        Lexer::new(source.into(), depth, self.sink, self.state)?.run()
    }

    /// Reads from `start` to the `)` that closes what stands there; returns the index just past it.
    fn read_to_paren(&mut self, start: usize, inside: Inside) -> Lex<usize> {
        let depth = self.depth + self.text_depth + 1;
        let mut inner = Lexer::new(Rc::clone(&self.source), depth, self.sink, self.state)?;
        inner.index = start;
        inner.inside = Some(inside);
        inner.run()?;
        let end = inner.index;
        // Older shells find this `)` by counting signs, comments and here-documents included. The command rules
        // follow only a text that both ways read alike.
        if self.sink.reader.is_none() && match_paren(self.state, &self.source, start)? != end {
            return Err(Unparsed);
        }
        Ok(end)
    }

    fn read_backticks(&mut self, in_double_quotes: bool) -> Lex<()> {
        let end = skip_backticks(self.state, &self.source, self.index + 1)?;
        let body = unescape_backticks(&self.source[self.index + 1..end - 1], in_double_quotes);
        self.nested(body)?;
        self.append_expansion(end, None, None);
        Ok(())
    }

    /// Syntax this lexer does not follow: the command is `unparsed`, unless only its words are being read.
    fn refuse(&self) -> Lex<()> {
        if self.sink.reader.is_none() {
            Err(Unparsed)
        } else {
            Ok(())
        }
    }

    /// Lets the reader have a word whose commands were already found.
    fn read_apart(&mut self, text: &[char]) {
        if self.sink.reader.is_none() {
            return;
        }
        let depth = self.depth + self.text_depth + 1;
        let nesting = self.state.scan_nesting;
        let read =
            Lexer::new(text.into(), depth, self.sink, self.state).and_then(|mut lexer| lexer.run());
        self.state.scan_nesting = nesting;
        if read.is_err()
            && let Some(reader) = self.sink.reader.as_mut()
        {
            reader.complete = false;
        }
    }

    fn end_word(&mut self) -> Lex<()> {
        let Some(mut word) = self.word.take() else {
            return Ok(());
        };
        // Only `{a,b}` and `{1..3}` expand; `{}` (find's placeholder) and `{x}` stay literal.
        if word.brace && has_brace_list(&word.text) {
            word.dynamic = true;
            word.dynamic_at.get_or_insert(0);
        }
        // `[` and `[[` are the test command and keyword, not a pattern.
        if word.glob && word.text != "[" && word.text != "[[" {
            word.dynamic = true;
            word.dynamic_at.get_or_insert(0);
        }
        if !matches!(self.redirect_next, Some(RedirectNext::Heredoc { .. })) {
            if runs_when_evaluated(&word) {
                self.refuse()?;
            }
            if let Some(reader) = self.sink.reader.as_mut() {
                let program = self
                    .program
                    .map_or("", |index| self.words[index].text.as_str());
                reader.add_word(&word, self.pipeline, program);
            }
        }
        if let Some(redirect) = self.redirect_next.take() {
            if let RedirectNext::Heredoc { strip_tabs } = redirect {
                // Shells differ on a delimiter with a line break.
                if word.dynamic || word.text.contains('\n') {
                    return Err(Unparsed);
                }
                self.pending_heredocs.push(PendingHeredoc {
                    delimiter: word.text,
                    expands: !word.quoted,
                    strip_tabs,
                    pipeline: self.pipeline,
                });
            }
            return Ok(());
        }
        if !word.quoted
            && !self.redirected
            && ["[[", "case", "esac"].contains(&word.text.as_str())
            && self
                .words
                .iter()
                .all(|leader| !leader.quoted && RESERVED_LEADERS.contains(&leader.text.as_str()))
        {
            match word.text.as_str() {
                "[[" => self.in_double_bracket = true,
                "case" => self.cases += 1,
                "esac" => self.cases = self.cases.saturating_sub(1),
                _ => {}
            }
        }
        if !word.quoted && word.text == "]]" && self.in_double_bracket {
            self.in_double_bracket = false;
        }
        if self.program.is_none() && !leads_command(&word) {
            self.program = Some(self.words.len());
        }
        self.words.push(word);
        Ok(())
    }

    fn end_segment(&mut self, pipes_on: bool) -> Lex<()> {
        self.end_word()?;
        // A redirection operator with no target is a syntax error; bash runs nothing.
        if self.redirect_next.is_some() || self.in_double_bracket {
            self.refuse()?;
        }
        self.redirect_next = None;
        self.in_double_bracket = false;
        self.read_directory_change();
        let words = std::mem::take(&mut self.words);
        self.program = None;
        if !words.is_empty() && self.inside != Some(Inside::Items) {
            self.sink.segments.push(LexedSegment {
                words,
                pipeline: self.pipeline,
            });
        }
        self.redirected = false;
        if !pipes_on {
            self.pipeline = self.state.new_pipeline();
        }
        Ok(())
    }

    /// `cd` without a directory goes home, and `cd -` back to the last one.
    fn read_directory_change(&mut self) {
        let Some(reader) = self.sink.reader.as_mut() else {
            return;
        };
        let Some(at) = self
            .words
            .iter()
            .rposition(|word| DIRECTORY_CHANGES.contains(&word.text.as_str()))
        else {
            return;
        };
        let operands = &self.words[at + 1..];
        if operands
            .iter()
            .any(|word| word.dynamic || !word.text.starts_with('-'))
        {
            return;
        }
        let back = operands.iter().any(|word| word.text == "-");
        let target = if back { "~-" } else { "~" };
        reader.add(vec![BashWordPart::Text(target.to_owned())], "cd");
    }

    fn read_double_quoted(&mut self) -> Lex<()> {
        self.append("", QUOTED);
        self.index += 1;
        while self.index < self.source.len() {
            let ch = self.source[self.index];
            match ch {
                '"' => {
                    self.index += 1;
                    return Ok(());
                }
                '\\' => {
                    let Some(next) = self.at(self.index + 1) else {
                        return Err(Unparsed);
                    };
                    if next == '\n' {
                        self.index += 2;
                        continue;
                    }
                    let text = if "$`\"\\".contains(next) {
                        next.to_string()
                    } else {
                        format!("\\{next}")
                    };
                    self.append(&text, PLAIN);
                    self.index += 2;
                }
                '`' => self.read_backticks(true)?,
                '$' => self.read_dollar(true)?,
                _ => {
                    self.append(&ch.to_string(), PLAIN);
                    self.index += 1;
                }
            }
        }
        Err(Unparsed)
    }

    /// `$…` in or out of double quotes: substitutions are searched, every expansion is dynamic.
    fn read_dollar(&mut self, in_double_quotes: bool) -> Lex<()> {
        let next = self.at(self.index + 1);
        if next == Some('(')
            && self.at(self.index + 2) == Some('(')
            && is_arithmetic(self.state, &self.source, self.index + 1)?
        {
            let end = match_paren(self.state, &self.source, self.index + 2)?;
            let body = self.source[self.index + 3..end - 2].to_vec();
            self.nested_text(body)?;
            self.append_expansion(end, None, None);
            return Ok(());
        }
        if next == Some('(') {
            let end = self.read_to_paren(self.index + 2, Inside::Commands)?;
            self.append_expansion(end, None, None);
            return Ok(());
        }
        if next == Some('{') {
            self.state.enter_scan()?;
            self.read_brace_expansion(in_double_quotes)?;
            self.state.scan_nesting -= 1;
            return Ok(());
        }
        if next == Some('\'') && !in_double_quotes {
            let end = skip_ansi_c(&self.source, self.index + 2)?;
            let body = &self.source[self.index + 2..end - 1];
            let text = decode_ansi_c(body);
            // Shells differ on these escapes, so the command rules take their value as unknown.
            if has_shell_specific_escape(body) {
                let flags = Flags {
                    dynamic: true,
                    quoted: true,
                };
                self.append_part("", flags, BashWordPart::Text(text));
            } else {
                self.append(&text, QUOTED);
            }
            self.index = end;
            return Ok(());
        }
        if let Some(next) = next.filter(|next| is_name_char(*next) || "@*#?$!-".contains(*next)) {
            let mut end = self.index + 2;
            if is_name_char(next) && !next.is_ascii_digit() {
                while self.at(end).is_some_and(is_name_char) {
                    end += 1;
                }
            }
            let name = self.source[self.index + 1..end].iter().collect();
            self.append_expansion(end, Some(name), None);
            return Ok(());
        }
        // `$"…"` is a translated string: the `$` is not part of it.
        if next == Some('"') && !in_double_quotes {
            self.append("", QUOTED);
        } else {
            self.append("$", PLAIN);
        }
        self.index += 1;
        Ok(())
    }

    /// `${…}`: its body is searched for commands, and a word in it is a word of its own.
    fn read_brace_expansion(&mut self, in_double_quotes: bool) -> Lex<()> {
        let start = self.index;
        let mut body = start + 2;
        let prefixed = matches!(self.at(body), Some('!' | '#'));
        body += usize::from(prefixed);
        let name_start = body;
        match self.at(body) {
            Some(ch) if ch.is_ascii_digit() => {
                while self.at(body).is_some_and(|ch| ch.is_ascii_digit()) {
                    body += 1;
                }
            }
            Some(ch) if is_name_char(ch) => {
                while self.at(body).is_some_and(is_name_char) {
                    body += 1;
                }
            }
            Some(ch) if "@*#?$!-".contains(ch) => body += 1,
            _ => {}
        }
        let name = (!prefixed && body > name_start)
            .then(|| self.source[name_start..body].iter().collect::<String>());
        // In double quotes a `'` quotes nothing, except in the pattern of `#`, `%`, `/`, `^` and `,`.
        let quotes = !in_double_quotes || self.at(body).is_some_and(|ch| "#%/^,".contains(ch));
        let word = self.word.take();
        self.index = body;
        loop {
            self.state.step()?;
            match self.at(self.index).ok_or(Unparsed)? {
                '}' => break,
                '\\' => self.index += 2,
                '\'' => {
                    let end = find_char(&self.source, self.index + 1, '\'').ok_or(Unparsed)?;
                    let quoted = &self.source[self.index + 1..end];
                    if quotes {
                        // A subscript is evaluated once more, so its quoted text can still run a command.
                        let quoted = quoted.to_vec();
                        self.nested_text(quoted)?;
                        self.index = end + 1;
                    } else if quoted.iter().any(|ch| matches!(ch, '}' | '"')) {
                        // Older shells do quote here: only a text both read alike is followed.
                        return Err(Unparsed);
                    } else {
                        self.index += 1;
                    }
                }
                '"' => self.read_double_quoted()?,
                '`' => self.read_backticks(in_double_quotes)?,
                '$' => self.read_dollar(in_double_quotes)?,
                _ => self.index += 1,
            }
        }
        let end = self.index + 1;
        let rest = self.source[body..self.index].to_vec();
        self.word = word;
        self.index = start;
        // `@P` runs the commands in the value.
        if rest.ends_with(&['@', 'P']) {
            self.refuse()?;
        }
        if let Some(value) = expansion_value(&rest) {
            self.read_apart(value);
        }
        self.append_expansion(end, name, Some(rest.iter().collect()));
        Ok(())
    }

    /// Searches text that is not a command list (a here-document, an arithmetic body) for substitutions.
    fn nested_text(&mut self, text: Vec<char>) -> Lex<()> {
        self.text_depth += 1;
        let depth = self.depth + self.text_depth;
        let result = Lexer::new(text.into(), depth, self.sink, self.state)
            .and_then(|mut lexer| lexer.read_text());
        self.text_depth -= 1;
        result
    }

    /// Reads the substitutions in this lexer's text, where a quote is a plain character.
    fn read_text(&mut self) -> Lex<()> {
        while let Some(ch) = self.at(self.index) {
            self.state.step()?;
            match ch {
                '`' => self.read_backticks(false)?,
                '$' => self.read_dollar(true)?,
                '\\' => self.index += 2,
                _ => self.index += 1,
            }
        }
        Ok(())
    }

    fn read_redirection(&mut self) -> Lex<()> {
        self.redirected = true;
        // Digits or a `{name}` right before the operator are where its file descriptor goes, not an argument.
        if self
            .word
            .as_ref()
            .is_some_and(|word| !word.quoted && !word.dynamic && is_descriptor(&word.text))
        {
            self.word = None;
        } else {
            self.end_word()?;
        }
        let ch = self.source[self.index];
        let next = self.at(self.index + 1);
        if ch == '<' && next == Some('<') && self.at(self.index + 2) == Some('<') {
            self.index += 3;
            self.redirect_next = Some(RedirectNext::Plain);
            return Ok(());
        }
        if ch == '<' && next == Some('<') {
            let strip_tabs = self.at(self.index + 2) == Some('-');
            self.index += if strip_tabs { 3 } else { 2 };
            self.redirect_next = Some(RedirectNext::Heredoc { strip_tabs });
            return Ok(());
        }
        self.index += 1;
        if (ch == '>' && matches!(next, Some('>' | '|' | '&')))
            || (ch == '<' && matches!(next, Some('>' | '&')))
        {
            self.index += 1;
        }
        self.redirect_next = Some(RedirectNext::Plain);
        Ok(())
    }

    fn read_open_paren(&mut self) -> Lex<()> {
        if let Some(word) = &self.word {
            // `name=( … )` is an array assignment; any other `word(` is a function definition or a syntax error.
            if word.quoted || !is_array_assignment_head(&word.text) {
                self.refuse()?;
            }
            let end = self.read_to_paren(self.index + 1, Inside::Items)?;
            self.append_expansion(end, None, None);
            return Ok(());
        }
        if self.at(self.index + 1) == Some('(')
            && is_arithmetic(self.state, &self.source, self.index)?
        {
            let end = match_paren(self.state, &self.source, self.index + 1)?;
            let body = self.source[self.index + 2..end - 2].to_vec();
            self.nested_text(body)?;
            self.index = end;
            return Ok(());
        }
        self.end_segment(false)?;
        self.index = self.read_to_paren(self.index + 1, Inside::Commands)?;
        Ok(())
    }

    fn read_heredoc_bodies(&mut self) -> Lex<()> {
        for heredoc in std::mem::take(&mut self.pending_heredocs) {
            let mut body: Vec<String> = Vec::new();
            let mut pending = String::new();
            loop {
                if self.index >= self.source.len() {
                    if !pending.is_empty() {
                        body.push(pending);
                    }
                    break;
                }
                let line_end = find_char(&self.source, self.index, '\n');
                let end = line_end.unwrap_or(self.source.len());
                let mut raw = std::mem::take(&mut pending);
                raw.extend(&self.source[self.index..end]);
                self.index = line_end.map_or(self.source.len(), |line_end| line_end + 1);
                // Where expansions are read, a line join comes before the search for the delimiter.
                if heredoc.expands && line_end.is_some() && ends_in_backslash(&raw) {
                    raw.pop();
                    pending = raw;
                    continue;
                }
                let line = if heredoc.strip_tabs {
                    raw.trim_start_matches('\t').to_owned()
                } else {
                    raw
                };
                if line == heredoc.delimiter {
                    break;
                }
                body.push(line);
            }
            let body = body.join("\n");
            if let Some(reader) = self.sink.reader.as_mut() {
                reader.script(body.clone(), heredoc.pipeline);
            }
            if heredoc.expands {
                self.nested_text(body.chars().collect())?;
            }
        }
        Ok(())
    }
}

/// The word in `${X:-word}` and its kin: what follows `/^(?:\[[^\]]*\])?:?[-=+?]/` in `rest`.
fn expansion_value(rest: &[char]) -> Option<&[char]> {
    let mut at = 0;
    if rest.first() == Some(&'[') {
        at = find_char(rest, 1, ']')? + 1;
    }
    at += usize::from(rest.get(at) == Some(&':'));
    matches!(rest.get(at), Some('-' | '=' | '+' | '?')).then(|| &rest[at + 1..])
}

/// Whether `text` has a `{` with a `,` or `..` before its `}`.
fn has_brace_list(text: &str) -> bool {
    text.rsplit_once('}').is_some_and(|(closed, _)| {
        closed.split('}').any(|piece| {
            piece
                .split_once('{')
                .is_some_and(|(_, list)| list.contains(',') || list.contains(".."))
        })
    })
}

/// `/^[A-Za-z_][A-Za-z0-9_]*\+?=$/`.
fn is_array_assignment_head(text: &str) -> bool {
    text.strip_suffix('=')
        .is_some_and(|name| is_variable_name(name.strip_suffix('+').unwrap_or(name)))
}

/// Options a wrapper takes: `Flag` = a flag alone, `Value` = a flag followed by one value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OptionKind {
    Flag,
    Value,
}
struct OptionTable {
    flags: &'static str,
    values: &'static str,
}
impl OptionTable {
    fn get(&self, name: &str) -> Option<OptionKind> {
        if self
            .values
            .split(' ')
            .any(|value| !value.is_empty() && value == name)
        {
            return Some(OptionKind::Value);
        }
        self.flags
            .split(' ')
            .any(|flag| !flag.is_empty() && flag == name)
            .then_some(OptionKind::Flag)
    }
}
const fn opts(flags: &'static str, values: &'static str) -> OptionTable {
    OptionTable { flags, values }
}

/// Skips a wrapper's options and returns the index of the wrapped command's first word, or
/// `words.len()` when there is none. An option the table does not list makes the command
/// unparsed: guessing whether it takes a value could hide the wrapped command.
fn skip_options(words: &[Word], start: usize, table: &OptionTable) -> Lex<usize> {
    let mut index = start;
    while index < words.len() {
        let word = &words[index];
        if word.dynamic {
            return Err(Unparsed);
        }
        let text = word.text.as_str();
        if text == "--" {
            return Ok(index + 1);
        }
        if !text.starts_with('-') || text == "-" {
            return Ok(index);
        }
        if text.starts_with("--") {
            let (name, has_value) = text
                .split_once('=')
                .map_or((text, false), |(name, _)| (name, true));
            let kind = table.get(name).ok_or(Unparsed)?;
            index += if kind == OptionKind::Value && !has_value {
                2
            } else {
                1
            };
            continue;
        }
        match table.get(text) {
            Some(OptionKind::Value) => {
                index += 2;
                continue;
            }
            Some(OptionKind::Flag) => {
                index += 1;
                continue;
            }
            None => {}
        }
        // A cluster of single-letter flags (`-lc`), where only the last may take a value (`-un`).
        let letters: Vec<char> = text[1..].chars().collect();
        let mut consumed = 1;
        for (position, letter) in letters.iter().enumerate() {
            match table.get(&format!("-{letter}")) {
                None => {
                    // Numeric options such as `nice -5`.
                    if is_digits(&text[1..]) && table.get("-N") == Some(OptionKind::Flag) {
                        break;
                    }
                    return Err(Unparsed);
                }
                Some(OptionKind::Value) => {
                    if position == letters.len() - 1 {
                        consumed = 2;
                    }
                    break;
                }
                Some(OptionKind::Flag) => {}
            }
        }
        index += consumed;
    }
    Ok(index)
}

fn wrapper_options(name: &str) -> Option<OptionTable> {
    Some(match name {
        "command" => opts("-p -v -V", ""),
        "builtin" => opts("", ""),
        "exec" => opts("-c -l", "-a"),
        "nohup" => opts("", ""),
        "time" => opts(
            "-p -l -v -a --portability --verbose --append",
            "-o -f --output --format",
        ),
        "nice" => opts("-N", "-n --adjustment"),
        "stdbuf" => opts("", "-i -o -e --input --output --error"),
        "caffeinate" => opts("-d -i -m -s -u", "-t -w"),
        "sudo" => opts(
            "-A -b -E -H -K -k -n -P -S -V -v --askpass --background --preserve-env --set-home --non-interactive --stdin",
            "-u -g -h -p -C -D -r -t -U -T --user --group --host --prompt --close-from --chdir --role --type --other-user --command-timeout",
        ),
        "doas" => opts("-n -s", "-u -C"),
        "setsid" => opts("-c -f -w --ctty --fork --wait", ""),
        "ionice" => opts("-t --ignore", "-c -n --class --classdata"),
        _ => return None,
    })
}

const ENV_OPTIONS: OptionTable = opts(
    "-i -0 -v --ignore-environment --null --debug",
    "-u -C --unset --chdir",
);
const TIMEOUT_OPTIONS: OptionTable = opts(
    "-v --preserve-status --foreground --verbose",
    "-s -k --signal --kill-after",
);
const XARGS_OPTIONS: OptionTable = opts(
    "-0 -r -t -p -x -o --null --no-run-if-empty --verbose --interactive --exit --open-tty",
    "-I -L -n -P -s -d -E -a --max-lines --max-args --max-procs --max-chars --delimiter --eof --arg-file --replace --process-slot-var",
);
const SHELL_OPTIONS: OptionTable = opts(
    "-e -u -x -v -f -n -l -i -s -p -a -b -h -k -m -B -C -E -H -P -T --login --norc --noprofile --posix --restricted --noediting -c",
    "-o -O --rcfile --init-file",
);

fn path_basename(text: &str) -> &str {
    text.rsplit('/').next().unwrap_or(text)
}

/// One command line the permission system decides, with the words and context it was built from.
struct Entry {
    line: Vec<String>,
    name: String,
    name_spelling: String,
    words: Vec<Word>,
    wrappers: Vec<BashCommandWrapper>,
    pipeline: usize,
    pipeline_ancestors: Vec<usize>,
}

/// Where a simple command sits: the wrappers around it (outermost first) and its pipeline.
#[derive(Clone)]
struct Place {
    wrappers: Vec<BashCommandWrapper>,
    /// Words held by `wrappers`, so charging for a clone of them stays O(1).
    wrapper_words: usize,
    pipeline: usize,
    pipeline_ancestors: Vec<usize>,
}

fn public_word(word: &Word) -> BashCommandWord {
    let literal_prefix = match word.dynamic_at {
        Some(at) => word.text[..at].to_owned(),
        None => word.text.clone(),
    };
    BashCommandWord {
        text: word.text.clone(),
        dynamic: word.dynamic,
        quoted: word.quoted,
        literal_prefix,
    }
}

/// Turns one simple command's words into the command lines it runs: the wrapper's own name first,
/// then the wrapped command, recursively. Every name is reduced to its basename.
fn expand_simple_command(
    state: &mut State,
    input: &[Word],
    out: &mut Vec<Entry>,
    place: Place,
) -> Lex<()> {
    if state.wrapper_depth >= MAX_WRAPPER_DEPTH {
        return Err(Unparsed);
    }
    state.wrapper_depth += 1;
    let result = expand_one_command(state, input, out, place);
    state.wrapper_depth -= 1;
    result
}

fn expand_one_command(
    state: &mut State,
    input: &[Word],
    out: &mut Vec<Entry>,
    place: Place,
) -> Lex<()> {
    // Leading assignments and reserved words do not name the command.
    let mut start = 0;
    while let Some(word) = input.get(start) {
        if !word.quoted && RESERVED_LEADERS.contains(&word.text.as_str()) {
            start += 1;
            continue;
        }
        if !word.quoted && UNSUPPORTED_LEADERS.contains(&word.text.as_str()) {
            return Err(Unparsed);
        }
        if is_assignment(word) {
            start += 1;
            continue;
        }
        break;
    }
    let words = &input[start..];
    let Some(first) = words.first() else {
        return Ok(());
    };
    if !first.quoted && LOOP_HEADERS.contains(&first.text.as_str()) {
        // `for NAME [in WORDS]` and `for (( … ))` run nothing themselves; substitutions in them were already found.
        if words.len() <= 2 || words[2].text == "in" {
            return Ok(());
        }
        return Err(Unparsed);
    }
    if first.dynamic || first.text.is_empty() {
        return Err(Unparsed);
    }
    let name = path_basename(&first.text).to_owned();
    if name.is_empty() {
        return Err(Unparsed);
    }
    let rest = &words[1..];
    // Every entry below clones its own words and the words of the wrappers around it, and a nested
    // command repeats that for each level. Charge the copy before making it, so a 64 KB wrapper
    // chain fails closed as `unparsed` instead of spending seconds cloning words it then discards.
    state.charge_expansion(rest.len().saturating_add(place.wrapper_words))?;
    let line: Vec<String> = std::iter::once(name.clone())
        .chain(rest.iter().map(|word| word.text.clone()))
        .collect();
    let own = Entry {
        line,
        name: name.clone(),
        name_spelling: first.text.clone(),
        words: rest.to_vec(),
        wrappers: place.wrappers.clone(),
        pipeline: place.pipeline,
        pipeline_ancestors: place.pipeline_ancestors.clone(),
    };
    // The wrapper's own entry: its name alone, as the permission line has always had it.
    let wrapper_entry = Entry {
        line: vec![name.clone()],
        name: name.clone(),
        name_spelling: first.text.clone(),
        words: Vec::new(),
        wrappers: place.wrappers.clone(),
        pipeline: place.pipeline,
        pipeline_ancestors: place.pipeline_ancestors.clone(),
    };
    let mut inside_wrappers = place.wrappers;
    let wrapper_words = place.wrapper_words.saturating_add(rest.len());
    inside_wrappers.push(BashCommandWrapper {
        name: name.clone(),
        words: rest.iter().map(public_word).collect(),
    });
    let inside = Place {
        wrappers: inside_wrappers,
        wrapper_words,
        pipeline: place.pipeline,
        pipeline_ancestors: place.pipeline_ancestors,
    };

    if SHELLS.contains(&name.as_str()) {
        out.push(wrapper_entry);
        let Some(command_index) = shell_command_index(rest)? else {
            out.push(own);
            return Ok(());
        };
        let script = rest
            .get(command_index)
            .filter(|script| !script.dynamic)
            .ok_or(Unparsed)?;
        return expand_script(state, &script.text, out, inside);
    }
    let kind = name.clone();
    match kind.as_str() {
        "eval" => {
            out.push(wrapper_entry);
            if rest.iter().any(|word| word.dynamic) {
                return Err(Unparsed);
            }
            let args = if rest.first().is_some_and(|word| word.text == "--") {
                &rest[1..]
            } else {
                rest
            };
            let script = args
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            return expand_script(state, &script, out, inside);
        }
        "su" => {
            out.push(wrapper_entry);
            return match su_command(rest)? {
                Some(script) => expand_script(state, &script, out, inside),
                None => Ok(()),
            };
        }
        "trap" => {
            out.push(wrapper_entry);
            let Some(script) = rest.iter().find(|word| !word.text.starts_with('-')) else {
                return Ok(());
            };
            if script.dynamic {
                return Err(Unparsed);
            }
            return expand_script(state, &script.text, out, inside);
        }
        "env" => {
            out.push(wrapper_entry);
            if rest.iter().any(|word| {
                !word.dynamic && (word.text == "-S" || word.text.starts_with("--split-string"))
            }) {
                return Err(Unparsed);
            }
            let mut index = skip_options(rest, 0, &ENV_OPTIONS)?;
            // env itself, not the shell, reads these: any NAME=VALUE word, quoted or not, is an assignment.
            while index < rest.len()
                && !rest[index].dynamic
                && rest[index].text.find('=').is_some_and(|at| at > 0)
            {
                index += 1;
            }
            return expand_simple_command(state, &rest[index..], out, inside);
        }
        "timeout" => {
            out.push(wrapper_entry);
            let index = skip_options(rest, 0, &TIMEOUT_OPTIONS)?;
            // The first operand is the duration.
            return expand_simple_command(
                state,
                rest.get(index + 1..).unwrap_or_default(),
                out,
                inside,
            );
        }
        "xargs" => {
            out.push(wrapper_entry);
            let index = skip_options(rest, 0, &XARGS_OPTIONS)?;
            return expand_simple_command(state, &rest[index..], out, inside);
        }
        "find" => {
            out.push(own);
            // find reads its words after quote removal, so a quoted action is still an action.
            if rest.iter().any(|word| word.dynamic) {
                return Err(Unparsed);
            }
            let mut index = 0;
            while index < rest.len() {
                if ["-exec", "-execdir", "-ok", "-okdir"].contains(&rest[index].text.as_str()) {
                    let mut end = index + 1;
                    while end < rest.len() && rest[end].text != ";" && rest[end].text != "+" {
                        end += 1;
                    }
                    if end >= rest.len() {
                        return Err(Unparsed);
                    }
                    expand_simple_command(state, &rest[index + 1..end], out, inside.clone())?;
                    index = end;
                }
                index += 1;
            }
            return Ok(());
        }
        _ => {}
    }
    if let Some(table) = wrapper_options(&name) {
        out.push(wrapper_entry);
        let index = skip_options(rest, 0, &table)?;
        return expand_simple_command(state, &rest[index..], out, inside);
    }
    out.push(own);
    Ok(())
}

fn expand_script(state: &mut State, script: &str, out: &mut Vec<Entry>, inside: Place) -> Lex<()> {
    let mut ancestors = inside.pipeline_ancestors.clone();
    ancestors.push(inside.pipeline);
    for segment in lex_segments(state, script)? {
        expand_simple_command(
            state,
            &segment.words,
            out,
            Place {
                wrappers: inside.wrappers.clone(),
                wrapper_words: inside.wrapper_words,
                pipeline: segment.pipeline,
                pipeline_ancestors: ancestors.clone(),
            },
        )?;
    }
    Ok(())
}

/// The command string `su` runs (`-c`, `--command`, `--session-command`, or `c` in a flag cluster), if any.
fn su_command(rest: &[Word]) -> Lex<Option<String>> {
    for (index, word) in rest.iter().enumerate() {
        let text = word.text.as_str();
        let long = ["--session-command", "--command"]
            .iter()
            .find_map(|prefix| {
                let tail = text.strip_prefix(prefix)?;
                if tail.is_empty() {
                    Some(None)
                } else {
                    tail.strip_prefix('=').map(Some)
                }
            });
        if let Some(attached) = long {
            let (value, source) = match attached {
                Some(value) => (Some(value.to_owned()), Some(word)),
                None => (
                    rest.get(index + 1).map(|next| next.text.clone()),
                    rest.get(index + 1),
                ),
            };
            return match (value, source) {
                (Some(value), Some(source)) if !source.dynamic => Ok(Some(value)),
                _ => Err(Unparsed),
            };
        }
        // `/^-[A-Za-z]*c/` outside long options.
        if !text.starts_with("--")
            && let Some(cluster) = text.strip_prefix('-')
            && let Some(at) = cluster.find(|ch: char| !ch.is_ascii_alphabetic() || ch == 'c')
            && cluster.as_bytes()[at] == b'c'
        {
            let attached = &text[text.find('c').map_or(text.len(), |at| at + 1)..];
            let source = if attached.is_empty() {
                rest.get(index + 1)
            } else {
                Some(word)
            };
            let source = source.filter(|source| !source.dynamic).ok_or(Unparsed)?;
            return Ok(Some(if attached.is_empty() {
                source.text.clone()
            } else {
                attached.to_owned()
            }));
        }
    }
    Ok(None)
}

/// The index (in `rest`) of a shell's `-c` command string, or `None` when it reads a file or stdin.
fn shell_command_index(rest: &[Word]) -> Lex<Option<usize>> {
    let mut index = 0;
    let mut has_command_flag = false;
    while let Some(word) = rest.get(index) {
        if word.dynamic {
            return Err(Unparsed);
        }
        let text = word.text.as_str();
        if text == "--" || text == "-" {
            index += 1;
            break;
        }
        if !text.starts_with('-') && !text.starts_with('+') {
            break;
        }
        if text.starts_with("--") {
            let kind = SHELL_OPTIONS
                .get(text.split('=').next().unwrap_or(text))
                .ok_or(Unparsed)?;
            index += if kind == OptionKind::Value && !text.contains('=') {
                2
            } else {
                1
            };
            continue;
        }
        let letters = &text[1..];
        if letters.contains('c') {
            has_command_flag = true;
        }
        if letters
            .chars()
            .any(|letter| SHELL_OPTIONS.get(&format!("-{letter}")).is_none())
        {
            return Err(Unparsed);
        }
        index += if letters.contains('o') || letters.contains('O') {
            2
        } else {
            1
        };
    }
    Ok(has_command_flag.then_some(index))
}

fn lex_segments(state: &mut State, command: &str) -> Lex<Vec<LexedSegment>> {
    let mut sink = SegmentSink::default();
    Lexer::new(command.chars().collect(), 0, &mut sink, state)?.run()?;
    Ok(sink.segments)
}

/// Every entry `command` would run, or `None` when any part of it is outside what this lexer understands. A shell
/// joins lines before it looks for signs and names, so the joined text has to give the same commands.
fn analyze(command: &str) -> Option<Vec<Entry>> {
    let mut state = State::new(0);
    let result = analyze_text(&mut state, command).and_then(|entries| {
        if !command.contains(LINE_JOIN) {
            return Ok(entries);
        }
        let joined = analyze_text(&mut state, &join_lines(command))?;
        let lines = |list: &[Entry]| -> Vec<Vec<String>> {
            list.iter()
                .map(|entry| entry.line.iter().map(|word| join_lines(word)).collect())
                .collect()
        };
        if lines(&joined) == lines(&entries) {
            Ok(entries)
        } else {
            Err(Unparsed)
        }
    });
    LAST_STEPS.with(|steps| steps.set(state.steps));
    result.ok()
}

const LINE_JOIN: &str = "\\\n";

fn join_lines(text: &str) -> String {
    text.replace(LINE_JOIN, "")
}

fn analyze_text(state: &mut State, command: &str) -> Lex<Vec<Entry>> {
    // `command.length` counts UTF-16 units upstream; the char count is never larger.
    if command.encode_utf16().count() > MAX_COMMAND_LENGTH {
        return Err(Unparsed);
    }
    let mut out = Vec::new();
    for segment in lex_segments(state, command)? {
        expand_simple_command(
            state,
            &segment.words,
            &mut out,
            Place {
                wrappers: Vec::new(),
                wrapper_words: 0,
                pipeline: segment.pipeline,
                pipeline_ancestors: Vec::new(),
            },
        )?;
    }
    Ok(out)
}

/// Every simple command `command` would run, each as its normalized words (command name first),
/// in source order; or `Unparsed` when any part of the command is outside what this lexer understands.
pub fn analyze_bash_command(command: &str) -> BashCommandAnalysis {
    match analyze(command) {
        Some(entries) => BashCommandAnalysis::Parsed {
            segments: entries.into_iter().map(|entry| entry.line).collect(),
        },
        None => BashCommandAnalysis::Unparsed,
    }
}

/// The same simple commands as [`analyze_bash_command`], with each one's words (dynamic and quoted
/// flags kept), the spelling of its name, the wrappers around it and its pipeline. Each segment's
/// `[name, ...words]` is exactly the line `analyze_bash_command` returns for it.
pub fn analyze_bash_command_words(command: &str) -> BashCommandWordsAnalysis {
    match analyze(command) {
        Some(entries) => BashCommandWordsAnalysis::Parsed {
            segments: entries
                .into_iter()
                .map(|entry| BashCommandSegment {
                    name: entry.name,
                    name_is_path: entry.name_spelling.contains('/'),
                    name_spelling: entry.name_spelling,
                    words: entry.words.iter().map(public_word).collect(),
                    wrappers: entry.wrappers,
                    pipeline: entry.pipeline,
                    pipeline_ancestors: entry.pipeline_ancestors,
                })
                .collect(),
        },
        None => BashCommandWordsAnalysis::Unparsed,
    }
}

/// Lexer steps the last `analyze_bash_command` call on this thread used (for scaling tests).
pub fn last_analysis_steps() -> usize {
    LAST_STEPS.with(Cell::get)
}

/// Candidate command names for a command the lexer could not parse, used only so a deny rule
/// still matches: every plain word, at every position, read as the start of a command.
pub fn best_effort_command_lines(command: &str) -> Vec<Vec<String>> {
    let words: Vec<String> = command
        .split(|ch: char| ch.is_whitespace() || ";&|()<>`$'\"{}\\".contains(ch))
        .filter(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "._+/-".contains(ch))
        })
        .map(|word| path_basename(word).to_owned())
        .filter(|word| !word.is_empty())
        .collect();
    (0..words.len())
        .map(|index| words[index..(index + CANDIDATE_WORDS).min(words.len())].to_vec())
        .collect()
}

/// Every word `command` makes a shell read, wherever it stands: arguments, redirection targets, assigned values,
/// loop items, and the same inside substitutions, compound commands and texts another shell may run. A word of a
/// text no shell is seen to run is a `guess`.
pub fn read_bash_words(command: &str) -> BashReadWords {
    let mut state = State::new(MAX_STEPS - MAX_READ_STEPS);
    let mut reader = WordReader {
        words: Vec::new(),
        guess: false,
        complete: true,
        pipelines: BTreeMap::new(),
    };
    // A line join can stand inside a name or an operator, so the joined text is read too.
    let mut texts = vec![(command.to_owned(), false)];
    if command.contains(LINE_JOIN) {
        texts.push((join_lines(command), false));
    }
    for _ in 0..MAX_DEPTH {
        if texts.is_empty() {
            break;
        }
        let mut scripts = Vec::new();
        for (text, guess) in texts {
            reader.guess = guess;
            let mut sink = SegmentSink {
                segments: Vec::new(),
                reader: Some(reader),
            };
            state.scan_nesting = 0;
            let read = Lexer::new(text.chars().collect(), 0, &mut sink, &mut state)
                .and_then(|mut lexer| lexer.run());
            reader = sink.reader.expect("the lexer keeps its reader");
            if read.is_err() {
                if guess {
                    reader.add_loose(&text);
                } else if text.contains("..") || text.contains(['/', '~', '$', '\\', '`']) {
                    // Text without any of these names no path outside a folder.
                    reader.complete = false;
                }
            }
            scripts.extend(reader.take_scripts());
        }
        texts = scripts;
    }
    BashReadWords {
        complete: reader.complete && texts.is_empty() && state.steps <= MAX_STEPS,
        words: reader.words,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_scripts_preserve_pipeline_relationships_without_collisions() {
        let BashCommandWordsAnalysis::Parsed { segments } =
            analyze_bash_command_words("a | b; sh -c 'c | d; e'; f | g")
        else {
            panic!("command is parsed");
        };
        let ids: Vec<_> = segments
            .iter()
            .map(|segment| (segment.name.as_str(), segment.pipeline))
            .collect();
        assert_eq!(
            ids.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            ["a", "b", "sh", "c", "d", "e", "f", "g"]
        );
        assert_eq!(ids[0].1, ids[1].1);
        assert_ne!(ids[2].1, ids[3].1);
        assert_eq!(segments[3].pipeline_ancestors, [ids[2].1]);
        assert_eq!(segments[5].pipeline_ancestors, [ids[2].1]);
        assert_eq!(ids[3].1, ids[4].1);
        assert_eq!(ids[6].1, ids[7].1);
        assert_ne!(ids[0].1, ids[3].1);
        assert_ne!(ids[3].1, ids[5].1);
        assert_ne!(ids[5].1, ids[6].1);
    }
}
