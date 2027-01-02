//! Port of `permission-system/shell-path-words.ts` (senpi#9638): the paths a shell command names, read from the words
//! the command rules read.

use crate::{
    bash_command_segments::{
        BRACE_CLOSE, BRACE_COMMA, BRACE_OPEN, BashReadWord, BashWordPart, plain_braces,
        read_bash_words,
    },
    external_dir::{expand_home, lexical_resolve, network_root_on},
};
use regex::Regex;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

/// Characters of spellings looked at for one command; past it the answer is that any path can be named.
const MAX_WORK: usize = 600_000;
/// What looking at one spelling costs besides its length.
const WORK_PER_LOOK: usize = 20;
/// Paths one command may name before the same answer.
const MAX_PATHS: usize = 2000;
/// No system opens a longer path.
const MAX_PATH_LENGTH: usize = 32_768;
/// Values kept for one variable the command itself sets.
const MAX_VALUES: usize = 8;
/// Programs that take a separator as in `cut -d/`, `awk -F/` and `sort -t/`.
const SEPARATOR_PROGRAMS: [&str; 8] = [
    "awk", "column", "cut", "gawk", "join", "mawk", "paste", "sort",
];
/// Commands that can change a variable without spelling its name as a word of its own.
const VARIABLE_CHANGERS: [&str; 16] = [
    "alias",
    "coproc",
    "declare",
    "eval",
    "export",
    "getopts",
    "local",
    "mapfile",
    "printf",
    "read",
    "readarray",
    "readonly",
    "source",
    "typeset",
    "unset",
    "wait",
];
/// Stands for an expansion that may be empty: `$dir/src` is `/src` only if `$dir` is.
const UNKNOWN: char = '\u{E000}';
/// Stands for the blank an unset `IFS` holds.
const BLANK: char = '\u{E001}';

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a fixed pattern")
}

/// Names a shell sets itself, so this process's environment does not know their value.
static SHELL_SET: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^(?:[?$#!@*-]|[0-9]+|BASH.*|COLUMNS|DIRSTACK|EPOCH.*|EUID|FUNCNAME|GROUPS|HIST.*|HOSTNAME|HOSTTYPE|IFS|LINENO|LINES|MACHTYPE|OPT.*|OSTYPE|PIPESTATUS|PPID|PS[0-4]|RANDOM|REPLY|SECONDS|SHELLOPTS|SHLVL|SRANDOM|UID|ZSH.*)$",
    )
});
/// Devices that hold no file of the user's; `/dev/fd/N` is a file the command has already opened by name.
static OWN_STREAM: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^/dev/(?:null|zero|tty|std(?:in|out|err)|fd/[0-9]+)$"));
static PRINT_DIRECTORY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:\$\(\s*pwd(?:\s+-[LP])?\s*\)|`\s*pwd(?:\s+-[LP])?\s*`)$"));

/// The command names more than can be looked at.
struct TooMuch;

/// The paths of one shell command, collected within a fixed amount of work.
struct PathReader<'a> {
    paths: Vec<String>,
    seen: HashSet<String>,
    work: usize,
    cwd: &'a Path,
    cwd_text: String,
    home: &'a Path,
    windows: bool,
    /// The names the command gives a value to, each with the plain values it gives.
    assigned: HashMap<String, Vec<String>>,
    /// Those of `assigned` that hold one of their values wherever the command reads them.
    settled: HashSet<String>,
}

impl<'a> PathReader<'a> {
    fn new(
        command: &str,
        words: &[BashReadWord],
        cwd: &'a Path,
        home: &'a Path,
        windows: bool,
    ) -> Self {
        let mut assigned: HashMap<String, Vec<String>> = HashMap::new();
        for word in words {
            let text = word.parts.first().map_or("", BashWordPart::as_written);
            let Some((name, value)) = named_value(text) else {
                continue;
            };
            let values = assigned.entry(name.to_owned()).or_default();
            if word.parts.len() == 1 && !value.is_empty() && values.len() < MAX_VALUES {
                values.push(plain_braces(value));
            }
        }
        Self {
            paths: Vec::new(),
            seen: HashSet::new(),
            work: 0,
            cwd,
            cwd_text: cwd.to_string_lossy().into_owned(),
            home,
            windows,
            assigned,
            settled: settled_names(command, words),
        }
    }

