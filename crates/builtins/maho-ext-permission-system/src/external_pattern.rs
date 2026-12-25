//! Port of `permission-system/external-pattern.ts` (senpi v2026.10.27-2, senpi#4351).
//!
//! `external_directory` rules also match by filesystem identity: the rule's literal prefix and the
//! value's ancestors are compared by device/inode, so a symlinked or case-variant spelling of a
//! ruled directory is still governed by that rule. Identity uses `stat`/`lstat` only, never open(2).
//! Windows answers it with the volume serial number and the file index.

use crate::wildcard;
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::HashMap,
    io,
    path::{MAIN_SEPARATOR, MAIN_SEPARATOR_STR, Path},
};

/// The identity type the worker answers with (`dev:ino`): one definition for every caller.
pub(crate) type Identity = crate::path_facts::Identity;

/// `stat` identity (follows links), like `statSync(path, { bigint: true })`.
///
/// senpi#7574 (ledger row 159): the probe runs on the path-identity worker, never on the caller's thread,
/// so a decision over a path a tool call supplied cannot block the host's event loop on a slow mount.
pub(crate) fn stat_identity(path: &str) -> io::Result<Identity> {
    crate::path_facts::stat_identity(path)
}

/// `lstat` identity (does not follow a final link), probed on the path-identity worker.
pub(crate) fn lstat_identity(path: &str) -> io::Result<Identity> {
    crate::path_facts::lstat_identity(path)
}

/// `value` against a path rule by its text. Windows reads `/` and `\` as the same separator, and rules and stored
/// approvals mix them (`C:\dir/*`).
pub fn matches_path_text(value: &str, pattern: &str, windows: bool) -> bool {
    if windows {
        wildcard::matches(&value.replace('\\', "/"), &pattern.replace('\\', "/"))
    } else {
        wildcard::matches(value, pattern)
    }
}

/// `path` with this system's separator; on Windows a rooted path without a drive gets the session's.
pub(crate) fn native_path(path: &str) -> Cow<'_, str> {
    if !cfg!(windows) {
        return Cow::Borrowed(path);
    }
    let text = path.replace('/', MAIN_SEPARATOR_STR);
    let native = Path::new(&text);
    if native.has_root()
        && !native.is_absolute()
        && let Ok(cwd) = crate::path_facts::session_cwd()
    {
        return Cow::Owned(cwd.join(native).to_string_lossy().into_owned());
    }
    Cow::Owned(text)
}

pub(crate) fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

pub(crate) fn is_absolute(value: &str) -> bool {
    Path::new(value).is_absolute()
}

/// `path.parse(value).root`.
pub(crate) fn root_of(value: &str) -> String {
    let path = Path::new(value);
    let mut root = String::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => {
                root.push_str(&prefix.as_os_str().to_string_lossy())
            }
            std::path::Component::RootDir => root.push(MAIN_SEPARATOR),
            _ => break,
        }
    }
    root
}

pub(crate) fn join_sep(parent: &str, child: &str) -> String {
    if parent.ends_with(MAIN_SEPARATOR) {
        format!("{parent}{child}")
    } else {
        format!("{parent}{MAIN_SEPARATOR}{child}")
    }
}

/// `path.dirname`: the root is its own parent.
pub(crate) fn dirname(value: &str) -> String {
    Path::new(value).parent().map_or_else(
        || value.to_owned(),
        |parent| parent.to_string_lossy().into_owned(),
    )
}

