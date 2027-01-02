//! Port of senpi `packages/tui/src/autocomplete.ts`.
//!
//! Combined autocomplete provider handling `/` slash commands, `@` and bare-path file
//! suggestions (fd-backed fuzzy search plus directory listing), and `$` skill invocations.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use regex::RegexBuilder;
use unicode_normalization::UnicodeNormalization;

use crate::dollar_invocation_autocomplete::{
    find_dollar_skill_mentions, get_dollar_invocation_context, get_dollar_invocation_suggestions,
    known_skill_names,
};
use crate::slash_command_autocomplete::get_slash_command_suggestions;
use crate::utils::is_autocomplete_separator;

const PATH_DELIMITERS: [char; 5] = [' ', '\t', '"', '\'', '='];

const MAX_WALK_RESULTS: usize = 100;
// A query with few matches never reaches MAX_WALK_RESULTS, so it reads the whole tree. After this
// time the matches found so far are offered while the walk goes on.
const PARTIAL_RESULTS_AFTER_MS: u64 = 800;
// fd starts one thread per core; they contend in the kernel and double the CPU cost of a large tree.
const RECURSIVE_WALK_THREADS: usize = 3;
// fd does not walk in depth order, so an early list can miss a shallow file. This depth is read first.
const SHALLOW_WALK_DEPTH: usize = 4;
const WALK_REUSE_MS: u64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct WalkEntry {
    path: String,
    is_directory: bool,
}

#[derive(Debug, Default)]
struct WalkResult {
    entries: Vec<WalkEntry>,
    /// Every match is listed: the walk was not aborted or cut by its result limit.
    complete: bool,
}

/// Receives the entries of each batch of complete lines (senpi `onEntries`).
type WalkEntrySink<'a> = &'a mut dyn FnMut(&[WalkEntry]);
/// Gets what a slow walk has found so far and answers whether it had something to show.
type WalkPartialOffer<'a> = &'a mut dyn FnMut(&[WalkEntry]) -> bool;
/// Receives partial `@` file suggestions while the walk goes on.
type PartialItemSink<'a> = &'a mut dyn FnMut(&[AutocompleteItem]);

/// Per-walk limits and the observer that hears each batch of entries as it arrives.
struct WalkOptions<'a> {
    max_depth: Option<usize>,
    threads: Option<usize>,
    /// Receives the entries of each batch of complete lines (senpi `onEntries`).
    on_entries: Option<WalkEntrySink<'a>>,
    /// Polled while the walk waits for output (senpi's partial-results timer).
    on_poll: Option<&'a mut dyn FnMut()>,
}

/// Characters that mean the same to fd's regex engine and to JavaScript's.
fn is_reusable_query(query: &str) -> bool {
    query
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | ' ' | '-'))
}

/// The entries fd would list for `query`, out of a complete walk for a prefix of it (file name
/// match, smart case).
fn narrow_walk_entries(entries: &[WalkEntry], query: &str) -> Vec<WalkEntry> {
    let has_upper = query.chars().any(char::is_uppercase);
    let pattern_source = query.nfc().collect::<String>();
    let Ok(pattern) = RegexBuilder::new(&pattern_source)
        .case_insensitive(!has_upper)
        .build()
    else {
        return entries.to_vec();
    };
    entries
        .iter()
        .filter(|entry| {
            let name = basename_posix(&entry.path);
            if has_upper {
                pattern.is_match(&name.nfc().collect::<String>())
            } else {
                pattern.is_match(&fold_name(&name))
            }
        })
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutocompleteItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompleteSuggestions {
    pub items: Vec<AutocompleteItem>,
    pub prefix: String,
}

/// A slow search's partial list: what it found so far, offered while the search goes on (senpi
/// `onPartial`). The final suggestions replace it.
pub type PartialSuggestionSink = Box<dyn Fn(AutocompleteSuggestions) + Send>;

/// Line-local character range, `end` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MentionRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyCompletionResult {
    pub lines: Vec<String>,
    pub cursor_line: usize,
    pub cursor_col: usize,
}

pub type ArgumentCompletions = Rc<dyn Fn(&str) -> Option<Vec<AutocompleteItem>>>;

/// senpi's `AbortSignal` for one autocomplete request. `abort` marks the request aborted and kills
/// the in-flight `fd` child (`child.kill("SIGKILL")`), so a superseded walk stops early.
#[derive(Clone, Default)]
pub struct AutocompleteSignal {
    state: Arc<AutocompleteSignalState>,
}

#[derive(Default)]
struct AutocompleteSignalState {
    aborted: AtomicBool,
    /// The request's running `fd` children; the `@` search runs its two walks at once.
    children: Mutex<Vec<Child>>,
}

impl AutocompleteSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn abort(&self) {
        self.state.aborted.store(true, Ordering::SeqCst);
        for child in self
            .state
            .children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter_mut()
        {
            // Upstream kills only a still-running child; killing an exited one is a harmless error.
            let _ = child.kill();
        }
    }

    pub fn is_aborted(&self) -> bool {
        self.state.aborted.load(Ordering::SeqCst)
    }
}

/// The native shape of senpi's async `getSuggestions`: either resolved now, or resolved later by a
/// worker thread through the channel (polled by the editor from the host loop).
pub enum SuggestionRequest {
    Ready(Option<AutocompleteSuggestions>),
    Pending(mpsc::Receiver<Option<AutocompleteSuggestions>>),
}

/// A slash command definition or a plain completion item; senpi's `SlashCommand | AutocompleteItem`.
#[derive(Clone)]
pub enum CommandSpec {
    Command {
        name: String,
        description: Option<String>,
        argument_hint: Option<String>,
        get_argument_completions: Option<ArgumentCompletions>,
    },
    Item(AutocompleteItem),
}

impl CommandSpec {
    pub fn command(name: &str) -> Self {
        CommandSpec::Command {
            name: name.to_string(),
            description: None,
            argument_hint: None,
            get_argument_completions: None,
        }
    }

    pub fn with_description(name: &str, description: &str) -> Self {
        CommandSpec::Command {
            name: name.to_string(),
            description: Some(description.to_string()),
            argument_hint: None,
            get_argument_completions: None,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            CommandSpec::Command { name, .. } => name,
            CommandSpec::Item(item) => &item.value,
        }
    }

    pub fn description(&self) -> Option<&str> {
        match self {
            CommandSpec::Command { description, .. } => description.as_deref(),
            CommandSpec::Item(item) => item.description.as_deref(),
        }
    }

    pub fn argument_hint(&self) -> Option<&str> {
        match self {
            CommandSpec::Command { argument_hint, .. } => argument_hint.as_deref(),
            CommandSpec::Item(_) => None,
        }
    }

    pub fn argument_completions(&self) -> Option<&ArgumentCompletions> {
        match self {
            CommandSpec::Command {
                get_argument_completions,
                ..
            } => get_argument_completions.as_ref(),
            CommandSpec::Item(_) => None,
        }
    }
}

