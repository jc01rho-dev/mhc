//! Execution-stage fence for a fork-mode reflection child.
//!
//! A fork reflection (`-p --fork <parent>`) keeps the parent's system prompt, tool list and cwd
//! byte-for-byte so the provider cache hits, so it inherits every parent tool and runs in the
//! parent's working tree. The OS path sandbox that contains a quick reflection is off (or
//! unavailable) on many hosts, so the child enforces its limits when a tool call executes.
//!
//! The fence is armed by [`REFLECTION_FORK_ROOT_ENV`] (the reflection worktree, set by the fork
//! spawn) together with the reflection sentinel. Its shell policy is an allowlist, not a list of
//! refused programs: a reflection has no legitimate reason to run anything but read-only
//! inspection and `git add`/`commit` inside the worktree, and every attempt to name a program
//! indirectly (`xargs`, `find -exec`, `$prog`, a wrapper, an interpreter, a function body, a shell
//! reading its commands from stdin) is refused by construction. Writes go through `edit`/`write`,
//! which are path-confined. Like the memory guard it is a soft boundary: shell text is read, not
//! sandboxed, and anything it cannot read with confidence (an unknown directory, a directory that
//! does not exist yet, deeper nesting) is refused.
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

/// Set by the fork spawn to the reflection worktree; with the reflection sentinel it arms the fence.
pub const REFLECTION_FORK_ROOT_ENV: &str = "MAHO_MEMORY_REFLECTION_FORK";
/// Typed code every refusal carries.
pub const REFLECTION_FORK_DENIED_CODE: &str = "reflection_fork_denied";
const REFLECTION_SENTINEL_ENV: &str = "SENPI_MEMORY_REFLECTION";
const EFFECT_TOOLS: &[&str] = &[
    "apply_patch",
    "lsp_rename",
    "lsp_format",
    "ast_grep_replace",
    "generate_image",
    "computer",
    "computer_actions",
    "omo_desktop_toolkit",
    "omo_browser_bridge",
    "onboarding_understand",
    "task",
    "dag",
    "workflow",
    "workpool",
];
const EFFECT_TOOL_PREFIXES: &[&str] = &["task_", "team_", "thread_", "desktop_"];
/// Shell words that only shape control flow, so the program word after them is the real one.
const KEYWORDS: &[&str] = &[
    "{", "}", "!", "if", "then", "else", "elif", "fi", "do", "done", "while", "until", "esac",
    "case", "in",
];
/// Shells whose `-c` text this fence reads and whose every other invocation is refused.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash", "busybox", "fish"];
/// The only programs a fork reflection may run. They read, or their single effect (`git add`,
/// `git commit`) is checked against the worktree afterwards. Anything absent is refused, which is
/// what makes `xargs`, `find -exec`, interpreters, wrappers and unknown helpers harmless: they can
/// only be reached by naming them here.
const ALLOWED_PROGRAMS: &[&str] = &[
    "cat", "head", "tail", "wc", "ls", "find", "grep", "rg", "sort", "uniq", "cut", "tr", "jq",
    "diff", "stat", "file", "du", "date", "echo", "printf", "true", "false", "pwd", "test", "[",
    "basename", "dirname", "realpath", "readlink", "tree", "which", "exit", "return",
];
const FIND_ESCAPES: &[&str] = &["-exec", "-execdir", "-ok", "-okdir", "-delete"];
const FIND_ESCAPE_PREFIXES: &[&str] = &["-fprint", "-fls"];
const GIT_READ_ONLY: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "rev-parse",
    "rev-list",
    "ls-files",
    "ls-tree",
    "cat-file",
    "check-ignore",
    "blame",
    "grep",
    "shortlog",
    "describe",
    "diff-tree",
    "show-ref",
    "name-rev",
    "merge-base",
    "for-each-ref",
    "version",
    "help",
];
const GIT_SAFE_CONFIG_KEYS: &[&str] = &["user.name", "user.email", "commit.gpgsign"];
const ALLOWED_REDIRECTS: &[&str] = &["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"];
/// Left in a word where a command substitution sat: its value is unknown to the fence, so a
/// directory that carries it becomes unknown while an ordinary program name still reads through it.
const EXPANSION_MARKER: char = '\u{1}';
const MAX_SHELL_DEPTH: usize = 3;

/// The directories a command chain is known to run in, innermost last. `None` is an unknown
/// directory (`cd -`, a variable, a path that does not exist), and an unknown directory refuses
/// `git add`/`commit` instead of guessing.
type DirStack = Vec<Option<PathBuf>>;

/// The reflection worktree when this process is a fork-mode reflection child.
pub fn fork_root(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    if env.get(REFLECTION_SENTINEL_ENV).map(String::as_str) != Some("1") {
        return None;
    }
    let root = PathBuf::from(env.get(REFLECTION_FORK_ROOT_ENV)?);
    root.is_absolute().then_some(root)
}

fn normalize(name: &str) -> String {
    name.trim().to_lowercase().replace('-', "_")
}

fn denied(root: &Path, what: &str) -> String {
    format!(
        "{REFLECTION_FORK_DENIED_CODE}: {what} refused; this is a fork-mode memory reflection child that inherits the parent's tools but may only inspect files and run git add/commit inside {}",
        root.display()
    )
}

