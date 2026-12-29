// omo#15455 (S22) / #15472: a memory store is owner-only whatever the process umask. Upstream measured a
// facts note created 0644 and the repository's git hooks readable by others. The contract is checked by
// walking every entry of the repository (worktree and .git), never by listing known files.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use super::repo::GitMemoryRepo;
use super::repo_types::{GitMemoryRepoOptions, InitializeGitRepoOptions};

const AUTHOR_NAME: &str = "Owner Only";

fn readable_by_others(root: &Path) -> Vec<String> {
    let mut open = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let info = std::fs::symlink_metadata(&path).expect("metadata");
        if info.file_type().is_symlink() {
            continue;
        }
        let mode = info.permissions().mode();
        if mode & 0o077 != 0 {
            let relative = path.strip_prefix(root).unwrap_or(&path).display();
            open.push(format!("{relative} {:o}", mode & 0o777));
        }
        if info.is_dir() {
            pending.extend(
                std::fs::read_dir(&path)
                    .expect("read_dir")
                    .map(|entry| entry.expect("entry").path()),
            );
        }
    }
    open.sort();
    open
}

/// Serializes the tests that change the process-wide umask, and restores it even on a panic.
static UMASK_LOCK: Mutex<()> = Mutex::new(());

struct UmaskGuard {
    previous: libc::mode_t,
    // Held for the guard's lifetime so no other umask-changing test runs meanwhile; declared last so
    // it is released only after the mask is restored.
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl UmaskGuard {
    /// Runs the rest of the test under umask 022, the common setting that used to leave the store
    /// readable by others.
    fn under_022() -> Self {
        let lock = UMASK_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: umask takes no pointer arguments; the guard restores the previous mask on drop.
        #[allow(unsafe_code)]
        let previous = unsafe { libc::umask(0o022) };
        Self {
            previous,
            _lock: lock,
        }
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        // SAFETY: as above; restoring the process mask this guard changed.
        #[allow(unsafe_code)]
        unsafe {
            libc::umask(self.previous);
        }
    }
}

/// Writes a note the way the memory writer does: a 0600 create whatever the umask (upstream's
/// writer is `fs/resilient`, which is owner-only). A plain `fs::write` here would be 0644 under the
/// umask this test sets and would fail the walk for a reason the store does not control.
fn write_note(path: &Path, content: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    let mut file = options.open(path).expect("open note");
    file.write_all(content.as_bytes()).expect("write note");
}

fn hook_installer() -> super::repo_types::GitHookInstaller {
    Arc::new(|dir: &Path| {
        crate::memfs::install_hooks(dir)
            .map(|_| ())
            .map_err(super::errors::GitError::Io)
    })
}

fn open_store(dir: &Path, with_hooks: bool) -> GitMemoryRepo {
    GitMemoryRepo::new(GitMemoryRepoOptions {
        dir: dir.to_path_buf(),
        agent_id: "owner-only-agent".to_string(),
        exec: None,
        install_hooks: with_hooks.then(hook_installer),
    })
    .expect("repo")
}

fn init_store(root: &Path) -> GitMemoryRepo {
    let repo = open_store(&root.join("repo"), true);
    repo.init(Some(InitializeGitRepoOptions {
        author_name: Some(AUTHOR_NAME.to_string()),
        seed_files: vec![super::repo_types::GitSeedFile {
            relative_path: "system/persona.md".to_string(),
            content: "---\ndescription: Persona\n---\nbody\n".to_string(),
        }],
        install_hooks: None,
    }))
    .expect("init");
    repo
}

#[test]
fn given_a_new_store_under_umask_022_when_it_is_created_then_nothing_in_it_is_readable_by_others() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical");
    let _umask = UmaskGuard::under_022();
    init_store(&root);
    let open = readable_by_others(&root.join("repo"));
    assert!(open.is_empty(), "readable by others: {open:?}");
}

#[test]
fn given_a_store_under_umask_022_when_git_writes_objects_and_hooks_then_every_entry_stays_owner_only()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical");
    let _umask = UmaskGuard::under_022();
    let repo = init_store(&root);
    write_note(&repo.dir.join("fact.md"), "fact\n");
    repo.commit_write(
        &["fact.md"],
        "record fact",
        &super::repo_types::GitCommitAuthor {
            agent_id: "owner-only-agent".into(),
            author_name: AUTHOR_NAME.into(),
            author_email: None,
        },
    )
    .expect("commit");
    assert!(repo.dir.join(".git/objects").is_dir(), "git objects exist");
    assert!(
        repo.dir.join(".git/hooks/pre-commit").is_file(),
        "hooks installed"
    );
    let open = readable_by_others(&root.join("repo"));
    assert!(open.is_empty(), "readable by others: {open:?}");
}

