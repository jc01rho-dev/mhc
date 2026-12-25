//! Port of `permission-system/external-spellings.ts` (senpi v2026.10.27-2, senpi#4351).

use crate::{
    external_pattern::{
        canonical_path_case_checked, is_absolute, join_sep, native_path, root_of,
        same_lexical_path_checked,
    },
    types::{Action, Rule},
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    io,
    path::{MAIN_SEPARATOR, MAIN_SEPARATOR_STR, Path},
};

/// One decision and the rules that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub action: Action,
    pub rules: Vec<Rule>,
}
impl Decision {
    pub(crate) fn ask() -> Self {
        Self {
            action: Action::Ask,
            rules: Vec::new(),
        }
    }
}

const MAX_SPELLINGS: usize = 16;
const MAX_HOPS: usize = 40;

fn absolute(value: &str) -> String {
    let value = native_path(value);
    if is_absolute(&value) {
        return value.into_owned();
    }
    let cwd = crate::path_facts::session_cwd()
        .map(|cwd| cwd.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{cwd}{MAIN_SEPARATOR}{value}")
}

/// `path.join(physical, part)` for one plain component.
fn join_component(parent: &str, part: &str) -> String {
    join_sep(parent, part)
}

/// `path.dirname` of a physical position.
fn physical_parent(physical: &str) -> String {
    crate::external_pattern::dirname(physical)
}

type PathDecision<'a> = dyn FnMut(&str, &str, &dyn Fn(&str) -> String) -> Decision + 'a;

/// A lookup refused for lack of permission (EACCES or EPERM, Windows access denied).
fn refused(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
}

/// A refused lookup alone does not prove the path is behind a folder closed to this user: macOS follows a link
/// whose mode or ACL hides its target or attributes. The trailing separator makes the system walk the whole path:
/// a file it reaches is ENOTDIR, whatever its attributes allow (senpi#6825).
fn closed_with(spelling: &str, stat: impl FnOnce(&str) -> io::Result<()>) -> bool {
    stat(&format!("{spelling}{MAIN_SEPARATOR}.")).is_err_and(|error| refused(&error))
}

fn closed(spelling: &str) -> bool {
    closed_with(spelling, |path| {
        crate::path_facts::stat_identity(path).map(|_| ())
    })
}

/// Walk a component queue like the kernel: the position is always physical, and link targets are
/// prepended without normalizing away dots. A `..` moves to the physical parent's directory. Keep
/// the absolute request, the physical prefix plus unresolved suffix at each followed link, and the
/// final physical path, with proven case forms. Never combine a relative target with an unresolved
/// lexical parent. Discovery uses only lstat/readlink; case recovery is separate. A network root is
/// decided on its text and never probed; a path the walk cannot resolve is still decided by the
/// rules, never asked ahead of them (senpi#6509). `allows_every_path` says the rules allow whatever
/// path they are given, so a path in a folder closed to this user cannot hide a spelling that changes
/// the answer (senpi#6825).
pub fn decide_external_paths(
    targets: &[&str],
    aliases: &[String],
    decide: &mut PathDecision<'_>,
    allows_every_path: bool,
) -> Decision {
    let directories: RefCell<HashMap<String, Vec<String>>> = RefCell::default();
    let cases: RefCell<HashMap<String, String>> = RefCell::default();
    let worker_unavailable = Cell::new(false);
    let canonical_case = |value: &str| -> String {
        if let Some(result) = cases.borrow().get(value) {
            return result.clone();
        }
        let (result, unavailable) = canonical_path_case_checked(value, &mut |directory: &str| {
            if let Some(entries) = directories.borrow().get(directory) {
                return Ok(entries.clone());
            }
            let entries: Vec<String> = crate::path_facts::list_directory(directory)?;
            directories
                .borrow_mut()
                .insert(directory.to_owned(), entries.clone());
            Ok(entries)
        });
        if unavailable {
            worker_unavailable.set(true);
        }
        cases.borrow_mut().insert(value.to_owned(), result.clone());
        result
    };
    let mut resolved_paths: HashMap<String, String> = HashMap::new();
    let mut resolve = |value: &str| -> io::Result<String> {
        if let Some(result) = resolved_paths.get(value) {
            return Ok(result.clone());
        }
        let result =
            maho_tools::path_utils::realpath_without_open_strict(Path::new(&absolute(value)))?
                .to_string_lossy()
                .into_owned();
        resolved_paths.insert(value.to_owned(), result.clone());
        Ok(result)
    };
    // Insertion-ordered like the TS `Map`.
    let mut spellings: Vec<(String, String)> = Vec::new();
    let add = |spellings: &mut Vec<(String, String)>, spelling: String, resolved: &str| -> bool {
        for candidate in [spelling.clone(), canonical_case(&spelling)] {
            if let Some(idx) = spellings.iter().position(|(known, _)| *known == candidate) {
                spellings[idx].1 = resolved.to_owned();
            } else if spellings.len() >= MAX_SPELLINGS {
                return false;
            } else {
                spellings.push((candidate, resolved.to_owned()));
            }
        }
        true
    };
    let mut values: Vec<&str> = Vec::new();
    for value in targets
        .iter()
        .copied()
        .chain(aliases.iter().map(String::as_str))
    {
        if !values.contains(&value) {
            values.push(value);
        }
    }
    let local: Vec<&str> = values
        .iter()
        .copied()
        .filter(|value| !crate::external_dir::network_root(value))
        .collect();
    for value in values
        .iter()
        .copied()
        .filter(|value| !local.contains(value))
    {
        if spellings.iter().any(|(known, _)| known.as_str() == value) {
            continue;
        }
        if spellings.len() >= MAX_SPELLINGS {
            return Decision::ask();
        }
        spellings.push((value.to_owned(), value.to_owned()));
    }
    let mut hops = 0;
    // A name too long for any filesystem call reaches nothing past the physical prefix, so its spellings
    // are complete; loops, hop exhaustion and unavailable metadata may hide one, so there the rules can
    // deny but never allow (senpi#6509). `complete` only ever goes from true to false, so the order of the
    // paths does not matter.
    let mut complete = true;
    // Only a path behind a folder closed to this user may still allow, when the rules allow every path
    // (senpi#6825).
    // Settle one unresolvable path on its own: the rules still decide its lexical spelling and the physical
    // prefix the walk reached, so a deny on a followed link's target applies.
    let mut settle_unresolved =
        |spellings: &mut Vec<(String, String)>, value: &str, error: &io::Error| -> bool {
            let spelling = absolute(value);
            if !add(spellings, spelling.clone(), &spelling) {
                return false;
            }
            let reached = crate::external_dir::resolve_without_open(Path::new(&spelling))
                .to_string_lossy()
                .into_owned();
            if !add(spellings, reached.clone(), &reached) {
                return false;
            }
            if error.kind() != io::ErrorKind::InvalidFilename
                && !(allows_every_path && refused(error) && closed(&spelling))
            {
                complete = false;
            }
            true
        };
    let mut resolved_targets: Vec<String> = Vec::new();
    let mut unresolved_targets: HashSet<&str> = HashSet::new();
    for target in targets
        .iter()
        .copied()
        .filter(|target| local.contains(target))
    {
        match resolve(target) {
            Ok(resolved) => resolved_targets.push(resolved),
            Err(error) => {
                unresolved_targets.insert(target);
                if !settle_unresolved(&mut spellings, target, &error) {
                    return Decision::ask();
                }
            }
        }
    }
    for &value in &local {
        if unresolved_targets.contains(value) {
            continue;
        }
        let walked = (|| -> io::Result<bool> {
            let resolved = resolve(value)?;
            // A multi-path request's aliases belong only to their own resolved target.
            let mut lexical_unavailable = false;
            let matches_target = resolved_targets.iter().any(|candidate| {
                same_lexical_path_checked(candidate, &resolved, &mut lexical_unavailable)
            });
            if lexical_unavailable {
                worker_unavailable.set(true);
                return Ok(false);
            }
            if !matches_target {
                return Ok(true);
            }
            if !add(&mut spellings, resolved.clone(), &resolved) {
                return Ok(false);
            }
            let spelling = absolute(value);
            if !add(&mut spellings, spelling.clone(), &resolved) {
                return Ok(false);
            }
            let mut physical = root_of(&spelling);
            let mut pending: std::collections::VecDeque<String> = spelling[physical.len()..]
                .split(MAIN_SEPARATOR)
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect();
            while let Some(part) = pending.pop_front() {
                if part == "." {
                    continue;
                }
                if part == ".." {
                    physical = physical_parent(&physical);
                    continue;
                }
                let candidate = join_component(&physical, &part);
                let link = match std::fs::symlink_metadata(&candidate) {
                    Ok(meta) if !meta.file_type().is_symlink() => {
                        physical = candidate;
                        continue;
                    }
                    Ok(_) => {
                        hops += 1;
                        if hops > MAX_HOPS {
                            return Err(maho_tools::bounded_realpath::symlink_loop_error());
                        }
                        // Concatenate the unresolved suffix verbatim: a join would collapse `S/..`
                        // before S was followed and could erase a genuine intermediate deny.
                        let intermediate = std::iter::once(candidate.clone())
                            .chain(pending.iter().cloned())
                            .collect::<Vec<_>>()
                            .join(MAIN_SEPARATOR_STR);
                        if !add(&mut spellings, intermediate, &resolved) {
                            return Ok(false);
                        }
                        let link = std::fs::read_link(&candidate)?;
                        // On Windows a rooted target without a drive is on the drive of its link.
                        let link = if link.has_root() {
                            Path::new(&root_of(&candidate)).join(link)
                        } else {
                            link
                        };
                        native_path(&link.to_string_lossy()).into_owned()
                    }
                    Err(error) if crate::external_pattern::is_missing(&error) => {
                        // No links can be followed inside a missing tail.
                        let folded = pending
                            .iter()
                            .fold(candidate, |path, part| join_component(&path, part));
                        physical = crate::external_dir::lexical_resolve(
                            Path::new(&root_of(&folded)),
                            Path::new(&folded),
                        )
                        .to_string_lossy()
                        .into_owned();
                        break;
                    }
                    Err(error) => return Err(error),
                };
                let parts: Vec<String> = if is_absolute(&link) {
                    physical = root_of(&link);
                    link[physical.len()..]
                        .split(MAIN_SEPARATOR)
                        .filter(|part| !part.is_empty())
                        .map(str::to_owned)
                        .collect()
                } else {
                    link.split(MAIN_SEPARATOR)
                        .filter(|part| !part.is_empty())
                        .map(str::to_owned)
                        .collect()
                };
                for part in parts.into_iter().rev() {
                    pending.push_front(part);
                }
            }
            if !add(&mut spellings, physical, &resolved) {
                return Ok(false);
            }
            Ok(true)
        })();
        match walked {
            Ok(true) => {}
            Ok(false) => return Decision::ask(),
            Err(error) => {
                if !settle_unresolved(&mut spellings, value, &error) {
                    return Decision::ask();
                }
            }
        }
    }
    let mut action = Action::Allow;
    let mut rules = Vec::new();
    for (spelling, resolved) in &spellings {
        let decision = decide(spelling, resolved, &canonical_case);
        if decision.action == Action::Deny
            || (decision.action == Action::Ask && action == Action::Allow)
        {
            action = decision.action;
        }
        rules.extend(decision.rules);
    }
    if (worker_unavailable.get() || !complete) && action == Action::Allow {
        action = Action::Ask;
    }
    Decision { action, rules }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// senpi#6825: a lookup refused for lack of permission is only excused when the trailing-separator probe of
    /// the whole path is refused too.
    #[test]
    fn a_closed_folder_is_detected_by_a_refused_trailing_separator_probe() {
        assert!(refused(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "denied"
        )));
        assert!(!refused(&io::Error::new(
            io::ErrorKind::NotFound,
            "missing"
        )));
        let probed = RefCell::new(Vec::new());
        assert!(closed_with("/root/link", |path| {
            probed.borrow_mut().push(path.to_owned());
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
        }));
        assert_eq!(
            probed.borrow().as_slice().to_vec(),
            vec![format!("/root/link{MAIN_SEPARATOR}.")]
        );
    }

    /// macOS follows a link whose mode or ACL hides its target or attributes: the trailing-separator probe reaches
    /// the file the link names and fails ENOTDIR (or another error), not EACCES, so the path is not closed and the
    /// decision asks (senpi#6825).
    #[test]
    fn a_followed_link_whose_lookup_failed_is_not_a_closed_folder() {
        assert!(!closed_with("/root/link", |_| Err(
            io::Error::from_raw_os_error(20)
        )));
        assert!(!closed_with("/root/link", |_| Ok(())));
        assert!(!closed_with("/root/link", |_| Err(io::Error::other("EIO"))));
    }

    #[cfg(unix)]
    #[test]
    fn refused_matches_eacces_and_eperm_and_nothing_else() {
        assert!(refused(&io::Error::from_raw_os_error(13)));
        assert!(refused(&io::Error::from_raw_os_error(1)));
        assert!(!refused(&io::Error::from_raw_os_error(5)));
        assert!(!refused(&io::Error::from_raw_os_error(36)));
    }
}
