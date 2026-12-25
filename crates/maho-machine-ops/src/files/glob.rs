//! Glob matching and the built-in walker (senpi `files/glob.ts`). It walks in-process with the same walker native grep
//! uses, so ignore files, hidden entries and `.git` follow `fd`'s rules. The walk never enters an identity or
//! privacy-protected directory (senpi#7528, senpi#7562).

use std::ffi::OsString;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use regex::{Regex, RegexBuilder};

use crate::cancel::CancellationToken;
use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::filesystem_answer::{FILESYSTEM_ANSWER_DEADLINE_MS, filesystem_answer_ms};
use crate::files::identity_access::IdentitySnapshot;
use crate::files::identity_walk::{hides_entry, identity_walk};
use crate::files::smallest::Smallest;
use crate::types::{GlobEntry, GlobOrder, GlobResult};

const DEFAULT_LIMIT: usize = 1000;
/// Matches the walk may find ahead of the identity check.
const WALK_AHEAD: usize = 256;
pub(crate) const WALK_SKIP: [&str; 2] = [".git", "node_modules"];

/// Whether `search_path` is inside a git repository. The walk asks for one before it applies `.gitignore` files,
/// except outside any repository, where those files apply on their own. The probe is bounded by the filesystem
/// answer deadline so a stalled mount cannot hold the walk.
async fn inside_git_repo(
    search_path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<bool, MachineOpError> {
    for dir in search_path.ancestors() {
        let git = dir.join(".git");
        match filesystem_answer_ms(tokio::fs::try_exists(&git), &git, signal, deadline_ms).await {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error)
                if error.is_filesystem_not_answering() || error.code == OpErrorCode::Aborted =>
            {
                return Err(error);
            }
            Err(_) => {}
        }
    }
    Ok(false)
}

/// A pattern with a separator, to be matched against whole paths: a relative one matches at any depth.
fn full_path_glob(pattern: &str) -> String {
    if pattern.starts_with('/') || pattern.starts_with("**/") || pattern == "**" {
        pattern.to_owned()
    } else {
        format!("**/{pattern}")
    }
}

/// The arguments that have fd match `pattern`, which holds a separator, against whole Windows paths. As a regular
/// expression, because fd's globs differ by release there: up to 10.5.0 they are matched against the `\` path as it is,
/// so that `/` never matches and `*` runs over directories, and from 10.5.1 on against the path rewritten with `/`.
pub fn windows_path_args(pattern: &str) -> Result<Vec<String>, MachineOpError> {
    let normalized = pattern.replace('\\', "/");
    let pattern = normalized.as_str();
    let case = if pattern.chars().any(char::is_uppercase) {
        "--case-sensitive"
    } else {
        "--ignore-case"
    };
    Ok(vec![
        "--regex".to_owned(),
        case.to_owned(),
        "--full-path".to_owned(),
        "--".to_owned(),
        glob_regex(&full_path_glob(pattern), r"/\\")?
            .as_str()
            .to_owned(),
    ])
}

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
    glob_regex(glob, "/")
}

/// [`glob_to_regex`] over paths separated by any of `separators`, written as inside a character class.
pub fn glob_regex(glob: &str, separators: &str) -> Result<Regex, MachineOpError> {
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
                    source.push_str(&if slash_follows {
                        format!("(?:.*[{separators}])?")
                    } else {
                        ".*".to_owned()
                    });
                    index += if slash_follows { 2 } else { 1 };
                } else {
                    source.push_str(&format!("[^{separators}]*"));
                }
            }
            '?' => source.push_str(&format!("[^{separators}]")),
            '/' => source.push_str(&format!("[{separators}]")),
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