/// `path.basename`.
pub(crate) fn basename(value: &str) -> String {
    Path::new(value)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn list_directory(directory: &str) -> io::Result<Vec<String>> {
    // senpi#7574 (ledger row 159): a directory listing is another path probe, so it runs on the worker too.
    crate::path_facts::list_directory(directory)
}

fn swap_case(name: &str) -> String {
    let mut swapped = String::with_capacity(name.len());
    for ch in name.chars() {
        let upper: String = ch.to_uppercase().collect();
        if upper == ch.to_string() {
            swapped.extend(ch.to_lowercase());
        } else {
            swapped.push_str(&upper);
        }
    }
    swapped
}

fn may_have_other_case(
    parent: &str,
    part: &str,
    identity: Identity,
    worker_unavailable: &mut bool,
) -> bool {
    let swapped = swap_case(part);
    if swapped == part {
        return false;
    }
    match lstat_identity(&join_sep(parent, &swapped)) {
        Ok(other) => other == identity,
        Err(error) => {
            if crate::path_facts::is_worker_unavailable(&error) {
                *worker_unavailable = true;
            }
            false
        }
    }
}

/// Recover on-disk case without replacing any lexical ancestor with its symlink target.
pub fn canonical_path_case(value: &str) -> String {
    canonical_path_case_with(value, &mut list_directory)
}

pub(crate) fn canonical_path_case_with(
    value: &str,
    list: &mut dyn FnMut(&str) -> io::Result<Vec<String>>,
) -> String {
    canonical_path_case_checked(value, list).0
}

/// Recover on-disk case and report whether the path-identity worker was unavailable, so callers
/// fail closed rather than trusting the uncanonicalized spelling.
pub(crate) fn canonical_path_case_checked(
    value: &str,
    list: &mut dyn FnMut(&str) -> io::Result<Vec<String>>,
) -> (String, bool) {
    if !is_absolute(value) {
        return (value.to_owned(), false);
    }
    let root = root_of(value);
    let mut parts: Vec<String> = value[root.len()..]
        .split(MAIN_SEPARATOR)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    let mut parent = root;
    let mut worker_unavailable = false;
    for index in 0..parts.len() {
        let attempt = (|| -> io::Result<()> {
            let identity = lstat_identity(&join_sep(&parent, &parts[index]))?;
            let entries =
                if may_have_other_case(&parent, &parts[index], identity, &mut worker_unavailable) {
                    list(&parent)?
                } else {
                    vec![parts[index].clone()]
                };
            if !entries.contains(&parts[index]) {
                let mut spelling = None;
                for entry in &entries {
                    if entry.to_lowercase() != parts[index].to_lowercase() {
                        continue;
                    }
                    if lstat_identity(&join_sep(&parent, entry))? == identity {
                        spelling = Some(entry.clone());
                        break;
                    }
                }
                if let Some(spelling) = spelling {
                    parts[index] = spelling;
                }
            }
            Ok(())
        })();
        if let Err(error) = attempt {
            if crate::path_facts::is_worker_unavailable(&error) {
                worker_unavailable = true;
            }
            // Missing or unreadable components have no proven alternative spelling.
            return (
                join_sep(&parent, &parts[index..].join(MAIN_SEPARATOR_STR)),
                worker_unavailable,
            );
        }
        parent = join_sep(&parent, &parts[index]);
    }
    (parent, worker_unavailable)
}

/// Case aliases must name the same component, not merely symlinks to the same destination.
pub fn same_lexical_path(left: &str, right: &str) -> bool {
    let mut worker_unavailable = false;
    same_lexical_path_checked(left, right, &mut worker_unavailable)
}

pub(crate) fn same_lexical_path_checked(
    left: &str,
    right: &str,
    worker_unavailable: &mut bool,
) -> bool {
    if left == right {
        return true;
    }
    if left.to_lowercase() != right.to_lowercase() {
        return false;
    }
    let (left_root, right_root) = (root_of(left), root_of(right));
    let left_parts: Vec<&str> = left[left_root.len()..].split(MAIN_SEPARATOR).collect();
    let right_parts: Vec<&str> = right[right_root.len()..].split(MAIN_SEPARATOR).collect();
    for index in 0..left_parts.len() {
        if left_parts.get(index) == right_parts.get(index) {
            continue;
        }
        let Some(right_prefix) = right_parts.get(..=index) else {
            return false;
        };
        let a = lstat_identity(&format!(
            "{left_root}{}",
            left_parts[..=index].join(MAIN_SEPARATOR_STR)
        ));
        let b = lstat_identity(&format!(
            "{right_root}{}",
            right_prefix.join(MAIN_SEPARATOR_STR)
        ));
        if let Err(ref error) = a
            && crate::path_facts::is_worker_unavailable(error)
        {
            *worker_unavailable = true;
        }
        if let Err(ref error) = b
            && crate::path_facts::is_worker_unavailable(error)
        {
            *worker_unavailable = true;
        }
        match (a, b) {
            (Ok(a), Ok(b)) if a == b => {}
            _ => return false,
        }
    }
    true
}

/// A matcher that keeps filesystem observations within one evaluation, never across decisions.
pub struct ExternalPathMatcher<'a> {
    preserve_ancestry: bool,
    canonical_case: Option<&'a dyn Fn(&str) -> String>,
    resolved: RefCell<HashMap<String, String>>,
    identities: RefCell<HashMap<String, Result<Identity, io::ErrorKind>>>,
    worker_unavailable: Cell<bool>,
}

