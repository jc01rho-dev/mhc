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

struct Roots {
    root: PathBuf,
    commit_message: Option<PathBuf>,
    dream: bool,
}

const FACTS_DIR: &str = "notes/facts/";
const NEVER_CHANGED: [&str; 2] = ["system/agreements.md", "system/boundaries.md"];

impl Roots {
    fn allows(&self, target: &Path) -> bool {
        if self.commit_message.as_deref() == Some(target) {
            return true;
        }
        let Ok(relative) = target.strip_prefix(&self.root) else {
            return false;
        };
        relative
            .components()
            .next()
            .is_some_and(|first| !first.as_os_str().eq_ignore_ascii_case(".git"))
    }

    fn repository_path(&self, target: &Path) -> String {
        target
            .strip_prefix(&self.root)
            .map(|relative| {
                relative
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .unwrap_or_default()
    }

    /// Why this run may not do that to a file it can reach, or None (#16207).
    fn protection(&self, action: &str, target: &Path) -> Option<String> {
        let path = self.repository_path(target);
        let lowered = path.to_lowercase();
        if !self.dream && lowered.starts_with(FACTS_DIR) {
            return Some(format!(
                "{path}: only the facts writer and dreams change {FACTS_DIR}. Put what you learned into another note."
            ));
        }
        if !target.exists() {
            return None;
        }
        if action == "create" {
            return Some(format!(
                "{path} already exists, and `write` only creates new files. Change it with `edit` or remove it with `apply_patch`."
            ));
        }
        if std::fs::metadata(target).is_ok_and(|metadata| metadata.is_file())
            && std::fs::read_to_string(target).is_ok_and(|content| is_read_only_note(&content))
        {
            return Some(format!(
                "{path} is marked read_only: true and stays as it is."
            ));
        }
        None
    }
}

fn is_read_only_note(content: &str) -> bool {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let Some((header, _)) = memory_core::memfs::split_frontmatter(&normalized) else {
        return false;
    };
    header.lines().any(|line| {
        let Some(rest) = line.strip_prefix("read_only:") else {
            return false;
        };
        matches!(
            rest.trim_matches([' ', '\t']),
            "true" | "\"true\"" | "'true'"
        )
    })
}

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
    let roots = std::fs::canonicalize(&memory_dir).ok().map(|root| Roots {
        root,
        commit_message: read("COMMIT_MESSAGE_PATH")
            .and_then(|path| canonical_file(Path::new(&path))),
        dream: read("OMO_MEMORY_RUN_KIND").as_deref() == Some("dream"),
    });
    Some(FilesystemPolicy {
        check: Arc::new(move |request| {
            let decision = if request.operation != FilesystemOperation::Write {
                FilesystemPolicyDecision::Allow
            } else if let Some(roots) = roots.as_ref()
                && roots.allows(&request.canonical_path)
            {
                if roots.commit_message.as_deref() == Some(request.canonical_path.as_path()) {
                    if request.tool_name == "write" || request.tool_name == "edit" {
                        FilesystemPolicyDecision::Allow
                    } else {
                        FilesystemPolicyDecision::Deny {
                            reason: "The commit message file cannot be deleted or moved; overwrite it with `write`."
                                .to_string(),
                        }
                    }
                } else if NEVER_CHANGED.contains(
                    &roots
                        .repository_path(&request.canonical_path)
                        .to_lowercase()
                        .as_str(),
                ) {
                    FilesystemPolicyDecision::Deny {
                        reason: format!(
                            "{} may not be changed, deleted, or moved by a reflection child.",
                            roots.repository_path(&request.canonical_path)
                        ),
                    }
                } else {
                    let action = if request.tool_name == "write" {
                        "create"
                    } else {
                        "change"
                    };
                    match roots.protection(action, &request.canonical_path) {
                        None => FilesystemPolicyDecision::Allow,
                        Some(reason) => FilesystemPolicyDecision::Deny { reason },
                    }
                }
            } else {
                FilesystemPolicyDecision::Deny {
                    reason: format!(
                        "Writes outside this run's memory worktree are refused: {} is not under MEMORY_DIR={memory_dir}. Make the change under MEMORY_DIR (the same repository-relative path), and the harness commits it.",
                        request.canonical_path.display()
                    ),
                }
            };
            Box::pin(async move { Ok(decision) })
        }),
        denied_roots: None,
        prunes_below: None,
        excludes_entry: None,
    })
}

/// Registers the reflection child's write policy; a no-op outside such a child.
pub fn register_child_write_confinement(
    api: &mut ExtensionApi,
    read: impl Fn(&str) -> Option<String>,
) {
    if let Some(policy) = child_write_policy(read) {
        api.register_filesystem_policy(policy);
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
        // Reads are not confined.
        let read = canonicalize_filesystem_path(&parent).await.unwrap();
        assert!(
            check_filesystem_policy(
                Some(&policy.check),
                &read,
                FilesystemOperation::Read,
                "read"
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn a_reflection_child_without_a_resolvable_worktree_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        let policy = policy_for(&missing, &root.path().join("commit-message.txt"));

        assert!(refused(&policy, &missing.join("note.md")).await);
    }

    fn policy_for_kind(memory_dir: &Path, commit_message: &Path, kind: &str) -> FilesystemPolicy {
        let values = [
            ("SENPI_MEMORY_REFLECTION", "1".to_owned()),
            ("OMO_MEMORY_RUN_KIND", kind.to_owned()),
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

    #[tokio::test]
    async fn a_reflection_child_keeps_existing_notes_read_only_notes_and_facts() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        std::fs::create_dir_all(worktree.join("notes/facts")).unwrap();
        std::fs::write(worktree.join("notes/topic.md"), "existing\n").unwrap();
        std::fs::write(
            worktree.join("notes/locked.md"),
            "---\ndescription: Locked\nread_only: true\n---\n\nbody\n",
        )
        .unwrap();
        std::fs::write(worktree.join("notes/facts/2026-12.md"), "fact\n").unwrap();
        let commit_message = root.path().join("commit-message.txt");
        let policy = policy_for_kind(&worktree, &commit_message, "reflection");

        let decision = check_filesystem_policy(
            Some(&policy.check),
            &canonicalize_filesystem_path(&worktree.join("notes/topic.md"))
                .await
                .unwrap(),
            FilesystemOperation::Write,
            "write",
        )
        .await;
        assert!(decision.is_err(), "write must not replace an existing note");
        let decision = check_filesystem_policy(
            Some(&policy.check),
            &canonicalize_filesystem_path(&worktree.join("notes/locked.md"))
                .await
                .unwrap(),
            FilesystemOperation::Write,
            "edit",
        )
        .await;
        assert!(decision.is_err(), "read_only note stays as it is");
        let decision = check_filesystem_policy(
            Some(&policy.check),
            &canonicalize_filesystem_path(&worktree.join("notes/facts/2026-12.md"))
                .await
                .unwrap(),
            FilesystemOperation::Write,
            "edit",
        )
        .await;
        assert!(decision.is_err(), "only a dream changes notes/facts/");
        let allowed = check_filesystem_policy(
            Some(&policy.check),
            &canonicalize_filesystem_path(&worktree.join("notes/new.md"))
                .await
                .unwrap(),
            FilesystemOperation::Write,
            "write",
        )
        .await;
        assert!(allowed.is_ok(), "a new note is allowed");
        for protected in ["system/agreements.md", "system/boundaries.md"] {
            let path = worktree.join(protected);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "---\ndescription: Protected\n---\n\nbody\n").unwrap();
            let denied = check_filesystem_policy(
                Some(&policy.check),
                &canonicalize_filesystem_path(&path).await.unwrap(),
                FilesystemOperation::Write,
                "apply_patch",
            )
            .await;
            assert!(denied.is_err(), "{protected} must stay protected");
        }
        let commit_message_ok = check_filesystem_policy(
            Some(&policy.check),
            &canonicalize_filesystem_path(&commit_message).await.unwrap(),
            FilesystemOperation::Write,
            "write",
        )
        .await;
        assert!(
            commit_message_ok.is_ok(),
            "write may set the commit message"
        );
        let commit_message_patch = check_filesystem_policy(
            Some(&policy.check),
            &canonicalize_filesystem_path(&commit_message).await.unwrap(),
            FilesystemOperation::Write,
            "apply_patch",
        )
        .await;
        assert!(
            commit_message_patch.is_err(),
            "apply_patch may not delete or move the commit message"
        );

        let dream = policy_for_kind(&worktree, &commit_message, "dream");
        let dream_facts = check_filesystem_policy(
            Some(&dream.check),
            &canonicalize_filesystem_path(&worktree.join("notes/facts/2026-12.md"))
                .await
                .unwrap(),
            FilesystemOperation::Write,
            "edit",
        )
        .await;
        assert!(dream_facts.is_ok(), "a dream may change notes/facts/");
    }

    #[test]
    fn other_processes_get_no_policy() {
        assert!(child_write_policy(|_| None).is_none());
    }

    #[tokio::test]
    async fn a_reflection_child_may_overwrite_an_existing_commit_message() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let commit_message = root.path().join("commit-message.txt");
        std::fs::write(&commit_message, "earlier\n").unwrap();
        let policy = policy_for(&worktree, &commit_message);

        let allowed = check_filesystem_policy(
            Some(&policy.check),
            &canonicalize_filesystem_path(&commit_message).await.unwrap(),
            FilesystemOperation::Write,
            "write",
        )
        .await;
        assert!(
            allowed.is_ok(),
            "write may overwrite an existing commit message"
        );
        let denied = check_filesystem_policy(
            Some(&policy.check),
            &canonicalize_filesystem_path(&commit_message).await.unwrap(),
            FilesystemOperation::Write,
            "apply_patch",
        )
        .await;
        assert!(
            denied.is_err(),
            "apply_patch may not delete or move the commit message"
        );
    }
}
