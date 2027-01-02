//! The permission system's on-disk store of a project's approved ("Always allow") rules
//! (`permission-system/storage.ts`). It lives in `maho-core` because the RPC host lists and removes a
//! project's remembered permissions (senpi#8870) and `maho-rpc` cannot depend on the extension crate
//! without a cycle; `maho_ext_permission_system::storage` re-exports this module.
use crate::permission_rules::{Action, Rule, Ruleset};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const USER_ANSWER_SOURCE: &str = "user-answer";
const LEGACY_FILE: &str = ".omo/permissions-approved.jsonl";
/// The store is shared by every mhc process working in the same project and is reread on every
/// decision whose file version moved. Cap it so a runaway writer can never make a session repay a
/// multi-gigabyte parse (mhc incident 2026-11-11: 2.3 GB, 21M lines, 82% torn by concurrent
/// appends, every reload re-appending the whole ruleset).
const MAX_STORE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct StoredRule {
    permission: String,
    pattern: String,
    action: Action,
    #[serde(default)]
    source: Option<String>,
}

impl From<&Rule> for StoredRule {
    fn from(rule: &Rule) -> Self {
        Self {
            permission: rule.permission.clone(),
            pattern: rule.pattern.clone(),
            action: rule.action,
            source: None,
        }
    }
}

fn stored_into_rule(stored: StoredRule) -> Option<Rule> {
    if stored.source.as_deref() != Some(USER_ANSWER_SOURCE)
        || !is_approved(&stored.permission, &stored.pattern, stored.action)
    {
        return None;
    }
    Some(Rule {
        preset: false,
        narrow_only: false,
        permission: stored.permission,
        pattern: stored.pattern,
        action: stored.action,
    })
}

fn is_approved(permission: &str, pattern: &str, action: Action) -> bool {
    action == Action::Allow
        && !permission.is_empty()
        && permission != "*"
        && !permission.contains('\n')
        && !pattern.is_empty()
        && !pattern.contains('\n')
        && !pattern.contains('\r')
}

pub fn approved_store_path(agent_dir: &Path, project_dir: &Path) -> PathBuf {
    use sha2::Digest;
    let canonical = fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let digest = sha2::Sha256::digest(canonical.to_string_lossy().as_bytes());
    let hash = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    agent_dir
        .join("permissions")
        .join("approved")
        .join(format!("{hash}.jsonl"))
}

pub fn approved_store_real_path(agent_dir: &Path, project_dir: &Path) -> PathBuf {
    let path = approved_store_path(agent_dir, project_dir);
    fs::canonicalize(&path).unwrap_or(path)
}

