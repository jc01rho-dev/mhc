//! Port of `permission-system/walk-entry-policy.ts` (senpi#7687).
//!
//! Deny rules reach every entry a search or listing walks, not only the root it was called with: a
//! grep, find, glob or ls rooted above a denied path leaves out each denied file and directory, so it
//! is not listed and no line of it is returned. An entry is judged by the same decision a direct call
//! on it gets, under every spelling that decision would see: as walked, as resolved through symlinks,
//! relative to the working directory, and by its canonical identity (the volume's case folding and the
//! file the entry leads to), so a rule written for another spelling of the same directory still holds.
//! Until the service is attached nothing can be cleared, so every entry is left out.
//!
//! DIVERGENCE: the native grep engine is vendored unchanged, so grep applies the judgement to the
//! files and rows the engine returns (an excluded directory still takes everything below it) instead
//! of inside the engine's own walk; find filters fd's output the same way. The excluded files are
//! read by the engine but nothing from them reaches the result.
//! DIVERGENCE: senpi's identity recovers the on-disk case of every component; here a case-folding
//! volume is compared case-folded on both sides, which names the same entries without a directory
//! listing per component per walked entry.

use crate::{
    external_pattern::lstat_identity,
    path_identity::{CanonicalPath, RuleIdentities},
    service::PermissionService,
    types::Action,
};
use maho_ext_api::{FilesystemPolicy, FilesystemPolicyDecision, WalkEntryCheck, WalkPruneCheck};
use std::{
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// TS `WalkEntryPolicySource`: runs `judge` against the attached service and the session's working
/// directory, or answers `None` while no service is attached.
pub type WalkEntrySource = Arc<
    dyn Fn(&mut dyn FnMut(&PermissionService, Option<&Path>) -> bool) -> Option<bool> + Send + Sync,
>;

/// Where the path rules of the current walk lead. Many entries are judged against the same rules, so a rule's folder is
/// looked up once per walk, and again in the next one, since a link on it may lead elsewhere by then.
pub type WalkRules = Mutex<Option<RuleIdentities>>;

fn lock_rules(rules: &WalkRules) -> MutexGuard<'_, Option<RuleIdentities>> {
    rules.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The entry's canonical identity: its resolved path, and whether its volume folds case (so a rule
/// spelled in another case than the entry on disk names the same entry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalIdentity {
    pub path: String,
    pub folds_case: bool,
}

/// TS `createWalkEntryPolicy`: `prunes_below` answers whether any rule could deny the walk's
/// permissions, `excludes_entry` whether the entry's decision is a deny; both fail closed (`true`)
/// while no service is attached.
pub fn create_walk_entry_policy(source: WalkEntrySource) -> FilesystemPolicy {
    let prune_source = Arc::clone(&source);
    let rules = Arc::new(WalkRules::default());
    let previous_rules = Arc::clone(&rules);
    let prunes_below: WalkPruneCheck = Arc::new(move |_root: &Path, tool: &str| {
        // Every walk begins with this question.
        *lock_rules(&previous_rules) = None;
        prune_source(
            &mut |service: &PermissionService, _cwd: Option<&Path>| -> bool {
                service.has_deny_rule(walk_permissions(tool))
            },
        )
        .unwrap_or(true)
    });
    let excludes_entry: WalkEntryCheck = Arc::new(move |walked: &Path, tool: &str| {
        source(
            &mut |service: &PermissionService, cwd: Option<&Path>| -> bool {
                excludes(service, walked, cwd, tool, &rules)
            },
        )
        .unwrap_or(true)
    });
    FilesystemPolicy {
        check: Arc::new(|_| Box::pin(async { Ok(FilesystemPolicyDecision::Allow) })),
        denied_roots: None,
        prunes_below: Some(prunes_below),
        excludes_entry: Some(excludes_entry),
    }
}

