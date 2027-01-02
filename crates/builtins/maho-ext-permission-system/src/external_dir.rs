use crate::{
    external_pattern::{root_of, stat_identity},
    path_facts::{canonical_path, is_worker_unavailable, longest_lookup},
    path_identity::{fold_case, opened_names, windows_file_name},
    shell_path_words::shell_path_words,
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};

/// A Windows network root (`\\host\share`, `//host/share`, `\\?\UNC\host`): any probe of it opens SMB to that
/// host and can block for minutes (senpi#3404), and may send credentials to a host named only in a command's text
/// (senpi#6509), so such a path is judged by its text alone. Device paths (`\\?\C:\`, `\\.\pipe`) are local.
pub fn network_root(path: &str) -> bool {
    network_root_on(path, cfg!(windows))
}
/// `networkRoot(path, platform)` with the platform given as `windows`.
pub fn network_root_on(path: &str, windows: bool) -> bool {
    if !windows {
        return false;
    }
    let bytes = path.as_bytes();
    let separator = |byte: u8| byte == b'/' || byte == b'\\';
    if bytes.len() >= 8
        && separator(bytes[0])
        && separator(bytes[1])
        && matches!(bytes[2], b'?' | b'.')
        && separator(bytes[3])
        && bytes[4..7].eq_ignore_ascii_case(b"UNC")
        && separator(bytes[7])
    {
        return true;
    }
    bytes.len() >= 2
        && separator(bytes[0])
        && separator(bytes[1])
        && !(bytes.len() >= 4 && matches!(bytes[2], b'?' | b'.') && separator(bytes[3]))
}
pub fn expand_home(input: &str, home: &Path) -> PathBuf {
    if input == "~" || input == "$HOME" {
        return home.to_owned();
    }
    for prefix in ["~/", "~\\", "$HOME/", "$HOME\\"] {
        if let Some(rest) = input.strip_prefix(prefix) {
            return home.join(rest);
        }
    }
    PathBuf::from(input)
}
pub fn to_parent_directory_pattern(input: &str, directory: bool) -> String {
    to_parent_directory_pattern_from(input, directory, input)
}
/// `toParentDirectoryPattern(target, scope, originalPath)`: a raw path written with a trailing
/// separator names a directory, so its "Allow always" scope is the directory (senpi#4311).
pub fn to_parent_directory_pattern_from(input: &str, directory: bool, original: &str) -> String {
    if input == "~" || input == "$HOME" {
        return format!("{input}/*");
    }
    // A command that names the root is no reason to remember every path on the machine.
    if !directory && !input.is_empty() && input == root_of(input) {
        return input.into();
    }
    // In a path rooted at `/` a backslash is part of a name.
    let separators: &[char] = if input.starts_with('/') {
        &['/']
    } else {
        &['/', '\\']
    };
    let trailing_separator = input.ends_with(separators);
    if directory || original.ends_with(separators) {
        return if trailing_separator {
            format!("{input}*")
        } else {
            format!("{input}/*")
        };
    }
    if trailing_separator {
        return format!("{input}*");
    }
    // `inputPath.replace(/[\\/][^\\/]+$/, "/*")`; a parent that is the filesystem root keeps the input.
    match input.rfind(separators) {
        Some(index) if index + 1 < input.len() => {
            let parent = format!("{}/*", &input[..index]);
            let root = root_of(input).replace('\\', "/");
            if parent.replace('\\', "/") == format!("{root}*") {
                input.into()
            } else {
                parent
            }
        }
        _ => input.into(),
    }
}
/// `path.resolve(cwd, path)`: join and normalize `.`/`..` without touching the filesystem. The join is the one the tools
/// make themselves (`resolve_to_cwd`), so on Windows a path rooted without a drive (`/x`, `\x`) is on the drive of `cwd`,
/// never on the one this process is on.
pub fn lexical_resolve(cwd: &Path, path: &Path) -> PathBuf {
    let (root, separator, parts) = split_root(&cwd.join(path));
    join_root(&root, separator, &normalize_parts(parts))
}
/// The root of `path` exactly as written (`/`, `C:\`, `\\?\C:\`), the separator to join its
/// components with, and its components (on Windows split on either separator, elsewhere a backslash is
/// part of a name). A path that is still without a drive after the join (its folder has none either) keeps
/// the separator it was written with, so `/Users/x` stays `/Users/x` on Windows.
fn split_root(path: &Path) -> (String, char, Vec<String>) {
    let text = path.to_string_lossy();
    let mut root_len = 0;
    let mut prefixed = false;
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => {
                root_len += prefix.as_os_str().len();
                prefixed = true;
            }
            std::path::Component::RootDir => {
                root_len += 1;
                break;
            }
            _ => break,
        }
    }
    let root_len = root_len.min(text.len());
    let root = text[..root_len].to_owned();
    let separator = if !prefixed && root == "/" {
        '/'
    } else {
        std::path::MAIN_SEPARATOR
    };
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let parts = text[root_len..]
        .split(separators)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    (root, separator, parts)
}
fn join_root(root: &str, separator: char, parts: &[String]) -> PathBuf {
    PathBuf::from(format!(
        "{root}{}",
        parts.join(separator.to_string().as_str())
    ))
}
/// Lexical `.`/`..` folding; `..` at the root stays at the root.
fn normalize_parts(parts: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut result = Vec::new();
    for part in parts {
        match part.as_str() {
            "." => {}
            ".." => {
                result.pop();
            }
            _ => result.push(part),
        }
    }
    result
}
pub fn split_link_target(link: &Path) -> (Option<PathBuf>, Vec<String>) {
    let mut parts: VecDeque<String> = link
        .to_string_lossy()
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    let root = if link.is_absolute() || link.to_string_lossy().starts_with(['/', '\\']) {
        if link.has_root() && !link.to_string_lossy().starts_with(['/', '\\']) {
            let prefix = parts.pop_front().unwrap_or_default();
            Some(PathBuf::from(format!(
                "{prefix}{}",
                std::path::MAIN_SEPARATOR
            )))
        } else {
            Some(PathBuf::from(std::path::MAIN_SEPARATOR.to_string()))
        }
    } else {
        None
    };
    (root, parts.into())
}
/// Resolve symlinks for the permission decision (senpi `external-dir.ts`), answering a walk of a path
/// already walked by the same decision from its first answer (senpi dcb20941b3).
pub fn resolve_without_open(path: &Path) -> PathBuf {
    // `path.isAbsolute` is `has_root` on Windows too: `/etc` is rooted on the current drive.
    let absolute = if path.has_root() {
        path.to_owned()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    crate::path_facts::remember_walk(&absolute, || walk_without_open(&absolute))
}

/// One walk of `absolute`: every component is probed with `lstat`/`readlink`, never `open(2)`.
fn walk_without_open(absolute: &Path) -> PathBuf {
    let (mut root, mut separator, parts) = split_root(absolute);
    let mut pending: VecDeque<String> = parts.into();
    let mut resolved: Vec<String> = Vec::new();
    let mut hops = 0;
    // Components from an unresolvable one onward are kept verbatim (folded lexically).
    let unresolved =
        |root: &str, separator: char, resolved: Vec<String>, pending: VecDeque<String>| {
            join_root(
                root,
                separator,
                &normalize_parts(resolved.into_iter().chain(pending)),
            )
        };
    while let Some(part) = pending.pop_front() {
        if part == "." {
            continue;
        }
        if part == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(part);
        let candidate = join_root(&root, separator, &resolved);
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > 40 {
                    return unresolved(&root, separator, resolved, pending);
                }
                match std::fs::read_link(&candidate) {
                    Ok(link) => {
                        resolved.pop();
                        // On Windows a rooted target without a drive is on the drive of its link.
                        let link = if link.has_root() {
                            Path::new(&root).join(link)
                        } else {
                            link
                        };
                        let (link_root, link_separator, parts) = split_root(&link);
                        if link.has_root() {
                            root = link_root;
                            separator = link_separator;
                            resolved.clear();
                        }
                        for part in parts.into_iter().rev() {
                            pending.push_front(part);
                        }
                    }
                    Err(_) => return unresolved(&root, separator, resolved, pending),
                }
            }
            Ok(_) => {}
            Err(_) => return unresolved(&root, separator, resolved, pending),
        }
    }
    join_root(&root, separator, &resolved)
}
/// The resolved target if it is external, shared by classification and the permission request.
pub fn resolve_external_path(input: &str, cwd: &Path, home: &Path) -> Option<String> {
    let expanded = expand_home(input, home);
    // A network root names another host: external by its text alone, never probed (senpi#6509).
    let expanded_text = expanded.to_string_lossy();
    if network_root(&expanded_text) {
        let target = lexical_resolve(Path::new(""), Path::new(&expanded_text.replace('/', "\\")))
            .to_string_lossy()
            .into_owned();
        let base = lexical_resolve(cwd, Path::new("."))
            .to_string_lossy()
            .replace('/', "\\")
            .to_lowercase();
        let folded = target.to_lowercase();
        let prefix = if base.ends_with('\\') {
            base.clone()
        } else {
            format!("{base}\\")
        };
        return (folded != base && !folded.starts_with(&prefix)).then_some(target);
    }
    let cwd = resolve_without_open(cwd);
    // A join keeps an absolute path, and puts a Windows path without a drive on the drive of `cwd`.
    let target = resolve_without_open(&cwd.join(expanded));
    if target.starts_with(&cwd) {
        return None;
    }
    let target_text = target.to_string_lossy().into_owned();
    // Case-preserving spellings can name the same directory on a case-insensitive volume. stat
    // compares filesystem identity without opening a directory. Walk through missing descendants to
    // their existing ancestor; never lowercase names, since two differently cased directories can be
    // distinct on a case-sensitive volume (senpi#4351).
    let Ok(cwd_identity) = stat_identity(&cwd.to_string_lossy()) else {
        return Some(target_text);
    };
    // More than the longest path a system call takes can resolve only if its start does (senpi#9642).
    let mut ancestor = longest_lookup(target.as_path());
    loop {
        if stat_identity(&ancestor.to_string_lossy()).is_ok_and(|identity| identity == cwd_identity)
        {
            return None;
        }
        match ancestor.parent() {
            Some(parent) => ancestor = parent,
            None => return Some(target_text),
        }
    }
}
pub fn is_external_path(input: &str, cwd: &Path, home: &Path) -> bool {
    resolve_external_path(input, cwd, home).is_some()
}
/// The files in the agent dir that hold credentials: `auth.json`, and the `oauth.json` of older versions with the
/// archive the move into `auth.json` (maho-cli `migrations.rs`) leaves beside it. Not `settings.json`, as agents read
/// and edit the settings for the user: its `apiKeys` are moved out at the first start, or at a later one while the
/// settings cannot be written.
const CREDENTIAL_FILES: [&str; 6] = [
    "auth.json",
    "auth.json.lock",
    "legacy-credentials.json",
    ".legacy-credentials-moving.json",
    "oauth.json",
    "oauth.json.migrated",
];
/// A credential file by its name: one of [`CREDENTIAL_FILES`], or a numbered archive (`oauth.json.migrated.1`).
fn is_credential_file_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    CREDENTIAL_FILES.contains(&name.as_str())
        || name
            .strip_prefix("oauth.json.migrated.")
            .is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            })
}
/// True when `input` opens one of mhc's credential files ([`is_credential_file_name`]) in `agent_dir`, under any
/// name, independent of whether the path is inside the working directory.
pub fn is_credential_path(input: &str, cwd: &Path, home: &Path, agent_dir: &Path) -> bool {
    let cwd = resolve_without_open(cwd);
    let expanded = opened_names(expand_home(input, home));
    // A join keeps an absolute path, and puts a Windows path without a drive on the drive of `cwd`.
    let target = resolve_without_open(&cwd.join(expanded));
    let agent_dir = resolve_without_open(agent_dir);
    CREDENTIAL_FILES
        .iter()
        .any(|name| is_same_file(&target, &agent_dir.join(name)))
        // The move numbers further archives without a gap.
        || (1u32..)
            .map(|number| agent_dir.join(format!("oauth.json.migrated.{number}")))
            .take_while(|archive| stat_identity(&archive.to_string_lossy()).is_ok())
            .any(|archive| is_same_file(&target, &archive))
        || target.file_name().is_some_and(|name| {
            let name = name.to_string_lossy().to_ascii_lowercase();
            is_credential_file_name(&name) && is_same_file(&target, &agent_dir.join(name))
        })
}
/// The same file on disk (a hard link, another case), or the same name for one that does not exist yet. A path nothing
/// can answer for is taken as the credential file.
fn is_same_file(target: &Path, file: &Path) -> bool {
    if target == file {
        return true;
    }
    let target_identity = stat_identity(&target.to_string_lossy());
    let file_identity = stat_identity(&file.to_string_lossy());
    if let (Ok(target), Ok(file)) = (&target_identity, &file_identity) {
        return target == file;
    }
    if [target_identity.err(), file_identity.err()]
        .iter()
        .flatten()
        .any(is_worker_unavailable)
    {
        return true;
    }
    let name = |path: &Path| {
        opened_names(path.to_path_buf())
            .file_name()
            .map(|name| fold_case(&name.to_string_lossy()))
    };
    if name(target) != name(file) {
        return false;
    }
    match (canonical_path(target), canonical_path(file)) {
        (Ok(target), Ok(file)) => target.is_same_file(&file),
        _ => true,
    }
}
/// The paths outside `cwd` a shell command names, read the way the command rules read it (senpi#9638).
pub fn extract_external_paths(command: &str, cwd: &Path, home: &Path) -> Vec<String> {
    keep_external_paths(shell_path_words(command, cwd, home), cwd, home)
}
/// The `paths` of a command that lie outside `cwd`.
pub(crate) fn keep_external_paths(paths: Vec<String>, cwd: &Path, home: &Path) -> Vec<String> {
    paths
        .into_iter()
        .filter(|token| {
            // Git Bash opens `/tmp/x` and `/c/x` as native paths, cmd.exe does not.
            let native = maho_tools::path_utils::native_shell_path(token);
            is_external_path(token, cwd, home)
                || (native != token.as_str() && is_external_path(&native, cwd, home))
        })
        .collect()
}
const NETWORK_URL_SCHEMES: [&str; 12] = [
    "http", "https", "ftp", "ftps", "sftp", "ssh", "git", "ws", "wss", "s3", "gs", "smb",
];

