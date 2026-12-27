//! The key a session file is reserved under (senpi `rpc/session-path-key.ts`): one key for every spelling
//! of one file. A path whose directory is gone keeps its missing tail verbatim under the deepest ancestor
//! that still exists, so another session's deleted directory can never fail a listing or an open
//! (senpi#2206).
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long one component probe or the final realpath may take before it counts as missing (senpi
/// `withResolutionDeadline` over `RESOLUTION_DEADLINE`).
const RESOLUTION_DEADLINE: Duration = maho_machine_ops::RESOLUTION_DEADLINE;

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

/// [`canonical_session_path`] resolved off the caller's thread (senpi `canonicalSessionPathAsync`, senpi#4565):
/// the same key, with every check bounded by the resolution deadline, so a hung mount yields the given spelling's key
/// instead of parking the caller.
pub async fn canonical_session_path_async(path: &Path) -> PathBuf {
    canonical_session_path_probed(path, |candidate| async move {
        tokio::fs::metadata(candidate).await.map(|_| ())
    })
    .await
}

/// [`canonical_session_path_async`] over `probe`, which answers whether one component exists and is raced against the
/// resolution deadline.
///
/// NATIVE-DIVERGENCE(senpi `canonicalSessionPathAsync` reads a probe that missed the deadline as a missing component
/// and probes its parent next): the first component that does not answer ends the walk with the given spelling. Every
/// parent under a hung mount hangs the same way, and a timed-out probe keeps its blocking `stat` thread, so walking on
/// would cost one deadline and one parked thread per component instead of a single deadline.
async fn canonical_session_path_probed<P, F>(path: &Path, probe: P) -> PathBuf
where
    P: Fn(PathBuf) -> F,
    F: std::future::Future<Output = std::io::Result<()>>,
{
    let absolute_path = absolute(path);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut existing = absolute_path.clone();
    loop {
        // A component under an unmounted automount trigger names nothing on this machine: it is missing, unprobed.
        if maho_machine_ops::automount_trigger_path_sync(&existing).is_none() {
            match maho_machine_ops::with_resolution_deadline(
                probe(existing.clone()),
                RESOLUTION_DEADLINE,
            )
            .await
            {
                Ok(Ok(())) => break,
                Ok(Err(_)) => {}
                Err(_) => return absolute_path,
            }
        }
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            return absolute_path;
        };
        missing.insert(0, name.to_owned());
        existing = parent.to_path_buf();
    }
    // A realpath that does not answer inside the deadline leaves the given spelling standing alone.
    let real = maho_machine_ops::with_resolution_deadline(
        tokio::fs::canonicalize(&existing),
        RESOLUTION_DEADLINE,
    )
    .await;
    match real {
        Ok(Ok(real)) => {
            let mut real = maho_core::paths::strip_verbatim_prefix(real);
            real.extend(missing);
            real
        }
        // A delete racing the existence check leaves the given spelling as the only one, and so does a probe that
        // never answered.
        Ok(Err(_)) | Err(_) => absolute_path,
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

    #[cfg(not(windows))]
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

    #[tokio::test]
    async fn the_async_key_answers_the_synchronous_one_and_keeps_a_missing_tail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let present = dir.path().join("s.jsonl");
        std::fs::write(&present, "").expect("write");
        assert_eq!(
            canonical_session_path_async(&present).await,
            canonical_session_path(&present)
        );
        let gone = dir.path().join("gone").join("s.jsonl");
        assert_eq!(
            canonical_session_path_async(&gone).await,
            canonical_session_path(&gone)
        );
    }

    // A hung mount costs one deadline, not one per component: the first probe that never answers ends the walk with the
    // given spelling, and no parent is probed after it.
    #[tokio::test(start_paused = true)]
    async fn a_component_that_never_answers_ends_the_walk_after_one_deadline() {
        let path = Path::new("/hung-mount/a/b/s.jsonl");
        let probes = std::cell::Cell::new(0_usize);
        let started = tokio::time::Instant::now();
        let key = canonical_session_path_probed(path, |_| {
            probes.set(probes.get() + 1);
            std::future::pending::<std::io::Result<()>>()
        })
        .await;
        assert_eq!(key, absolute(path));
        assert_eq!(probes.get(), 1);
        let waited = started.elapsed();
        assert!(
            waited >= RESOLUTION_DEADLINE && waited < RESOLUTION_DEADLINE * 2,
            "{waited:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_async_key_resolves_every_spelling_of_one_file_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        std::fs::create_dir(&target).expect("mkdir");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert_eq!(
            canonical_session_path_async(&link.join("s.jsonl")).await,
            canonical_session_path_async(&target.join("..").join("target").join("s.jsonl")).await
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