/// Whether `walked` is left out: its decision under any of the walk's permissions is a deny.
///
/// senpi#7574 (ledger row 159): the path probe runs on the identity worker, so no synchronous filesystem
/// call for a path a tool call supplied touches the thread the host decides on. A probe the worker could not
/// answer (it never started, or the path's identity is unknown) fails closed, so a link into a denied
/// directory is refused instead of matching by spelling (senpi#7796). A merely missing path stays judged by
/// its name, which keeps row 153's boundary.
pub fn excludes(
    service: &PermissionService,
    walked: &Path,
    cwd: Option<&Path>,
    tool: &str,
    rules: &WalkRules,
) -> bool {
    let Some(facts) = crate::path_facts::path_facts(walked) else {
        return true;
    };
    if facts.unresolved {
        return true;
    }
    let spellings = walk_entry_spellings(walked, facts.canonical.as_deref(), cwd);
    let canonical = facts
        .canonical
        .as_deref()
        .map(|resolved| CanonicalIdentity {
            path: resolved.to_string_lossy().into_owned(),
            folds_case: facts.folds_case,
        });
    // The file a direct call on the entry opens. A link to a missing file is followed by name.
    let target = match facts.canonical.as_deref() {
        Some(resolved) => CanonicalPath::of_resolved(resolved, facts.folds_case),
        None => match crate::path_facts::canonical_path(walked) {
            Ok(target) => target,
            Err(_) => return true,
        },
    };
    let mut rules = lock_rules(rules);
    if let Some(cwd) = cwd
        && rules.is_none()
    {
        let home = maho_core::config::home_dir_path();
        *rules = Some(RuleIdentities::new(cwd, &home));
    }
    let opened = rules.as_ref().map(|rules| (rules, &target));
    walk_permissions(tool).iter().any(|permission| {
        service.decide_walked(permission, &spellings, canonical.as_ref(), opened) == Action::Deny
    })
}

/// The permissions a walked entry is judged under: grep reads what it walks, the listing tools only
/// name it.
pub fn walk_permissions(tool: &str) -> &'static [&'static str] {
    if tool == "grep" {
        &["grep", "read"]
    } else {
        &["list"]
    }
}

/// The entry as walked, as `resolved` through symlinks (the walked spelling when it could not be
/// resolved), and each of those relative to `cwd` (`.` for the working directory itself), in that
/// order without repeats.
pub fn walk_entry_spellings(
    walked: &Path,
    resolved: Option<&Path>,
    cwd: Option<&Path>,
) -> Vec<String> {
    let resolved = resolved.unwrap_or(walked);
    let mut spellings: Vec<String> = Vec::new();
    let mut add = |spelling: String| {
        if !spellings.contains(&spelling) {
            spellings.push(spelling);
        }
    };
    add(walked.to_string_lossy().into_owned());
    add(resolved.to_string_lossy().into_owned());
    if let Some(cwd) = cwd {
        for path in [walked, resolved] {
            add(relative(cwd, path));
        }
    }
    spellings
}

/// Node `path.relative(from, to) || "."` for absolute paths.
fn relative(from: &Path, to: &Path) -> String {
    let from: Vec<Component<'_>> = from.components().collect();
    let to: Vec<Component<'_>> = to.components().collect();
    let shared = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    let mut result = PathBuf::new();
    for _ in shared..from.len() {
        result.push("..");
    }
    for part in &to[shared..] {
        result.push(part.as_os_str());
    }
    let text = result.to_string_lossy().into_owned();
    if text.is_empty() {
        ".".to_owned()
    } else {
        text
    }
}

/// The canonical identity of an entry resolved through symlinks to `resolved`. Rather than recover
/// the on-disk case of every component (a directory listing per component per entry), a case-folding
/// volume is compared case-folded on both sides: any case of a rule names the same entry.
pub fn canonical_identity(resolved: &Path) -> CanonicalIdentity {
    CanonicalIdentity {
        path: resolved.to_string_lossy().into_owned(),
        folds_case: volume_folds_case(resolved),
    }
}