pub fn approved_file_version(agent_dir: &Path, project_dir: &Path) -> Option<String> {
    let metadata = fs::metadata(approved_store_path(agent_dir, project_dir)).ok()?;
    Some(format!(
        "{:?}:{}",
        metadata.modified().ok()?,
        metadata.len()
    ))
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

/// Reads at most [`MAX_STORE_BYTES`] from the end of the store. Recent approvals are the ones a
/// decision needs, and a bounded read keeps an oversized or corrupt file from stalling startup.
fn read_bounded_io(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut bytes = Vec::new();
    if len > MAX_STORE_BYTES {
        file.seek(SeekFrom::Start(len - MAX_STORE_BYTES))?;
    }
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if len <= MAX_STORE_BYTES {
        return Ok(text);
    }
    // The seek landed mid-record: drop the torn first line.
    let start = text.find('\n').map_or(text.len(), |index| index + 1);
    Ok(text[start..].to_owned())
}

fn parse_stored(content: &str, require_source: bool) -> Ruleset {
    content
        .lines()
        .filter_map(|line| {
            let stored = serde_json::from_str::<StoredRule>(line).ok()?;
            if require_source {
                stored_into_rule(stored)
            } else {
                if !is_approved(&stored.permission, &stored.pattern, stored.action) {
                    return None;
                }
                Some(Rule {
                    preset: false,
                    narrow_only: false,
                    permission: stored.permission,
                    pattern: stored.pattern,
                    action: stored.action,
                })
            }
        })
        .collect()
}

fn read_stored(path: &Path, require_source: bool) -> Ruleset {
    if is_symlink(path) {
        return Vec::new();
    }
    read_bounded_io(path)
        .map(|content| parse_stored(&content, require_source))
        .unwrap_or_default()
}

pub fn load_approved(agent_dir: &Path, project_dir: &Path) -> Ruleset {
    let store = approved_store_path(agent_dir, project_dir);
    if is_symlink(&store) {
        return Vec::new();
    }
    let marker = PathBuf::from(format!("{}.migrated", store.display()));
    let legacy = project_dir.join(LEGACY_FILE);
    if !marker.exists() && !store.exists() && legacy.exists() {
        // The legacy file is read inside the lock every writer of the store takes, so another process
        // settling the old file first is seen instead of overwritten (senpi#8870), and the legacy file
        // is opened after the lock is held.
        let mut release: Option<StoreLock> = None;
        let mut imported: Option<Ruleset> = None;
        let settled = (|| -> io::Result<Option<Ruleset>> {
            fs::create_dir_all(store.parent().expect("store parent"))?;
            release = Some(StoreLock::acquire(&store)?);
            // Another process settled the old file first, perhaps without a rule a person just removed.
            if marker.exists() || store.exists() {
                return Ok(Some(read_stored(&store, true)));
            }
            // One read of the legacy file: the rules and the line count come from the same snapshot,
            // so the file is opened once and its content cannot change between the two.
            let legacy_raw = if is_symlink(&legacy) {
                String::new()
            } else {
                fs::read_to_string(&legacy).unwrap_or_default()
            };
            let legacy_line_count = legacy_raw
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            let rules = parse_stored(&legacy_raw, false);
            let mut file = fs::File::create(&store)?;
            for rule in &rules {
                let mut stored = StoredRule::from(rule);
                stored.source = Some(USER_ANSWER_SOURCE.to_owned());
                serde_json::to_writer(&mut file, &stored)?;
                file.write_all(b"\n")?;
            }
            fs::write(&marker, b"")?;
            if rules.len() == legacy_line_count {
                let _ = fs::remove_file(&legacy);
            }
            imported = Some(rules);
            Ok(None)
        })();
        match settled {
            Ok(Some(rules)) => return rules,
            Ok(None) => return imported.unwrap_or_default(),
            Err(error) => {
                // Undo a partial import, so "already migrated" stays false and the next load retries it.
                // Without the lock nothing was written here, and the store may be another process's.
                if release.is_some() {
                    let _ = fs::remove_file(&store);
                    let _ = fs::remove_file(&marker);
                }
                eprintln!(
                    "permission: importing the legacy approvals file failed; retrying on the next load ({error})"
                );
                // The rules a failed import still read from the legacy file are answered for this load.
                return imported.unwrap_or_else(|| read_stored(&legacy, false));
            }
        }
    }
    read_stored(&store, true)
}

/// Reads the project's store with the version it had before the read, so a rule removed while a
/// session starts is seen on the first decision (senpi#8870).
pub fn load_approved_at(agent_dir: &Path, project_dir: &Path) -> (Option<String>, Ruleset) {
    let version = approved_file_version(agent_dir, project_dir);
    (version, load_approved(agent_dir, project_dir))
}

/// An exclusive advisory lock over one store, so concurrent mhc processes append whole records
/// instead of interleaving partial lines. The lock lives beside the store (`<store>.lock`) because
/// the store itself is replaced atomically on compaction.
struct StoreLock(fs::File);

impl StoreLock {
    fn acquire(store: &Path) -> io::Result<Self> {
        let path = PathBuf::from(format!("{}.lock", store.display()));
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        match file.lock() {
            Ok(()) => Ok(Self(file)),
            // A filesystem without advisory locks still behaves as before, unlocked.
            Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(Self(file)),
            Err(error) => Err(error),
        }
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn rule_key(rule: &Rule) -> (String, String, Action) {
    (rule.permission.clone(), rule.pattern.clone(), rule.action)
}

fn append_new_rules(path: &Path, rules: &[Rule]) -> io::Result<()> {
    let existing: HashSet<(String, String, Action)> =
        read_stored(path, true).iter().map(rule_key).collect();
    let mut seen = existing;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    for rule in rules {
        // A reload re-offers every rule it knows; only genuinely new approvals are persisted.
        if !seen.insert(rule_key(rule)) {
            continue;
        }
        let mut stored = StoredRule::from(rule);
        stored.source = Some(USER_ANSWER_SOURCE.to_owned());
        serde_json::to_writer(&mut file, &stored)?;
        file.write_all(b"\n")?;
    }
    Ok(())
}

/// Rewrites the store as its distinct rules. Called with the store lock held: the caller owns the
/// guard so the read, the rewrite, and the rename cannot interleave with another appender.
fn rewrite_unique(agent_dir: &Path, project_dir: &Path, path: &Path) -> io::Result<()> {
    let mut unique = Vec::<(String, Rule)>::new();
    let mut seen = HashSet::new();
    for rule in load_approved(agent_dir, project_dir) {
        let key = format!("{}:{}", rule.permission, rule.pattern);
        if seen.insert(key) {
            unique.push((rule.permission.clone(), rule));
        }
    }
    let temp = PathBuf::from(format!("{}.{}.tmp", path.display(), std::process::id()));
    {
        let mut file = fs::File::create(&temp)?;
        for (_, rule) in &unique {
            let mut stored = StoredRule::from(rule);
            stored.source = Some(USER_ANSWER_SOURCE.to_owned());
            serde_json::to_writer(&mut file, &stored)?;
            file.write_all(b"\n")?;
        }
        file.sync_all()?;
    }
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

/// Appends user-answer rules to the store, each stamped with the source marker, and returns the ones
/// it now holds. A rule that would not load again is not written: the session that got the answer is
/// its only place (senpi#8870).
pub fn append_approved(
    agent_dir: &Path,
    project_dir: &Path,
    rules: &[Rule],
) -> io::Result<Ruleset> {
    let loadable: Ruleset = rules
        .iter()
        .filter(|rule| is_approved(&rule.permission, &rule.pattern, rule.action))
        .cloned()
        .collect();
    if loadable.is_empty() {
        return Ok(loadable);
    }
    let path = approved_store_path(agent_dir, project_dir);
    if is_symlink(&path) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing symlinked approval store",
        ));
    }
    fs::create_dir_all(path.parent().expect("store parent"))?;
    let _lock = StoreLock::acquire(&path)?;
    append_new_rules(&path, &loadable)?;
    if fs::metadata(&path)?.len() > MAX_STORE_BYTES {
        rewrite_unique(agent_dir, project_dir, &path)?;
    }
    Ok(loadable)
}

/// A project's remembered "Always allow" rule (senpi `RememberedPermission`, senpi#8870).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RememberedPermission {
    pub permission: String,
    pub pattern: String,
}