pub fn create_external_path_matcher<'a>(
    preserve_ancestry: bool,
    canonical_case: Option<&'a dyn Fn(&str) -> String>,
) -> ExternalPathMatcher<'a> {
    ExternalPathMatcher {
        preserve_ancestry,
        canonical_case,
        resolved: RefCell::default(),
        identities: RefCell::default(),
        worker_unavailable: Cell::new(false),
    }
}

impl ExternalPathMatcher<'_> {
    pub(crate) fn worker_unavailable(&self) -> bool {
        self.worker_unavailable.get()
    }

    #[cfg(test)]
    pub(crate) fn mark_worker_unavailable(&self) {
        self.worker_unavailable.set(true);
    }

    fn realpath(&self, value: &str) -> String {
        if let Some(result) = self.resolved.borrow().get(value) {
            return result.clone();
        }
        let result = if self.preserve_ancestry {
            match self.canonical_case {
                Some(canonical) => canonical(value),
                None => {
                    let (path, unavailable) =
                        canonical_path_case_checked(value, &mut list_directory);
                    if unavailable {
                        self.worker_unavailable.set(true);
                    }
                    path
                }
            }
        } else {
            crate::external_dir::resolve_without_open(Path::new(value))
                .to_string_lossy()
                .into_owned()
        };
        self.resolved
            .borrow_mut()
            .insert(value.to_owned(), result.clone());
        result
    }

    fn stat(&self, value: &str) -> Result<Identity, io::ErrorKind> {
        if let Some(result) = self.identities.borrow().get(value) {
            return *result;
        }
        let result = stat_identity(value).map_err(|error| {
            if crate::path_facts::is_worker_unavailable(&error) {
                self.worker_unavailable.set(true);
            }
            if is_missing(&error) {
                io::ErrorKind::NotFound
            } else {
                error.kind()
            }
        });
        self.identities
            .borrow_mut()
            .insert(value.to_owned(), result);
        result
    }

    fn same_lexical(&self, left: &str, right: &str) -> bool {
        let mut unavailable = false;
        let same = same_lexical_path_checked(left, right, &mut unavailable);
        if unavailable {
            self.worker_unavailable.set(true);
        }
        same
    }

    /// Match the literal prefix and glob components by filesystem identity. This also covers
    /// remembered scopes and missing descendants. Lexical matching keeps ancestry and
    /// canonicalizes case through directory entries; resolved matching follows literal prefixes.
    pub fn matches(&self, value: &str, pattern: &str) -> bool {
        // The tools open `/tmp/x` and `/c/x` as native Windows paths, so a rule in that spelling names the same place.
        let shell = maho_tools::path_utils::native_shell_path(pattern);
        let (value, native) = (native_path(value), native_path(&shell));
        if matches_path_text(&value, &native, cfg!(windows)) {
            return true;
        }
        let (value, pattern): (&str, &str) = (&value, &native);
        if !is_absolute(value) || !is_absolute(pattern) {
            return false;
        }
        // A network root is judged by its text alone; its identity is never probed (senpi#6509).
        if crate::external_dir::network_root(value) || crate::external_dir::network_root(pattern) {
            return false;
        }
        let wildcard = pattern.find(['*', '?']);
        let (mut prefix, mut suffix): (String, Vec<String>) = match wildcard {
            None => (pattern.to_owned(), Vec::new()),
            Some(wildcard) => {
                let head = &pattern[..wildcard];
                let boundary = head
                    .rfind('/')
                    .into_iter()
                    .chain(head.rfind(MAIN_SEPARATOR))
                    .max()
                    .unwrap_or(0);
                (
                    pattern[..=boundary].to_owned(),
                    vec![pattern[boundary + 1..].to_owned()],
                )
            }
        };
        prefix = self.realpath(&prefix);
        let identity = loop {
            match self.stat(&prefix) {
                Ok(identity) => break identity,
                Err(io::ErrorKind::NotFound) => {
                    let parent = dirname(&prefix);
                    if parent == prefix {
                        return false;
                    }
                    suffix.insert(0, basename(&prefix));
                    prefix = parent;
                }
                Err(_) => return false,
            }
        };
        let mut ancestor = self.realpath(value);
        let mut tail: Vec<String> = Vec::new();
        loop {
            match self.stat(&ancestor) {
                Ok(candidate)
                    if candidate == identity
                        && (!self.preserve_ancestry || self.same_lexical(&ancestor, &prefix)) =>
                {
                    if tail.is_empty() && !suffix.is_empty() {
                        return false;
                    }
                    let suffix = suffix.join("/").replace(MAIN_SEPARATOR, "/");
                    return matches_suffix(&ancestor, &tail, &suffix, &self.worker_unavailable);
                }
                Ok(_) | Err(io::ErrorKind::NotFound) => {}
                Err(_) => return false,
            }
            let parent = dirname(&ancestor);
            if parent == ancestor {
                return false;
            }
            tail.insert(0, basename(&ancestor));
            ancestor = parent;
        }
    }
}