/// The test an entry's path must pass to match `pattern`, by the rules fd applies to it: the name alone for a pattern
/// without a separator, else the whole path, and ignoring case unless the pattern holds an upper-case letter. A
/// pattern starting with `./` matches from `search_path` down only.
fn entry_matcher(
    pattern: &str,
    search_path: &Path,
) -> Result<impl Fn(&Path) -> bool + Send + 'static, MachineOpError> {
    #[cfg(windows)]
    let normalized = pattern.replace('\\', "/");
    #[cfg(windows)]
    let pattern = normalized.as_str();
    let anchored = pattern.strip_prefix("./");
    let by_name = !pattern.contains('/');
    let glob = match anchored {
        Some(rest) => rest.to_owned(),
        None if by_name => pattern.to_owned(),
        None => full_path_glob(pattern),
    };
    let regex = RegexBuilder::new(glob_to_regex(&glob)?.as_str())
        .case_insensitive(!pattern.chars().any(char::is_uppercase))
        .build()
        .map_err(|err| {
            MachineOpError::new(
                OpErrorCode::InvalidPattern,
                format!("invalid glob pattern '{pattern}': {err}"),
            )
        })?;
    let base = anchored.map(|_| search_path.to_path_buf());
    Ok(move |path: &Path| {
        let candidate = if by_name {
            path.file_name().map_or(path, Path::new)
        } else {
            base.as_ref()
                .and_then(|base| path.strip_prefix(base).ok())
                .unwrap_or(path)
        };
        regex.is_match(
            &candidate
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/"),
        )
    })
}

