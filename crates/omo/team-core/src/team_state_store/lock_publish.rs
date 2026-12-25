use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::lock_record::{mark_lock_record_held, mark_lock_record_released};
pub use super::locks::{
    LockOpenErrorDeps, assert_retryable_lock_open_error, assert_retryable_lock_open_error_with,
};

/// Publishes a complete record atomically. The temp file is in the lock directory, so the hard
/// link either exposes the entire record or leaves no lock path for contenders to observe.
pub fn publish_lock_record(lock_path: &Path, record: &str) -> io::Result<bool> {
    publish_lock_record_with(lock_path, record, || {})
}

fn publish_lock_record_with(
    lock_path: &Path,
    record: &str,
    before_record_write: impl FnOnce(),
) -> io::Result<bool> {
    mark_lock_record_held(record);
    let mut temp_name = lock_path.as_os_str().to_owned();
    temp_name.push(format!(".tmp.{}", uuid::Uuid::new_v4()));
    let temp_path = PathBuf::from(temp_name);
    let published = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .and_then(|mut file| {
            before_record_write();
            file.write_all(record.as_bytes())?;
            drop(file);
            fs::hard_link(&temp_path, lock_path)
        });
    // Upstream deliberately ignores a temp unlink failure and preserves the publish result.
    let _ = fs::remove_file(&temp_path);
    if let Err(error) = published {
        mark_lock_record_released(record);
        assert_retryable_lock_open_error(lock_path, error)?;
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team_state_store::locks::{LockReclaimOutcome, reap_stale_lock_with_threshold};

    #[test]
    fn a_contender_never_observes_a_record_still_being_written() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("lock");

        let first = publish_lock_record_with(&path, "first\n1\n1\n", || {
            assert_eq!(
                reap_stale_lock_with_threshold(&path, 0).expect("reap"),
                LockReclaimOutcome::Absent
            );
            assert!(publish_lock_record(&path, "second\n2\n2\n").expect("second"));
        })
        .expect("first");

        assert!(!first);
        assert_eq!(fs::read_to_string(&path).expect("read"), "second\n2\n2\n");
        assert_eq!(fs::read_dir(root.path()).expect("read dir").count(), 1);
        mark_lock_record_released("second\n2\n2\n");
    }
}