/// The refusal for one tool call of a fork reflection child, `None` when it may proceed.
pub fn reflection_fork_block(root: &Path, tool_name: &str, input: &Value) -> Option<String> {
    let name = normalize(tool_name);
    if EFFECT_TOOLS.contains(&name.as_str())
        || EFFECT_TOOL_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(*prefix))
    {
        return Some(denied(
            root,
            &format!("{tool_name} (an effect tool outside the memory worktree)"),
        ));
    }
    if name.starts_with("mcp_")
        && !crate::write_policy::mcp_call_allowed(
            &crate::write_policy::MEMORY_WRITE_DENY_READ_ONLY_MCP_TOOLS,
            tool_name.trim(),
            input,
        )
    {
        return Some(denied(
            root,
            &format!("{tool_name} (MCP tool outside the read-only allowlist)"),
        ));
    }
    match name.as_str() {
        "edit" | "write" => {
            let path = input.get("path").and_then(Value::as_str);
            match path {
                Some(path) if path_confined(root, path) => None,
                _ => Some(denied(
                    root,
                    &format!("{tool_name} on {}", path.unwrap_or("no path")),
                )),
            }
        }
        // An eval cell reaches the filesystem and the network directly, so nothing about it can be
        // checked here; a reflection writes memory through the edit and write tools instead.
        "eval" => Some(denied(
            root,
            "eval (a code cell reaches the filesystem and the network without a tool call to read)",
        )),
        // Typed input reaches a shell one keystroke at a time, so no whole command exists to read.
        "bash_input" => Some(denied(
            root,
            "bash_input (typed input into a live shell cannot be read as a command)",
        )),
        // PowerShell text has its own grammar; reading it as POSIX shell would pass anything.
        "powershell" => Some(denied(
            root,
            "powershell (its command text is outside this fence's reader)",
        )),
        _ if name == "bash" || name == "monitor" || name.ends_with("_bash") => {
            let text = shell_input_text(input);
            match text {
                Some(text) => shell_block(root, &text, 0).map(|what| denied(root, &what)),
                None => Some(denied(
                    root,
                    &format!("{tool_name} with no command text to read"),
                )),
            }
        }
        _ => None,
    }
}