/// Walk `search_path` and collect entries matching `pattern`, under the same ignore rules as fd: hidden entries are
/// included, `.git` and what `.gitignore`/`.ignore` exclude are not, and links are not followed. A pattern without a
/// separator matches the entry name; one with a separator matches the whole path (relative to `search_path` when it
/// starts with `./`, otherwise as `full_path_glob` spells it). Never enters a privacy-protected folder below
/// `search_path` (senpi#7562) or an identity directory (senpi#7528), hides identity entries, and stops at `limit`
/// (default 1000) in walk order.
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
    let matches = entry_matcher(pattern, search_path)?;
    let mut out = Collector::new(effective_limit, order);
    let walk = identity_walk(search_path).await?;
    let snapshot = IdentitySnapshot::load_with_signal(Some(signal), deadline_ms).await?;
    filesystem_answer_ms(
        tokio::fs::metadata(search_path),
        search_path,
        Some(signal),
        deadline_ms,
    )
    .await?;
    if out.full() {
        return Ok(out.result());
    }
    let require_git = inside_git_repo(search_path, Some(signal), deadline_ms).await?;
    let (found, mut matched) = tokio::sync::mpsc::channel(WALK_AHEAD);
    let (root, protected) = (search_path.to_path_buf(), walk.dirs.clone());
    let progress = Arc::new(AtomicU64::new(0));
    let walker_progress = Arc::clone(&progress);
    // Dropping `matched`, at the limit or on abort, ends the walk at its next entry.
    let walker = tokio::task::spawn_blocking(move || {
        maho_grep::walk_entries_with_filter(
            &root,
            &protected,
            require_git,
            move |path| !guard.skips(path),
            |path, is_dir| {
                walker_progress.fetch_add(1, Ordering::Relaxed);
                if found.is_closed() {
                    return ControlFlow::Break(());
                }
                if !matches(path) {
                    return ControlFlow::Continue(());
                }
                let path = if is_dir {
                    path.join("")
                } else {
                    path.to_path_buf()
                };
                match found.blocking_send(path) {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(_) => ControlFlow::Break(()),
                }
            },
        )
    });
    let mut last_progress = 0u64;
    let mut last_progress_at = tokio::time::Instant::now();
    let poll = std::time::Duration::from_millis((deadline_ms / 4).max(1));
    let deadline = std::time::Duration::from_millis(deadline_ms);
    loop {
        let next = tokio::select! {
            biased;
            () = signal.cancelled() => return Err(MachineOpError::aborted()),
            next = matched.recv() => next,
            () = tokio::time::sleep(poll) => {
                let current = progress.load(Ordering::Relaxed);
                if current != last_progress {
                    last_progress = current;
                    last_progress_at = tokio::time::Instant::now();
                } else if last_progress_at.elapsed() >= deadline {
                    return Err(MachineOpError::from(
                        crate::files::filesystem_answer::FilesystemNotAnsweringError {
                            path: search_path.to_path_buf(),
                            deadline_ms,
                        },
                    ));
                }
                continue;
            }
        };
        let Some(path) = next else {
            walker
                .await
                .unwrap_or_else(|join_error| Err(std::io::Error::other(join_error)))
                .map_err(MachineOpError::from)?;
            break;
        };
        if hides_entry(
            &walk,
            &snapshot,
            search_path,
            &path,
            Some(signal),
            deadline_ms,
        )
        .await?
        {
            continue;
        }
        out.add(path);
        if out.full() {
            break;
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

    #[test]
    fn windows_separator_patterns_match_backslash_paths() {
        let regex = glob_regex("src/*.rs", r"/\\").expect("valid separator glob");
        assert!(regex.is_match("src\\a.rs"));
        assert!(regex.is_match("src/a.rs"));
        assert!(!regex.is_match("src\\deep\\a.rs"));
        let args = windows_path_args("src/*.rs").expect("windows fd arguments");
        assert_eq!(
            args,
            vec![
                "--regex",
                "--ignore-case",
                "--full-path",
                "--",
                r"^(?:.*[/\\])?src[/\\][^/\\]*\.rs$"
            ]
        );
        let full = Regex::new(&args[4]).expect("compiled regex");
        assert!(full.is_match("C:\\work\\src\\a.rs"));
    }

    #[tokio::test]
    async fn the_walker_matches_basenames_without_a_slash_and_paths_with_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "node_modules/\n").unwrap();
        std::fs::write(dir.path().join("a.rs"), "a").unwrap();
        std::fs::write(dir.path().join(".hidden.rs"), "h").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "b").unwrap();
        std::fs::write(dir.path().join("src/deep/c.rs"), "c").unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/d.rs"), "d").unwrap();
        std::fs::write(dir.path().join(".git/ignored.rs"), "g").unwrap();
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
                dir.path().join(".hidden.rs"),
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

    #[tokio::test]
    async fn the_walker_honors_ignore_files_anchors_and_smart_case_outside_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["src", "nested/src"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        std::fs::write(dir.path().join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(dir.path().join(".ignore"), "skipped.rs\n").unwrap();
        std::fs::write(dir.path().join("ignored.rs"), "").unwrap();
        std::fs::write(dir.path().join("skipped.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/top.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/UPPER.RS"), "").unwrap();
        std::fs::write(dir.path().join("nested/src/deep.rs"), "").unwrap();
        let signal = CancellationToken::new();
        let sorted = |mut paths: Vec<std::path::PathBuf>| {
            paths.sort();
            paths
        };

        let by_name = local_glob("*.rs", dir.path(), None, &signal).await.unwrap();
        assert_eq!(
            sorted(by_name.entries.into_iter().map(|e| e.path).collect()),
            vec![
                dir.path().join("nested/src/deep.rs"),
                dir.path().join("src/UPPER.RS"),
                dir.path().join("src/top.rs"),
            ]
        );

        let unanchored = local_glob("src/*.rs", dir.path(), None, &signal)
            .await
            .unwrap();
        assert_eq!(
            sorted(unanchored.entries.into_iter().map(|e| e.path).collect()),
            vec![
                dir.path().join("nested/src/deep.rs"),
                dir.path().join("src/UPPER.RS"),
                dir.path().join("src/top.rs"),
            ]
        );

        let anchored = local_glob("./src/*.rs", dir.path(), None, &signal)
            .await
            .unwrap();
        assert_eq!(
            sorted(anchored.entries.into_iter().map(|e| e.path).collect()),
            vec![
                dir.path().join("src/UPPER.RS"),
                dir.path().join("src/top.rs"),
            ]
        );

        let upper = local_glob("*.RS", dir.path(), None, &signal).await.unwrap();
        assert_eq!(
            sorted(upper.entries.into_iter().map(|e| e.path).collect()),
            vec![dir.path().join("src/UPPER.RS")]
        );
    }
}