fn matches_component(
    parent: &str,
    value: &str,
    pattern: &str,
    worker_unavailable: &Cell<bool>,
) -> bool {
    if wildcard::matches(value, pattern) {
        return true;
    }
    if !wildcard::matches(&value.to_lowercase(), &pattern.to_lowercase()) {
        return false;
    }
    // Instantiate the rule's literal spelling, retaining what each wildcard consumed. Case-
    // insensitive text matching only proposes an alias: lexical entry identity must prove it.
    let value_chars: Vec<char> = value.chars().collect();
    let pattern_chars: Vec<char> = pattern.chars().collect();
    let mut spelling = value_chars.clone();
    let (mut value_index, mut pattern_index) = (0, 0);
    let mut star: Option<usize> = None;
    let mut consumed = 0;
    let lower = |ch: char| ch.to_lowercase().collect::<String>();
    while value_index < value_chars.len() {
        let token = pattern_chars.get(pattern_index).copied();
        if token == Some('*') {
            star = Some(pattern_index);
            pattern_index += 1;
            consumed = value_index;
        } else if let Some(token) =
            token.filter(|token| *token == '?' || lower(*token) == lower(value_chars[value_index]))
        {
            spelling[value_index] = if token == '?' {
                value_chars[value_index]
            } else {
                token
            };
            value_index += 1;
            pattern_index += 1;
        } else if let Some(star) = star {
            // Backtracking into * discards the literal casing from its previous attempt.
            spelling[consumed..value_index].copy_from_slice(&value_chars[consumed..value_index]);
            consumed += 1;
            value_index = consumed;
            pattern_index = star + 1;
        } else {
            return false;
        }
    }
    while pattern_chars.get(pattern_index) == Some(&'*') {
        pattern_index += 1;
    }
    if pattern_index != pattern_chars.len() {
        return false;
    }
    let spelling: String = spelling.into_iter().collect();
    let mut unavailable = false;
    let same = same_lexical_path_checked(
        &join_sep(parent, value),
        &join_sep(parent, &spelling),
        &mut unavailable,
    );
    if unavailable {
        worker_unavailable.set(true);
    }
    same
}