    fn spend(&mut self, text: &str) -> Result<(), TooMuch> {
        self.work += text.chars().count() + WORK_PER_LOOK;
        if self.work > MAX_WORK || self.paths.len() > MAX_PATHS {
            Err(TooMuch)
        } else {
            Ok(())
        }
    }

    fn insert(&mut self, path: &str) {
        if self.seen.insert(path.to_owned()) {
            self.paths.push(path.to_owned());
        }
    }

    fn read(&mut self, word: &BashReadWord) -> Result<(), TooMuch> {
        let changes_directory = matches!(word.program.as_str(), "cd" | "chdir" | "pushd");
        for spelled in self.spellings(&word.parts)? {
            for item in self.expand_braces(spelled)? {
                if item.is_empty() && changes_directory {
                    self.insert("~");
                }
                // `IFS` starts out as blanks, so `a${IFS}b` is two words.
                for text in item.split(BLANK) {
                    self.read_text(text, word)?;
                }
            }
        }
        Ok(())
    }

    /// What the word reads as once expanded: with each value a variable is known to take, as a name, and as nothing.
    fn spellings(&mut self, parts: &[BashWordPart]) -> Result<Vec<String>, TooMuch> {
        let known: Vec<Vec<String>> = parts.iter().map(|part| self.values_of(part)).collect();
        let count = known.iter().map(Vec::len).max().unwrap_or(0);
        let mut spelled: Vec<String> = (0..count)
            .map(|at| {
                known
                    .iter()
                    .filter_map(|values| values.get(at).or(values.last()))
                    .map(String::as_str)
                    .collect()
            })
            .collect();
        if known.iter().any(|values| is_open(values)) {
            spelled.push(
                known
                    .iter()
                    .zip(parts)
                    .map(|(values, part)| {
                        if is_open(values) {
                            part.as_written().replace(['/', '\\'], "_")
                        } else {
                            values.first().cloned().unwrap_or_default()
                        }
                    })
                    .collect(),
            );
        }
        let mut texts = Vec::new();
        for text in spelled {
            self.spend(&text)?;
            let text = self.spell_home(&text);
            if !texts.contains(&text) {
                texts.push(text);
            }
        }
        Ok(texts)
    }

    /// Only `$HOME/…` keeps its spelling: `$HOME.old` is another folder.
    fn spell_home(&self, text: &str) -> String {
        let mut pieces = text.split("$HOME");
        let mut out = pieces.next().unwrap_or_default().to_owned();
        let mut pieces = pieces.peekable();
        while let Some(piece) = pieces.next() {
            let ends = piece.is_empty() && pieces.peek().is_none();
            if ends || piece.starts_with(['/', '\\']) {
                out.push_str("$HOME");
            } else {
                out.push_str(&self.home.to_string_lossy());
            }
            out.push_str(piece);
        }
        out
    }

    /// The values a part can take; [`UNKNOWN`] among them when only the shell will know.
    fn values_of(&self, part: &BashWordPart) -> Vec<String> {
        let unknown = || UNKNOWN.to_string();
        let (raw, name, rest) = match part {
            BashWordPart::Text(text) => return vec![text.clone()],
            BashWordPart::Expansion { raw, name, rest } => {
                (raw, name, rest.as_deref().unwrap_or_default())
            }
        };
        if PRINT_DIRECTORY.is_match(raw) {
            return vec![self.cwd_text.clone()];
        }
        let Some(name) = name else {
            return vec![unknown()];
        };
        let assigned = self.assigned.get(name);
        if name == "IFS" && rest.is_empty() && assigned.is_none() {
            return vec![BLANK.to_string()];
        }
        let own = self.own_value(name);
        let mut values = match assigned {
            None => vec![own.unwrap_or_else(unknown)],
            // DIVERGENCE(permission-system/shell-path-words.ts): upstream also reads `$out/lib` as `/lib` after
            // `out=dist;`, and so asks for a folder the command does not name wherever `/lib` exists.
            Some(assigned) if self.settled.contains(name) => assigned.clone(),
            Some(assigned) => {
                let own = own.filter(|value| !value.is_empty());
                let mut values = assigned.clone();
                values.extend([own.unwrap_or_else(unknown), unknown()]);
                values
            }
        };
        if rest.is_empty() {
            return values;
        }
        let operator = rest.strip_prefix(':').unwrap_or(rest);
        if let Some(fallback) = operator.strip_prefix(['-', '=', '+']) {
            values.retain(|value| !value.is_empty());
            values.push(fallback.replace(['"', '\'', '\\'], ""));
            return values;
        }
        if operator.starts_with('?') {
            return values;
        }
        // Any other operator changes the value in a way this does not follow; `%` cuts a path to a folder above.
        if rest.starts_with('%') {
            let cut: Vec<String> = values
                .iter()
                .filter(|value| **value != unknown())
                .map(|value| parent_folder(&expand_home(value, self.home)))
                .collect();
            values.extend(cut);
        }
        values.push(unknown());
        values
    }