/// Everything a shell tool call would feed a shell: the command, the typed input and key names.
fn shell_input_text(input: &Value) -> Option<String> {
    let mut parts: Vec<String> = ["command", "input"]
        .iter()
        .filter_map(|key| input.get(*key).and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    if let Some(keys) = input.get("keys").and_then(Value::as_array) {
        parts.extend(keys.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Resolves `path` the way the OS does: components are walked in order, each existing prefix is
/// canonicalized (so a symlink is followed before a later `..` applies), the rest is kept lexical.
fn canonical_lenient(path: &Path) -> PathBuf {
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                current.pop();
            }
            Component::CurDir => {}
            Component::Normal(part) => {
                current.push(part);
                if let Ok(real) = current.canonicalize() {
                    current = real;
                }
            }
            other => current.push(other.as_os_str()),
        }
    }
    current
}

fn is_git_admin(part: &OsStr) -> bool {
    part.to_str()
        .is_some_and(|text| text.eq_ignore_ascii_case(".git"))
}

/// `raw` (relative to the process cwd) resolves inside `root`, and not into its git admin entry.
fn path_confined(root: &Path, raw: &str) -> bool {
    if raw.starts_with('~') {
        return false;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let resolved = canonical_lenient(&cwd.join(raw));
    match resolved.strip_prefix(canonical_lenient(root)) {
        Ok(rest) => !rest.components().next().is_some_and(
            |component| matches!(component, Component::Normal(part) if is_git_admin(part)),
        ),
        Err(_) => false,
    }
}

fn dir_confined(root: &Path, dir: &Path) -> bool {
    canonical_lenient(dir)
        .strip_prefix(canonical_lenient(root))
        .is_ok()
}

fn basename(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// A directory argument with `$MEMORY_DIR` filled in, or `None` when it cannot be known.
/// Only the whole-word form is expanded; any other expansion or a shell assignment (which the
/// fence refuses anyway) makes the directory unknown.
fn expand_dir(root: &Path, raw: &str) -> Option<String> {
    if raw.contains(EXPANSION_MARKER) {
        return None;
    }
    let root_text = root.to_string_lossy();
    let text = if raw == "$MEMORY_DIR" || raw == "${MEMORY_DIR}" {
        root_text.to_string()
    } else if let Some(rest) = raw.strip_prefix("$MEMORY_DIR/") {
        format!("{root_text}/{rest}")
    } else if let Some(rest) = raw.strip_prefix("${MEMORY_DIR}/") {
        format!("{root_text}/{rest}")
    } else {
        raw.to_owned()
    };
    (!(text.contains('$') || text.contains('~') || text.contains('`') || text == "-"))
        .then_some(text)
}

/// The directory `raw` names, when it exists right now as a directory inside the fence's reach.
///
/// A `cd` into a missing or not-yet-created path fails in the real shell and leaves the command
/// running in the previous directory, so following it would anchor a commit to the wrong tree.
fn known_dir(root: &Path, base: &Option<PathBuf>, raw: &str) -> Option<PathBuf> {
    let base = base.as_ref()?;
    let text = expand_dir(root, raw)?;
    let real = base.join(&text).canonicalize().ok()?;
    real.is_dir().then_some(real)
}

fn current_dir_of(dirs: &DirStack) -> Option<PathBuf> {
    dirs.last().cloned().flatten()
}

/// The refusal for one shell command line, `None` when every command in it is allowed.
fn shell_block(root: &Path, command: &str, depth: usize) -> Option<String> {
    if depth > MAX_SHELL_DEPTH {
        return Some("shell text nested more than three levels deep".to_owned());
    }
    let parsed = parse_shell(command);
    if let Some(found) = &parsed.refusal {
        return Some(found.clone());
    }
    if let Some(found) = parsed
        .nested
        .iter()
        .find_map(|inner| shell_block(root, inner, depth + 1))
    {
        return Some(found);
    }
    let initial = std::env::current_dir().unwrap_or_default();
    let mut dirs: DirStack = vec![Some(initial.clone())];
    for segment in &parsed.segments {
        if let Some(found) = redirect_block(&segment.redirects) {
            return Some(found);
        }
        if segment.reset {
            dirs = vec![Some(initial.clone())];
        }
        if let Some(found) = segment_block(root, &segment.words, &mut dirs, depth) {
            return Some(found);
        }
    }
    None
}

/// Only writes inside `/dev/null` and file-descriptor duplicates are harmless; any other write
/// target is a file write outside the `edit`/`write` path check. Reads may name any file.
fn redirect_block(targets: &[(bool, String)]) -> Option<String> {
    for (writes, target) in targets {
        if !*writes || target.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if target.starts_with('&') || ALLOWED_REDIRECTS.contains(&target.as_str()) {
            continue;
        }
        return Some(format!(
            "a redirection into {target} (only /dev/null and file-descriptor duplicates are allowed; write files with the edit and write tools)"
        ));
    }
    None
}

fn segment_block(
    root: &Path,
    words: &[String],
    dirs: &mut DirStack,
    depth: usize,
) -> Option<String> {
    if let Some(word) = words.first().filter(|word| is_assignment(word.as_str())) {
        return Some(format!(
            "{word} (an assignment: the fence cannot follow a name whose meaning the shell changes)"
        ));
    }
    let mut rest = words;
    while let Some(first) = rest.first() {
        if !KEYWORDS.contains(&first.as_str()) {
            break;
        }
        rest = &rest[1..];
    }
    // `command` and `builtin` only choose how the next word runs, so the next word is the program.
    while let Some(first) = rest.first() {
        let name = basename(first).to_lowercase();
        let name = name.trim_end_matches(".exe");
        if !matches!(name, "command" | "builtin") {
            break;
        }
        rest = &rest[1..];
        while rest.first().is_some_and(|arg| arg.starts_with('-')) {
            rest = &rest[1..];
        }
    }
    let program_word = rest.first()?;
    let args = &rest[1..];
    if program_word.contains(EXPANSION_MARKER)
        || program_word.contains('$')
        || program_word.contains('`')
        || program_word.contains('*')
        || program_word.contains('?')
    {
        return Some(
            "a program named by an expansion or a glob (its real name is unknown to the fence)"
                .to_owned(),
        );
    }
    let lowered = basename(program_word).to_lowercase();
    let program = lowered.trim_end_matches(".exe");
    if SHELLS.contains(&program) {
        return shell_program_block(root, args, depth);
    }
    match program {
        "cd" | "pushd" | "popd" => {
            change_dir(root, dirs, program, args);
            None
        }
        "git" => git_block(root, &current_dir_of(dirs), args),
        _ if ALLOWED_PROGRAMS.contains(&program) => program_block(program, args),
        _ => Some(format!(
            "{program} (not on the reflection's read-only program list)"
        )),
    }
}

/// A listed program that writes a file or runs another program is refused: `find` through
/// `-exec`/`-execdir`/`-ok`/`-okdir`/`-delete`/`-fprint`/`-fls`, `sort`/`tree` through `-o`, `rg`
/// through `--pre`, `uniq` through a second operand, and `date` through `-s`/`-f`.
fn program_block(program: &str, args: &[String]) -> Option<String> {
    let refused: Option<String> = match program {
        "find" => args
            .iter()
            .find(|arg| {
                FIND_ESCAPES.contains(&arg.as_str())
                    || FIND_ESCAPE_PREFIXES
                        .iter()
                        .any(|prefix| arg.starts_with(*prefix))
            })
            .cloned(),
        "sort" | "tree" => args
            .iter()
            .find(|arg| {
                arg.starts_with("-o")
                    || arg.starts_with("--output")
                    || arg.starts_with("--compress-program")
                    || arg.starts_with("-T")
                    || arg.starts_with("--temporary-directory")
            })
            .cloned(),
        "rg" => args.iter().find(|arg| arg.starts_with("--pre")).cloned(),
        "uniq" => {
            let operands = args.iter().filter(|arg| !arg.starts_with('-')).count();
            (operands > 1).then(|| "<second operand>".to_owned())
        }
        "date" => args
            .iter()
            .find(|arg| arg.starts_with("-s") || arg.starts_with("-f"))
            .cloned(),
        _ => None,
    };
    refused.map(|arg| format!("{program} {arg} (writes a file or starts another program)"))
}

/// A shell is read only through `-c`: any other form takes its commands from stdin or a file.
fn shell_program_block(root: &Path, args: &[String], depth: usize) -> Option<String> {
    let mut has_command = false;
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--" {
            index += 1;
            break;
        }
        if !arg.starts_with('-') || arg.len() < 2 {
            break;
        }
        let letters = &arg[1..];
        if !letters.chars().all(|c| c.is_ascii_alphabetic()) {
            return Some(format!("the shell option {arg} (unknown to the fence)"));
        }
        if letters.contains('c') {
            has_command = true;
        }
        index += 1;
    }
    let operand = args.get(index);
    if !has_command {
        return Some(
            "a shell without -c (it would read its commands from stdin or a script file)"
                .to_owned(),
        );
    }
    match operand {
        Some(text) => shell_block(root, text, depth + 1),
        None => Some("a shell with -c but no command text".to_owned()),
    }
}

fn change_dir(root: &Path, dirs: &mut DirStack, program: &str, args: &[String]) {
    let target = args
        .iter()
        .find(|arg| !arg.starts_with('-'))
        .map(String::as_str);
    if program == "popd" {
        if dirs.len() > 1 {
            dirs.pop();
        } else if let Some(last) = dirs.last_mut() {
            *last = None;
        }
        return;
    }
    let base = current_dir_of(dirs);
    let next = target.and_then(|raw| known_dir(root, &base, raw));
    if program == "pushd" {
        dirs.push(next);
    } else if let Some(last) = dirs.last_mut() {
        *last = next;
    }
}

fn git_block(root: &Path, dir: &Option<PathBuf>, args: &[String]) -> Option<String> {
    let mut effective = dir.clone();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let arg = arg.as_str();
        if arg == "-C" {
            let Some(next) = args.get(index + 1) else {
                return Some("git -C without a directory".to_owned());
            };
            effective = known_dir(root, &effective, next);
            index += 2;
        } else if arg == "-c" {
            let Some(setting) = args.get(index + 1) else {
                return Some("git -c without a setting".to_owned());
            };
            let key = setting.split('=').next().unwrap_or_default();
            if !GIT_SAFE_CONFIG_KEYS.contains(&key.to_lowercase().as_str()) {
                return Some(format!(
                    "git -c {key} (config can run commands or alias git)"
                ));
            }
            index += 2;
        } else if arg.starts_with("--git-dir")
            || arg.starts_with("--work-tree")
            || arg.starts_with("--config-env")
            || arg.starts_with("--namespace")
            || arg.starts_with("--super-prefix")
            || arg.starts_with("--attr-source")
            || arg.starts_with("--exec-path")
            || (arg.starts_with("-C") && arg.len() > 2)
        {
            return Some(format!("git {arg} (redirects or reconfigures git)"));
        } else if arg.starts_with('-') {
            index += 1;
        } else {
            break;
        }
    }
    let Some(subcommand) = args.get(index).map(String::as_str) else {
        return if !args.is_empty() && args.iter().all(|arg| arg == "--version" || arg == "--help") {
            None
        } else {
            Some("git without a subcommand".to_owned())
        };
    };
    if !GIT_READ_ONLY.contains(&subcommand) && subcommand != "add" && subcommand != "commit" {
        return Some(format!(
            "git {subcommand} (only reads, add and commit are allowed)"
        ));
    }
    if let Some(arg) = args[index + 1..].iter().find(|arg| {
        arg.starts_with("--output")
            || arg.starts_with("--ext-diff")
            || arg.starts_with("--open-files-in-pager")
            || (subcommand == "grep" && arg.starts_with("-O"))
            || (subcommand == "help" && arg.starts_with('-'))
    }) {
        return Some(format!(
            "git {subcommand} {arg} (writes a file or starts another program)"
        ));
    }
    if subcommand != "add" && subcommand != "commit" {
        return None;
    }
    match &effective {
        Some(dir) if dir_confined(root, dir) => None,
        _ => Some(format!(
            "git {subcommand} outside the memory worktree (cd into {} or use git -C {} first)",
            root.display(),
            root.display()
        )),
    }
}