pub trait AutocompleteProvider {
    /// Characters that should naturally trigger this provider at token boundaries.
    fn trigger_characters(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_suggestions(
        &mut self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
    ) -> Option<AutocompleteSuggestions>;

    /// senpi's `getSuggestions(lines, line, col, { signal, force })`. Providers with slow work (the
    /// `fd` walk) return [`SuggestionRequest::Pending`] and honour `signal`; the default resolves
    /// synchronously through [`AutocompleteProvider::get_suggestions`]. Wrappers must forward it.
    fn request_suggestions(
        &mut self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
        _signal: &AutocompleteSignal,
    ) -> SuggestionRequest {
        SuggestionRequest::Ready(self.get_suggestions(lines, cursor_line, cursor_col, force))
    }

    /// senpi's `getSuggestions(lines, line, col, { signal, force, onPartial })`: a slow provider
    /// offers what it found so far through `on_partial` while the search goes on. Providers with
    /// slow work override this; the default drops the callback and resolves through
    /// [`AutocompleteProvider::request_suggestions`]. Wrappers must forward it.
    fn request_suggestions_with_partial(
        &mut self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
        signal: &AutocompleteSignal,
        _on_partial: Option<PartialSuggestionSink>,
    ) -> SuggestionRequest {
        self.request_suggestions(lines, cursor_line, cursor_col, force, signal)
    }

    fn apply_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        item: &AutocompleteItem,
        prefix: &str,
    ) -> ApplyCompletionResult;

    fn should_trigger_file_completion(
        &self,
        _lines: &[String],
        _cursor_line: usize,
        _cursor_col: usize,
    ) -> bool {
        true
    }

    /// Ranges on one logical line that resolve to a known mention (for example a `$skill` token).
    fn get_mention_ranges(&self, _line: &str) -> Vec<MentionRange> {
        Vec::new()
    }
}

pub fn to_display_path(value: &str) -> String {
    value.replace('\\', "/")
}

fn escape_regex(value: &str) -> String {
    let special = ".*+?^${}()|[]\\";
    let mut out = String::new();
    for ch in value.chars() {
        if special.contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// `segment` as a literal pattern. File names may be stored composed or decomposed (macOS keeps what
/// the program wrote), so a segment whose two forms differ matches either.
fn fd_segment_pattern(segment: &str) -> String {
    let composed: String = segment.nfc().collect();
    let decomposed: String = segment.nfd().collect();
    if composed == decomposed {
        return escape_regex(segment);
    }
    format!(
        "(?:{}|{})",
        escape_regex(&composed),
        escape_regex(&decomposed)
    )
}

fn build_fd_path_query(query: &str) -> String {
    let normalized = to_display_path(query);
    if !normalized.contains('/') {
        return if normalized.nfc().eq(normalized.nfd()) {
            normalized
        } else {
            fd_segment_pattern(&normalized)
        };
    }

    let has_trailing_separator = normalized.ends_with('/');
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        return normalized;
    }

    let separator_pattern = "[\\\\/]";
    let segments: Vec<String> = trimmed
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(fd_segment_pattern)
        .collect();
    if segments.is_empty() {
        return normalized;
    }

    let mut pattern = segments.join(separator_pattern);
    if has_trailing_separator {
        pattern.push_str(separator_pattern);
    }
    pattern
}

fn find_last_delimiter_end(text: &str) -> Option<usize> {
    text.char_indices()
        .rev()
        .find(|(_, ch)| PATH_DELIMITERS.contains(ch) || is_autocomplete_separator(*ch))
        .map(|(index, ch)| index + ch.len_utf8())
}

fn find_unclosed_quote_start(text: &str) -> Option<usize> {
    let mut in_quotes = false;
    let mut quote_start = None;
    for (index, ch) in text.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
            if in_quotes {
                quote_start = Some(index);
            }
        }
    }
    if in_quotes { quote_start } else { None }
}

fn is_token_start(text: &str, index: usize) -> bool {
    if index == 0 {
        return true;
    }
    text[..index].chars().next_back().is_some_and(|ch| {
        PATH_DELIMITERS.contains(&ch)
            || is_autocomplete_separator(ch)
            || matches!(ch, '(' | '[' | '{' | '<' | '`')
    })
}

fn extract_quoted_prefix(text: &str) -> Option<String> {
    let quote_start = find_unclosed_quote_start(text)?;

    if quote_start > 0 && text.as_bytes()[quote_start - 1] == b'@' {
        if !is_token_start(text, quote_start - 1) {
            return None;
        }
        return Some(text[quote_start - 1..].to_string());
    }

    if !is_token_start(text, quote_start) {
        return None;
    }

    Some(text[quote_start..].to_string())
}

struct ParsedPathPrefix {
    raw_prefix: String,
    is_at_prefix: bool,
    is_quoted_prefix: bool,
}

fn parse_path_prefix(prefix: &str) -> ParsedPathPrefix {
    if let Some(rest) = prefix.strip_prefix("@\"") {
        return ParsedPathPrefix {
            raw_prefix: rest.to_string(),
            is_at_prefix: true,
            is_quoted_prefix: true,
        };
    }
    if let Some(rest) = prefix.strip_prefix('"') {
        return ParsedPathPrefix {
            raw_prefix: rest.to_string(),
            is_at_prefix: false,
            is_quoted_prefix: true,
        };
    }
    if let Some(rest) = prefix.strip_prefix('@') {
        return ParsedPathPrefix {
            raw_prefix: rest.to_string(),
            is_at_prefix: true,
            is_quoted_prefix: false,
        };
    }
    ParsedPathPrefix {
        raw_prefix: prefix.to_string(),
        is_at_prefix: false,
        is_quoted_prefix: false,
    }
}

fn build_completion_value(path: &str, is_at_prefix: bool, is_quoted_prefix: bool) -> String {
    let needs_quotes = is_quoted_prefix || path.contains(' ');
    let prefix = if is_at_prefix { "@" } else { "" };

    if !needs_quotes {
        return format!("{prefix}{path}");
    }

    format!("{prefix}\"{path}\"")
}

// ---------- path helpers on `/` paths (Node `path` parity on Linux) ----------

fn normalize_posix(path: &str) -> String {
    let is_absolute = path.starts_with('/');
    let trailing = path.len() > 1 && path.ends_with('/');
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if matches!(out.last(), Some(&last) if last != "..") {
                    out.pop();
                } else if !is_absolute {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    let mut result = if is_absolute {
        format!("/{}", out.join("/"))
    } else {
        out.join("/")
    };
    if is_absolute && out.is_empty() {
        result = "/".to_string();
    }
    if trailing && !result.ends_with('/') {
        result.push('/');
    }
    if result.is_empty() {
        result = ".".to_string();
    }
    result
}

fn join_posix(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .copied()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        ".".to_string()
    } else {
        normalize_posix(&joined)
    }
}

