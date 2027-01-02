//! Port of `worker/child-write-confinement.ts`: a reflection or dream child may write only inside its
//! own worktree (`MEMORY_DIR`), outside its `.git`, plus the commit message file the harness reads.
//!
//! The child sees absolute paths of the parent memory repository in its transcript; an edit there lands
//! outside the run, which then ends `no_changes` and leaves the parent dirty, so every later memory
//! write is refused. The OS sandbox does not run under `sandbox: "off"`, an unavailable sandbox under
//! `"auto"`, or on Windows; this filesystem policy holds everywhere. The composition registers it
//! before its disabled gate, so it holds in a child that loads extensions with omo switched off.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use maho_ext_api::{ExtensionApi, FilesystemPolicy};
use maho_tools::FilesystemPolicyDecision;
use maho_tools::filesystem_policy::FilesystemOperation;

pub const CHILD_CONFINEMENT_LOADED_FILENAME: &str = "confinement-loaded";

#[derive(Clone)]
struct Roots {
    root: PathBuf,
    commit_message: Option<PathBuf>,
    inputs: Vec<PathBuf>,
}

impl Roots {
    fn inside_tree(&self, target: &Path) -> bool {
        let Ok(relative) = target.strip_prefix(&self.root) else {
            return false;
        };
        relative
            .components()
            .next()
            .is_some_and(|first| !first.as_os_str().eq_ignore_ascii_case(".git"))
    }

    fn allows_write(&self, target: &Path) -> bool {
        self.commit_message.as_deref() == Some(target) || self.inside_tree(target)
    }

    fn allows_read(&self, target: &Path) -> bool {
        target == self.root.as_path()
            || self.inside_tree(target)
            || self.inputs.iter().any(|path| path.as_path() == target)
    }
}

const INPUT_ENV_NAMES: [&str; 8] = [
    "TRANSCRIPT_PATH",
    "COMMIT_MESSAGE_PATH",
    "SYSTEM_TOKENS_PATH",
    "SKILLS_USAGE_PATH",
    "MEMORY_USAGE_PATH",
    "DREAM_STATE_PATH",
    "DREAM_POLICY_PATH",
    "AUDIT_PATH",
];

fn canonical_file(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent = std::fs::canonicalize(parent).ok()?;
    Some(parent.join(path.file_name()?))
}

/// The write policy of a reflection child, `None` in every other process. A child whose `MEMORY_DIR`
/// cannot be resolved may write nothing.
fn child_write_policy(read: impl Fn(&str) -> Option<String>) -> Option<FilesystemPolicy> {
    if read("SENPI_MEMORY_REFLECTION").as_deref() != Some("1") {
        return None;
    }
    let memory_dir = read("MEMORY_DIR").unwrap_or_default();
    let inputs: Vec<PathBuf> = INPUT_ENV_NAMES
        .iter()
        .filter_map(|name| read(name))
        .filter_map(|path| canonical_file(Path::new(&path)))
        .collect();
    let roots = std::fs::canonicalize(&memory_dir).ok().map(|root| {
        Arc::new(Roots {
            root,
            commit_message: read("COMMIT_MESSAGE_PATH")
                .and_then(|path| canonical_file(Path::new(&path))),
            inputs,
        })
    });
    let exclude_roots = roots.clone();
    Some(FilesystemPolicy {
        check: Arc::new(move |request| {
            let allowed = match request.operation {
                FilesystemOperation::Write => roots
                    .as_ref()
                    .is_some_and(|roots| roots.allows_write(&request.canonical_path)),
                FilesystemOperation::Read | FilesystemOperation::Enumerate => roots
                    .as_ref()
                    .is_some_and(|roots| roots.allows_read(&request.canonical_path)),
            };
            let decision = if allowed {
                FilesystemPolicyDecision::Allow
            } else if request.operation == FilesystemOperation::Write {
                FilesystemPolicyDecision::Deny {
                    reason: format!(
                        "Writes outside this run's memory worktree are refused: {} is not under MEMORY_DIR={memory_dir}. Make the change under MEMORY_DIR (the same repository-relative path), and the harness commits it.",
                        request.canonical_path.display()
                    ),
                }
            } else {
                FilesystemPolicyDecision::Deny {
                    reason: format!(
                        "Reads outside this run's memory worktree and its input files are refused: {} is not under MEMORY_DIR={memory_dir}. For a memory file, read the same repository-relative path under MEMORY_DIR.",
                        request.canonical_path.display()
                    ),
                }
            };
            Box::pin(async move { Ok(decision) })
        }),
        denied_roots: None,
        prunes_below: None,
        excludes_entry: Some(Arc::new(move |walked, _tool| {
            let Some(roots) = exclude_roots.as_ref() else {
                return true;
            };
            match std::fs::canonicalize(walked) {
                Ok(target) => !roots.allows_read(&target),
                Err(_) => true,
            }
        })),
    })
}