struct Segment {
    words: Vec<String>,
    /// Redirection targets with whether the redirection writes; reads may name any file.
    redirects: Vec<(bool, String)>,
    /// The segment runs in a subshell or pipeline, so earlier `cd` state does not carry in.
    reset: bool,
}

struct Parsed {
    segments: Vec<Segment>,
    /// Command substitutions found inside double quotes and unquoted here-document bodies.
    nested: Vec<String>,
    /// A construct whose boundaries could not be read, refused as a whole.
    refusal: Option<String>,
}

struct Heredoc {
    delimiter: String,
    /// An unquoted delimiter means the shell expands `$(…)` and backticks inside the body.
    expands: bool,
}

struct Lexer {
    segments: Vec<Segment>,
    words: Vec<String>,
    redirects: Vec<(bool, String)>,
    word: String,
    in_word: bool,
    redirect_next: bool,
    redirect_writes: bool,
    drop_next: bool,
    pending_reset: bool,
}

impl Lexer {
    fn end_word(&mut self) {
        if !self.in_word {
            return;
        }
        let word = std::mem::take(&mut self.word);
        self.in_word = false;
        if std::mem::take(&mut self.drop_next) {
            return;
        }
        if std::mem::take(&mut self.redirect_next) {
            self.redirects.push((self.redirect_writes, word));
            return;
        }
        self.words.push(word);
    }

    fn end_redirect_word(&mut self) {
        if self.in_word && !self.word.is_empty() && self.word.chars().all(|c| c.is_ascii_digit()) {
            self.word.clear();
            self.in_word = false;
        } else {
            self.end_word();
        }
    }

    fn end_segment(&mut self, reset: bool) {
        self.end_word();
        self.redirect_next = false;
        self.drop_next = false;
        if self.words.is_empty() {
            self.pending_reset |= reset;
            return;
        }
        self.segments.push(Segment {
            words: std::mem::take(&mut self.words),
            redirects: std::mem::take(&mut self.redirects),
            reset: std::mem::take(&mut self.pending_reset),
        });
        self.pending_reset = reset;
    }
}

/// The closing index of the `$(` whose `(` is at `open`, counting parentheses and skipping quoted
/// ones, so `"$(echo ')'; gh pr create)"` ends where the shell ends it.
fn matching_paren(chars: &[char], open: usize) -> usize {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut index = open;
    while index < chars.len() {
        let ch = chars[index];
        match quote {
            Some(open_quote) => {
                if ch == '\\' {
                    index += 2;
                    continue;
                }
                if ch == open_quote {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                '\\' => {
                    index += 2;
                    continue;
                }
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return index;
                    }
                }
                _ => {}
            },
        }
        index += 1;
    }
    chars.len()
}