/// Whether the volume holding `path` opens a name under another case: the deepest component whose
/// case can change is looked up under the swapped case and compared by filesystem identity.
///
/// senpi#7574 (ledger row 159): both probes run on the path-identity worker, so deciding an entry's case
/// folding never blocks the host's thread on a mount.
fn volume_folds_case(path: &Path) -> bool {
    if cfg!(windows) {
        return true;
    }
    for ancestor in path.ancestors() {
        let (Some(parent), Some(name)) = (ancestor.parent(), ancestor.file_name()) else {
            continue;
        };
        let name = name.to_string_lossy();
        let lower = name.to_lowercase();
        let swapped = if lower == name {
            name.to_uppercase()
        } else {
            lower
        };
        if swapped == name {
            continue;
        }
        let (identity, other) = (
            lstat_identity(&ancestor.to_string_lossy()),
            lstat_identity(&parent.join(&swapped).to_string_lossy()),
        );
        if let Err(ref error) = identity
            && crate::path_facts::is_worker_unavailable(error)
        {
            return true;
        }
        if let Err(ref error) = other
            && crate::path_facts::is_worker_unavailable(error)
        {
            return true;
        }
        let (Ok(identity), Ok(other)) = (identity, other) else {
            return false;
        };
        return identity == other;
    }
    false
}

#[cfg(test)]
mod row153_tests {
    use super::*;
    use crate::events::PermissionEventEmitter;

    fn service_with(action: Action, pattern: &str) -> PermissionService {
        PermissionService::new(
            vec![crate::types::Rule {
                permission: "read".into(),
                pattern: pattern.into(),
                action,
                preset: false,
                narrow_only: false,
            }],
            vec![],
            PermissionEventEmitter::default(),
        )
    }

    /// Row 153: a path whose identity cannot be resolved (here ENOTDIR: a regular file used as a
    /// directory) fails closed - excluded even under an allow-all rule, instead of matching by spelling.
    /// Unix-only premise: Windows reports a path through a file as NotFound, which is the missing case.
    #[cfg(unix)]
    #[test]
    fn an_unresolvable_identity_fails_closed() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("afile");
        std::fs::write(&file, "x").expect("write");
        let impossible = file.join("child");
        let allow_all = service_with(Action::Allow, "*");
        assert!(
            excludes(
                &allow_all,
                &impossible,
                Some(dir.path()),
                "grep",
                &WalkRules::default()
            ),
            "unresolvable identity must fail closed"
        );
    }

    /// Row 153 boundary: a merely missing path (ENOENT) is judged by spelling, not blanket-denied.
    #[test]
    fn a_missing_path_is_judged_by_spelling() {
        let dir = tempfile::tempdir().expect("dir");
        let missing = dir.path().join("nope.txt");
        let deny = service_with(Action::Deny, &missing.to_string_lossy());
        assert!(excludes(
            &deny,
            &missing,
            Some(dir.path()),
            "grep",
            &WalkRules::default()
        ));
        let allow = service_with(Action::Allow, "*");
        assert!(
            !excludes(
                &allow,
                &missing,
                Some(dir.path()),
                "grep",
                &WalkRules::default()
            ),
            "a missing path under an allow rule is not excluded"
        );
    }
}

#[cfg(test)]
mod fail_closed_tests {
    use super::*;

    /// senpi#7796 (ledger row 153) review: an entry whose identity cannot be resolved is left out even when
    /// no rule would match its spelling, so a link into a denied directory is refused rather than walked.
    #[cfg(unix)]
    #[test]
    fn an_unresolvable_entry_is_excluded_before_any_rule_is_consulted() {
        let service = PermissionService::new(
            Vec::new(),
            Vec::new(),
            crate::events::PermissionEventEmitter::default(),
        );
        // A path under a directory that is not a directory: canonicalize fails with NotADirectory, which is
        // not NotFound, so the answer is a deny regardless of the rules. Windows reports NotFound instead,
        // which is the missing-path case, so this premise is Unix-only.
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("plain.txt");
        std::fs::write(&file, "x").expect("write");
        let through_a_file = file.join("child");
        assert!(
            excludes(
                &service,
                &through_a_file,
                None,
                "read",
                &WalkRules::default()
            ),
            "an identity that cannot be proven is excluded"
        );
    }
}