/// Registers the reflection child's write policy; a no-op outside such a child.
pub fn register_child_write_confinement(
    api: &mut ExtensionApi,
    read: impl Fn(&str) -> Option<String>,
) {
    if let Some(policy) = child_write_policy(&read) {
        api.register_filesystem_policy(policy);
        if let Some(loaded) = read("COMMIT_MESSAGE_PATH")
            .and_then(|path| canonical_file(Path::new(&path)))
            .and_then(|path| {
                path.parent()
                    .map(|parent| parent.join(CHILD_CONFINEMENT_LOADED_FILENAME))
            })
        {
            let _ = std::fs::write(&loaded, "");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&loaded, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_tools::filesystem_policy::{canonicalize_filesystem_path, check_filesystem_policy};

    async fn refused(policy: &FilesystemPolicy, path: &Path) -> bool {
        check_filesystem_policy(
            Some(&policy.check),
            path,
            FilesystemOperation::Write,
            "write",
        )
        .await
        .is_err()
    }

    async fn read_refused(policy: &FilesystemPolicy, path: &Path) -> bool {
        check_filesystem_policy(Some(&policy.check), path, FilesystemOperation::Read, "read")
            .await
            .is_err()
    }

    fn policy_for(memory_dir: &Path, commit_message: &Path) -> FilesystemPolicy {
        let values = [
            ("SENPI_MEMORY_REFLECTION", "1".to_owned()),
            ("MEMORY_DIR", memory_dir.to_string_lossy().into_owned()),
            (
                "COMMIT_MESSAGE_PATH",
                commit_message.to_string_lossy().into_owned(),
            ),
        ];
        child_write_policy(|name| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
        })
        .expect("reflection child policy")
    }

    #[test]
    fn a_bare_commit_message_name_is_in_the_working_directory() {
        assert_eq!(
            canonical_file(Path::new("commit-message.txt")),
            Some(
                std::env::current_dir()
                    .and_then(std::fs::canonicalize)
                    .unwrap()
                    .join("commit-message.txt")
            )
        );
    }

    #[tokio::test]
    async fn a_reflection_child_writes_only_its_worktree_and_commit_message() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        let parent = root.path().join("repo");
        let session = root.path().join("session");
        for dir in [&worktree, &parent, &session] {
            std::fs::create_dir(dir).unwrap();
        }
        let commit_message = session.join("commit-message.txt");
        let policy = policy_for(&worktree, &commit_message);

        assert!(!refused(&policy, &worktree.join("system/new.md")).await);
        assert!(!refused(&policy, &commit_message).await);
        assert!(refused(&policy, &parent.join("system/persona.md")).await);
        assert!(refused(&policy, &worktree.join("../repo/note.md")).await);
        assert!(refused(&policy, &worktree.join(".git")).await);
        assert!(refused(&policy, &worktree.join(".GIT/config")).await);
        assert!(refused(&policy, &session.join("other.txt")).await);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&parent, worktree.join("link")).unwrap();
            assert!(refused(&policy, &worktree.join("link/note.md")).await);
        }
        assert!(!read_refused(&policy, &worktree.join("system/new.md")).await);
        assert!(!read_refused(&policy, &worktree).await);
        assert!(!read_refused(&policy, &commit_message).await);
        assert!(read_refused(&policy, &parent.join("system/persona.md")).await);
        assert!(read_refused(&policy, &session.join("other.txt")).await);
        let read = canonicalize_filesystem_path(&parent).await.unwrap();
        assert!(read_refused(&policy, &read).await);
    }

    #[tokio::test]
    async fn a_walk_leaves_out_entries_outside_the_worktree_and_the_git_directory() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        let parent = root.path().join("repo");
        let session = root.path().join("session");
        for dir in [&worktree, &parent, &session] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::create_dir(worktree.join(".git")).unwrap();
        std::fs::write(worktree.join("inside.md"), "inside").unwrap();
        std::fs::write(parent.join("outside.md"), "outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(parent.join("outside.md"), worktree.join("link.md")).unwrap();
        let policy = policy_for(&worktree, &session.join("commit-message.txt"));
        let excludes = policy.excludes_entry.as_ref().expect("walk filter");
        assert!(!excludes(&worktree.join("inside.md"), "find"));
        assert!(excludes(&worktree.join(".git"), "find"));
        #[cfg(unix)]
        assert!(excludes(&worktree.join("link.md"), "find"));
    }

    #[tokio::test]
    async fn a_reflection_child_without_a_resolvable_worktree_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        let policy = policy_for(&missing, &root.path().join("commit-message.txt"));

        assert!(refused(&policy, &missing.join("note.md")).await);
    }

    #[test]
    fn other_processes_get_no_policy() {
        assert!(child_write_policy(|_| None).is_none());
    }

    #[test]
    fn only_a_reflection_child_registers_a_policy_and_writes_the_marker() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        let session = root.path().join("session");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        let commit_message = session.join("commit-message.txt");
        let marker = session.join(CHILD_CONFINEMENT_LOADED_FILENAME);
        let api = || {
            ExtensionApi::new(
                maho_ext_api::LoadedExtension::new(
                    "memory",
                    root.path().into(),
                    Default::default(),
                ),
                Default::default(),
                Default::default(),
                Default::default(),
            )
        };
        let read = |reflection: &'static str| {
            let memory_dir = worktree.to_string_lossy().into_owned();
            let commit = commit_message.to_string_lossy().into_owned();
            move |name: &str| match name {
                "SENPI_MEMORY_REFLECTION" => Some(reflection.to_owned()),
                "MEMORY_DIR" => Some(memory_dir.clone()),
                "COMMIT_MESSAGE_PATH" => Some(commit.clone()),
                _ => None,
            }
        };
        let mut child = api();
        register_child_write_confinement(&mut child, read("1"));
        assert_eq!(child.registered.filesystem_policies.len(), 1);
        assert!(marker.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_file(&marker).unwrap();
        let mut other = api();
        register_child_write_confinement(&mut other, read("0"));
        assert!(other.registered.filesystem_policies.is_empty());
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn an_input_file_is_readable_but_never_writable_and_enumeration_stays_in_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        let parent = root.path().join("repo");
        let session = root.path().join("session");
        for dir in [&worktree, &parent, &session] {
            std::fs::create_dir(dir).unwrap();
        }
        let transcript = session.join("transcript.jsonl");
        std::fs::write(&transcript, "payload").unwrap();
        let commit_message = session.join("commit-message.txt");
        let values = [
            ("SENPI_MEMORY_REFLECTION", "1".to_owned()),
            ("MEMORY_DIR", worktree.to_string_lossy().into_owned()),
            (
                "COMMIT_MESSAGE_PATH",
                commit_message.to_string_lossy().into_owned(),
            ),
            ("TRANSCRIPT_PATH", transcript.to_string_lossy().into_owned()),
        ];
        let policy = child_write_policy(|name| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
        })
        .expect("reflection child policy");
        assert!(!read_refused(&policy, &transcript).await);
        assert!(refused(&policy, &transcript).await);
        assert!(!read_refused(&policy, &worktree).await);
        let enumerate_refused = |path: std::path::PathBuf| {
            let policy = policy.clone();
            async move {
                check_filesystem_policy(
                    Some(&policy.check),
                    &path,
                    FilesystemOperation::Enumerate,
                    "find",
                )
                .await
                .is_err()
            }
        };
        assert!(!enumerate_refused(worktree.clone()).await);
        assert!(!enumerate_refused(worktree.join("system")).await);
        assert!(enumerate_refused(worktree.join(".git")).await);
        assert!(enumerate_refused(parent.clone()).await);
        assert!(enumerate_refused(session.clone()).await);
    }
}