fn matches_suffix(
    parent: &str,
    parts: &[String],
    pattern: &str,
    worker_unavailable: &Cell<bool>,
) -> bool {
    if wildcard::matches(&parts.join("/"), pattern) {
        return true;
    }
    let pattern_chars: Vec<char> = pattern.chars().collect();
    let slice = |start: usize, end: usize| pattern_chars[start..end].iter().collect::<String>();
    let mut parent = parent.to_owned();
    let mut positions = std::collections::BTreeSet::from([0usize]);
    for (index, value) in parts.iter().enumerate() {
        let mut next = std::collections::BTreeSet::new();
        for &start in &positions {
            if index == parts.len() - 1 {
                if matches_component(
                    &parent,
                    value,
                    &slice(start, pattern_chars.len()),
                    worker_unavailable,
                ) {
                    return true;
                }
                continue;
            }
            // Wildcard matching lets both * and ? consume '/'. Keep every possible pattern
            // position at a component boundary, rather than choosing one greedy match whose case
            // spelling could fail on a different volume.
            for (end, &token) in pattern_chars.iter().enumerate().skip(start) {
                if token != '*' && token != '?' && token != '/' {
                    continue;
                }
                let component = slice(start, if token == '*' { end + 1 } else { end });
                if matches_component(&parent, value, &component, worker_unavailable) {
                    next.insert(if token == '*' { end } else { end + 1 });
                }
                if token == '/' {
                    break;
                }
            }
        }
        if next.is_empty() {
            return false;
        }
        positions = next;
        parent = join_sep(&parent, value);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_dir::to_parent_directory_pattern_from;

    #[test]
    fn swap_case_inverts_letters_and_preserves_caseless_names() {
        assert_eq!(swap_case("Work"), "wORK");
        assert_eq!(swap_case("123_-"), "123_-");
    }

    #[cfg(unix)]
    #[test]
    fn canonical_path_case_does_not_open_case_sensitive_ancestors() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nested = temp.path().join("Mount").join("Child");
        std::fs::create_dir_all(&nested).expect("create nested");
        let path_str = nested.to_string_lossy().into_owned();
        let swapped_mount = temp.path().join("mOUNT");
        let case_sensitive = !swapped_mount.exists();
        let mut opened = Vec::new();
        let resolved = canonical_path_case_with(&path_str, &mut |dir| {
            opened.push(dir.to_owned());
            Err(io::Error::other("EWEDGED"))
        });
        assert_eq!(resolved, path_str);
        if case_sensitive {
            assert!(opened.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_path_without_a_drive_is_on_the_drive_of_the_session() {
        for (cwd, expected) in [
            (r"D:\project", r"D:\secret\key"),
            (r"E:\", r"E:\secret\key"),
        ] {
            let native = crate::path_facts::decide_in(Some(Path::new(cwd)), || {
                native_path("/secret/key").into_owned()
            });
            assert_eq!(native, expected);
        }
    }

    #[test]
    fn a_windows_rule_matches_with_either_separator() {
        let target = r"C:\Users\x\secret\f";
        for rule in [
            r"C:\Users\x/secret/*",
            r"C:\Users\x\secret\*",
            "C:/Users/x/secret/*",
        ] {
            assert!(matches_path_text(target, rule, true), "{rule}");
        }
        assert!(!matches_path_text(target, r"C:\Users\x/other/*", true));
        // A backslash is an ordinary character of a name elsewhere.
        assert!(!matches_path_text(r"/a\b", "/a/*", false));
    }

    #[test]
    fn an_approved_windows_folder_covers_its_other_files() {
        let approved =
            to_parent_directory_pattern_from(r"C:\dir\one.txt", false, r"C:\dir\one.txt");
        assert!(matches_path_text(r"C:\dir\two.txt", &approved, true));
        assert!(!matches_path_text(r"C:\other\two.txt", &approved, true));
    }

    #[test]
    fn a_folder_has_one_identity_in_every_spelling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).expect("sub");
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let identity = |path: &Path| stat_identity(&text(path)).expect("identity");
        assert_eq!(identity(&sub), identity(&sub.join("..").join("sub")));
        assert_ne!(identity(&sub), identity(dir.path()));
    }
}
