//! Port of the core of `permission-system/path-identity.ts`, `identity-decision.ts` and `rule-identity-cache.ts`
//! (senpi#4391): a path rule also decides by the file a call opens, whatever spelling the call used.
//!
//! DIVERGENCE: the canonical forms are read on the `path_facts` worker, under its deadline, and kept for one decision.
//! Upstream's breaker, mount rewrite and RPC status are not ported. An allow rule that begins with a wildcard reads a
//! path below the working directory relative to it, so the directory's own name grants nothing.

use crate::{
    external_dir::{lexical_resolve, network_root},
    external_pattern::is_missing,
    parsers::PermissionRequest,
    path_facts::{
        PathProbe, canonical_path, is_worker_unavailable, longest_lookup, volume_folds_case_with,
    },
    types::{Action, Rule},
    wildcard,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    path::{Component, Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization;

/// The absolute paths a call opens, each with the request pattern it was written as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutedPaths {
    /// The folder relative rules are anchored at.
    pub cwd: PathBuf,
    /// The folder a remembered `~` stands for, as in the tools.
    pub home: PathBuf,
    pub opened: Vec<(String, PathBuf)>,
}

/// The one spelling every name of a file resolves to. Separators are `/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalPath {
    path: String,
    /// Two spellings that differ in case name one file on this volume.
    folds_case: bool,
}

impl CanonicalPath {
    /// The form of `resolved`, a path the system has already spelled out.
    pub(crate) fn of_resolved(resolved: &Path, folds_case: bool) -> Self {
        Self {
            path: comparable(resolved),
            folds_case,
        }
    }

    /// Both name one file, whether it exists yet or not.
    pub(crate) fn is_same_file(&self, other: &Self) -> bool {
        self.path == other.path
            || (self.folds_case && fold_case(&self.path) == fold_case(&other.path))
    }
}

/// What Windows opens for one written name: trailing dots and spaces are dropped, and `:stream` is a part of the file.
pub fn windows_file_name(name: &str) -> &str {
    let file = name
        .split(':')
        .next()
        .unwrap_or(name)
        .trim_end_matches(['.', ' ']);
    if file.is_empty() { name } else { file }
}

/// `path` with every name written the way the system opens it.
pub(crate) fn opened_names(path: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return path;
    }
    path.components()
        .map(|component| match component {
            Component::Normal(name) => {
                PathBuf::from(windows_file_name(&name.to_string_lossy()).to_owned())
            }
            other => PathBuf::from(other.as_os_str()),
        })
        .collect()
}

/// Lowercase per character, only where that is exactly one character (U+0130 stays).
pub(crate) fn fold_case(text: &str) -> String {
    text.chars()
        .map(|ch| {
            let mut lower = ch.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some(lower), None) => lower,
                _ => ch,
            }
        })
        .collect()
}

/// macOS stores and compares names in one Unicode form whatever form was typed.
fn normal_form(text: &str) -> String {
    if cfg!(target_os = "macos") {
        text.nfc().collect()
    } else {
        text.to_owned()
    }
}

fn comparable(path: &Path) -> String {
    let mut text = normal_form(&path.to_string_lossy());
    if cfg!(windows) {
        text = text.replace('\\', "/");
        // `canonicalize` answers `\\?\C:\x` or `\\?\UNC\server\share\x`.
        if let Some(share) = text.strip_prefix("//?/UNC/") {
            text = format!("//{share}");
        } else if let Some(local) = text.strip_prefix("//?/") {
            text = local.to_owned();
        }
    }
    text.truncate(text.trim_end_matches('/').len());
    text
}

