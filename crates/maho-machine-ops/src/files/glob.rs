//! Glob matching and the built-in walker (senpi `files/glob.ts`). senpi shells out to `fd` when it is on
//! `PATH` and walks in-process otherwise; this crate only has the walker, so results never depend on an
//! `fd` binary and `.gitignore` is not read. The walk never enters an identity directory (senpi#7528).

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use regex::Regex;

use crate::cancel::CancellationToken;
use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::filesystem_answer::{FILESYSTEM_ANSWER_DEADLINE_MS, filesystem_answer_ms};
use crate::files::identity_access::{IdentitySnapshot, is_symlink_loop_error};
use crate::files::identity_walk::{identity_walk, walked};
use crate::files::smallest::Smallest;
use crate::policy::filesystem::canonicalize_filesystem_path;
use crate::types::{GlobEntry, GlobOrder, GlobResult};

const DEFAULT_LIMIT: usize = 1000;
pub(crate) const WALK_SKIP: [&str; 2] = [".git", "node_modules"];

fn push_class(source: &mut String, body: &[char]) {
    source.push('[');
    for (position, ch) in body.iter().enumerate() {
        match ch {
            '!' if position == 0 => source.push('^'),
            '\\' | '[' | '&' | '~' => {
                source.push('\\');
                source.push(*ch);
            }
            other => source.push(*other),
        }
    }
    source.push(']');
}

/// Glob syntax (`**`, `*`, `?`, `{a,b}`, `[...]`) to a whole-string regular expression over
/// `/`-separated paths. A pattern whose brace or class cannot compile is `invalid_pattern`.
pub fn glob_to_regex(glob: &str) -> Result<Regex, MachineOpError> {
    let chars: Vec<char> = glob.chars().collect();
    let mut source = String::new();
    let mut brace_depth = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '*' => {
                if chars.get(index + 1) == Some(&'*') {
                    let slash_follows = chars.get(index + 2) == Some(&'/');
                    source.push_str(if slash_follows { "(?:.*/)?" } else { ".*" });
                    index += if slash_follows { 2 } else { 1 };
                } else {
                    source.push_str("[^/]*");
                }
            }
            '?' => source.push_str("[^/]"),
            '{' => {
                brace_depth += 1;
                source.push_str("(?:");
            }
            '}' if brace_depth > 0 => {
                brace_depth -= 1;
                source.push(')');
            }
            ',' if brace_depth > 0 => source.push('|'),
            '[' => match chars[index + 1..].iter().position(|c| *c == ']') {
                None => source.push_str("\\["),
                Some(offset) => {
                    let close = index + 1 + offset;
                    push_class(&mut source, &chars[index + 1..close]);
                    index = close;
                }
            },
            other => {
                let mut buffer = [0u8; 4];
                source.push_str(&regex::escape(other.encode_utf8(&mut buffer)));
            }
        }
        index += 1;
    }
    Regex::new(&format!("^{source}$")).map_err(|error| {
        MachineOpError::new(
            OpErrorCode::InvalidPattern,
            format!("invalid glob pattern: {error}"),
        )
    })
}

/// Where the matches go: walk order stops at the limit; sorted order keeps the `limit` smallest of every visible
/// match and counts the rest.
enum Collector {
    Walk {
        entries: Vec<GlobEntry>,
        limit: usize,
    },
    Sorted {
        pick: Smallest<OsString>,
        limit: usize,
    },
}

impl Collector {
    fn new(limit: usize, order: GlobOrder) -> Self {
        match order {
            GlobOrder::Walk => Self::Walk {
                entries: Vec::new(),
                limit,
            },
            GlobOrder::Sorted => Self::Sorted {
                pick: Smallest::new(limit),
                limit,
            },
        }
    }

    fn full(&self) -> bool {
        matches!(self, Self::Walk { entries, limit } if entries.len() >= *limit)
    }

    fn add(&mut self, path: PathBuf) {
        match self {
            Self::Walk { entries, .. } => entries.push(GlobEntry { path }),
            Self::Sorted { pick, .. } => pick.offer(path.into_os_string()),
        }
    }

    fn result(self) -> GlobResult {
        match self {
            Self::Walk { entries, limit } => {
                let truncated = entries.len() >= limit;
                GlobResult { entries, truncated }
            }
            Self::Sorted { pick, limit } => {
                let truncated = pick.seen() > limit;
                let entries = pick
                    .into_sorted()
                    .into_iter()
                    .map(|path| GlobEntry {
                        path: PathBuf::from(path),
                    })
                    .collect();
                GlobResult { entries, truncated }
            }
        }
    }
}