/// Finds `$(…)` and backtick substitutions in text the lexer otherwise drops, so an expansion in a
/// here-document body is still read as a command.
fn collect_substitutions(text: &str, nested: &mut Vec<String>) {
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '$' && chars.get(index + 1) == Some(&'(') {
            let close = matching_paren(&chars, index + 1);
            nested.push(chars[index + 2..close.min(chars.len())].iter().collect());
            index = (close + 1).min(chars.len());
            continue;
        }
        if chars[index] == '`' {
            let close = chars[index + 1..]
                .iter()
                .position(|ch| *ch == '`')
                .map_or(chars.len(), |offset| index + 1 + offset);
            nested.push(chars[index + 1..close.min(chars.len())].iter().collect());
            index = (close + 1).min(chars.len());
            continue;
        }
        index += 1;
    }
}

/// Splits shell text into simple commands of words. Quotes group words; `;` `&&` `||` newlines end a
/// command; `|`, a lone `&`, parentheses and backticks end one and mark the next as a new shell;
/// redirection targets are collected for a file-write check and here-string words are dropped;
/// comments and here-document bodies are dropped after their own substitutions are collected;
/// command substitutions inside double quotes are returned for a second pass.
fn parse_shell(command: &str) -> Parsed {
    let chars: Vec<char> = command.chars().collect();
    let mut lexer = Lexer {
        segments: Vec::new(),
        words: Vec::new(),
        redirects: Vec::new(),
        word: String::new(),
        in_word: false,
        redirect_next: false,
        redirect_writes: false,
        drop_next: false,
        pending_reset: false,
    };
    let mut nested: Vec<String> = Vec::new();
    let mut refusal: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut heredocs: Vec<Heredoc> = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        index += 1;
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    lexer.word.push(c);
                }
                continue;
            }
            Some(open) => {
                if c == open {
                    quote = None;
                } else if c == '\\' && index < chars.len() {
                    lexer.word.push(chars[index]);
                    index += 1;
                } else if c == '$' && chars.get(index) == Some(&'(') {
                    let close = matching_paren(&chars, index);
                    nested.push(chars[index + 1..close.min(chars.len())].iter().collect());
                    lexer.word.push(EXPANSION_MARKER);
                    lexer.in_word = true;
                    index = (close + 1).min(chars.len());
                } else if c == '`' {
                    let close = chars[index..]
                        .iter()
                        .position(|ch| *ch == '`')
                        .map_or(chars.len(), |offset| index + offset);
                    nested.push(chars[index..close].iter().collect());
                    lexer.word.push(EXPANSION_MARKER);
                    lexer.in_word = true;
                    index = (close + 1).min(chars.len());
                } else {
                    lexer.word.push(c);
                    lexer.in_word = true;
                }
                continue;
            }
            None => {}
        }
        // Arithmetic expansion holds a `<<` the shell does not read as a here-document, and is not
        // a command; unquoted `$(…)` runs one, so it is read like a quoted substitution.
        if c == '$' && chars.get(index) == Some(&'(') {
            let arithmetic = chars.get(index + 1) == Some(&'(');
            let close = matching_paren(&chars, index);
            if !arithmetic {
                nested.push(chars[index + 1..close.min(chars.len())].iter().collect());
            }
            lexer.word.push(EXPANSION_MARKER);
            lexer.in_word = true;
            index = (close + 1).min(chars.len());
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                lexer.in_word = true;
            }
            '\\' => {
                if index < chars.len() {
                    let next = chars[index];
                    index += 1;
                    if next != '\n' {
                        lexer.word.push(next);
                        lexer.in_word = true;
                    }
                }
            }
            '\n' => {
                lexer.end_segment(false);
                for doc in std::mem::take(&mut heredocs) {
                    let mut terminated = false;
                    while index < chars.len() {
                        let line_end = chars[index..]
                            .iter()
                            .position(|ch| *ch == '\n')
                            .map_or(chars.len(), |offset| index + offset);
                        let line: String = chars[index..line_end].iter().collect();
                        index = (line_end + 1).min(chars.len());
                        if line.trim() == doc.delimiter {
                            terminated = true;
                            break;
                        }
                        if doc.expands {
                            collect_substitutions(&line, &mut nested);
                        }
                    }
                    if !terminated {
                        refusal = Some(
                            "a here-document that never terminates (its text cannot be read)"
                                .to_owned(),
                        );
                    }
                }
            }
            ';' => lexer.end_segment(false),
            '&' | '|' => {
                if c == '&' && chars.get(index) == Some(&'>') {
                    index += 1;
                    if chars.get(index) == Some(&'>') {
                        index += 1;
                    }
                    lexer.end_redirect_word();
                    lexer.redirect_next = true;
                    lexer.redirect_writes = true;
                    continue;
                }
                let doubled = chars.get(index) == Some(&c);
                if doubled {
                    index += 1;
                }
                lexer.end_segment(!doubled);
            }
            '(' | ')' | '`' => lexer.end_segment(true),
            '#' if !lexer.in_word => {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
            }
            '<' | '>' => {
                if c == '<' && chars.get(index) == Some(&'<') {
                    index += 1;
                    if chars.get(index) == Some(&'<') {
                        index += 1;
                        lexer.end_redirect_word();
                        lexer.drop_next = true;
                        continue;
                    }
                    if chars.get(index) == Some(&'-') {
                        index += 1;
                    }
                    while chars.get(index).is_some_and(|ch| *ch == ' ' || *ch == '\t') {
                        index += 1;
                    }
                    let mut delimiter = String::new();
                    let mut quoted = false;
                    while let Some(&ch) = chars.get(index) {
                        if ch.is_whitespace()
                            || matches!(ch, ';' | '|' | '&' | '(' | ')' | '<' | '>')
                        {
                            break;
                        }
                        index += 1;
                        if ch == '\'' || ch == '"' || ch == '\\' {
                            quoted = true;
                        } else {
                            delimiter.push(ch);
                        }
                    }
                    if delimiter.is_empty() {
                        refusal = Some("a here-document with no delimiter".to_owned());
                    } else {
                        heredocs.push(Heredoc {
                            delimiter,
                            expands: !quoted,
                        });
                    }
                    lexer.end_word();
                    continue;
                }
                lexer.end_redirect_word();
                let writes = c == '>';
                while chars
                    .get(index)
                    .is_some_and(|ch| *ch == c || *ch == '|' || *ch == '&')
                {
                    let seen = chars[index];
                    index += 1;
                    if seen == '&' {
                        break;
                    }
                }
                lexer.redirect_next = true;
                lexer.redirect_writes = writes;
            }
            c if c.is_whitespace() => lexer.end_word(),
            c => {
                lexer.word.push(c);
                lexer.in_word = true;
            }
        }
    }
    lexer.end_segment(false);
    Parsed {
        segments: lexer.segments,
        nested,
        refusal,
    }
}