/// The canonical form of the absolute path `opened`: links followed, a missing tail kept as written. Runs on the
/// path-identity worker, see [`crate::path_facts::canonical_path`].
pub(crate) fn canonical_path_with(
    probe: &dyn PathProbe,
    opened: &Path,
) -> io::Result<CanonicalPath> {
    let opened = opened_names(opened.to_path_buf());
    // A network root is judged by its text alone, never probed (senpi#6509).
    if network_root(&opened.to_string_lossy()) {
        return Ok(CanonicalPath {
            path: comparable(&opened),
            folds_case: true,
        });
    }
    // The walk also follows a dangling link; the system then spells the existing part (case, short names).
    let physical = probe.follow_links(&opened)?;
    let finish = |real: &Path, ancestor: &Path| -> io::Result<CanonicalPath> {
        let folds_case = volume_folds_case_with(probe, real);
        let tail = physical.strip_prefix(ancestor).map_err(io::Error::other)?;
        Ok(CanonicalPath {
            path: comparable(&real.join(tail)),
            folds_case,
        })
    };
    // The `realpath` of glibc goes name by name and takes any length; more than the start can resolve
    // only if that does, so the climb meets the start unless the full path itself answers (senpi#9642).
    let start = longest_lookup(&physical);
    let mut answered_at_start = None;
    let mut climbed = physical.as_path();
    if start != physical.as_path() {
        match probe.canonicalize(start) {
            Ok(real) => {
                climbed = start;
                if let Ok(full) = probe.canonicalize(&physical) {
                    return finish(&full, &physical);
                }
                answered_at_start = Some(real);
            }
            Err(error) if is_missing(&error) => {
                climbed = match start.parent() {
                    Some(parent) => parent,
                    None => return Err(io::Error::from(io::ErrorKind::NotFound)),
                };
            }
            Err(error) => return Err(error),
        }
    }
    loop {
        let answer = match answered_at_start.take() {
            Some(real) => Ok(real),
            None => probe.canonicalize(climbed),
        };
        match answer {
            Ok(real) => return finish(&real, climbed),
            Err(error) if is_missing(&error) => {}
            Err(error) => return Err(error),
        }
        match climbed.parent() {
            Some(parent) => climbed = parent,
            None => return Err(io::Error::from(io::ErrorKind::NotFound)),
        }
    }
}

/// Every file the requests of one call open, by its written path and its canonical form (`None` when it cannot be
/// resolved). Two readings differ when a link or folder on one of the paths was replaced in between.
pub fn opened_files(executed: &[ExecutedPaths]) -> BTreeMap<PathBuf, Option<CanonicalPath>> {
    let opened: BTreeSet<&PathBuf> = executed
        .iter()
        .flat_map(|executed| &executed.opened)
        .map(|(_, opened)| opened)
        .collect();
    opened
        .into_iter()
        .map(|opened| (opened.clone(), canonical_path(opened).ok()))
        .collect()
}

/// What the requests of one call open.
pub fn executed_of(requests: &[PermissionRequest]) -> Vec<ExecutedPaths> {
    requests
        .iter()
        .filter_map(|request| request.executed.clone())
        .collect()
}

/// What is left of `value` below `folder`: empty for the folder itself, else starting with `/`.
fn below<'a>(value: &'a str, folder: &str) -> Option<&'a str> {
    value
        .strip_prefix(folder)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The canonical form of a rule's folder, or `None` when it has none. A worker that did not answer is noted in
/// `unavailable`, since what the rule governs is then unknown.
fn known_form(folder: &Path, unavailable: &Cell<bool>) -> Option<String> {
    match canonical_path(folder) {
        Ok(form) => Some(form.path),
        Err(error) => {
            if is_worker_unavailable(&error) {
                unavailable.set(true);
            }
            None
        }
    }
}

/// A rule pattern as the canonical form of its literal folder and the glob below it.
#[derive(Clone, Debug)]
struct RuleForm {
    /// `None` when the pattern begins with a wildcard and names no folder.
    folder: Option<String>,
    glob: String,
}

/// `pattern` with a leading `~` read as the home directory. "Allow always" stores the argument as it was written, and
/// the tools, `apply_patch` included, open `~/x` in the home directory. `$HOME` is only text to all of them.
fn from_home(pattern: String, home: &Path) -> String {
    match pattern.strip_prefix('~') {
        Some("") => home.to_string_lossy().into_owned(),
        Some(rest) if rest.starts_with(std::path::is_separator) => {
            let home = home.to_string_lossy();
            format!("{}{rest}", home.trim_end_matches(std::path::is_separator))
        }
        _ => pattern,
    }
}