    /// The value a variable has before the command runs, or `None` when it is unknown here.
    fn own_value(&self, name: &str) -> Option<String> {
        match name {
            // `$HOME` stays as written: the path resolver, the prompt and stored rules know it.
            "HOME" => return Some("$HOME".to_owned()),
            "PWD" => return Some(self.cwd_text.clone()),
            _ if SHELL_SET.is_match(name) => return None,
            _ => {}
        }
        let value = std::env::var_os(name)
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        // A list such as `PATH` names no one path.
        (!value.contains(if self.windows { ';' } else { ':' })).then_some(value)
    }

    /// `a{b,c}` as `ab` and `ac`.
    fn expand_braces(&mut self, text: String) -> Result<Vec<String>, TooMuch> {
        let mut done = Vec::new();
        let mut pending = vec![text];
        while let Some(next) = pending.pop() {
            let list = next
                .find(BRACE_CLOSE)
                .and_then(|close| Some((next[..close].rfind(BRACE_OPEN)?, close)));
            let Some((open, close)) = list else {
                done.push(plain_braces(&next));
                continue;
            };
            let before = &next[..open];
            let after = &next[close + BRACE_CLOSE.len_utf8()..];
            let items = &next[open + BRACE_OPEN.len_utf8()..close];
            if items.contains(BRACE_COMMA) {
                for item in items.split(BRACE_COMMA) {
                    let spelled = format!("{before}{item}{after}");
                    self.spend(&spelled)?;
                    pending.push(spelled);
                }
            } else {
                // `{x}` and `{1..3}` name nothing new.
                let spelled = format!("{before}{{{items}}}{after}");
                self.spend(&spelled)?;
                pending.push(spelled);
            }
        }
        Ok(done)
    }