/// Which remembered rules to remove (senpi `removeRememberedPermissions`'s `remove` argument).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RememberedPermissionRemoval {
    All,
    One(RememberedPermission),
}

/// Whether the store exists, refusing a link or a non-file. `Ok(false)` when no store has been written yet.
fn remembered_store_present(store: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(store) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "The remembered permissions file is a link; it is not read or changed.",
                ));
            }
            if !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "The remembered permissions path is not a file.",
                ));
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The project's remembered "Always" rules, each once, in store order. Unlike `load_approved`, which drops what it
/// cannot read because fewer rules only means more questions, this returns an error: a person must not be shown
/// "none" for a store that could not be read (senpi#8870). It reads the store (or the legacy file a store would be
/// migrated from) without writing, so a read never mutates the project or deletes an unreadable legacy file.
pub fn list_remembered_permissions(
    agent_dir: &Path,
    project_dir: &Path,
) -> io::Result<Vec<RememberedPermission>> {
    let store = approved_store_path(agent_dir, project_dir);
    let (content, require_source) = if remembered_store_present(&store)? {
        (read_bounded_io(&store)?, true)
    } else {
        let legacy = project_dir.join(LEGACY_FILE);
        if remembered_store_present(&legacy)? {
            (read_bounded_io(&legacy)?, false)
        } else {
            (String::new(), true)
        }
    };
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for rule in parse_stored(&content, require_source) {
        if seen.insert((rule.permission.clone(), rule.pattern.clone())) {
            unique.push(RememberedPermission {
                permission: rule.permission,
                pattern: rule.pattern,
            });
        }
    }
    Ok(unique)
}