/// The form of one rule for a session working in `cwd`. Its folder goes through the same [`lexical_resolve`] as the paths
/// the tools open, so on Windows `/secret/*` and `\secret\*` name a folder on the drive of `cwd`.
fn rule_form(pattern: &str, cwd: &Path, home: &Path, unavailable: &Cell<bool>) -> RuleForm {
    let mut pattern = from_home(
        maho_tools::path_utils::native_shell_path(pattern).into_owned(),
        home,
    );
    if cfg!(windows) {
        pattern = pattern.replace('\\', "/");
    }
    let (literal, glob) = match pattern.find(['*', '?']) {
        None => (pattern.as_str(), String::new()),
        Some(0) if pattern.starts_with('*') => {
            return RuleForm {
                folder: None,
                glob: normal_form(&pattern),
            };
        }
        Some(wildcard) => match pattern[..wildcard].rfind('/') {
            Some(boundary) => (&pattern[..=boundary], normal_form(&pattern[boundary..])),
            None => ("", format!("/{}", normal_form(&pattern))),
        },
    };
    let folder = opened_names(lexical_resolve(cwd, Path::new(literal)));
    RuleForm {
        // A folder that cannot be resolved still governs the spelling it was written in.
        folder: Some(known_form(&folder, unavailable).unwrap_or_else(|| comparable(&folder))),
        glob,
    }
}

/// Whether `pattern` names some files and not all of them: a folder that is no root, or a part of the names.
pub(crate) fn names_some_files(pattern: &str, cwd: &Path) -> bool {
    if pattern.starts_with(['*', '?']) {
        return pattern.contains(char::is_alphanumeric);
    }
    // The canonical root is empty, or the bare drive on Windows.
    let home = maho_core::config::home_dir();
    let unavailable = Cell::new(false);
    rule_form(pattern, cwd, Path::new(&home), &unavailable)
        .folder
        .is_some_and(|folder| folder.contains('/'))
}

/// The path rules of one decision, or of one walk, by the files they name.
pub struct RuleIdentities {
    cwd: PathBuf,
    home: PathBuf,
    canonical_cwd: Option<String>,
    forms: RefCell<HashMap<String, RuleForm>>,
    unavailable: Cell<bool>,
}

impl RuleIdentities {
    pub fn new(cwd: &Path, home: &Path) -> Self {
        let unavailable = Cell::new(false);
        Self {
            cwd: cwd.to_owned(),
            home: home.to_owned(),
            canonical_cwd: known_form(cwd, &unavailable),
            forms: RefCell::default(),
            unavailable,
        }
    }

    /// The worker did not answer for a rule or the working directory, so [`Self::covers`] may have missed a rule.
    pub fn unavailable(&self) -> bool {
        self.unavailable.get()
    }