    /// Adds the paths one expanded word can name: itself, and what stands behind an option or a separator in it.
    fn read_text(&mut self, text: &str, word: &BashReadWord) -> Result<(), TooMuch> {
        let (program, guess) = (word.program.as_str(), word.guess);
        self.spend(text)?;
        if guess && is_slashes(text) {
            // `ls /` names the root; the `/` in `s/^/> /` or in a sentence does not.
            if program.starts_with(|ch: char| ch.is_ascii_alphabetic())
                && program
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "_+-".contains(ch))
            {
                self.insert("/");
            }
            return Ok(());
        }
        let gives_separator =
            matches!(text, "-d/" | "-F/" | "-t/") && SEPARATOR_PROGRAMS.contains(&program);
        if !text.starts_with('-') {
            self.add(text, guess)?;
        } else if !(text.starts_with("--") || gives_separator) {
            // `-C../x`, and a cluster as in `-xf../x`.
            for (at, (index, _)) in text.char_indices().enumerate().take(8).skip(2) {
                let value = &text[index..];
                let value = value.strip_prefix('@').unwrap_or(value);
                self.add(value, guess || (at > 2 && self.starts_at_root(value)))?;
                if self.windows && starts_with_drive_path(value) {
                    break;
                }
            }
        }
        let separators = self.separators(text);
        if separators.len() > MAX_PATHS {
            return Err(TooMuch);
        }
        let bytes = text.as_bytes();
        let is_assignment = text
            .split_once('=')
            .is_some_and(|(name, _)| is_name(name.strip_suffix('+').unwrap_or(name)));
        for (count, &index) in separators.iter().enumerate() {
            let sign = bytes[index];
            let end = separators.get(count + 1).copied().unwrap_or(text.len());
            let value = &text[index + 1..end];
            self.spend(value)?;
            // The start of a sentence is no list.
            if count == 0 && sign != b'=' {
                self.add(&text[..index], guess || text.contains(char::is_whitespace))?;
            }
            // `https://…` names a host, not a path.
            if sign == b':' && value.starts_with("//") {
                continue;
            }
            // `/a` in `x:/a` can belong to another machine or a container; in `X=b:/a`, `--x=/a` and `@/a` it is a
            // path here.
            let is_path = sign == b'='
                || (sign == b':' && is_assignment)
                || index == 0
                || bytes[index - 1] == b'=';
            self.add(value, guess || (!is_path && self.starts_at_root(value)))?;
            if sign == b'=' && count < 4 {
                self.spend(text)?;
                self.add(&text[index + 1..], guess)?;
            }
        }
        Ok(())
    }

    /// Where `text` has a sign that splits a word into names.
    fn separators(&self, text: &str) -> Vec<usize> {
        let bytes = text.as_bytes();
        let splits = |byte: u8| b"=:,@<".contains(&byte);
        // The `:` of a drive (`C:\`, `X=C:/`, `-IC:/`) belongs to its path.
        let of_drive = |index: usize| {
            self.windows
                && bytes[index] == b':'
                && index > 0
                && bytes[index - 1].is_ascii_alphabetic()
                && matches!(bytes.get(index + 1), Some(b'/' | b'\\'))
                && (index == 1
                    || splits(bytes[index - 2])
                    || (index == 3 && bytes[0] == b'-' && bytes[1].is_ascii_alphanumeric()))
        };
        (0..bytes.len())
            .filter(|index| splits(bytes[*index]) && !of_drive(*index))
            .collect()
    }

    fn starts_at_root(&self, text: &str) -> bool {
        text.starts_with('/') || (self.windows && text.starts_with('\\'))
    }

    /// Whether `text` is a path that can lead out of a folder.
    fn leads_out(&self, text: &str) -> bool {
        let separators: &[char] = if self.windows { &['/', '\\'] } else { &['/'] };
        self.starts_at_root(text)
            || text.starts_with('~')
            || text.starts_with("$HOME")
            || (self.windows && starts_with_drive(text))
            || text.split(separators).any(|name| name == "..")
    }

    /// Adds `spelled`, with what an unknown expansion inside it can leave behind. A `guess` counts only where it leads
    /// somewhere.
    fn add(&mut self, spelled: &str, guess: bool) -> Result<(), TooMuch> {
        if spelled.is_empty() || spelled.chars().count() > MAX_PATH_LENGTH {
            return Ok(());
        }
        let whole = spelled.replace(UNKNOWN, "");
        if !(spelled.starts_with(UNKNOWN) && whole.starts_with('/')) {
            self.add_path(&whole, guess)?;
        }
        // The value can be empty, or hold a blank that starts a new word: `$dir/src` is `/src` only where that is there.
        for tail in spelled.split(UNKNOWN).skip(1) {
            let below = tail.trim_start_matches('/');
            if below == ".." || below.starts_with("../") {
                let path = format!("{}/{tail}", self.cwd_text);
                self.add_path(&path, guess)?;
            } else if tail.starts_with('/') && !below.is_empty() {
                self.add_path(tail, true)?;
            }
        }
        Ok(())
    }

    fn add_path(&mut self, value: &str, guess: bool) -> Result<(), TooMuch> {
        if value.is_empty() || OWN_STREAM.is_match(value) {
            return Ok(());
        }
        let opened = match_parent_folders(&self.as_opened(value));
        if self.seen.contains(&opened) {
            return Ok(());
        }
        // `"\bword\b"` is a pattern far more often than a path from the root of the drive.
        let from_drive_root =
            self.windows && opened.starts_with('\\') && !opened.starts_with("\\\\");
        if (guess || from_drive_root) && !self.leads_somewhere(&opened) {
            return Ok(());
        }
        self.insert(&opened);
        self.spend(&opened)
    }

    fn leads_somewhere(&self, opened: &str) -> bool {
        if is_slashes(opened) || !self.leads_out(opened) {
            return false;
        }
        // A network path is judged by its text: looking it up would open a connection to that host (senpi#6509).
        if network_root_on(opened, self.windows) {
            return true;
        }
        let absolute = lexical_resolve(self.cwd, &expand_home(opened, self.home));
        let exists = |path: &Path| crate::path_facts::exists(&path.to_string_lossy());
        // A file still to be written has only its folder.
        exists(&absolute)
            || absolute
                .parent()
                .is_some_and(|folder| folder.parent().is_some() && exists(folder))
    }

    /// Spellings the shell or its programs read as a path that the path resolver does not know.
    fn as_opened(&self, value: &str) -> String {
        if value
            .get(..5)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
        {
            let path = &value[5..];
            let path = path.strip_prefix("//").map_or(path, |host| {
                host.find('/').map_or("", |index| &host[index..])
            });
            return decode_url(path);
        }
        let Some(after) = value.strip_prefix('~') else {
            return value.to_owned();
        };
        let (user, rest) = after.split_at(after.find('/').unwrap_or(after.len()));
        let folder = match user {
            "" => return value.to_owned(),
            "+" => self.cwd_text.clone(),
            "-" => std::env::var_os("OLDPWD").map_or_else(
                || parent_folder(self.cwd),
                |value| value.to_string_lossy().into_owned(),
            ),
            "root" => "/root".to_owned(),
            user if user.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
                && user
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "_.-".contains(ch)) =>
            {
                self.home
                    .with_file_name(user)
                    .to_string_lossy()
                    .into_owned()
            }
            _ => return value.to_owned(),
        };
        folder + rest
    }
}