fn relative_slash_path(base: &Path, full: &Path) -> String {
    let relative = full.strip_prefix(base).unwrap_or(full);
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Walk `search_path` breadth first and collect entries whose name (pattern without `/`) or
/// `/`-separated relative path matches `pattern`. Skips `.git` and `node_modules`, does not follow
/// symlinked directories, never enters a privacy-protected folder below `search_path` (senpi#7562) or an
/// identity directory (senpi#7528), and stops at `limit` (default 1000) in walk order.
pub async fn local_glob(
    pattern: &str,
    search_path: &Path,
    limit: Option<usize>,
    signal: &CancellationToken,
) -> Result<GlobResult, MachineOpError> {
    local_glob_guarded(
        pattern,
        search_path,
        limit,
        signal,
        &crate::files::privacy_protected::current_privacy_protected_dirs(),
        GlobOrder::Walk,
    )
    .await
}

/// [`local_glob`] under an explicit protected-folder set, so a test never depends on the host's own home, and
/// in an explicit order: [`GlobOrder::Sorted`] reads every visible match and answers the `limit` smallest
/// paths, the same in any walk order (omo-relay-daemon#1508).
pub async fn local_glob_guarded(
    pattern: &str,
    search_path: &Path,
    limit: Option<usize>,
    signal: &CancellationToken,
    protected: &crate::files::privacy_protected::ProtectedDirs,
    order: GlobOrder,
) -> Result<GlobResult, MachineOpError> {
    local_glob_guarded_with_deadline(
        pattern,
        search_path,
        limit,
        signal,
        protected,
        order,
        FILESYSTEM_ANSWER_DEADLINE_MS,
    )
    .await
}

/// [`local_glob_guarded`] with an explicit filesystem answer deadline.
pub(crate) async fn local_glob_guarded_with_deadline(
    pattern: &str,
    search_path: &Path,
    limit: Option<usize>,
    signal: &CancellationToken,
    protected: &crate::files::privacy_protected::ProtectedDirs,
    order: GlobOrder,
    deadline_ms: u64,
) -> Result<GlobResult, MachineOpError> {
    if signal.is_cancelled() {
        return Err(MachineOpError::aborted());
    }
    let guard = crate::files::privacy_protected::walk_guard(search_path, protected);
    let effective_limit = limit.unwrap_or(DEFAULT_LIMIT);
    let matcher = glob_to_regex(pattern.strip_prefix("./").unwrap_or(pattern))?;
    let match_basename = !pattern.contains('/');
    let mut out = Collector::new(effective_limit, order);
    let mut pending = VecDeque::from([search_path.to_path_buf()]);
    let walk = identity_walk(search_path).await?;
    let snapshot = IdentitySnapshot::load_with_signal(Some(signal), deadline_ms).await?;
    filesystem_answer_ms(
        tokio::fs::metadata(search_path),
        search_path,
        Some(signal),
        deadline_ms,
    )
    .await?;
    'walk: while !out.full() {
        let Some(dir) = pending.pop_front() else {
            break;
        };
        if signal.is_cancelled() {
            return Err(MachineOpError::aborted());
        }
        let mut read_dir =
            match filesystem_answer_ms(tokio::fs::read_dir(&dir), &dir, Some(signal), deadline_ms)
                .await
            {
                Ok(read_dir) => read_dir,
                Err(error)
                    if error.is_filesystem_not_answering()
                        || error.code == OpErrorCode::Aborted =>
                {
                    return Err(error);
                }
                Err(_) => continue,
            };
        loop {
            let dirent =
                match filesystem_answer_ms(read_dir.next_entry(), &dir, Some(signal), deadline_ms)
                    .await
                {
                    Ok(Some(dirent)) => dirent,
                    Ok(None) => break,
                    Err(error)
                        if error.is_filesystem_not_answering()
                            || error.code == OpErrorCode::Aborted =>
                    {
                        return Err(error);
                    }
                    Err(_) => break,
                };
            let name = dirent.file_name();
            if name.to_str().is_some_and(|text| WALK_SKIP.contains(&text)) {
                continue;
            }
            let full = dir.join(&name);
            if walk.hidden(&walked(&walk.start, search_path, &full)) {
                continue;
            }
            let kind =
                match filesystem_answer_ms(dirent.file_type(), &full, Some(signal), deadline_ms)
                    .await
                {
                    Ok(kind) => kind,
                    Err(error)
                        if error.is_filesystem_not_answering()
                            || error.code == OpErrorCode::Aborted =>
                    {
                        return Err(error);
                    }
                    Err(_) => continue,
                };
            let mut symlink_loop = false;
            if kind.is_symlink() {
                match canonicalize_filesystem_path(&full).await {
                    Ok(target) if walk.hidden(&target) => continue,
                    Ok(_) => {}
                    Err(error)
                        if error.is_filesystem_not_answering()
                            || error.code == OpErrorCode::PolicyDenied
                            || error.code == OpErrorCode::Aborted =>
                    {
                        return Err(error);
                    }
                    Err(error) if is_symlink_loop_error(&error) => {
                        symlink_loop = true;
                    }
                    Err(_) => continue,
                }
            }
            let candidate = if match_basename {
                name.to_string_lossy().into_owned()
            } else {
                relative_slash_path(search_path, &full)
            };
            if matcher.is_match(&candidate) {
                if !symlink_loop {
                    match snapshot
                        .check_path_with_signal(&full, Some(signal), deadline_ms)
                        .await
                    {
                        Ok(()) => {}
                        Err(error) if error.code == OpErrorCode::PolicyDenied => return Err(error),
                        Err(error)
                            if error.is_filesystem_not_answering()
                                || error.code == OpErrorCode::Aborted =>
                        {
                            return Err(error);
                        }
                        Err(error) if is_symlink_loop_error(&error) => {}
                        Err(_) => continue,
                    }
                }
                out.add(full.clone());
                if out.full() {
                    break 'walk;
                }
            }
            if kind.is_dir() && !guard.skips(&full) {
                pending.push_back(full);
            }
        }
    }
    Ok(out.result())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(glob: &str, text: &str) -> bool {
        glob_to_regex(glob).expect("valid glob").is_match(text)
    }

    #[test]
    fn star_stays_inside_one_segment_and_double_star_crosses_them() {
        assert!(matches("*.ts", "a.ts"));
        assert!(!matches("*.ts", "dir/a.ts"));
        assert!(matches("**/*.ts", "a.ts"));
        assert!(matches("**/*.ts", "x/y/a.ts"));
        assert!(matches("src/**", "src/a/b.rs"));
        assert!(matches("src/**/mod.rs", "src/mod.rs"));
        assert!(matches("src/**/mod.rs", "src/a/b/mod.rs"));
    }

    #[test]
    fn question_mark_is_one_non_separator_character() {
        assert!(matches("a?c", "abc"));
        assert!(!matches("a?c", "a/c"));
        assert!(!matches("a?c", "ac"));
    }

    #[test]
    fn braces_alternate_and_may_nest() {
        assert!(matches("*.{ts,tsx}", "a.tsx"));
        assert!(matches("*.{ts,tsx}", "a.ts"));
        assert!(!matches("*.{ts,tsx}", "a.js"));
        assert!(matches("{a,b{1,2}}.x", "b2.x"));
    }

    #[test]
    fn character_classes_support_ranges_and_negation() {
        assert!(matches("[a-c]x", "bx"));
        assert!(!matches("[a-c]x", "dx"));
        assert!(matches("[!a-c]x", "dx"));
        assert!(!matches("[!a-c]x", "ax"));
    }

    #[test]
    fn regex_metacharacters_in_a_glob_are_literal() {
        assert!(matches("a.b", "a.b"));
        assert!(!matches("a.b", "axb"));
        assert!(matches("a+b(1)|c", "a+b(1)|c"));
        assert!(matches("x}", "x}"));
        assert!(matches("a,b", "a,b"));
        assert!(matches("[", "["));
    }

    #[test]
    fn matching_is_whole_string() {
        assert!(!matches("a", "ab"));
        assert!(!matches("a", "ba"));
        assert!(!matches("b", "a\nb"));
    }

    #[test]
    fn a_brace_that_never_closes_is_an_invalid_pattern() {
        let error = glob_to_regex("{a,b").unwrap_err();
        assert_eq!(error.code, OpErrorCode::InvalidPattern);
    }

    #[tokio::test]
    async fn the_walker_matches_basenames_without_a_slash_and_paths_with_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::write(dir.path().join("a.rs"), "a").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "b").unwrap();
        std::fs::write(dir.path().join("src/deep/c.rs"), "c").unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/d.rs"), "d").unwrap();
        let signal = CancellationToken::new();

        let mut by_name = local_glob("*.rs", dir.path(), None, &signal)
            .await
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| entry.path)
            .collect::<Vec<_>>();
        by_name.sort();
        assert_eq!(
            by_name,
            vec![
                dir.path().join("a.rs"),
                dir.path().join("src/b.rs"),
                dir.path().join("src/deep/c.rs"),
            ]
        );

        let by_path = local_glob("src/*.rs", dir.path(), None, &signal)
            .await
            .unwrap();
        assert_eq!(
            by_path
                .entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>(),
            vec![dir.path().join("src/b.rs")]
        );
    }

    #[tokio::test]
    async fn the_walker_truncates_at_the_limit_and_reports_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let signal = CancellationToken::new();
        let limited = local_glob("*.txt", dir.path(), Some(2), &signal)
            .await
            .unwrap();
        assert_eq!(limited.entries.len(), 2);
        assert!(limited.truncated);
        let missing = local_glob("*", &dir.path().join("nope"), None, &signal)
            .await
            .unwrap_err();
        assert_eq!(missing.code, OpErrorCode::NotFound);
    }

    #[tokio::test]
    async fn a_cancelled_signal_aborts_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let signal = CancellationToken::new();
        signal.cancel();
        let error = local_glob("*", dir.path(), None, &signal)
            .await
            .unwrap_err();
        assert_eq!(error.code, OpErrorCode::Aborted);
    }
}