#[test]
fn given_a_store_an_older_version_left_readable_when_it_is_opened_again_then_the_open_repairs_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical");
    let dir = root.join("repo");
    let repo = init_store(&root);
    repo.config_set("omo.ownerOnly", "").expect("clear marker");
    for (path, mode) in [
        (dir.join(".git/config"), 0o644),
        (dir.join(".git/objects"), 0o755),
    ] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }
    assert!(
        !readable_by_others(&dir).is_empty(),
        "the damaged store is readable by others"
    );

    let _umask = UmaskGuard::under_022();
    open_store(&dir, false).init(None).expect("reopen");

    let open = readable_by_others(&dir);
    assert!(open.is_empty(), "readable by others after reopen: {open:?}");
    assert_eq!(
        open_store(&dir, false)
            .config_get("omo.ownerOnly")
            .expect("config"),
        Some("1".to_string()),
        "a completed walk records the marker so the next open skips it"
    );
}

#[test]
fn given_a_store_whose_walk_is_marked_done_when_it_is_opened_again_then_it_is_not_walked() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical");
    let dir = root.join("repo");
    let repo = init_store(&root);
    assert_eq!(
        repo.config_get("omo.ownerOnly").expect("config"),
        Some("1".to_string()),
        "the first open records the marker"
    );

    let widened = dir.join("fact.md");
    std::fs::write(&widened, "fact\n").expect("write");
    std::fs::set_permissions(&widened, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    open_store(&dir, false).init(None).expect("reopen");

    // Upstream walks only a store without the marker: an entry that appears readable afterwards is
    // left alone, so the next marked open must not even try to repair it.
    assert_eq!(
        std::fs::metadata(&widened)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777,
        0o644,
        "a marked store is left alone, matching upstream"
    );
}

#[test]
fn given_a_hook_installer_when_hooks_are_installed_then_no_hook_is_readable_or_runnable_by_others()
{
    let temp = tempfile::tempdir().expect("tempdir");
    let hooks = temp.path().join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("mkdir");
    let installed = crate::memfs::install_hooks(temp.path()).expect("hooks");
    assert_eq!(installed.len(), 3);
    for hook in installed {
        let mode = std::fs::metadata(&hook.path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "{} mode", hook.name);
    }
}

/// A recorded set of the marker writes, so the walk's retry contract is asserted without a filesystem.
#[derive(Default)]
struct RecordedConfig(Mutex<Vec<(String, String)>>);

#[test]
fn given_a_walk_that_fails_when_defaults_are_ensured_then_the_marker_is_not_recorded() {
    let temp = tempfile::tempdir().expect("tempdir");
    let recorded = RecordedConfig::default();
    let get = |key: &str| -> Result<Option<String>, super::errors::GitError> {
        Ok(match key {
            "omo.agentId" => Some("owner-only-agent".to_string()),
            "user.email" => Some("owner-only-agent@omo.local".to_string()),
            "user.name" => Some(AUTHOR_NAME.to_string()),
            "commit.gpgsign" => Some("false".to_string()),
            "gc.auto" => Some("0".to_string()),
            "core.fsync" => Some("committed".to_string()),
            "core.autocrlf" => Some("false".to_string()),
            "core.eol" => Some("lf".to_string()),
            _ => None,
        })
    };
    let set = |key: &str, value: &str| -> Result<(), super::errors::GitError> {
        recorded
            .0
            .lock()
            .expect("recorded")
            .push((key.to_string(), value.to_string()));
        Ok(())
    };
    let run = |_argv: &[String], _stdin: Option<&[u8]>| {
        Ok(super::exec::GitExecResult {
            code: 0,
            stdout: String::new(),
            stderr: String::new(),
            termination: None,
        })
    };
    // A path that does not exist makes the walk fail, as a rejected git call does upstream.
    super::repo_config_defaults::ensure_repo_config_defaults(
        &temp.path().join("missing"),
        "owner-only-agent",
        AUTHOR_NAME,
        get,
        set,
        &run,
    )
    .expect("defaults");
    assert_eq!(
        recorded.0.lock().expect("recorded").clone(),
        Vec::new(),
        "an incomplete walk leaves the marker unset so the next open retries"
    );
}

#[test]
fn given_a_store_under_umask_022_when_maintenance_packs_it_then_the_packs_stay_owner_only() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical");
    let _umask = UmaskGuard::under_022();
    let repo = init_store(&root);
    write_note(&repo.dir.join("fact.md"), "fact\n");
    repo.commit_write(
        &["fact.md"],
        "record fact",
        &super::repo_types::GitCommitAuthor {
            agent_id: "owner-only-agent".into(),
            author_name: AUTHOR_NAME.into(),
            author_email: None,
        },
    )
    .expect("commit");
    // A loose-object bound of 1 makes the pass pack what the commit wrote.
    super::repo_maintenance::run_memory_repo_maintenance(
        &repo.dir,
        &super::repo_maintenance::GitMaintenanceOptions {
            min_loose_objects: 1,
            timeout_ms: 60_000,
            executable: None,
        },
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("maintenance");
    let packs = std::fs::read_dir(repo.dir.join(".git/objects/pack"))
        .expect("pack dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
        .count();
    assert!(packs > 0, "the pass wrote a pack");
    let open = readable_by_others(&root.join("repo"));
    assert!(open.is_empty(), "readable by others: {open:?}");
}