fn is_name(text: &str) -> bool {
    text.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// `NAME`, `NAME[`, `NAME=value` or `NAME+=value`: the name and the value it is given, empty for the first two.
fn named_value(text: &str) -> Option<(&str, &str)> {
    let end = text
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .unwrap_or(text.len());
    let (name, rest) = text.split_at(end);
    if !is_name(name) {
        return None;
    }
    if rest.is_empty() || rest.starts_with('[') {
        return Some((name, ""));
    }
    let value = rest.strip_prefix("+=").or(rest.strip_prefix('='))?;
    Some((name, value))
}

/// The names `command` gives a plain value before it does anything else with them, and never empties, splits or hands
/// to another shell. Any doubt leaves a name out: `$out/lib` is then read as `/lib` too.
fn settled_names(command: &str, words: &[BashReadWord]) -> HashSet<String> {
    let mut settled = leading_assignments(command);
    // The body of a here-document can be a script for another shell, and is no word.
    if settled.is_empty() || command.contains("<<") || words.iter().any(can_change_any_variable) {
        return HashSet::new();
    }
    let mut given: HashMap<&str, usize> = HashMap::new();
    for word in words {
        for part in &word.parts {
            let BashWordPart::Text(text) = part else {
                continue;
            };
            // A `$` this shell does not expand is one another shell may, without the value given here.
            for after in text.split('$').skip(1) {
                if after.starts_with(['{', BRACE_OPEN]) {
                    return HashSet::new();
                }
                let end = after
                    .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                    .unwrap_or(after.len());
                settled.remove(&after[..end]);
            }
        }
        let text = word.parts.first().map_or("", BashWordPart::as_written);
        let Some((name, value)) = named_value(text) else {
            continue;
        };
        // Another `IFS` can split any value.
        if name == "IFS" {
            return HashSet::new();
        }
        let count = given.entry(name).or_default();
        *count += 1;
        if word.parts.len() != 1
            || value.is_empty()
            || value.contains(char::is_whitespace)
            || *count > MAX_VALUES
        {
            settled.remove(name);
        }
    }
    settled
}

/// Whether `word` names a command that can change variables this cannot tell.
fn can_change_any_variable(word: &BashReadWord) -> bool {
    let names_command =
        word.program.is_empty() || word.program == "time" || word.program.starts_with('-');
    match word.parts.as_slice() {
        [BashWordPart::Text(text)] => {
            VARIABLE_CHANGERS.contains(&text.as_str()) || (names_command && text == ".")
        }
        // A command whose name only the shell will know; `NAME=$value` is none.
        [BashWordPart::Text(first), ..] if first.contains('=') => false,
        [] => false,
        _ => names_command && !word.guess,
    }
}

/// The names given a plain value by the statements `command` starts with, as in `date; out=dist; …`: the shell itself
/// runs those whatever comes of the others, unlike `out=dist tool`, `tool && out=dist`, `(out=dist)` or `out=dist | tool`.
fn leading_assignments(command: &str) -> HashSet<String> {
    let is_plain = |text: &str| {
        text.chars()
            .all(|ch| ch.is_alphanumeric() || "_-./:=+,@%".contains(ch))
    };
    let assigned_name = |word: &str| {
        let (name, value) = word.split_once('=')?;
        let value = ['"', '\'']
            .iter()
            .find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote))
            .unwrap_or(value);
        let gives_value = is_name(name) && !value.is_empty() && is_plain(value);
        let changes_itself =
            matches!(name, "HOME" | "PWD" | "OLDPWD" | "_") || SHELL_SET.is_match(name);
        (gives_value && !changes_itself).then(|| name.to_owned())
    };
    let mut names = HashSet::new();
    let mut rest = command;
    while let Some(end) = rest.find([';', '\n', '&']) {
        let (statement, after) = rest.split_at(end);
        let words = || statement.split([' ', '\t']).filter(|word| !word.is_empty());
        let chained = after.strip_prefix("&&");
        if chained.is_none() && after.starts_with('&') {
            break;
        }
        if let Some(assigned) = words().map(assigned_name).collect::<Option<Vec<_>>>() {
            names.extend(assigned);
        } else if chained.is_some()
            || !words().all(is_plain)
            || words()
                .next()
                .is_some_and(|word| matches!(word, "do" | "then"))
        {
            break;
        }
        rest = chained.unwrap_or(&after[1..]);
    }
    names
}