/// Removes one remembered rule, or all, and returns how many there were. Every open session of the project re-reads
/// the store on its next decision, so the removed rule asks again there too. The read, the rewrite and the rename
/// run under the store lock, so a concurrent `append_approved` cannot have its new rules overwritten by the old
/// snapshot and a withdrawn rule cannot come back.
pub fn remove_remembered_permissions(
    agent_dir: &Path,
    project_dir: &Path,
    remove: &RememberedPermissionRemoval,
) -> io::Result<usize> {
    let store = approved_store_path(agent_dir, project_dir);
    let legacy = project_dir.join(LEGACY_FILE);
    if !remembered_store_present(&store)? && !remembered_store_present(&legacy)? {
        return Ok(0);
    }
    fs::create_dir_all(store.parent().expect("store parent"))?;
    let _lock = StoreLock::acquire(&store)?;
    // Re-checked under the lock: another process may have replaced the path since the first look.
    let rules = list_remembered_permissions(agent_dir, project_dir)?;
    let kept: Vec<&RememberedPermission> = match remove {
        RememberedPermissionRemoval::All => Vec::new(),
        RememberedPermissionRemoval::One(one) => rules
            .iter()
            .filter(|rule| rule.permission != one.permission || rule.pattern != one.pattern)
            .collect(),
    };
    if kept.len() == rules.len() {
        return Ok(0);
    }
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let temp = format!(
        "{}.{}.{}.tmp",
        store.display(),
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let write_result = (|| -> io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        for rule in &kept {
            let stored = StoredRule {
                permission: rule.permission.clone(),
                pattern: rule.pattern.clone(),
                action: Action::Allow,
                source: Some(USER_ANSWER_SOURCE.to_owned()),
            };
            serde_json::to_writer(&mut file, &stored)?;
            file.write_all(b"\n")?;
        }
        file.sync_all()?;
        fs::rename(&temp, &store)
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_result?;
    Ok(rules.len() - kept.len())
}

#[cfg(test)]
mod remembered_permission_tests {
    use super::*;

    fn rule(permission: &str, pattern: &str) -> Rule {
        Rule {
            preset: false,
            narrow_only: false,
            permission: permission.to_owned(),
            pattern: pattern.to_owned(),
            action: Action::Allow,
        }
    }

    #[test]
    fn remembered_permissions_list_each_rule_once_and_remove_one_or_all() {
        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        append_approved(agent.path(), project.path(), &[rule("bash", "git *")])
            .expect("append first");
        append_approved(
            agent.path(),
            project.path(),
            &[rule("bash", "git *"), rule("bash", "ls *")],
        )
        .expect("append second");

        let listed = list_remembered_permissions(agent.path(), project.path()).expect("list");
        assert_eq!(
            listed,
            vec![
                RememberedPermission {
                    permission: "bash".into(),
                    pattern: "git *".into(),
                },
                RememberedPermission {
                    permission: "bash".into(),
                    pattern: "ls *".into(),
                },
            ]
        );

        let missing = remove_remembered_permissions(
            agent.path(),
            project.path(),
            &RememberedPermissionRemoval::One(RememberedPermission {
                permission: "bash".into(),
                pattern: "rm *".into(),
            }),
        )
        .expect("remove absent");
        assert_eq!(missing, 0);
        assert_eq!(
            list_remembered_permissions(agent.path(), project.path())
                .expect("still two")
                .len(),
            2
        );

        let removed = remove_remembered_permissions(
            agent.path(),
            project.path(),
            &RememberedPermissionRemoval::One(RememberedPermission {
                permission: "bash".into(),
                pattern: "git *".into(),
            }),
        )
        .expect("remove one");
        assert_eq!(removed, 1);
        assert_eq!(
            list_remembered_permissions(agent.path(), project.path()).expect("one left"),
            vec![RememberedPermission {
                permission: "bash".into(),
                pattern: "ls *".into(),
            }]
        );

        let all = remove_remembered_permissions(
            agent.path(),
            project.path(),
            &RememberedPermissionRemoval::All,
        )
        .expect("remove all");
        assert_eq!(all, 1);
        assert!(
            list_remembered_permissions(agent.path(), project.path())
                .expect("empty")
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_remembered_permissions_store_is_refused() {
        use std::os::unix::fs::symlink;
        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let store = approved_store_path(agent.path(), project.path());
        fs::create_dir_all(store.parent().expect("store parent")).expect("store dir");
        let target = project.path().join("elsewhere.jsonl");
        fs::write(&target, b"").expect("target");
        symlink(&target, &store).expect("symlink");
        let error = list_remembered_permissions(agent.path(), project.path())
            .expect_err("a link is refused");
        assert!(error.to_string().contains("is a link"));
        let error = remove_remembered_permissions(
            agent.path(),
            project.path(),
            &RememberedPermissionRemoval::All,
        )
        .expect_err("removal through a link is refused");
        assert!(error.to_string().contains("is a link"));
        assert_eq!(fs::read(&target).expect("target untouched"), b"");
    }

    #[test]
    fn removing_from_a_project_without_a_store_returns_zero() {
        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let store = approved_store_path(agent.path(), project.path());
        let removed = remove_remembered_permissions(
            agent.path(),
            project.path(),
            &RememberedPermissionRemoval::All,
        )
        .expect("nothing to remove");
        assert_eq!(removed, 0);
        assert!(!store.parent().expect("store parent").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_or_linked_legacy_file_is_refused_without_creating_a_store() {
        use std::os::unix::fs::symlink;
        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let store = approved_store_path(agent.path(), project.path());
        let marker = PathBuf::from(format!("{}.migrated", store.display()));
        let legacy = project.path().join(LEGACY_FILE);
        fs::create_dir_all(legacy.parent().expect("legacy parent")).expect("legacy dir");
        // A directory where the legacy file should be: present, but not readable as a file.
        fs::create_dir(&legacy).expect("legacy as a directory");
        let error = list_remembered_permissions(agent.path(), project.path())
            .expect_err("a non-file legacy path is refused");
        assert!(error.to_string().contains("not a file"));
        assert!(!store.exists());
        assert!(!marker.exists());
        assert!(legacy.is_dir());
        fs::remove_dir(&legacy).expect("remove legacy dir");
        let target = project.path().join("elsewhere.jsonl");
        fs::write(&target, b"").expect("target");
        symlink(&target, &legacy).expect("legacy symlink");
        let error = list_remembered_permissions(agent.path(), project.path())
            .expect_err("a linked legacy file is refused");
        assert!(error.to_string().contains("is a link"));
        assert!(!store.exists());
        assert!(!marker.exists());
        assert!(target.exists());
    }

    #[test]
    fn a_store_path_that_is_not_a_file_is_refused_by_listing() {
        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let store = approved_store_path(agent.path(), project.path());
        fs::create_dir_all(&store).expect("directory at store path");
        let error = list_remembered_permissions(agent.path(), project.path())
            .expect_err("a non-file store is refused");
        assert!(error.to_string().contains("not a file"));
    }

    #[test]
    fn a_legacy_import_does_not_overwrite_a_store_another_process_settled_first() {
        use std::thread;

        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let store = approved_store_path(agent.path(), project.path());
        let marker = PathBuf::from(format!("{}.migrated", store.display()));
        let legacy = project.path().join(LEGACY_FILE);
        fs::create_dir_all(legacy.parent().expect("legacy parent")).expect("legacy dir");
        fs::write(
            &legacy,
            format!(
                "{}\n",
                serde_json::to_string(&StoredRule {
                    permission: "bash".into(),
                    pattern: "legacy-rule".into(),
                    action: Action::Allow,
                    source: None,
                })
                .expect("legacy rule")
            ),
        )
        .expect("legacy file");
        fs::create_dir_all(store.parent().expect("store parent")).expect("store dir");
        // Another process holds the store lock while it settles the store, so the loader either sees
        // the store before it looks or waits for the lock and re-reads the store once it gets it.
        let lock_path = PathBuf::from(format!("{}.lock", store.display()));
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .expect("store lock");
        lock.lock().expect("hold the store lock");
        let settled = rule("bash", "settled-rule");
        let loader = {
            let agent = agent.path().to_path_buf();
            let project = project.path().to_path_buf();
            thread::spawn(move || load_approved(&agent, &project))
        };
        let temp = PathBuf::from(format!("{}.settling.tmp", store.display()));
        let mut file = fs::File::create(&temp).expect("settled store");
        let mut stored = StoredRule::from(&settled);
        stored.source = Some(USER_ANSWER_SOURCE.to_owned());
        serde_json::to_writer(&mut file, &stored).expect("write settled");
        file.write_all(b"\n").expect("newline");
        drop(file);
        fs::rename(&temp, &store).expect("settled store rename");
        fs::write(&marker, b"").expect("marker");
        lock.unlock().expect("release the store lock");
        drop(lock);
        let loaded = loader.join().expect("loader");
        assert_eq!(loaded, vec![settled]);
        assert_eq!(
            list_remembered_permissions(agent.path(), project.path()).expect("settled store"),
            vec![RememberedPermission {
                permission: "bash".into(),
                pattern: "settled-rule".into(),
            }]
        );
        assert!(marker.exists());
        assert!(legacy.exists(), "the legacy file is left to its owner");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_legacy_import_rolls_back_and_retries_on_the_next_load() {
        use std::os::unix::fs::symlink;

        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let store = approved_store_path(agent.path(), project.path());
        let marker = PathBuf::from(format!("{}.migrated", store.display()));
        let legacy = project.path().join(LEGACY_FILE);
        fs::create_dir_all(legacy.parent().expect("legacy parent")).expect("legacy dir");
        let legacy_rule = rule("bash", "git *");
        let mut stored = StoredRule::from(&legacy_rule);
        stored.source = Some(USER_ANSWER_SOURCE.to_owned());
        fs::write(
            &legacy,
            format!("{}\n", serde_json::to_string(&stored).expect("legacy")),
        )
        .expect("legacy file");
        fs::create_dir_all(store.parent().expect("store parent")).expect("store parent");
        // A dangling link into a missing folder makes writing the marker fail after the store is written.
        symlink(project.path().join("missing/marker"), &marker).expect("dangling marker link");
        assert!(!marker.exists());
        let first = load_approved(agent.path(), project.path());
        assert_eq!(first, vec![legacy_rule.clone()]);
        assert!(!store.exists(), "the partial store is removed");
        assert!(!marker.exists(), "the failed marker is removed");
        assert!(legacy.exists(), "the legacy file stays for the retry");
        let second = load_approved(agent.path(), project.path());
        assert_eq!(second, vec![legacy_rule]);
        assert!(store.exists());
        assert!(marker.exists());
        assert!(
            !legacy.exists(),
            "a complete import removes the legacy file"
        );
    }

    #[test]
    fn append_approved_returns_only_the_rules_the_store_can_load() {
        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let loadable = Rule {
            preset: false,
            narrow_only: false,
            permission: "bash".into(),
            pattern: "git status".into(),
            action: Action::Allow,
        };
        let unloadable = Rule {
            preset: false,
            narrow_only: false,
            permission: "bash".into(),
            pattern: "two\nlines".into(),
            action: Action::Allow,
        };
        let stored = append_approved(
            agent.path(),
            project.path(),
            &[loadable.clone(), unloadable],
        )
        .expect("append");
        assert_eq!(stored, vec![loadable.clone()]);
        assert_eq!(load_approved(agent.path(), project.path()), vec![loadable]);
    }
}