fn is_scheme_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')
}

fn is_network_url_at(chars: &[char], start: usize) -> bool {
    let Some(&first) = chars.get(start) else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    let mut end = start + 1;
    while end < chars.len() && is_scheme_char(chars[end]) {
        end += 1;
    }
    // A scheme of two or more letters keeps a drive (`C://`) out; `file:` names a local path and
    // is not a network scheme, so it stays visible.
    if end - start < 2 || end + 3 > chars.len() || !starts_with_at(&chars[end..], "://") {
        return false;
    }
    let scheme: String = chars[start..end].iter().collect();
    // Fork divergence (preserved): only reviewed network schemes are blanked, so an unknown
    // scheme (`ab://../../x`) stays visible to the guard instead of being classified as a URL.
    NETWORK_URL_SCHEMES
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known))
}

fn starts_with_at(chars: &[char], prefix: &str) -> bool {
    chars.len() >= prefix.len()
        && chars[..prefix.len()]
            .iter()
            .zip(prefix.chars())
            .all(|(ch, expected)| *ch == expected)
}

fn starts_local_path(chars: &[char]) -> bool {
    match chars.first() {
        Some('/') | Some('~') => true,
        Some('$') => {
            starts_with_at(chars, "$HOME")
                || starts_with_at(chars, "${HOME}")
                || starts_with_at(chars, "$env:USERPROFILE")
        }
        Some('%') => starts_with_at(chars, "%USERPROFILE%"),
        Some(ch) if ch.is_ascii_alphabetic() => {
            chars.get(1).copied() == Some(':') && matches!(chars.get(2).copied(), Some('/' | '\\'))
        }
        _ => false,
    }
}