    /// Whether `rule` governs `target`. The volume of the target decides whether case matters.
    pub fn covers(&self, rule: &Rule, target: &CanonicalPath) -> bool {
        if rule.pattern == "*" {
            // The text match decides it.
            return false;
        }
        let form = self
            .forms
            .borrow_mut()
            .entry(rule.pattern.clone())
            .or_insert_with(|| rule_form(&rule.pattern, &self.cwd, &self.home, &self.unavailable))
            .clone();
        let fold = |text: &str| {
            if target.folds_case {
                fold_case(text)
            } else {
                text.to_owned()
            }
        };
        let (value, glob) = (fold(&target.path), fold(&form.glob));
        let Some(folder) = form.folder else {
            let relative = (rule.action == Action::Allow)
                .then_some(self.canonical_cwd.as_deref())
                .flatten()
                .and_then(|cwd| below(&value, &fold(cwd)))
                .map(|rest| rest.trim_start_matches('/'));
            return wildcard::matches(relative.unwrap_or(&value), &glob);
        };
        below(&value, &fold(&folder)).is_some_and(|rest| {
            if glob.is_empty() {
                rest.is_empty()
            } else {
                wildcard::matches(rest, &glob)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_name_is_read_without_its_ignored_ending() {
        for (written, opened) in [
            ("auth.json", "auth.json"),
            ("auth.json.", "auth.json"),
            ("auth.json . ", "auth.json"),
            ("auth.json::$DATA", "auth.json"),
            ("auth.json:other", "auth.json"),
            ("a b", "a b"),
            ("...", "..."),
        ] {
            assert_eq!(windows_file_name(written), opened, "{written:?}");
        }
    }

    /// Nothing is on the drive, so the folder of a rule is known by its written form alone.
    #[cfg(windows)]
    #[test]
    fn a_rule_without_a_drive_is_on_the_drive_of_the_session() {
        let rules = RuleIdentities::new(Path::new(r"Q:\project"), Path::new(r"C:\Users\u"));
        let target = |path: &str| CanonicalPath {
            path: path.into(),
            folds_case: true,
        };
        for pattern in ["/secret/*", r"\secret\*", "/secret/key"] {
            let rule = Rule {
                preset: false,
                narrow_only: false,
                permission: "read".into(),
                pattern: pattern.into(),
                action: Action::Deny,
            };
            assert!(rules.covers(&rule, &target("Q:/secret/key")), "{pattern}");
            assert!(!rules.covers(&rule, &target("C:/secret/key")), "{pattern}");
        }
    }

    /// A path longer than a system call takes is asked from its longest start, and the full path is
    /// tried only when that start resolves (senpi#9642).
    #[test]
    fn a_path_over_the_limit_is_asked_from_its_longest_start() {
        struct StartOnly {
            start: PathBuf,
            calls: std::sync::Mutex<Vec<PathBuf>>,
        }
        impl PathProbe for StartOnly {
            fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
                self.calls.lock().expect("calls").push(path.to_path_buf());
                if path == self.start {
                    Ok(path.to_path_buf())
                } else {
                    Err(io::Error::new(io::ErrorKind::NotFound, "start only"))
                }
            }
            fn stat(&self, _: &Path) -> io::Result<crate::path_facts::Identity> {
                Err(io::Error::new(io::ErrorKind::NotFound, "start only"))
            }
            fn lstat(&self, _: &Path) -> io::Result<crate::path_facts::Identity> {
                Err(io::Error::new(io::ErrorKind::NotFound, "start only"))
            }
            fn entries(&self, _: &Path) -> io::Result<Vec<String>> {
                Err(io::Error::new(io::ErrorKind::NotFound, "start only"))
            }
            fn exists(&self, _: &Path) -> io::Result<bool> {
                Err(io::Error::new(io::ErrorKind::NotFound, "start only"))
            }
            fn is_file(&self, _: &Path) -> io::Result<bool> {
                Err(io::Error::new(io::ErrorKind::NotFound, "start only"))
            }
            fn is_symlink(&self, _: &Path) -> io::Result<bool> {
                Err(io::Error::new(io::ErrorKind::NotFound, "start only"))
            }
            fn kind(&self, _: &Path) -> io::Result<crate::path_facts::TargetKind> {
                Err(io::Error::new(io::ErrorKind::NotFound, "start only"))
            }
            fn follow_links(&self, path: &Path) -> io::Result<PathBuf> {
                Ok(path.to_path_buf())
            }
        }
        let long: PathBuf = format!("/senpi-no-such-folder{}", "/name".repeat(8000)).into();
        let start = longest_lookup(&long).to_path_buf();
        assert_ne!(start, long, "the text is over the limit on every platform");
        let probe = StartOnly {
            start: start.clone(),
            calls: std::sync::Mutex::new(Vec::new()),
        };
        let canonical = canonical_path_with(&probe, &long).expect("the start answers");
        // The start resolves, so its real path is spelled out and the tail below it joins back on.
        assert_eq!(canonical.path, comparable(&long));
        let calls = probe.calls.lock().expect("calls");
        assert_eq!(calls.first().map(PathBuf::as_path), Some(start.as_path()));
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.as_path() != start.as_path())
                .count(),
            1,
            "the full path is asked once"
        );
    }
    #[test]
    fn case_folds_one_character_at_a_time() {
        assert_eq!(fold_case("Secret/\u{c9}T\u{c9}"), "secret/\u{e9}t\u{e9}");
        assert_eq!(fold_case("\u{130}"), "\u{130}");
    }
}