fn is_open(values: &[String]) -> bool {
    values
        .iter()
        .any(|value| value.chars().eq(std::iter::once(UNKNOWN)))
}

fn is_slashes(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte == b'/')
}

fn starts_with_drive(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() > 1 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn starts_with_drive_path(text: &str) -> bool {
    starts_with_drive(text) && matches!(text.as_bytes().get(2), Some(b'/' | b'\\'))
}

/// `path.dirname`.
fn parent_folder(path: &Path) -> String {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => ".".to_owned(),
        Some(parent) => parent.to_string_lossy().into_owned(),
        None => path.to_string_lossy().into_owned(),
    }
}

/// Some shells let `.*` and `..*` match `..`, so a folder spelled that way is read as `..`.
fn match_parent_folders(path: &str) -> String {
    let Some((folders, last)) = path.rsplit_once('/') else {
        return path.to_owned();
    };
    let mut out = String::with_capacity(path.len());
    for name in folders.split('/') {
        let matched = name
            .strip_prefix("..")
            .or(name.strip_prefix('.'))
            .is_some_and(|rest| rest.starts_with(['*', '?', '[']));
        out.push_str(if matched { ".." } else { name });
        out.push('/');
    }
    out.push_str(last);
    out
}

/// `decodeURIComponent`, or `value` itself where that cannot decode it.
fn decode_url(value: &str) -> String {
    let mut bytes = Vec::with_capacity(value.len());
    let mut rest = value.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        if byte != b'%' {
            bytes.push(byte);
            rest = after;
            continue;
        }
        let digit = |at: usize| {
            after
                .get(at)
                .and_then(|byte| char::from(*byte).to_digit(16))
        };
        let (Some(high), Some(low)) = (digit(0), digit(1)) else {
            return value.to_owned();
        };
        bytes.extend(u8::try_from(high * 16 + low));
        rest = &after[2..];
    }
    String::from_utf8(bytes).unwrap_or_else(|_| value.to_owned())
}

/// Every path a shell command names, as spelled, wherever in the command it stands. `/` stands for any path.
pub fn shell_path_words(command: &str, cwd: &Path, home: &Path) -> Vec<String> {
    shell_path_words_on(command, cwd, home, cfg!(windows))
}

/// `shellPathWords(command, cwd, platform)` with the platform given as `windows`.
pub fn shell_path_words_on(command: &str, cwd: &Path, home: &Path, windows: bool) -> Vec<String> {
    // A shell drops a NUL, a terminal takes a carriage return for Enter, and the signs used here are no text.
    let text: String = command
        .chars()
        .filter(|ch| *ch != '\0')
        .map(|ch| match ch {
            '\r' => '\n',
            UNKNOWN..=BRACE_CLOSE => '_',
            other => other,
        })
        .collect();
    let read = read_bash_words(&text);
    let mut reader = PathReader::new(&text, &read.words, cwd, home, windows);
    for word in &read.words {
        if reader.read(word).is_err() {
            return vec!["/".to_owned()];
        }
    }
    if !read.complete {
        reader.insert("/");
    }
    reader.paths
}