/// The command with every network URL token blanked, classified token by token rather than by one
/// pattern over the whole text (upstream `withoutNetworkUrls`, senpi#3404 review of #5533): a
/// quoted URL runs to its closing quote (its query may hold `&`, `;` or `=`), an unquoted one to
/// whitespace or an unquoted shell metacharacter. Either ends at a comma that starts a local path,
/// so a brace or comma alternative next to the URL is still extracted as a local operand. A
/// backslash escapes the next character exactly as `extract_command_paths` reads it, so an escaped
/// quote (`it\'s`) never opens a quote that would let a URL run past an unquoted metacharacter.
fn without_network_urls(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if escaped || ch == '\\' {
            escaped = !escaped;
            out.push(ch);
            index += 1;
            continue;
        }
        let at_scheme_start = index == 0 || !is_scheme_char(chars[index - 1]);
        if at_scheme_start && is_network_url_at(&chars, index) {
            let mut end = index;
            while end < chars.len() {
                let next = chars[end];
                if next == ' ' || next == '\t' || next == '\n' || next == '\r' || next == '`' {
                    break;
                }
                let ends_quoted = quote.is_some_and(|open| open == next);
                if ends_quoted
                    || (quote.is_none()
                        && matches!(
                            next,
                            ';' | '|' | '&' | '<' | '>' | '(' | ')' | '"' | '\'' | '}'
                        ))
                {
                    break;
                }
                if next == ',' && starts_local_path(&chars[end + 1..]) {
                    break;
                }
                end += 1;
            }
            out.push_str(&" ".repeat(end - index));
            index = end;
            continue;
        }
        match quote {
            Some(open) if ch == open => quote = None,
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            _ => {}
        }
        out.push(ch);
        index += 1;
    }
    out
}

