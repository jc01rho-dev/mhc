//! Port of `worker/child-write-confinement.ts`: a reflection or dream child may write only inside its
//! own worktree (`MEMORY_DIR`), outside its `.git`, plus the commit message file the harness reads.
//!
//! The child sees absolute paths of the parent memory repository in its transcript; an edit there lands
//! outside the run, which then ends `no_changes` and leaves the parent dirty, so every later memory
//! write is refused. The OS sandbox does not run under `sandbox: "off"`, an unavailable sandbox under
//! `"auto"`, or on Windows; this filesystem policy holds everywhere. The composition registers it
//! before its disabled gate, so it holds in a child that loads extensions with omo switched off.
//!
//! Inside the worktree it also keeps existing notes (#16207): `write` only creates files, a note marked
//! `read_only: true` stays as it is, and only a dream changes `notes/facts/`. `revert_file` takes an edit
//! back to the run's launch commit and `delete_file` deletes, so neither needs an empty `write`.
//!
//! `apply_patch` writes without asking the filesystem policy, and a policy request could not tell its
//! deletes and moves from edits, so the same rules judge its patch before the call runs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use maho_ext_api::{
    EventKind, EventResult, ExtensionApi, ExtensionEvent, FilesystemPolicy, ToolCallEventResult,
    ToolDefinition, ToolError, ToolResult,
};
use maho_tools::FilesystemPolicyDecision;
use maho_tools::filesystem_policy::{
    FilesystemOperation, canonicalize_filesystem_path, lexical_walk_path,
};
use maho_tools::path_utils::{expand_shell_path, home_variable};
use memory_core::reflection::completion_protected::NEVER_DELETED;

pub const CHILD_CONFINEMENT_LOADED_FILENAME: &str = "confinement-loaded";

const FACTS_DIR: &str = "notes/facts/";
const APPLY_PATCH_TOOL_NAME: &str = "apply_patch";
const REVERT_FILE_TOOL_NAME: &str = "revert_file";
const DELETE_FILE_TOOL_NAME: &str = "delete_file";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtectionAction {
    Create,
    Change,
    Delete,
}