/// Refuses the calls [`reflection_fork_block`] names before they execute.
pub fn register_reflection_fork_guard(api: &mut maho_ext_api::ExtensionApi, root: PathBuf) {
    api.on(
        maho_ext_api::EventKind::ToolCall,
        Arc::new(move |event, _context| {
            let reason = match event {
                maho_ext_api::ExtensionEvent::ToolCall(call) => {
                    reflection_fork_block(&root, &call.tool_name, &call.input)
                }
                _ => None,
            };
            Box::pin(async move {
                Ok(match reason {
                    Some(reason) => {
                        maho_ext_api::EventResult::ToolCall(maho_ext_api::ToolCallEventResult {
                            block: Some(true),
                            reason: Some(reason),
                            terminate: None,
                        })
                    }
                    None => maho_ext_api::EventResult::None,
                })
            })
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A fence rooted at a directory that really exists, since a `cd` into a missing path is refused.
    struct Fence {
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    fn fence() -> Fence {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("memory/run-1");
        std::fs::create_dir_all(root.join("notes")).unwrap();
        Fence { _dir: dir, root }
    }

    impl Fence {
        fn blocked(&self, tool: &str, input: Value) -> bool {
            reflection_fork_block(&self.root, tool, &input).is_some()
        }

        fn bash_blocked(&self, command: &str) -> bool {
            self.blocked("bash", json!({ "command": command }))
        }

        fn root(&self) -> &str {
            self.root.to_str().unwrap()
        }
    }

    #[test]
    fn fence_needs_the_reflection_sentinel_and_an_absolute_root() {
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect()
        };
        let absolute = std::env::temp_dir()
            .join("work")
            .join("memory")
            .join("run-1");
        let absolute = absolute.to_string_lossy().into_owned();
        let armed = env(&[
            ("SENPI_MEMORY_REFLECTION", "1"),
            (REFLECTION_FORK_ROOT_ENV, absolute.as_str()),
        ]);
        assert_eq!(fork_root(&armed), Some(PathBuf::from(&absolute)));
        assert_eq!(
            fork_root(&env(&[(REFLECTION_FORK_ROOT_ENV, absolute.as_str())])),
            None
        );
        assert_eq!(fork_root(&env(&[("SENPI_MEMORY_REFLECTION", "1")])), None);
        assert_eq!(
            fork_root(&env(&[
                ("SENPI_MEMORY_REFLECTION", "1"),
                (REFLECTION_FORK_ROOT_ENV, "relative/run"),
            ])),
            None
        );
        assert_eq!(
            fork_root(&env(&[
                ("SENPI_MEMORY_REFLECTION", "true"),
                (REFLECTION_FORK_ROOT_ENV, "/work/memory/run-1"),
            ])),
            None
        );
    }

    #[test]
    fn commands_that_publish_the_parent_task_are_refused() {
        let fence = fence();
        for command in [
            "git push -u origin task/omo101-memory-data",
            "git fetch -q origin main && git rebase origin/main",
            "git -C /work/repo commit -m x",
            "cd /work/repo && git commit -m x",
            "git add -A",
            "git commit --amend",
            "git checkout -b other",
            "git reset --hard origin/main",
            "git worktree add ../other",
            "git --git-dir=/work/repo/.git status",
            "GIT_MASTER=1 git push",
            "gh pr create -R jc01rho/mhc",
            "env GH_TOKEN=x gh pr list",
            "echo done | gh api user",
            "scripts/gh-verify.sh",
            "bash scripts/gh-verify.sh",
            "bash -c 'git push'",
            "sh -c \"gh pr merge 1\"",
            "eval \"gh pr merge 1\"",
            "eval ls",
            "GH.EXE pr list",
            "/usr/bin/GIT.EXE push",
            "cargo publish",
            "npm publish",
        ] {
            assert!(fence.bash_blocked(command), "{command}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn reflection_work_inside_the_worktree_is_allowed() {
        let fence = fence();
        let root = fence.root();
        for command in [
            format!("cd {root} && git add -A && git commit -m 'note'"),
            format!("git -C {root} commit -m x"),
            "git -C \"$MEMORY_DIR\" commit -m x".to_owned(),
            "cd \"$MEMORY_DIR\" && git add notes/a.md".to_owned(),
            format!("cd {root} && cd notes && git commit -m x"),
            format!("git -C {root} -C notes commit -m x"),
        ] {
            assert!(!fence.bash_blocked(&command), "{command}");
        }
        for command in [
            "git status --short",
            "git status>/dev/null",
            "git diff HEAD~1",
            "git log --oneline -3 2>&1 | tail -3",
            "git -C /anywhere show HEAD",
            "ls notes && cat notes/a.md | head -5",
            "grep -rn gh notes",
            "echo \"$(git status)\"",
            "cat <<'EOF'\ngit push is only a word here\nEOF",
        ] {
            assert!(!fence.bash_blocked(command), "{command}");
        }
        assert!(!fence.bash_blocked(&format!(
            "cd {root} && git commit -F - <<'EOF'\nfeat: x\ngit push is mentioned here\nEOF"
        )));
        assert!(!fence.bash_blocked("# gh pr create\nls"));
        assert!(!fence.bash_blocked("bash -c 'cat notes/a.md'"));
        assert!(!fence.bash_blocked("cd \"$MEMORY_DIR\" || exit 1; ls"));
    }

    #[test]
    fn a_directory_change_anchors_a_commit_only_while_it_really_lands_in_the_worktree() {
        let fence = fence();
        let root = fence.root();
        for command in [
            format!(
                "cd {root} && git commit -m mem && cd /work/repo && git add -A && git commit -m parent"
            ),
            format!("git commit -m \"see {root}\""),
            format!("cd {root}x && git commit -m x"),
            "git -C \"$MEMORY_DIR/../repo\" commit -m x".to_owned(),
            format!("git -C {root} -C ../../repo commit -m x"),
            format!("(cd {root} && git status); git commit -m x"),
            format!("cd {root} | git commit -m x"),
            "cd - && git commit -m x".to_owned(),
            "cd \"$OTHER\" && git commit -m x".to_owned(),
            format!("cd {root}/missing && git commit -m x"),
            format!("cd {root}/no* && git commit -m x"),
            format!("pushd {root} >/dev/null; popd; git commit -m x"),
        ] {
            assert!(fence.bash_blocked(&command), "{command}");
        }
    }

    #[test]
    fn here_documents_and_here_strings_do_not_hide_later_commands() {
        let fence = fence();
        assert!(fence.bash_blocked("cat <<EOF\nnote\nEOF\ngit push origin main"));
        assert!(fence.bash_blocked("grep foo <<< bar\ngit push origin main"));
        // An unquoted delimiter expands its body, so a substitution there is a command.
        assert!(fence.bash_blocked("cat <<EOF\n$(gh pr create)\nEOF"));
        assert!(fence.bash_blocked("echo $((1<<2))\ngit push"));
        // A here-document that never closes swallows the rest of the text.
        assert!(fence.bash_blocked("cat <<EOF\ngit push"));
        assert!(!fence.bash_blocked("echo $((1<<2))"));
    }

    #[test]
    fn command_substitution_inside_quotes_is_read() {
        let fence = fence();
        for command in [
            "PR_URL=\"$(gh pr create --title x)\"",
            "OUT=\"$(git push -u origin x 2>&1)\"",
            "echo \"`git rebase origin/main`\"",
            "x=$(gh pr list)",
            "\"$(echo gh)\" pr create",
            "cd \"$(git rev-parse --show-toplevel)\" && git commit -m x",
        ] {
            assert!(fence.bash_blocked(command), "{command}");
        }
        assert!(!fence.bash_blocked("echo \"$(git status)\""));
        assert!(!fence.bash_blocked("ls $(pwd)"));
    }

    #[test]
    fn a_shell_reads_its_commands_only_through_c() {
        let fence = fence();
        for command in [
            "bash -c -e 'git push'",
            "bash -c -- 'gh pr create'",
            "bash -lc 'git push'",
            "eval eval eval eval eval ls",
            "bash <<'EOF'\ngit push\nEOF",
            "sh <<< 'gh pr create'",
            "printf 'git push' | sh",
            "printf 'git push' > /tmp/x.sh; sh /tmp/x.sh",
            "bash -s",
            "bash -O extglob -c 'git push'",
            "bash -c -O extglob 'git push'",
            "bash --rcfile x -c 'git push'",
            "bash +e -c 'git push'",
            "ksh -c 'git push'",
            "busybox sh -c 'git push'",
            "bash",
        ] {
            assert!(fence.bash_blocked(command), "{command}");
        }
    }

    #[test]
    fn programs_outside_the_read_only_list_are_refused() {
        let fence = fence();
        for command in [
            "xargs git push",
            "find . -exec gh pr create {} +",
            "find . -fprint /tmp/x",
            "trap 'git push' EXIT",
            "g=gh; $g pr create",
            "python -c 'import os; os.system(\"git push\")'",
            "node -e 'require(\"child_process\").execSync(\"git push\")'",
            "awk 'BEGIN{system(\"git push\")}'",
            "sed -i 's/a/b/' notes/a.md",
            "cp notes/a.md /work/repo/x",
            "rm -rf notes",
            "mkdir -p /work/repo/x",
            "\"$(git --exec-path)\"/git-push origin HEAD",
            "f(){ cd /work/repo; }; cd . && f",
            "command git push",
            "exec git push",
            "nohup git push",
            "git-push origin HEAD",
            "sort -o /work/repo/x notes/a.md",
            "sort --output=/tmp/x",
            "rg --pre 'git push' pattern notes",
            "date -s 2020-01-01",
            "tree -o /tmp/x",
            "sort --compress-program=/work/repo/x notes/a.md",
            "sort -T /tmp notes/a.md",
            "git grep --open-files-in-pager='git push' x",
        ] {
            assert!(fence.bash_blocked(command), "{command}");
        }
        assert!(!fence.bash_blocked("ls -la notes"));
        assert!(!fence.bash_blocked("find . -name '*.md'"));
        assert!(!fence.bash_blocked("command -v ls"));
        assert!(!fence.bash_blocked("sort notes/a.md"));
        assert!(!fence.bash_blocked("uniq notes/a.md"));
        assert!(!fence.bash_blocked("date"));
    }

    #[test]
    fn git_redirection_variables_and_options_are_refused() {
        let fence = fence();
        let root = fence.root();
        for command in [
            format!("GIT_DIR=/work/repo/.git git -C {root} commit -m x"),
            "export GIT_WORK_TREE=/work/repo; git status".to_owned(),
            "env GIT_WORK_TREE=/work/repo git status".to_owned(),
            "git -C/work/repo commit -m x".to_owned(),
            "git --config-env status push".to_owned(),
            "git -c alias.status='!git push' status".to_owned(),
            "git -c core.fsmonitor=x status".to_owned(),
            "git log --output=/tmp/out".to_owned(),
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/h git status".to_owned(),
            "PAGER=less git log".to_owned(),
            "git --exec-path=/tmp git status".to_owned(),
            "git -C".to_owned(),
            "git grep --open-files-in-pager='git push' x".to_owned(),
            "git log --ext-diff".to_owned(),
        ] {
            assert!(fence.bash_blocked(&command), "{command}");
        }
        assert!(!fence.bash_blocked("git --version"));
        assert!(!fence.bash_blocked("git log --oneline -3"));
    }

    #[test]
    fn wrappers_and_redirections_do_not_hide_the_program() {
        let fence = fence();
        for command in [
            "env -u GITHUB_TOKEN gh pr list",
            "sudo -u deploy git push",
            "timeout 60 gh pr checks 1",
            "env -C /work/repo git commit -m x",
            ">/dev/null git push",
            "2>/dev/null gh pr create",
            "git>/dev/null push",
            ">| /dev/null git push",
            "cat notes/a.md > /work/repo/x",
            "ls >> /tmp/out",
            "sudo --chdir /work/repo git commit -m x",
            "env -S 'git push'",
            "nice -n 5 git push",
            "stdbuf -o0 git push",
        ] {
            assert!(fence.bash_blocked(command), "{command}");
        }
        assert!(!fence.bash_blocked("ls 2>/dev/null"));
        assert!(!fence.bash_blocked("cat notes/a.md >/dev/null"));
    }

    #[test]
    fn file_writes_outside_the_worktree_are_refused() {
        let fence = fence();
        let root = fence.root();
        for path in [
            "/work/repo/src/lib.rs".to_owned(),
            format!("{root}/../repo/x"),
            format!("{root}x/a.md"),
            format!("{root}/.git"),
            format!("{root}/.git/config"),
            format!("{root}/.GIT/config"),
            "~/notes.md".to_owned(),
        ] {
            assert!(
                fence.blocked("edit", json!({ "path": path })),
                "edit {path}"
            );
            assert!(
                fence.blocked("write", json!({ "path": path })),
                "write {path}"
            );
        }
        for path in [
            format!("{root}/notes/a.md"),
            format!("{root}/system/persona.md"),
        ] {
            assert!(
                !fence.blocked("edit", json!({ "path": path })),
                "edit {path}"
            );
            assert!(
                !fence.blocked("write", json!({ "path": path })),
                "write {path}"
            );
        }
        assert!(!fence.blocked("read", json!({ "path": "/work/repo/src/lib.rs" })));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_worktree_does_not_confine_a_write() {
        let fence = fence();
        let outside = fence._dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, fence.root.join("link")).unwrap();
        let through_link = fence.root.join("link").join("x.md");
        let climbing = fence.root.join("link").join("..").join("x.md");
        let inside = fence.root.join("notes").join("x.md");
        assert!(fence.blocked("write", json!({ "path": through_link })));
        assert!(fence.blocked("write", json!({ "path": climbing })));
        assert!(!fence.blocked("write", json!({ "path": inside })));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_created_in_the_worktree_does_not_move_the_fence() {
        let fence = fence();
        let outside = fence._dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, fence.root.join("l")).unwrap();
        // `cd` resolves the link, so a commit there is outside the worktree.
        assert!(fence.bash_blocked(&format!("cd {}/l && git commit -m x", fence.root())));
    }

    #[test]
    fn effect_tools_spawners_and_code_cells_are_refused() {
        let fence = fence();
        for tool in [
            "apply_patch",
            "task",
            "task_send",
            "team_create",
            "dag",
            "workflow",
            "workpool",
            "generate_image",
            "computer",
            "computer_actions",
            "omo_desktop_toolkit",
            "omo_browser_bridge",
            "onboarding_understand",
            "thread_create",
            "desktop_send",
            "lsp_rename",
            "ast_grep_replace",
            "mcp_filesystem_write_file",
            "bash_input",
            "powershell",
            "eval",
        ] {
            assert!(fence.blocked(tool, json!({})), "{tool}");
        }
        assert!(fence.blocked(
            "eval",
            json!({ "code": "await tool.bash({ command: 'git status' })" })
        ));
        assert!(!fence.blocked("mcp_context7_query-docs", json!({})));
    }

    #[test]
    fn nested_shell_tools_are_read_the_same_way() {
        let fence = fence();
        assert!(fence.blocked("bash_input", json!({ "input": "git push\n" })));
        assert!(fence.blocked("bash_input", json!({ "keys": ["ctrl+c"] })));
        assert!(fence.blocked("monitor", json!({ "command": "git rebase origin/main" })));
        assert!(fence.blocked("git_bash", json!({ "command": "gh pr create" })));
        assert!(fence.blocked("bash", json!({})));
        assert!(!fence.blocked("monitor", json!({ "command": "ls" })));
        assert!(!fence.blocked("read", json!({ "path": "/work/repo/x.rs" })));
    }

    #[test]
    fn registering_the_fence_hooks_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", dir.path().into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        register_reflection_fork_guard(&mut api, PathBuf::from("/work/memory/run-1"));
        assert!(
            api.registered
                .handlers
                .contains_key(&maho_ext_api::EventKind::ToolCall)
        );
    }
}