/// Path-like shell tokens (external or not), plus bare credential file names: what the credential check reads, and the
/// external check of a command that is not for bash ([`extract_external_paths`] reads those).
pub fn extract_command_paths(command: &str) -> Vec<String> {
    let command = without_network_urls(command);
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    for ch in command.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            current.push(ch);
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            current.push(ch);
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            current.push(ch);
            continue;
        }
        if ch == ' ' || ch == '\t' || is_shell_operator(ch) {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
        .into_iter()
        .enumerate()
        .filter_map(|(index, token)| {
            let token = if token.len() >= 2
                && ((token.starts_with('"') && token.ends_with('"'))
                    || (token.starts_with('\'') && token.ends_with('\'')))
            {
                token[1..token.len() - 1].to_owned()
            } else {
                token
            };
            let pathlike = token.starts_with('/')
                || token.starts_with('\\')
                || token.starts_with('~')
                || token.starts_with("$HOME")
                || token.starts_with("./")
                || token.starts_with(".\\")
                || token.starts_with("../")
                || token.starts_with("..\\")
                || token.contains('/')
                || token.contains('\\');
            let credential_name = index > 0 && is_credential_file_name(windows_file_name(&token));
            if index == 0 && !pathlike {
                return None;
            }
            let assignment = token.split_once('=').is_some_and(|(name, _)| {
                let mut chars = name.chars();
                chars
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
                    && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            });
            if token.starts_with('-')
                || assignment
                || ["|", "||", "&&", ";", "&", "$(", "${", "`"]
                    .iter()
                    .any(|op| token.contains(op))
                || !(pathlike || credential_name)
            {
                return None;
            }
            Some(token)
        })
        .collect()
}
/// Outside quotes and escapes these end a word: `;`, `&` and `|` separate commands, a line break
/// ends one, and `<` and `>` open a redirection. The command after a separator and the target of a
/// redirection are then operands of their own: `x;cat</etc/passwd` reads as `x`, `cat`, `/etc/passwd`.
// SAFETY-DIVERGENCE(packages/coding-agent/src/core/extensions/builtin/permission-system/external-dir.ts): upstream reads a command as bash whatever shell runs it, so a cmd.exe or PowerShell path loses its backslashes; mhc splits such a command at blanks and operators and keeps them.
fn is_shell_operator(ch: char) -> bool {
    matches!(ch, ';' | '&' | '|' | '<' | '>' | '\n')
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_lookup_starts_at_the_longest_path_the_system_takes() {
        // senpi#9642: a quoted argument longer than a system call takes must not cost one lookup per
        // name above the limit.
        let limit = if cfg!(target_os = "macos") {
            1024
        } else if cfg!(windows) {
            32_767
        } else {
            4096
        };
        let short = std::path::Path::new("/project/file");
        assert_eq!(crate::path_facts::longest_lookup(short), short);
        let long: std::path::PathBuf = std::iter::once("/senpi-no-such-folder".to_owned())
            .chain(std::iter::repeat_n("/name".to_owned(), 4000))
            .collect::<String>()
            .into();
        let start = crate::path_facts::longest_lookup(&long);
        assert!(
            start.as_os_str().len() < limit,
            "{}",
            start.as_os_str().len()
        );
        assert!(long.starts_with(start));
        assert!(
            start.to_string_lossy().ends_with("/name"),
            "{}",
            start.display()
        );
        assert_eq!(crate::path_facts::longest_lookup(start), start);
        if long.as_os_str().len() >= limit {
            // The next name below the start is the first path over the limit: the start is the
            // longest one still under it.
            let child = start.join("name");
            assert!(
                child.as_os_str().len() >= limit,
                "the start is the longest under the limit: {}",
                start.display()
            );
        }
    }

    #[test]
    fn a_long_quoted_path_keeps_its_answer() {
        // senpi#9642: a quoted bash argument longer than a system call takes is still classified by
        // its text, and the climb over its ancestors changes nothing.
        let long = format!("/senpi-no-such-folder{}", "/name".repeat(4000));
        let cwd = std::env::temp_dir();
        let answer = resolve_external_path(&long, &cwd, std::path::Path::new("/home/u"));
        assert!(answer.is_some(), "{answer:?}");
    }

    #[test]
    fn network_urls_are_not_command_paths_but_file_urls_stay() {
        assert!(extract_command_paths("curl -sS https://host.example/a/b").is_empty());
        assert!(extract_command_paths("git clone ssh://git.example/org/repo").is_empty());
        assert_eq!(
            extract_command_paths("curl -o /tmp/out https://host.example/a/b"),
            vec!["/tmp/out"]
        );
        assert!(
            extract_command_paths("open file:///var/data/report.txt")
                .iter()
                .any(|path| path.contains("/var/data/report.txt"))
        );
    }

    #[test]
    fn an_unknown_scheme_traversal_token_is_still_a_command_path() {
        for command in [
            "cat ab://../../x",
            "cat zz://secret/file",
            "cat git@host:path/x",
        ] {
            assert!(
                !extract_command_paths(command).is_empty(),
                "{command} must stay visible to the path guard"
            );
        }
        assert!(extract_command_paths("curl HTTPS://host.example/a").is_empty());
        assert!(extract_command_paths("curl s3://bucket/key").is_empty());
    }

    #[test]
    fn an_escaped_quote_does_not_hide_the_text_after_a_url() {
        // An escaped quote opens nothing in the shell, so the URL ends at the unquoted `;` and the
        // command after it stays visible to the path scan instead of being blanked with the URL.
        for command in [
            "echo it\\'s https://x;cat</outside/secret",
            "echo \\\"x https://x;cat</outside/secret",
        ] {
            let visible = without_network_urls(command);
            assert!(
                visible.ends_with(";cat</outside/secret"),
                "{command} blanked past the URL: {visible:?}"
            );
            assert!(!visible.contains("https://"), "{visible:?}");
        }
    }

    #[test]
    fn url_tokens_are_classified_as_whole_tokens() {
        // Upstream senpi#3404 (review of #5533): a URL token is classified as a whole; a quoted
        // query keeps its separators, so no `//host/share` tail of a query value is left behind.
        for command in [
            "https://docs.z.ai/devpack/overview",
            "fetch(\"https://host.example/a/b\")",
            "curl \"https://host.example/a?x=1&next=//other.example/share\"",
            "curl 'https://host.example/a?x=1;y=/b/c'",
            "curl https://host.example/a,b/c",
        ] {
            assert!(
                extract_command_paths(command).is_empty(),
                "{command} is one URL token and must yield no target"
            );
        }
        // A brace or comma alternative, or a path after a quoted URL, stays a local operand.
        for command in [
            "cp {https://host.example/a,/old/project/file} dest",
            "fetch-all https://host.example/a,/old/project/file",
            "note \"see https://host.example/a /old/project/file\"",
        ] {
            let paths = extract_command_paths(command);
            assert!(
                paths.iter().any(|path| path.contains("/old/project/file")),
                "{command} must keep the local operand next to the URL: {paths:?}"
            );
            assert!(
                !paths.iter().any(|path| path.contains("https://")),
                "{command} must not keep the URL as a path: {paths:?}"
            );
        }
    }

    #[test]
    fn network_roots_are_recognized_by_their_text_on_windows_only() {
        // senpi#6509: `networkRoot` moved to utils; device paths stay local.
        for root in [
            "//192.0.2.1/share/probe.txt",
            r"\\host\share",
            r"\\?\UNC\host\share",
            r"\\?\unc\host\share",
            r"\\.\UNC\host\share",
            "//?/UNC/host/share",
            "//./UNC/host/share",
            r"\\?\UNC/host/share",
            "//h",
        ] {
            assert!(network_root_on(root, true), "{root}");
            assert!(!network_root_on(root, false), "{root}");
        }
        for local in [
            r"\\?\C:\x",
            r"\\.\pipe\x",
            "//./pipe/x",
            "/etc/hosts",
            r"C:\x",
        ] {
            assert!(!network_root_on(local, true), "{local}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_network_root_is_external_by_its_text() {
        // senpi#6509: classified without a probe of the host, spelled as `path.win32.resolve` spells it.
        let cwd = std::env::temp_dir();
        assert_eq!(
            resolve_external_path("//192.0.2.1/share/probe.txt", &cwd, &cwd).as_deref(),
            Some(r"\\192.0.2.1\share\probe.txt")
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_without_open_handles_windows_drive_symlink_target() {
        let (root, parts) = split_link_target(Path::new(r"C:\target\file.txt"));
        assert_eq!(
            root,
            Some(PathBuf::from(format!("C:{}", std::path::MAIN_SEPARATOR)))
        );
        assert_eq!(parts, vec!["target".to_string(), "file.txt".to_string()]);
    }
}