fn basename_posix(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let bytes = path.as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    let slice = &path[..end];
    match slice.rfind('/') {
        None => slice.to_string(),
        Some(index) => slice[index + 1..].to_string(),
    }
}

/// How a typed path is read: the user's home, if there is one, and whether the Windows forms (`\`,
/// drives, network shares) apply.
struct PathRules {
    home: Option<String>,
    windows: bool,
}

impl PathRules {
    fn current() -> Self {
        Self {
            home: crate::process_env::home_dir().map(|home| home.to_string_lossy().into_owned()),
            windows: cfg!(windows),
        }
    }

    /// `path` with `/` only. On Unix `\` is an ordinary character of a name.
    fn with_slashes(&self, path: &str) -> String {
        if self.windows {
            to_display_path(path)
        } else {
            path.to_string()
        }
    }

    /// The length of the part of a `/` path that `..` cannot leave: `/`, and on Windows `C:/`, `C:`
    /// (the current folder of that drive) and `//server/share/`. `None` for a share that is not typed
    /// up to its closing separator: asking the network about every letter would stall the editor.
    fn root_len(&self, path: &str) -> Option<usize> {
        if self.windows {
            if let Some(rest) = path.strip_prefix("//") {
                let (server, rest) = rest.split_once('/')?;
                let (share, _) = rest.split_once('/')?;
                return (!server.is_empty() && !share.is_empty())
                    .then_some("//".len() + server.len() + "/".len() + share.len() + "/".len());
            }
            if let [drive, b':', rest @ ..] = path.as_bytes()
                && drive.is_ascii_alphabetic()
            {
                return Some(if rest.first() == Some(&b'/') { 3 } else { 2 });
            }
        }
        Some(usize::from(path.starts_with('/')))
    }

