//! Live completion deadline of a supervised run (`worker/ledger-deadline-reader.ts`).
//!
//! The parent reads the deadline from the run ledger on every state change instead of arming one
//! fixed timeout at launch: a queued supervisor has no deadline at all, and an admitted one carries
//! the deadline the supervisor rebased by the queue duration. The read runs inside timer and watcher
//! callbacks, where a failure would be a panic in the user's session, so a failed read (a torn or
//! missing file) keeps the last deadline it read and the next read retries. An unchanged ledger is
//! not read or parsed again, so an idle waiter pays one stat per check instead of a full read and
//! decode. "Unchanged" means the same device, inode, size, mtime and ctime on Unix. Other targets
//! have only size and the modified and created times (see `metadata_stamp`).

use std::path::{Path, PathBuf};

use super::run_artifacts::{ArtifactError, read_run_json};

fn ledger_file_stamp(path: &Path) -> Option<String> {
    std::fs::metadata(path)
        .ok()
        .map(|metadata| metadata_stamp(&metadata))
}

#[cfg(unix)]
fn metadata_stamp(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    let nanos = |seconds: i64, nanoseconds: i64| {
        i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds)
    };
    format!(
        "{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.size(),
        nanos(metadata.mtime(), metadata.mtime_nsec()),
        nanos(metadata.ctime(), metadata.ctime_nsec()),
    )
}

// Stable `std` exposes no file identity here, so this stamp is weaker than the Unix one: a rewrite
// of the same length within one timestamp tick keeps the stamp, and `created` can survive an atomic
// replace (NTFS name tunneling). The reader then returns the cached deadline until a later write
// changes the stamp.
#[cfg(not(unix))]
fn metadata_stamp(metadata: &std::fs::Metadata) -> String {
    let nanos = |time: std::io::Result<std::time::SystemTime>| {
        time.ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_nanos())
    };
    format!(
        "{}:{}:{}",
        metadata.len(),
        nanos(metadata.modified()),
        nanos(metadata.created()),
    )
}

/// Reads `runDir/ledger.json` and returns `deadlineAt + marginMs`, or `None` while the run is queued.
pub fn create_ledger_deadline_reader(
    run_dir: &Path,
    margin_ms: f64,
) -> impl FnMut() -> Option<f64> {
    ledger_deadline_reader(run_dir, margin_ms, read_run_json::<serde_json::Value>)
}

pub(super) fn ledger_deadline_reader<R>(
    run_dir: &Path,
    margin_ms: f64,
    mut read: R,
) -> impl FnMut() -> Option<f64>
where
    R: FnMut(&Path) -> Result<serde_json::Value, ArtifactError>,
{
    let ledger_path: PathBuf = run_dir.join("ledger.json");
    let mut last_read: Option<f64> = None;
    let mut last_stamp: Option<String> = None;
    move || {
        let stamp = ledger_file_stamp(&ledger_path);
        if stamp.is_some() && stamp == last_stamp {
            return last_read;
        }
        match read(&ledger_path) {
            Ok(current) => {
                if current["queued"] == true {
                    last_read = None;
                } else if let Some(deadline) = current["deadlineAt"]
                    .as_f64()
                    .filter(|deadline| deadline.is_finite())
                {
                    last_read = Some(deadline + margin_ms);
                }
                last_stamp = stamp;
            }
            Err(_) => {
                last_stamp = None;
            }
        }
        last_read
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn write(run_dir: &Path, value: serde_json::Value) {
        super::super::run_artifacts::write_run_json_atomic(
            &run_dir.join("ledger.json"),
            &value,
            0o600,
        )
        .unwrap();
    }

    #[test]
    fn a_queued_run_has_no_deadline_and_an_admitted_one_adds_the_margin() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            serde_json::json!({"version":1,"queued":true,"deadlineAt":100.0}),
        );
        let mut read = create_ledger_deadline_reader(root.path(), 5.0);
        assert_eq!(read(), None);
        write(
            root.path(),
            serde_json::json!({"version":1,"queued":false,"deadlineAt":100.0}),
        );
        assert_eq!(read(), Some(105.0));
    }

    #[test]
    fn a_successful_but_invalid_ledger_read_preserves_the_last_deadline() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), serde_json::json!({"deadlineAt":100.0}));
        let mut read = create_ledger_deadline_reader(root.path(), 5.0);
        assert_eq!(read(), Some(105.0));
        write(root.path(), serde_json::json!({"deadlineAt":"invalid"}));
        assert_eq!(read(), Some(105.0));
    }

    #[test]
    fn a_failed_read_keeps_the_last_good_deadline() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            serde_json::json!({"version":1,"deadlineAt":100.0}),
        );
        let mut read = create_ledger_deadline_reader(root.path(), 5.0);
        assert_eq!(read(), Some(105.0));
        std::fs::write(root.path().join("ledger.json"), "{torn").unwrap();
        assert_eq!(read(), Some(105.0));
        std::fs::remove_file(root.path().join("ledger.json")).unwrap();
        assert_eq!(read(), Some(105.0));
    }

    #[test]
    fn the_reader_is_usable_from_a_shared_callback() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            serde_json::json!({"version":1,"deadlineAt":7.0}),
        );
        let read = RefCell::new(create_ledger_deadline_reader(root.path(), 1.0));
        assert_eq!((read.borrow_mut())(), Some(8.0));
    }

    #[test]
    fn an_unchanged_ledger_is_decoded_once() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            serde_json::json!({"version":1,"queued":false,"deadlineAt":300.0}),
        );
        let reads = std::cell::Cell::new(0u32);
        let mut read = ledger_deadline_reader(root.path(), 5.0, |path: &Path| {
            reads.set(reads.get() + 1);
            read_run_json::<serde_json::Value>(path)
        });
        assert_eq!(read(), Some(305.0));
        assert_eq!(read(), Some(305.0));
        assert_eq!(read(), Some(305.0));
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn a_rewritten_ledger_is_decoded_again() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            serde_json::json!({"version":1,"queued":true,"deadlineAt":100.0}),
        );
        let reads = std::cell::Cell::new(0u32);
        let mut read = ledger_deadline_reader(root.path(), 5.0, |path: &Path| {
            reads.set(reads.get() + 1);
            read_run_json::<serde_json::Value>(path)
        });
        assert_eq!(read(), None);
        write(
            root.path(),
            serde_json::json!({"version":1,"queued":false,"deadlineAt":400.0}),
        );
        assert_eq!(read(), Some(405.0));
        assert_eq!(reads.get(), 2);
    }
}