#[derive(Clone)]
struct Roots {
    root: PathBuf,
    commit_message: Option<PathBuf>,
    inputs: Vec<PathBuf>,
    dream: bool,
    base_sha: Option<String>,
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
            || self.commit_message.as_deref() == Some(target)
            || self.inside_tree(target)
            || self.inputs.iter().any(|path| path.as_path() == target)
    }

    fn repository_path(&self, target: &Path) -> Option<String> {
        target
            .strip_prefix(&self.root)
            .ok()
            .map(|relative| relative.to_string_lossy().replace('\\', "/"))
    }

    /// Why this run may not do that to that file, or `None`.
    fn write_refusal(
        &self,
        memory_dir: &str,
        action: ProtectionAction,
        target: &Path,
    ) -> Option<String> {
        if !self.allows_write(target) {
            return Some(refusal_message(memory_dir, target));
        }
        self.protection(action, target)
    }

    /// Why this run may not do that to a file it can reach, or `None`.
    fn protection(&self, action: ProtectionAction, target: &Path) -> Option<String> {
        if self.commit_message.as_deref() == Some(target) {
            return (action == ProtectionAction::Delete).then(|| {
                "The commit message file cannot be deleted or moved; overwrite it with `write`."
                    .to_string()
            });
        }
        let path = self.repository_path(target)?;
        if !self.dream && path.to_ascii_lowercase().starts_with(FACTS_DIR) {
            return Some(format!(
                "{path}: only the facts writer and dreams change {FACTS_DIR}. Put what you learned into another note."
            ));
        }
        if std::fs::symlink_metadata(target).is_err() {
            return None;
        }
        if action == ProtectionAction::Create {
            return Some(format!(
                "{path} already exists, and `write` only creates new files. Change it with `edit`, take your changes back with `revert_file`, or remove it with `delete_file`."
            ));
        }
        if action == ProtectionAction::Delete
            && NEVER_DELETED.contains(&path.to_ascii_lowercase().as_str())
        {
            return Some(format!("{path} may not be deleted or moved."));
        }
        if std::fs::symlink_metadata(target).is_ok_and(|metadata| metadata.is_file())
            && std::fs::read(target)
                .is_ok_and(|bytes| is_read_only_note(&String::from_utf8_lossy(&bytes)))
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
    let header = memory_core::memfs::split_frontmatter(&normalized)
        .map(|(header, _)| header)
        .unwrap_or_default();
    header.lines().any(|line| {
        let Some(rest) = line.strip_prefix("read_only:") else {
            return false;
        };
        let value = rest.trim();
        let value = value
            .strip_prefix('"')
            .or_else(|| value.strip_prefix('\''))
            .unwrap_or(value);
        let value = value
            .strip_suffix('"')
            .or_else(|| value.strip_suffix('\''))
            .unwrap_or(value);
        value == "true"
    })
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

fn child_write_roots(read: &dyn Fn(&str) -> Option<String>) -> Option<Arc<Roots>> {
    let memory_dir = read("MEMORY_DIR").unwrap_or_default();
    let inputs: Vec<PathBuf> = INPUT_ENV_NAMES
        .iter()
        .filter_map(|name| read(name))
        .filter_map(|path| canonical_file(Path::new(&path)))
        .collect();
    std::fs::canonicalize(&memory_dir).ok().map(|root| {
        Arc::new(Roots {
            root,
            commit_message: read("COMMIT_MESSAGE_PATH")
                .and_then(|path| canonical_file(Path::new(&path))),
            inputs,
            dream: read("SENPI_MEMORY_DREAM").as_deref() == Some("1"),
            base_sha: read("MEMORY_BASE_SHA"),
        })
    })
}

fn refusal_message(memory_dir: &str, target: &Path) -> String {
    format!(
        "Writes outside this run's memory worktree are refused: {} is not under MEMORY_DIR={memory_dir}. Make the change under MEMORY_DIR (the same repository-relative path), and the harness commits it.",
        target.display()
    )
}

fn policy_for_roots(roots: Option<Arc<Roots>>, memory_dir: String) -> FilesystemPolicy {
    let exclude_roots = roots.clone();
    FilesystemPolicy {
        check: Arc::new(move |request| {
            let decision = match request.operation {
                FilesystemOperation::Write => match roots.as_ref() {
                    None => FilesystemPolicyDecision::Deny {
                        reason: refusal_message(&memory_dir, &request.canonical_path),
                    },
                    Some(roots) => {
                        let action = if request.tool_name == "write" {
                            ProtectionAction::Create
                        } else {
                            ProtectionAction::Change
                        };
                        match roots.write_refusal(&memory_dir, action, &request.canonical_path) {
                            Some(reason) => FilesystemPolicyDecision::Deny { reason },
                            None => FilesystemPolicyDecision::Allow,
                        }
                    }
                },
                FilesystemOperation::Read | FilesystemOperation::Enumerate => {
                    let allowed = roots
                        .as_ref()
                        .is_some_and(|roots| roots.allows_read(&request.canonical_path));
                    if allowed {
                        FilesystemPolicyDecision::Allow
                    } else {
                        FilesystemPolicyDecision::Deny {
                            reason: format!(
                                "Reads outside this run's memory worktree and its input files are refused: {} is not under MEMORY_DIR={memory_dir}. For a memory file, read the same repository-relative path under MEMORY_DIR.",
                                request.canonical_path.display()
                            ),
                        }
                    }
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
    }
}

/// What each header of an `apply_patch` patch does to the file it names; a move deletes its source.
fn patch_writes(patch: &str) -> Vec<(ProtectionAction, String)> {
    let patch = patch.replace("\r\n", "\n").replace('\r', "\n");
    let mut writes: Vec<(ProtectionAction, String)> = Vec::new();
    for line in patch.split('\n') {
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            writes.push((ProtectionAction::Create, path.to_owned()));
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            writes.push((ProtectionAction::Change, path.to_owned()));
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            writes.push((ProtectionAction::Delete, path.to_owned()));
        } else if let Some(path) = line.strip_prefix("*** Move to: ")
            && !path.is_empty()
        {
            if let Some((source, _)) = writes.last_mut() {
                *source = ProtectionAction::Delete;
            }
            writes.push((ProtectionAction::Create, path.to_owned()));
        }
    }
    writes
}

/// Why this run may not apply that patch, or `None`. Paths resolve as `apply_patch` resolves them.
async fn patch_refusal(
    roots: Option<&Roots>,
    memory_dir: &str,
    cwd: &Path,
    patch: &str,
) -> Option<String> {
    for (action, path) in patch_writes(patch) {
        let path = lexical_walk_path(&cwd.join(expand_shell_path(&path, home_variable)));
        let target = match canonicalize_filesystem_path(&path).await {
            Ok(target) => target,
            Err(error) => return Some(error.to_string()),
        };
        let reason = match roots {
            Some(roots) => roots.write_refusal(memory_dir, action, &target),
            None => Some(refusal_message(memory_dir, &target)),
        };
        if reason.is_some() {
            return reason;
        }
    }
    None
}

fn register_patch_guard(api: &mut ExtensionApi, roots: Option<Arc<Roots>>, memory_dir: String) {
    api.on(
        EventKind::ToolCall,
        Arc::new(move |event, context| {
            let patch = match event {
                ExtensionEvent::ToolCall(call) if call.tool_name == APPLY_PATCH_TOOL_NAME => call
                    .input
                    .as_str()
                    .or_else(|| call.input.get("input").and_then(serde_json::Value::as_str))
                    .map(str::to_owned),
                _ => None,
            };
            let roots = roots.clone();
            let memory_dir = memory_dir.clone();
            let cwd = context.cwd.clone();
            Box::pin(async move {
                let Some(patch) = patch else {
                    return Ok(EventResult::None);
                };
                let reason = patch_refusal(roots.as_deref(), &memory_dir, &cwd, &patch).await;
                Ok(reason.map_or(EventResult::None, |reason| {
                    EventResult::ToolCall(ToolCallEventResult {
                        block: Some(true),
                        reason: Some(reason),
                        terminate: None,
                    })
                }))
            })
        }),
    );
}

/// The write policy of a reflection child, `None` in every other process. A child whose `MEMORY_DIR`
/// cannot be resolved may write nothing.
#[cfg(test)]
fn child_write_policy(read: impl Fn(&str) -> Option<String>) -> Option<FilesystemPolicy> {
    if read("SENPI_MEMORY_REFLECTION").as_deref() != Some("1") {
        return None;
    }
    let memory_dir = read("MEMORY_DIR").unwrap_or_default();
    let roots = child_write_roots(&read);
    Some(policy_for_roots(roots, memory_dir))
}

fn real_target(root: &Path, path: &str) -> PathBuf {
    // `..` is applied before the lookup, so it cannot climb out through a directory that is missing.
    let absolute = lexical_walk_path(&root.join(path));
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut existing = absolute.as_path();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(existing) {
            let mut resolved = canonical;
            for part in missing.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        let Some(name) = existing.file_name() else {
            return absolute;
        };
        missing.push(name.to_os_string());
        match existing.parent() {
            Some(parent) => existing = parent,
            None => return absolute,
        }
    }
}

fn git_output(roots: &Roots, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = std::process::Command::new("git")
        .arg("--literal-pathspecs")
        .args(args)
        .current_dir(&roots.root)
        .output()
        .map_err(|error| format!("git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

/// The file's content in the commit this run started from, or `None` when it is not in it.
fn launch_content(roots: &Roots, relative: &str) -> Result<Option<Vec<u8>>, String> {
    let Some(base_sha) = roots.base_sha.as_deref() else {
        return Err("the run's launch commit is unknown".to_string());
    };
    let listed = git_output(roots, &["ls-tree", "-z", base_sha, "--", relative])?;
    if listed.is_empty() {
        return Ok(None);
    }
    let header_end = listed
        .iter()
        .position(|byte| *byte == b'\t')
        .unwrap_or(listed.len());
    let header = String::from_utf8_lossy(&listed[..header_end]).into_owned();
    let mut parts = header.split(' ');
    let mode = parts.next().unwrap_or_default();
    let kind = parts.next().unwrap_or_default();
    let id = parts.next().unwrap_or_default();
    // A symlink is a blob too (mode 120000), and its content is the path it points to.
    if !mode.starts_with("100") || kind != "blob" {
        return Err(format!("{relative} is not a file."));
    }
    git_output(roots, &["cat-file", "blob", id]).map(Some)
}

fn revert_file(roots: &Roots, target: &Path) -> Result<String, String> {
    if roots.commit_message.as_deref() == Some(target) {
        return Err("The commit message file is not part of the memory repository.".to_string());
    }
    let Some(relative) = roots.repository_path(target) else {
        return Err(refusal_message(&roots.root.to_string_lossy(), target));
    };
    let current = std::fs::symlink_metadata(target).ok();
    if current.as_ref().is_some_and(|metadata| !metadata.is_file()) {
        return Err(format!("{relative} is not a file."));
    }
    if let Some(content) = launch_content(roots, &relative)? {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(target, content).map_err(|error| error.to_string())?;
        return Ok(format!(
            "Restored {relative} to what it was when this run started."
        ));
    }
    if current.is_none() {
        return Err(format!(
            "{relative} did not exist when this run started, and does not now."
        ));
    }
    std::fs::remove_file(target).map_err(|error| error.to_string())?;
    Ok(format!("Removed {relative}, which this run had created."))
}

fn delete_file(roots: &Roots, target: &Path) -> Result<String, String> {
    if let Some(reason) = roots.protection(ProtectionAction::Delete, target) {
        return Err(reason);
    }
    let Some(relative) = roots.repository_path(target) else {
        return Err(refusal_message(&roots.root.to_string_lossy(), target));
    };
    let metadata =
        std::fs::symlink_metadata(target).map_err(|_| format!("{relative} does not exist."))?;
    if !metadata.is_file() {
        return Err(format!("{relative} is not a file."));
    }
    std::fs::remove_file(target).map_err(|error| error.to_string())?;
    Ok(format!("Deleted {relative}."))
}

fn file_tool_parameters() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Path of the file, absolute or relative to MEMORY_DIR"
            }
        },
        "required": ["path"]
    })
}

fn file_tool(
    name: &'static str,
    description: &'static str,
    roots: Arc<Roots>,
    run: fn(&Roots, &Path) -> Result<String, String>,
) -> ToolDefinition {
    ToolDefinition::new(
        name,
        description,
        file_tool_parameters(),
        Arc::new(move |call| {
            let roots = Arc::clone(&roots);
            let path = call
                .params
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            Box::pin(async move {
                let Some(path) = path else {
                    return Err(ToolError::Message(format!("{name}: `path` is required")));
                };
                let target = real_target(&roots.root, &path);
                if !roots.allows_write(&target) {
                    return Err(ToolError::Message(refusal_message(
                        &roots.root.to_string_lossy(),
                        &target,
                    )));
                }
                run(&roots, &target)
                    .map(ToolResult::text)
                    .map_err(ToolError::Message)
            })
        }),
    )
}

/// Registers the reflection child's write policy; a no-op outside such a child.
pub fn register_child_write_confinement(
    api: &mut ExtensionApi,
    read: impl Fn(&str) -> Option<String>,
) {
    if read("SENPI_MEMORY_REFLECTION").as_deref() != Some("1") {
        return;
    }
    let memory_dir = read("MEMORY_DIR").unwrap_or_default();
    let roots = child_write_roots(&read);
    api.register_filesystem_policy(policy_for_roots(roots.clone(), memory_dir.clone()));
    register_patch_guard(api, roots.clone(), memory_dir);
    if let Some(roots) = roots {
        api.register_tool(file_tool(
            REVERT_FILE_TOOL_NAME,
            "Take back every change this run made to one memory file: restores it to its content at the start of the run, or removes it if this run created it.",
            Arc::clone(&roots),
            revert_file,
        ));
        api.register_tool(file_tool(
            DELETE_FILE_TOOL_NAME,
            "Delete one memory file.",
            roots,
            delete_file,
        ));
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use maho_tools::filesystem_policy::check_filesystem_policy;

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

    async fn refused_by(policy: &FilesystemPolicy, path: &Path, tool_name: &str) -> Option<String> {
        check_filesystem_policy(
            Some(&policy.check),
            path,
            FilesystemOperation::Write,
            tool_name,
        )
        .await
        .err()
        .map(|error| error.to_string())
    }

    async fn read_refused(policy: &FilesystemPolicy, path: &Path) -> bool {
        check_filesystem_policy(Some(&policy.check), path, FilesystemOperation::Read, "read")
            .await
            .is_err()
    }

    fn roots_for(memory_dir: &Path, commit_message: &Path) -> Arc<Roots> {
        Arc::new(Roots {
            root: std::fs::canonicalize(memory_dir).expect("canonical memory dir"),
            commit_message: Some(
                commit_message
                    .parent()
                    .map(|parent| {
                        std::fs::canonicalize(parent)
                            .expect("canonical message parent")
                            .join(commit_message.file_name().expect("message name"))
                    })
                    .expect("message parent"),
            ),
            inputs: Vec::new(),
            dream: false,
            base_sha: None,
        })
    }

    fn policy_for(memory_dir: &Path, commit_message: &Path) -> FilesystemPolicy {
        let roots = roots_for(memory_dir, commit_message);
        policy_for_roots(Some(roots), memory_dir.to_string_lossy().into_owned())
    }

    #[test]
    fn a_bare_commit_message_name_is_in_the_working_directory() {
        assert_eq!(
            canonical_file(Path::new("commit-message.txt")),
            Some(
                std::env::current_dir()
                    .and_then(std::fs::canonicalize)
                    .expect("cwd")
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
        let policy = policy_for_roots(None, missing.to_string_lossy().into_owned());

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

    #[tokio::test]
    async fn write_only_creates_and_read_only_notes_and_facts_stay_as_they_are() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        let session = root.path().join("session");
        std::fs::create_dir_all(worktree.join("notes/facts")).unwrap();
        std::fs::create_dir_all(worktree.join("system")).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(
            worktree.join("notes/locked.md"),
            "---\ndescription: locked\nread_only: true\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(worktree.join("notes/topic.md"), "topic\n").unwrap();
        std::fs::write(worktree.join("notes/facts/2026-12.md"), "- fact\n").unwrap();
        let policy = policy_for(&worktree, &session.join("commit-message.txt"));

        assert!(!refused(&policy, &worktree.join("notes/new.md")).await);
        let reason = refused_by(&policy, &worktree.join("notes/topic.md"), "write")
            .await
            .expect("write on an existing note is refused");
        assert!(reason.contains("already exists"), "{reason}");
        assert!(
            refused_by(&policy, &worktree.join("notes/topic.md"), "edit")
                .await
                .is_none(),
            "an existing note is changed with edit"
        );
        let reason = refused_by(&policy, &worktree.join("notes/locked.md"), "edit")
            .await
            .expect("a read_only note stays");
        assert!(reason.contains("read_only"), "{reason}");
        let reason = refused_by(&policy, &worktree.join("notes/facts/2026-12.md"), "edit")
            .await
            .expect("only the facts writer and dreams change facts");
        assert!(reason.contains("facts writer"), "{reason}");
    }

    #[tokio::test]
    async fn a_read_only_note_with_invalid_utf8_bytes_stays_protected() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        let session = root.path().join("session");
        std::fs::create_dir_all(worktree.join("notes")).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(
            worktree.join("notes/binary-locked.md"),
            b"---\ndescription: Locked\nread_only: true\n---\n\n\xffbody\n",
        )
        .unwrap();
        let policy = policy_for(&worktree, &session.join("commit-message.txt"));

        let reason = refused_by(&policy, &worktree.join("notes/binary-locked.md"), "edit")
            .await
            .expect("a read_only note stays protected even with a non-UTF-8 body");
        assert!(reason.contains("read_only"), "{reason}");
    }

    #[tokio::test]
    async fn a_dream_may_change_facts_and_delete_a_note_but_keeps_agreements() {
        let root = tempfile::tempdir().unwrap();
        let raw_worktree = root.path().join("worktree");
        let session = root.path().join("session");
        std::fs::create_dir_all(raw_worktree.join("notes/facts")).unwrap();
        std::fs::create_dir_all(raw_worktree.join("system")).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        let worktree = std::fs::canonicalize(&raw_worktree).expect("canonical worktree");
        std::fs::write(worktree.join("notes/facts/2026-12.md"), "- fact\n").unwrap();
        std::fs::write(worktree.join("system/agreements.md"), "- agreement\n").unwrap();
        let roots = Arc::new(Roots {
            dream: true,
            ..(*roots_for(&worktree, &session.join("commit-message.txt"))).clone()
        });
        let policy = policy_for_roots(
            Some(Arc::clone(&roots)),
            worktree.to_string_lossy().into_owned(),
        );

        assert!(
            refused_by(&policy, &worktree.join("notes/facts/2026-12.md"), "edit")
                .await
                .is_none()
        );
        assert!(
            refused_by(&policy, &worktree.join("system/agreements.md"), "edit")
                .await
                .is_none(),
            "agreements may be edited; only deletion is refused"
        );
        let reason = delete_file(&roots, &worktree.join("system/agreements.md"))
            .expect_err("agreements may not be deleted");
        assert!(reason.contains("may not be deleted"), "{reason}");
        assert_eq!(
            delete_file(&roots, &worktree.join("notes/facts/2026-12.md")).expect("delete"),
            "Deleted notes/facts/2026-12.md."
        );
        assert!(!worktree.join("notes/facts/2026-12.md").exists());
    }

    /// A repository whose launch commit holds what `seed` writes, and the roots of a run started there.
    fn launched_repo(root: &Path, seed: impl FnOnce(&Path)) -> (PathBuf, Arc<Roots>) {
        let raw_repo = root.join("worktree");
        let session = root.join("session");
        std::fs::create_dir_all(&raw_repo).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        let repo = std::fs::canonicalize(&raw_repo).expect("canonical repo");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .expect("git");
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        seed(&repo);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "seed",
        ]);
        let roots = Arc::new(Roots {
            base_sha: Some(git(&["rev-parse", "HEAD"])),
            ..(*roots_for(&repo, &session.join("commit-message.txt"))).clone()
        });
        (repo, roots)
    }

    #[test]
    fn revert_file_restores_a_changed_note_and_removes_a_new_one() {
        let root = tempfile::tempdir().unwrap();
        let (repo, roots) = launched_repo(root.path(), |repo| {
            std::fs::write(repo.join("notes.md"), "before\n").unwrap();
        });
        std::fs::write(repo.join("notes.md"), "after\n").unwrap();
        std::fs::write(repo.join("fresh.md"), "new\n").unwrap();

        assert_eq!(
            revert_file(&roots, &repo.join("notes.md")).expect("revert"),
            "Restored notes.md to what it was when this run started."
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("notes.md")).unwrap(),
            "before\n"
        );
        assert_eq!(
            revert_file(&roots, &repo.join("fresh.md")).expect("remove"),
            "Removed fresh.md, which this run had created."
        );
        assert!(!repo.join("fresh.md").exists());
        assert!(revert_file(&roots, &repo.join("fresh.md")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn revert_file_never_writes_through_or_restores_a_symlink_or_a_directory() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let (repo, roots) = launched_repo(root.path(), |repo| {
            std::fs::write(repo.join("notes.md"), "before\n").unwrap();
            symlink("notes.md", repo.join("link.md")).unwrap();
        });
        let note = repo.join("notes.md");
        let outside = root.path().join("outside.md");

        std::fs::remove_file(repo.join("link.md")).unwrap();
        let reason = revert_file(&roots, &repo.join("link.md"))
            .expect_err("a symlink of the launch commit is not a file");
        assert!(reason.contains("is not a file"), "{reason}");
        assert!(!repo.join("link.md").exists());

        std::fs::remove_file(&note).unwrap();
        symlink(&outside, &note).unwrap();
        assert_eq!(
            real_target(&repo, "notes.md"),
            note,
            "a dangling link resolves to itself"
        );
        let reason = revert_file(&roots, &note).expect_err("a symlink is not written through");
        assert!(reason.contains("is not a file"), "{reason}");
        assert!(!outside.exists());

        std::fs::remove_file(&note).unwrap();
        std::fs::create_dir(&note).unwrap();
        let reason = revert_file(&roots, &note).expect_err("a directory is not replaced");
        assert!(reason.contains("is not a file"), "{reason}");
        assert!(note.is_dir());
    }

    #[tokio::test]
    async fn a_file_tool_applies_parent_segments_before_it_judges_the_path() {
        let root = tempfile::tempdir().unwrap();
        let raw_worktree = root.path().join("worktree");
        let session = root.path().join("session");
        for dir in [
            &raw_worktree.join("notes/facts"),
            &raw_worktree.join(".git"),
            &session,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let worktree = std::fs::canonicalize(&raw_worktree).expect("canonical worktree");
        std::fs::write(worktree.join("notes/topic.md"), "topic\n").unwrap();
        std::fs::write(worktree.join("notes/facts/2026-12.md"), "- fact\n").unwrap();
        std::fs::write(worktree.join(".git/config"), "config\n").unwrap();
        std::fs::write(root.path().join("outside.md"), "outside\n").unwrap();
        let roots = roots_for(&worktree, &session.join("commit-message.txt"));
        assert_eq!(
            real_target(&roots.root, "missing/./../notes/topic.md"),
            worktree.join("notes/topic.md")
        );
        assert_eq!(real_target(&roots.root, "missing/.."), worktree);

        let tool = file_tool(DELETE_FILE_TOOL_NAME, "", roots, delete_file);
        for (path, deleted) in [
            ("missing/../notes/facts/2026-12.md", false),
            ("missing/../.git/config", false),
            ("missing/../../outside.md", false),
            ("missing/../notes/topic.md", true),
        ] {
            let result = (tool.execute)(maho_tools::definition::ToolCall {
                id: "call",
                params: serde_json::json!({"path": path}),
                signal: Default::default(),
                on_update: None,
                context: None,
            })
            .await;
            assert_eq!(result.is_ok(), deleted, "{path}");
        }
        assert!(worktree.join("notes/facts/2026-12.md").exists());
        assert!(worktree.join(".git/config").exists());
        assert!(root.path().join("outside.md").exists());
        assert!(!worktree.join("notes/topic.md").exists());
    }

    #[tokio::test]
    async fn apply_patch_deletes_and_moves_are_judged_as_deletions() {
        let root = tempfile::tempdir().unwrap();
        let raw_worktree = root.path().join("worktree");
        let session = root.path().join("session");
        for dir in [
            &raw_worktree.join("notes"),
            &raw_worktree.join("system"),
            &session,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let worktree = std::fs::canonicalize(&raw_worktree).expect("canonical worktree");
        for note in ["system/agreements.md", "system/boundaries.md", "notes/a.md"] {
            std::fs::write(worktree.join(note), "text\n").unwrap();
        }
        let message = session.join("commit-message.txt");
        std::fs::write(&message, "message\n").unwrap();
        let message = message.to_string_lossy().into_owned();
        let mut api = ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", worktree.clone(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        register_child_write_confinement(&mut api, |name| match name {
            "SENPI_MEMORY_REFLECTION" | "SENPI_MEMORY_DREAM" => Some("1".to_owned()),
            "MEMORY_DIR" => Some(worktree.to_string_lossy().into_owned()),
            "COMMIT_MESSAGE_PATH" => Some(message.clone()),
            _ => None,
        });
        let handler = api.registered.handlers[&EventKind::ToolCall][0].clone();
        let mut context = crate::commands::test_support::extension_context(Default::default());
        context.cwd = worktree.clone();
        let update = "@@\n-text\n+changed";
        let message_reason = "commit message file cannot be deleted or moved";
        for (body, refusal) in [
            (
                "*** Delete File: system/agreements.md".to_owned(),
                Some("system/agreements.md may not be deleted or moved"),
            ),
            (
                "*** Update File: missing/../system/boundaries.md\n*** Move to: notes/b.md"
                    .to_owned(),
                Some("system/boundaries.md may not be deleted or moved"),
            ),
            (format!("*** Delete File: {message}"), Some(message_reason)),
            (
                format!("*** Update File: {message}\n*** Move to: notes/b.md"),
                Some(message_reason),
            ),
            (
                "*** Add File: notes/a.md\n+new".to_owned(),
                Some("already exists"),
            ),
            (
                "*** Add File: ../outside.md\n+new".to_owned(),
                Some("Writes outside"),
            ),
            (
                format!("*** Update File: system/agreements.md\n{update}"),
                None,
            ),
            (
                format!("*** Update File: notes/a.md\n*** Move to: notes/b.md\n{update}"),
                None,
            ),
            ("*** Delete File: notes/a.md".to_owned(), None),
            (format!("*** Add File: {message}\n+new"), None),
        ] {
            let patch = format!("*** Begin Patch\n{body}\n*** End Patch");
            let mut event = ExtensionEvent::ToolCall(maho_ext_api::ToolCallEvent {
                tool_call_id: "call".into(),
                tool_name: APPLY_PATCH_TOOL_NAME.into(),
                input: serde_json::json!({"input": patch}),
                parent_tool_call_id: None,
            });
            let reason = match handler(&mut event, &context).await.unwrap() {
                EventResult::ToolCall(result) => {
                    assert_eq!(result.block, Some(true), "{body}");
                    result.reason
                }
                _ => None,
            };
            match refusal {
                Some(expected) => {
                    let reason = reason.unwrap_or_else(|| panic!("{body} is refused"));
                    assert!(reason.contains(expected), "{body}: {reason}");
                }
                None => assert!(reason.is_none(), "{body}: {reason:?}"),
            }
        }
    }
}