    /// `relative` (a `/` path) below `base`, with `.` and `..` folded.
    fn join(&self, base: &str, relative: &str) -> String {
        let mut base = self.with_slashes(base);
        if !base.is_empty() && !base.ends_with('/') {
            base.push('/');
        }
        match self.root_len(&base) {
            None | Some(0) => join_posix(&[&base, relative]),
            Some(root) => {
                let below = normalize_posix(&format!("/{}/{relative}", &base[root..]));
                format!("{}{below}", base[..root].trim_end_matches('/'))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathRoot {
    Home,
    Absolute,
    Relative,
    /// A network share that is not typed completely; there is no folder to list yet.
    Incomplete,
}

/// A typed path as the folder to list and the start of the name to look for in it.
#[derive(Debug, PartialEq, Eq)]
struct PathPrefix {
    root: PathRoot,
    /// As typed, with `/`; ends with `/` unless it is empty or the current folder of a drive (`C:`).
    folder: String,
    name: String,
}

fn split_path_prefix(prefix: &str, rules: &PathRules) -> PathPrefix {
    let mut path = rules.with_slashes(prefix);
    if path == "~" && rules.home.is_some() {
        path.push('/');
    }
    let root_len = rules.root_len(&path);
    let root = match root_len {
        _ if rules.home.is_some() && path.starts_with("~/") => PathRoot::Home,
        None => PathRoot::Incomplete,
        Some(0) => PathRoot::Relative,
        Some(_) => PathRoot::Absolute,
    };
    let name_start = path
        .rfind('/')
        .map_or(0, |index| index + 1)
        .max(root_len.unwrap_or(0));
    let name = path.split_off(name_start);
    PathPrefix {
        root,
        folder: path,
        name,
    }
}

impl PathPrefix {
    /// The folder on disk.
    fn search_dir(&self, base_path: &str, rules: &PathRules) -> Option<String> {
        match self.root {
            PathRoot::Home => Some(rules.join(rules.home.as_deref()?, &self.folder["~/".len()..])),
            PathRoot::Absolute => Some(self.folder.clone()),
            PathRoot::Relative => Some(rules.join(base_path, &self.folder)),
            PathRoot::Incomplete => None,
        }
    }

    /// The typed folder followed by the directory entry `name`.
    fn completed_with(&self, name: &str) -> String {
        if self.name.is_empty() {
            return format!("{}{name}", self.folder);
        }
        match self.root {
            PathRoot::Home => {
                format!("~/{}", join_posix(&[&self.folder["~/".len()..], name]))
            }
            PathRoot::Absolute if self.folder.ends_with('/') => {
                format!("{}/{name}", self.folder.trim_end_matches('/'))
            }
            PathRoot::Absolute | PathRoot::Incomplete => format!("{}{name}", self.folder),
            PathRoot::Relative => {
                let joined = join_posix(&[&self.folder, name]);
                if self.folder.starts_with("./") && !joined.starts_with("./") {
                    format!("./{joined}")
                } else {
                    joined
                }
            }
        }
    }
}

/// `text` for a comparison that ignores case and whether accents and Hangul are composed.
fn fold_name(text: &str) -> String {
    text.nfc().collect::<String>().to_lowercase()
}

fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
    let left_lower = left.to_lowercase();
    let right_lower = right.to_lowercase();
    match left_lower.cmp(&right_lower) {
        std::cmp::Ordering::Equal => left.cmp(right),
        other => other,
    }
}

// ---------- fd walk ----------

fn kill_walk_child(signal: &AutocompleteSignal, child_id: u32) {
    let mut children = signal
        .state
        .children
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(child) = children.iter_mut().find(|child| child.id() == child_id) {
        let _ = child.kill();
    }
}

fn walk_directory_with_fd(
    base_dir: &str,
    fd_path: &str,
    query: &str,
    signal: &AutocompleteSignal,
    options: WalkOptions<'_>,
) -> WalkResult {
    let WalkOptions {
        max_depth,
        threads,
        mut on_entries,
        mut on_poll,
    } = options;
    let mut args: Vec<String> = vec![
        "--base-directory".into(),
        base_dir.into(),
        "--max-results".into(),
        MAX_WALK_RESULTS.to_string(),
        "--type".into(),
        "f".into(),
        "--type".into(),
        "d".into(),
        "--follow".into(),
        "--hidden".into(),
        "--exclude".into(),
        ".git".into(),
        "--exclude".into(),
        ".git/*".into(),
        "--exclude".into(),
        ".git/**".into(),
    ];

    if let Some(depth) = max_depth {
        args.push("--max-depth".into());
        args.push(depth.to_string());
    }
    if let Some(threads) = threads {
        args.push("--threads".into());
        args.push(threads.to_string());
    }

    if to_display_path(query).contains('/') {
        args.push("--full-path".into());
    }

    if !query.is_empty() {
        args.push(build_fd_path_query(query));
    }

    if signal.is_aborted() {
        return WalkResult::default();
    }
    let Ok(mut child) = Command::new(fd_path)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return WalkResult::default();
    };
    let child_stdout = child.stdout.take();
    let child_id = child.id();
    {
        // Publish the child under the lock that `abort` takes, so an abort racing the spawn either
        // sees the child (and kills it) or is seen here.
        let mut children = signal
            .state
            .children
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if signal.is_aborted() {
            let _ = child.kill();
            let _ = child.wait();
            return WalkResult::default();
        }
        children.push(child);
    }

    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    let reader = child_stdout.map(|mut stdout| {
        std::thread::spawn(move || {
            let mut buffer = [0u8; 16 * 1024];
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if sender.send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        })
    });

    let mut results: Vec<WalkEntry> = Vec::new();
    let mut line_count = 0usize;
    let mut partial: Vec<u8> = Vec::new();
    let mut aborted = false;
    let read_started = reader.is_some();
    if reader.is_some() {
        loop {
            if signal.is_aborted() {
                aborted = true;
                break;
            }
            if let Some(poll) = on_poll.as_deref_mut() {
                poll();
            }
            match receiver.recv_timeout(Duration::from_millis(5)) {
                Ok(bytes) => {
                    partial.extend_from_slice(&bytes);
                    let Some(last_newline) = partial.iter().rposition(|byte| *byte == b'\n') else {
                        continue;
                    };
                    let complete: Vec<u8> = partial.drain(..=last_newline).collect();
                    let text = String::from_utf8_lossy(&complete);
                    let mut entries = Vec::new();
                    for line in text.split('\n') {
                        if line.is_empty() {
                            continue;
                        }
                        line_count += 1;
                        let display_line = to_display_path(line);
                        let has_trailing_separator = display_line.ends_with('/');
                        let normalized_path = if has_trailing_separator {
                            &display_line[..display_line.len() - 1]
                        } else {
                            display_line.as_str()
                        };
                        if normalized_path == ".git"
                            || normalized_path.starts_with(".git/")
                            || normalized_path.contains("/.git/")
                        {
                            continue;
                        }
                        entries.push(WalkEntry {
                            path: display_line,
                            is_directory: has_trailing_separator,
                        });
                    }
                    results.extend(entries.iter().cloned());
                    if let Some(callback) = on_entries.as_deref_mut() {
                        callback(&entries);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    aborted = aborted || signal.is_aborted();
    if aborted {
        kill_walk_child(signal, child_id);
    }
    // Take this walk's child out before waiting so a concurrent `abort` never blocks on the wait.
    let child = {
        let mut children = signal
            .state
            .children
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        children
            .iter()
            .position(|child| child.id() == child_id)
            .map(|index| children.swap_remove(index))
    };
    let status = child.map(|mut child| child.wait());
    let succeeded = matches!(status, Some(Ok(status)) if status.success());
    if aborted || signal.is_aborted() || !read_started || !succeeded {
        return WalkResult::default();
    }
    WalkResult {
        entries: results,
        complete: line_count < MAX_WALK_RESULTS,
    }
}

/// `fold_name(name).starts_with(folded_prefix)`, without folding an ASCII name: ASCII lowers byte for
/// byte, and a non-ASCII byte of `folded_prefix` never equals an ASCII byte of `name`.
fn starts_with_folded(name: &str, folded_prefix: &str) -> bool {
    // PERF-DIVERGENCE(senpi autocomplete.ts): upstream lowercases every directory entry name; an ASCII name is compared case-insensitively in place instead.
    if name.is_ascii() {
        return name
            .as_bytes()
            .get(..folded_prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(folded_prefix.as_bytes()));
    }
    fold_name(name).starts_with(folded_prefix)
}

struct LastCompleteWalk {
    base_dir: String,
    query: String,
    entries: Vec<WalkEntry>,
    at: Instant,
}

/// Offers a slow walk's finds once `PARTIAL_RESULTS_AFTER_MS` has passed, and again with each
/// further find until `on_partial` returns true: it had something to show.
struct PartialOffer<'a> {
    found: Vec<WalkEntry>,
    offered: Option<Vec<WalkEntry>>,
    due: bool,
    deadline: Instant,
    signal: &'a AutocompleteSignal,
    on_partial: Option<WalkPartialOffer<'a>>,
}

impl PartialOffer<'_> {
    fn poll_due(&mut self) {
        if !self.due && Instant::now() >= self.deadline {
            self.due = true;
            self.offer();
        }
    }

    fn on_entries(&mut self, entries: &[WalkEntry]) {
        self.found.extend(entries.iter().cloned());
        self.offer();
    }

    fn offer(&mut self) {
        if self.offered.is_some() || !self.due || self.signal.is_aborted() {
            return;
        }
        let Some(callback) = self.on_partial.as_deref_mut() else {
            return;
        };
        let entries = self.found.clone();
        if callback(&entries) {
            self.offered = Some(entries);
        }
    }
}

pub struct CombinedAutocompleteProvider {
    commands: Vec<CommandSpec>,
    known_skills: BTreeSet<String>,
    base_path: String,
    fd_path: Option<String>,
    last_complete_walk: Arc<Mutex<Option<LastCompleteWalk>>>,
}

impl CombinedAutocompleteProvider {
    pub fn new(commands: Vec<CommandSpec>, base_path: &str, fd_path: Option<String>) -> Self {
        Self {
            known_skills: known_skill_names(&commands),
            commands,
            base_path: base_path.to_string(),
            fd_path,
            last_complete_walk: Arc::new(Mutex::new(None)),
        }
    }

    fn is_leading_known_skill_command_run(&self, text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return false;
        }
        trimmed.split_whitespace().all(|token| {
            if !token.starts_with("/skill:") {
                return false;
            }
            let full = &token[1..];
            self.commands.iter().any(|command| command.name() == full)
        })
    }

    fn extract_at_prefix(&self, text: &str) -> Option<String> {
        if let Some(quoted) = extract_quoted_prefix(text)
            && quoted.starts_with("@\"")
        {
            return Some(quoted);
        }

        let token_start = find_last_delimiter_end(text).unwrap_or_default();

        let token = &text[token_start..];
        if token.starts_with('@') {
            return Some(token.to_string());
        }

        None
    }

    fn extract_path_prefix(
        &self,
        text: &str,
        force_extract: bool,
        windows: bool,
    ) -> Option<String> {
        if let Some(quoted) = extract_quoted_prefix(text) {
            return Some(quoted);
        }

        let path_prefix = match find_last_delimiter_end(text) {
            Some(index) => text[index..].to_string(),
            None => text.to_string(),
        };

        if force_extract {
            return Some(path_prefix);
        }

        if path_prefix.contains('/')
            || path_prefix.starts_with('.')
            || (windows && path_prefix.contains('\\'))
        {
            return Some(path_prefix);
        }

        if path_prefix.is_empty() && text.ends_with(' ') {
            return Some(path_prefix);
        }

        None
    }

    fn resolve_scoped_fuzzy_query(
        base_path: &str,
        raw_query: &str,
        rules: &PathRules,
    ) -> Option<(String, String, String)> {
        let normalized_query = to_display_path(raw_query);
        if !normalized_query.contains('/') {
            return None;
        }
        let typed = split_path_prefix(&normalized_query, rules);
        let base_dir = typed.search_dir(base_path, rules)?;
        if !Path::new(&base_dir).is_dir() {
            return None;
        }

        Some((base_dir, typed.name, typed.folder))
    }

    fn scoped_path_for_display(display_base: &str, relative_path: &str) -> String {
        let normalized_relative_path = to_display_path(relative_path);
        if display_base == "/" {
            return format!("/{normalized_relative_path}");
        }
        format!(
            "{}{}",
            to_display_path(display_base),
            normalized_relative_path
        )
    }

    fn get_file_suggestions(&self, prefix: &str, rules: &PathRules) -> Vec<AutocompleteItem> {
        let parsed = parse_path_prefix(prefix);
        let typed = split_path_prefix(&parsed.raw_prefix, rules);
        let Some(search_dir) = typed.search_dir(&self.base_path, rules) else {
            return Vec::new();
        };

        let entries = match std::fs::read_dir(&search_dir) {
            Ok(entries) => entries,
            Err(_) => return Vec::new(),
        };

        let mut suggestions: Vec<AutocompleteItem> = Vec::new();
        let folded_prefix = fold_name(&typed.name);
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !starts_with_folded(&name, &folded_prefix) {
                continue;
            }

            let file_type = entry.file_type();
            let mut is_directory = file_type
                .as_ref()
                .map(|file_type| file_type.is_dir())
                .unwrap_or(false);
            // Only a symlink (or an unknown type) can resolve to a directory; skip the stat otherwise.
            if !is_directory
                && file_type
                    .as_ref()
                    .ok()
                    .is_none_or(|file_type| file_type.is_symlink())
                && let Ok(metadata) = std::fs::metadata(entry.path())
            {
                is_directory = metadata.is_dir();
            }

            let relative_path = to_display_path(&typed.completed_with(&name));
            let path_value = if is_directory {
                format!("{relative_path}/")
            } else {
                relative_path
            };
            let value =
                build_completion_value(&path_value, parsed.is_at_prefix, parsed.is_quoted_prefix);

            suggestions.push(AutocompleteItem {
                value,
                label: format!("{name}{}", if is_directory { "/" } else { "" }),
                description: None,
            });
        }

        suggestions.sort_by(|left, right| {
            let left_is_dir = left.value.ends_with('/');
            let right_is_dir = right.value.ends_with('/');
            if left_is_dir && !right_is_dir {
                return std::cmp::Ordering::Less;
            }
            if !left_is_dir && right_is_dir {
                return std::cmp::Ordering::Greater;
            }
            locale_compare(&left.label, &right.label)
        });

        suggestions
    }

    fn score_entry(file_path: &str, query: &str, is_directory: bool) -> i64 {
        let folded_path = fold_name(file_path);
        let file_name = basename_posix(&folded_path);
        let folded_query = fold_name(query);

        let mut score = if file_name == folded_query {
            100
        } else if file_name.starts_with(&folded_query) {
            80
        } else if file_name.contains(&folded_query) {
            50
        } else if folded_path.contains(&folded_query) {
            30
        } else {
            0
        };

        if is_directory && score > 0 {
            score += 10;
        }

        score
    }

    /// Matches at any depth, shallow ones first. When the walks take long, `on_partial` gets what
    /// they found so far, and again with each further find until it returns true: it had something
    /// to show. Typing on after a complete walk narrows its entries instead of walking again.
    fn get_recursive_entries<'a>(
        fd_path: &str,
        base_dir: &str,
        query: &str,
        signal: &'a AutocompleteSignal,
        last_complete_walk: &Mutex<Option<LastCompleteWalk>>,
        on_partial: Option<WalkPartialOffer<'a>>,
    ) -> Vec<WalkEntry> {
        let reusable = is_reusable_query(query);
        if reusable {
            let cache = last_complete_walk
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(last) = cache.as_ref()
                && last.base_dir == base_dir
                && query.starts_with(&last.query)
                && last.at.elapsed().as_millis() < u128::from(WALK_REUSE_MS)
            {
                return narrow_walk_entries(&last.entries, query);
            }
        }
        let at = Instant::now();
        let offer = std::cell::RefCell::new(PartialOffer {
            found: Vec::new(),
            offered: None,
            due: false,
            deadline: at + Duration::from_millis(PARTIAL_RESULTS_AFTER_MS),
            signal,
            on_partial,
        });
        let mut on_entries = |entries: &[WalkEntry]| offer.borrow_mut().on_entries(entries);
        let mut on_poll = || offer.borrow_mut().poll_due();
        let shallow = walk_directory_with_fd(
            base_dir,
            fd_path,
            query,
            signal,
            WalkOptions {
                max_depth: Some(SHALLOW_WALK_DEPTH),
                threads: Some(RECURSIVE_WALK_THREADS),
                on_entries: Some(&mut on_entries),
                on_poll: Some(&mut on_poll),
            },
        );
        offer.borrow_mut().poll_due();
        let deep = walk_directory_with_fd(
            base_dir,
            fd_path,
            query,
            signal,
            WalkOptions {
                max_depth: None,
                threads: Some(RECURSIVE_WALK_THREADS),
                on_entries: Some(&mut on_entries),
                on_poll: Some(&mut on_poll),
            },
        );
        if reusable && deep.complete {
            let mut cache = last_complete_walk
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *cache = Some(LastCompleteWalk {
                base_dir: base_dir.to_string(),
                query: query.to_string(),
                entries: deep.entries.clone(),
                // The reuse window counts from when the walk finished, so a long walk is still
                // reusable right after it returns.
                at: Instant::now(),
            });
        }
        // A walk that fails lists nothing; what was already offered stays.
        let mut entries = shallow.entries;
        entries.extend(deep.entries);
        if let Some(offered) = offer.into_inner().offered {
            entries.extend(offered);
        }
        entries
    }

    /// Associated (not `&self`) so the walk can run on a worker thread with owned inputs.
    #[allow(clippy::too_many_arguments)]
    fn get_fuzzy_file_suggestions(
        base_path: &str,
        fd_path: &str,
        query: &str,
        is_quoted_prefix: bool,
        rules: &PathRules,
        signal: &AutocompleteSignal,
        last_complete_walk: &Mutex<Option<LastCompleteWalk>>,
        on_partial: Option<PartialItemSink<'_>>,
    ) -> Vec<AutocompleteItem> {
        if signal.is_aborted() {
            return Vec::new();
        }

        let scoped_query = Self::resolve_scoped_fuzzy_query(base_path, query, rules);
        let (fd_base_dir, fd_query) = match &scoped_query {
            Some((base_dir, scoped, _)) => (base_dir.clone(), scoped.clone()),
            None => (base_path.to_string(), query.to_string()),
        };

        let base_dir_entries = walk_directory_with_fd(
            &fd_base_dir,
            fd_path,
            &fd_query,
            signal,
            WalkOptions {
                max_depth: Some(1),
                threads: None,
                on_entries: None,
                on_poll: None,
            },
        )
        .entries;
        let display_base = scoped_query
            .as_ref()
            .map(|(_, _, display_base)| display_base.as_str());
        let suggest = |recursive_entries: &[WalkEntry]| -> Vec<AutocompleteItem> {
            let mut entries = base_dir_entries.clone();
            entries.extend(recursive_entries.iter().cloned());
            Self::rank_file_suggestions(&entries, &fd_query, display_base, is_quoted_prefix)
        };
        let recursive_entries = match on_partial {
            Some(on_partial) => {
                let mut offer = |entries: &[WalkEntry]| -> bool {
                    let items = suggest(entries);
                    if !items.is_empty() {
                        on_partial(&items);
                    }
                    !items.is_empty()
                };
                Self::get_recursive_entries(
                    fd_path,
                    &fd_base_dir,
                    &fd_query,
                    signal,
                    last_complete_walk,
                    Some(&mut offer),
                )
            }
            None => Self::get_recursive_entries(
                fd_path,
                &fd_base_dir,
                &fd_query,
                signal,
                last_complete_walk,
                None,
            ),
        };
        if signal.is_aborted() {
            return Vec::new();
        }
        suggest(&recursive_entries)
    }

    /// The best 20 of `entries` for `query`, each path once.
    fn rank_file_suggestions(
        entries: &[WalkEntry],
        query: &str,
        display_base: Option<&str>,
        is_quoted_prefix: bool,
    ) -> Vec<AutocompleteItem> {
        let mut seen_paths: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut unique_entries: Vec<&WalkEntry> = Vec::new();
        for entry in entries {
            if seen_paths.insert(entry.path.as_str()) {
                unique_entries.push(entry);
            }
        }

        let mut scored: Vec<(i64, &WalkEntry)> = unique_entries
            .into_iter()
            .map(|entry| {
                let score = if query.is_empty() {
                    1
                } else {
                    Self::score_entry(&entry.path, query, entry.is_directory)
                };
                (score, entry)
            })
            .filter(|(score, _)| *score > 0)
            .collect();

        // PERF-DIVERGENCE(senpi autocomplete.ts): upstream recomputes depth and lowercase inside every comparator call; we compute the same ordering key once per element. The resulting order is identical (stable sort).
        scored.sort_by_cached_key(|(score, entry)| {
            let depth = to_display_path(&entry.path)
                .split('/')
                .filter(|part| !part.is_empty())
                .count();
            (
                std::cmp::Reverse(*score),
                depth,
                entry.path.len(),
                entry.path.to_lowercase(),
                entry.path.clone(),
            )
        });

        scored
            .into_iter()
            .take(20)
            .map(|(_, entry)| {
                let path_without_slash = if entry.is_directory {
                    entry.path[..entry.path.len() - 1].to_string()
                } else {
                    entry.path.clone()
                };
                let display_path = match display_base {
                    Some(display_base) => {
                        Self::scoped_path_for_display(display_base, &path_without_slash)
                    }
                    None => path_without_slash.clone(),
                };
                let entry_name = basename_posix(&path_without_slash);
                let completion_path = if entry.is_directory {
                    format!("{display_path}/")
                } else {
                    display_path.clone()
                };
                let value = build_completion_value(&completion_path, true, is_quoted_prefix);

                AutocompleteItem {
                    value,
                    label: format!("{entry_name}{}", if entry.is_directory { "/" } else { "" }),
                    description: Some(display_path),
                }
            })
            .collect()
    }
}

impl AutocompleteProvider for CombinedAutocompleteProvider {
    /// The `@` fuzzy search walks with `fd`; senpi spawns it asynchronously with an abort signal, so
    /// here it runs on a worker thread and resolves through the channel. Everything else is
    /// synchronous and resolves immediately.
    fn request_suggestions(
        &mut self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
        signal: &AutocompleteSignal,
    ) -> SuggestionRequest {
        self.request_suggestions_with_partial(lines, cursor_line, cursor_col, force, signal, None)
    }

    fn request_suggestions_with_partial(
        &mut self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
        signal: &AutocompleteSignal,
        on_partial: Option<PartialSuggestionSink>,
    ) -> SuggestionRequest {
        let current_line = lines.get(cursor_line).cloned().unwrap_or_default();
        let text_before_cursor = current_line.get(..cursor_col).unwrap_or(&current_line);
        if let Some(at_prefix) = self.extract_at_prefix(text_before_cursor) {
            let Some(fd_path) = self.fd_path.clone() else {
                return SuggestionRequest::Ready(None);
            };
            let parsed = parse_path_prefix(&at_prefix);
            let base_path = self.base_path.clone();
            let rules = PathRules::current();
            let signal = signal.clone();
            let last_complete_walk = Arc::clone(&self.last_complete_walk);
            let (sender, receiver) = mpsc::channel();
            let partial_prefix = at_prefix.clone();
            std::thread::spawn(move || {
                let mut emit = on_partial.map(|sink| {
                    let prefix = partial_prefix;
                    move |items: &[AutocompleteItem]| {
                        sink(AutocompleteSuggestions {
                            items: items.to_vec(),
                            prefix: prefix.clone(),
                        });
                    }
                });
                let items = Self::get_fuzzy_file_suggestions(
                    &base_path,
                    &fd_path,
                    &parsed.raw_prefix,
                    parsed.is_quoted_prefix,
                    &rules,
                    &signal,
                    &last_complete_walk,
                    emit.as_mut()
                        .map(|callback| callback as PartialItemSink<'_>),
                );
                let suggestions = (!items.is_empty()).then_some(AutocompleteSuggestions {
                    items,
                    prefix: at_prefix,
                });
                // The receiver is gone when the editor dropped a superseded request.
                let _ = sender.send(suggestions);
            });
            return SuggestionRequest::Pending(receiver);
        }
        SuggestionRequest::Ready(self.get_suggestions(lines, cursor_line, cursor_col, force))
    }
    fn get_mention_ranges(&self, line: &str) -> Vec<MentionRange> {
        if !line.contains('$') {
            return Vec::new();
        }
        find_dollar_skill_mentions(line, &self.known_skills)
            .into_iter()
            .map(|mention| MentionRange {
                start: mention.start,
                end: mention.end,
            })
            .collect()
    }

    fn get_suggestions(
        &mut self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
    ) -> Option<AutocompleteSuggestions> {
        let current_line = lines.get(cursor_line).cloned().unwrap_or_default();
        let text_before_cursor = current_line
            .get(..cursor_col)
            .unwrap_or(&current_line)
            .to_string();

        if let Some(at_prefix) = self.extract_at_prefix(&text_before_cursor) {
            let parsed = parse_path_prefix(&at_prefix);
            let Some(fd_path) = &self.fd_path else {
                return None;
            };
            let suggestions = Self::get_fuzzy_file_suggestions(
                &self.base_path,
                fd_path,
                &parsed.raw_prefix,
                parsed.is_quoted_prefix,
                &PathRules::current(),
                &AutocompleteSignal::new(),
                &self.last_complete_walk,
                None,
            );
            if suggestions.is_empty() {
                return None;
            }
            return Some(AutocompleteSuggestions {
                items: suggestions,
                prefix: at_prefix,
            });
        }

        if let Some(context) =
            get_dollar_invocation_context(&text_before_cursor, cursor_line, &self.commands)
        {
            let suggestions = get_dollar_invocation_suggestions(
                &self.commands,
                &context.query,
                context.skills_only,
            );
            if suggestions.is_empty() {
                return None;
            }
            return Some(AutocompleteSuggestions {
                items: suggestions,
                prefix: context.prefix,
            });
        }

        if !force && text_before_cursor.starts_with('/') {
            if let Some(space_index) = text_before_cursor.find(' ') {
                let token_start = text_before_cursor
                    .char_indices()
                    .rev()
                    .find(|(_, ch)| ch.is_whitespace())
                    .map(|(index, _)| index + 1)
                    .unwrap_or(0);
                let current_token = text_before_cursor
                    .get(token_start..)
                    .unwrap_or("")
                    .to_string();
                if current_token.starts_with("/skill:") {
                    let before = text_before_cursor.get(..token_start).unwrap_or("");
                    if self.is_leading_known_skill_command_run(before) {
                        let skill_commands: Vec<CommandSpec> = self
                            .commands
                            .iter()
                            .filter(|command| command.name().starts_with("skill:"))
                            .cloned()
                            .collect();
                        let filtered =
                            get_slash_command_suggestions(&skill_commands, &current_token[1..]);
                        if filtered.is_empty() {
                            return None;
                        }
                        return Some(AutocompleteSuggestions {
                            items: filtered,
                            prefix: current_token,
                        });
                    }
                }

                let command_name = &text_before_cursor[1..space_index];
                let argument_text = &text_before_cursor[space_index + 1..];

                let command = self
                    .commands
                    .iter()
                    .find(|command| command.name() == command_name)?;
                let get_argument_completions = command.argument_completions()?;
                let argument_suggestions = get_argument_completions(argument_text)?;
                if argument_suggestions.is_empty() {
                    return None;
                }

                return Some(AutocompleteSuggestions {
                    items: argument_suggestions,
                    prefix: argument_text.to_string(),
                });
            }

            let prefix = &text_before_cursor[1..];
            let filtered = get_slash_command_suggestions(&self.commands, prefix);
            if filtered.is_empty() {
                return None;
            }
            return Some(AutocompleteSuggestions {
                items: filtered,
                prefix: text_before_cursor.clone(),
            });
        }

        let rules = PathRules::current();
        let path_match = self.extract_path_prefix(&text_before_cursor, force, rules.windows)?;
        let suggestions = self.get_file_suggestions(&path_match, &rules);
        if suggestions.is_empty() {
            return None;
        }

        Some(AutocompleteSuggestions {
            items: suggestions,
            prefix: path_match,
        })
    }

    fn apply_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        item: &AutocompleteItem,
        prefix: &str,
    ) -> ApplyCompletionResult {
        let current_line = lines.get(cursor_line).cloned().unwrap_or_default();
        let before_prefix = current_line
            .get(..cursor_col.saturating_sub(prefix.len()))
            .unwrap_or_default()
            .to_string();
        let after_cursor = current_line
            .get(cursor_col..)
            .unwrap_or_default()
            .to_string();
        let is_quoted_prefix = prefix.starts_with('"') || prefix.starts_with("@\"");
        let has_leading_quote_after_cursor = after_cursor.starts_with('"');
        let has_trailing_quote_in_item = item.value.ends_with('"');
        let adjusted_after_cursor =
            if is_quoted_prefix && has_trailing_quote_in_item && has_leading_quote_after_cursor {
                after_cursor[1..].to_string()
            } else {
                after_cursor.clone()
            };

        let mut new_lines = lines.to_vec();

        if prefix.starts_with('$') && (item.value.starts_with('/') || item.value.starts_with('$')) {
            let new_line = format!("{before_prefix}{} {adjusted_after_cursor}", item.value);
            new_lines[cursor_line] = new_line;
            return ApplyCompletionResult {
                lines: new_lines,
                cursor_line,
                cursor_col: before_prefix.len() + item.value.len() + 1,
            };
        }

        let is_slash_command = prefix.starts_with('/')
            && !prefix[1..].contains('/')
            && (before_prefix.trim().is_empty()
                || (prefix.starts_with("/skill:")
                    && self.is_leading_known_skill_command_run(&before_prefix)));
        if is_slash_command {
            let new_line = format!("{before_prefix}/{} {adjusted_after_cursor}", item.value);
            new_lines[cursor_line] = new_line;
            return ApplyCompletionResult {
                lines: new_lines,
                cursor_line,
                cursor_col: before_prefix.len() + item.value.len() + 2,
            };
        }

        if prefix.starts_with('@') {
            let is_directory = item.label.ends_with('/');
            let suffix = if is_directory { "" } else { " " };
            let new_line = format!(
                "{before_prefix}{}{suffix}{adjusted_after_cursor}",
                item.value
            );
            new_lines[cursor_line] = new_line;

            let has_trailing_quote = item.value.ends_with('"');
            let cursor_offset = if is_directory && has_trailing_quote {
                item.value.len() - 1
            } else {
                item.value.len()
            };

            return ApplyCompletionResult {
                lines: new_lines,
                cursor_line,
                cursor_col: before_prefix.len() + cursor_offset + suffix.len(),
            };
        }

        let text_before_cursor = current_line
            .get(..cursor_col)
            .unwrap_or_default()
            .to_string();
        if text_before_cursor.contains('/') && text_before_cursor.contains(' ') {
            let new_line = format!("{before_prefix}{}{adjusted_after_cursor}", item.value);
            new_lines[cursor_line] = new_line;

            let is_directory = item.label.ends_with('/');
            let has_trailing_quote = item.value.ends_with('"');
            let cursor_offset = if is_directory && has_trailing_quote {
                item.value.len() - 1
            } else {
                item.value.len()
            };

            return ApplyCompletionResult {
                lines: new_lines,
                cursor_line,
                cursor_col: before_prefix.len() + cursor_offset,
            };
        }

        let new_line = format!("{before_prefix}{}{adjusted_after_cursor}", item.value);
        new_lines[cursor_line] = new_line;

        let is_directory = item.label.ends_with('/');
        let has_trailing_quote = item.value.ends_with('"');
        let cursor_offset = if is_directory && has_trailing_quote {
            item.value.len() - 1
        } else {
            item.value.len()
        };

        ApplyCompletionResult {
            lines: new_lines,
            cursor_line,
            cursor_col: before_prefix.len() + cursor_offset,
        }
    }

    fn should_trigger_file_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
    ) -> bool {
        let current_line = lines.get(cursor_line).cloned().unwrap_or_default();
        let text_before_cursor = current_line.get(..cursor_col).unwrap_or(&current_line);
        let trimmed = text_before_cursor.trim();
        if trimmed.starts_with('/') && !trimmed.contains(' ') {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(home: Option<&str>, windows: bool) -> PathRules {
        PathRules {
            home: home.map(str::to_string),
            windows,
        }
    }

    /// The folder on disk and the completion of `prefix` with an entry called `entry`.
    fn resolved(prefix: &str, base: &str, rules: &PathRules) -> (Option<String>, String) {
        let typed = split_path_prefix(prefix, rules);
        (typed.search_dir(base, rules), typed.completed_with("entry"))
    }

    fn file_values(base: &Path, prefix: &str, rules: &PathRules) -> Vec<String> {
        CombinedAutocompleteProvider::new(vec![], &base.to_string_lossy(), None)
            .get_file_suggestions(prefix, rules)
            .into_iter()
            .map(|item| item.value)
            .collect()
    }

    #[test]
    fn splits_windows_paths() {
        use PathRoot::{Absolute, Home, Incomplete, Relative};
        let rules = rules(Some(r"C:\Users\me"), true);
        for (prefix, root, folder, name) in [
            (r"C:\Us", Absolute, "C:/", "Us"),
            ("C:/", Absolute, "C:/", ""),
            (r"d:\a\b c", Absolute, "d:/a/", "b c"),
            ("C:", Absolute, "C:", ""),
            ("C:Us", Absolute, "C:", "Us"),
            (r"\Us", Absolute, "/", "Us"),
            (r"\\", Incomplete, "//", ""),
            (r"\\server", Incomplete, "//", "server"),
            (r"\\server\share", Incomplete, "//server/", "share"),
            (r"\\server\share\", Absolute, "//server/share/", ""),
            (r"\\server\share\a\b", Absolute, "//server/share/a/", "b"),
            ("~", Home, "~/", ""),
            (r"~\Doc", Home, "~/", "Doc"),
            (r"src\ma", Relative, "src/", "ma"),
            ("ma", Relative, "", "ma"),
        ] {
            let expected = PathPrefix {
                root,
                folder: folder.into(),
                name: name.into(),
            };
            assert_eq!(split_path_prefix(prefix, &rules), expected, "{prefix}");
        }
    }

    #[test]
    fn windows_paths_keep_their_drive_and_share() {
        let rules = rules(Some(r"C:\Users\me"), true);
        let share = r"\\server\share\work";
        for (prefix, base, folder, completed) in [
            (r"C:\Us", r"D:\work", Some("C:/"), "C:/entry"),
            ("C:/", r"D:\work", Some("C:/"), "C:/entry"),
            ("C:Us", r"D:\work", Some("C:"), "C:entry"),
            (r"..\..\..\x", r"D:\work", Some("D:/"), "../../../entry"),
            (r".\src\x", r"D:\work", Some("D:/work/src/"), "./src/entry"),
            ("sr", r"D:\work", Some("D:/work/"), "entry"),
            (r"~\Doc", r"D:\work", Some("C:/Users/me/"), "~/entry"),
            ("sr", share, Some("//server/share/work/"), "entry"),
            (r"..\..\x", share, Some("//server/share/"), "../../entry"),
            (
                r"\\server\share\a",
                "",
                Some("//server/share/"),
                "//server/share/entry",
            ),
            (r"\\server\sh", r"D:\work", None, "//server/entry"),
        ] {
            assert_eq!(
                resolved(prefix, base, &rules),
                (folder.map(str::to_string), completed.to_string()),
                "{prefix} in {base}"
            );
        }
    }

    #[test]
    fn unix_paths_know_only_the_slash() {
        let rules = rules(Some("/home/me"), false);
        for (prefix, folder, completed) in [
            ("/usr/lo", "/usr/", "/usr/entry"),
            ("/", "/", "/entry"),
            ("//a", "//", "/entry"),
            ("/a/../b", "/a/../", "/a/../entry"),
            ("~", "/home/me/", "~/entry"),
            ("~/a/../b", "/home/me/", "~/entry"),
            ("a/../b", "/work/", "entry"),
            ("./s", "/work/", "./entry"),
            ("../s", "/", "../entry"),
            ("C:/a", "/work/C:/", "C:/entry"),
            (r"C:\a", "/work/", "entry"),
            (r"~\a", "/work/", "entry"),
            (r"dir/a\b", "/work/dir/", "dir/entry"),
        ] {
            assert_eq!(
                resolved(prefix, "/work", &rules),
                (Some(folder.to_string()), completed.to_string()),
                "{prefix}"
            );
        }
        assert_eq!(split_path_prefix(r"dir/a\b", &rules).name, r"a\b");
    }

    #[test]
    fn completes_typed_backslashes_on_windows_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("src")).expect("mkdir");
        std::fs::write(dir.path().join("src").join("main.rs"), "").expect("write");

        let provider = CombinedAutocompleteProvider::new(vec![], "", None);
        let line = r"see src\ma";
        let typed = provider.extract_path_prefix(line, false, true);
        assert_eq!(typed.as_deref(), Some(r"src\ma"));
        assert_eq!(provider.extract_path_prefix(line, false, false), None);

        assert_eq!(
            file_values(dir.path(), r"src\ma", &rules(None, true)),
            ["src/main.rs"]
        );
        assert!(file_values(dir.path(), r"\\server\src", &rules(None, true)).is_empty());
        #[cfg(unix)]
        assert!(file_values(dir.path(), r"src\ma", &rules(None, false)).is_empty());
    }

    #[test]
    fn tilde_is_an_ordinary_name_without_a_home() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("~notes.md"), "").expect("write");
        std::fs::write(dir.path().join("other.md"), "").expect("write");
        for windows in [false, true] {
            let rules = rules(None, windows);
            assert_eq!(file_values(dir.path(), "~", &rules), ["~notes.md"]);
            assert!(file_values(dir.path(), "~/", &rules).is_empty());
            assert!(file_values(dir.path(), "~/other", &rules).is_empty());
            let base = dir.path().to_string_lossy();
            assert_eq!(
                CombinedAutocompleteProvider::resolve_scoped_fuzzy_query(&base, "~/other", &rules),
                None
            );
        }
    }

    #[test]
    fn fuzzy_search_matches_composed_and_decomposed_names() {
        let decomposed = "\u{1112}\u{1161}\u{11ab}";
        assert_eq!(build_fd_path_query("한"), format!("(?:한|{decomposed})"));
        assert_eq!(
            build_fd_path_query("src/한/a.b"),
            format!(r"src[\\/](?:한|{decomposed})[\\/]a\.b")
        );
        assert_eq!(build_fd_path_query("file.txt"), "file.txt");

        let path = format!("docs/{decomposed}.md");
        for query in ["한", decomposed] {
            assert_eq!(
                CombinedAutocompleteProvider::score_entry(&path, query, false),
                80
            );
        }
    }
}
