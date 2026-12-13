//! The key a session file is reserved under (senpi `rpc/session-path-key.ts`): one key for every spelling
//! of one file. A path whose directory is gone keeps its missing tail verbatim under the deepest ancestor
//! that still exists, so another session's deleted directory can never fail a listing or an open
//! (senpi#2206).
use std::path::{Path, PathBuf};

fn absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    // Lexical normalization, as node's `path.resolve` does.
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub fn canonical_session_path(path: &Path) -> PathBuf {
    let absolute_path = absolute(path);
    // A path under an unmounted automount trigger (macOS `/home`, `/net`) must never be probed here: this runs on the
    // host thread, and an automounter that does not answer would park it in the kernel, stopping every connection and
    // the heartbeat with it (senpi#7557). The answer comes from the last settled mount view, so nothing blocks.
    if let Some(trigger) = maho_machine_ops::automount_trigger_path_sync(&absolute_path) {
        return PathBuf::from(trigger);
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut existing = absolute_path.clone();
    while !existing.exists() {
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            return absolute_path;
        };
        missing.insert(0, name.to_owned());
        existing = parent.to_path_buf();
    }
    // node `realpathSync` never spells a Windows path with the `\\?\` verbatim prefix.
    match std::fs::canonicalize(&existing).map(maho_core::paths::strip_verbatim_prefix) {
        Ok(mut real) => {
            real.extend(missing);
            real
        }
        // A delete racing the existence check leaves the given spelling as the only one.
        Err(_) => absolute_path,
    }
}

/// The directory a session writes its transcript into is gone: it can never persist again.
pub fn session_directory_removed(session_file: &Path) -> bool {
    match absolute(session_file).parent() {
        Some(parent) => !parent.exists(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_tail_is_kept_under_the_real_ancestor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = maho_core::paths::strip_verbatim_prefix(
            std::fs::canonicalize(dir.path()).expect("canonical"),
        );
        let path = dir.path().join("gone").join("s.jsonl");
        assert_eq!(
            canonical_session_path(&path),
            real.join("gone").join("s.jsonl")
        );
        assert!(session_directory_removed(&path));
        assert!(!session_directory_removed(&dir.path().join("s.jsonl")));
    }

    #[tokio::test]
    async fn a_path_under_an_unmounted_automount_is_never_probed_on_the_host_thread() {
        // senpi#7557: this runs on the host thread, where a realpath into an automounter that does not answer parks
        // the process in the kernel. The default macOS map says `/home/<user>` sits under an autofs trigger, and the
        // session key answers that from the settled view without a single stat.
        let _guard = maho_machine_ops::answer_automount_triggers_from(
            || async { maho_machine_ops::darwin_default_mount_view() },
            Default::default(),
        );
        // One awaited lookup settles the view the synchronous answer reads.
        assert!(
            maho_machine_ops::automount_trigger_path("/home/nobody/state/s.jsonl")
                .await
                .is_some()
        );
        let key = canonical_session_path(Path::new("/home/nobody/state/s.jsonl"));
        assert_eq!(
            key,
            PathBuf::from("/System/Volumes/Data/home/nobody/state/s.jsonl"),
            "the trigger answers the resolved spelling, never a probe"
        );
    }

    #[cfg(unix)]
    #[test]
    fn every_spelling_of_one_file_has_one_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        std::fs::create_dir(&target).expect("mkdir");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert_eq!(
            canonical_session_path(&link.join("s.jsonl")),
            canonical_session_path(&target.join("..").join("target").join("s.jsonl"))
        );
    }
}
