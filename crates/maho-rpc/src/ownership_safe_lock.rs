use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("Legacy lock directory is present at {0}")]
    LegacyLockArtifact(PathBuf),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

pub struct LockRetries {
    pub retries: u32,
    pub min_timeout: Duration,
    pub max_timeout: Duration,
}

impl Default for LockRetries {
    fn default() -> Self {
        Self {
            retries: 100,
            min_timeout: Duration::from_millis(20),
            max_timeout: Duration::from_millis(100),
        }
    }
}

pub struct OwnershipSafeLock {
    database: Option<rusqlite::Connection>,
}

impl OwnershipSafeLock {
    pub fn release(&mut self) -> Result<(), LockError> {
        let Some(database) = self.database.take() else {
            return Ok(());
        };
        let result = database.execute_batch("COMMIT;");
        drop(database);
        result.map_err(Into::into)
    }
}

fn is_busy_rusqlite(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(code, _) => {
            matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) || error.to_string().to_lowercase().contains("busy")
                || error.to_string().to_lowercase().contains("locked")
        }
        _ => {
            let message = error.to_string().to_lowercase();
            message.contains("busy") || message.contains("locked")
        }
    }
}

pub fn is_busy(error: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(lock_error) = error.downcast_ref::<LockError>() {
        return match lock_error {
            LockError::Sqlite(sqlite) => is_busy_rusqlite(sqlite),
            _ => {
                let message = lock_error.to_string().to_lowercase();
                message.contains("busy") || message.contains("locked")
            }
        };
    }
    if let Some(sqlite_error) = error.downcast_ref::<rusqlite::Error>() {
        return is_busy_rusqlite(sqlite_error);
    }
    let message = error.to_string().to_lowercase();
    message.contains("busy") || message.contains("locked")
}

fn reject_legacy_directory(path: &Path) -> Result<(), LockError> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Err(LockError::LegacyLockArtifact(path.into())),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub async fn acquire_ownership_safe_lock(
    path: &Path,
    retries: LockRetries,
) -> Result<OwnershipSafeLock, LockError> {
    let deadline = tokio::time::Instant::now() + retries.max_timeout * retries.retries;
    loop {
        reject_legacy_directory(path)?;
        let per_connection_deadline =
            deadline.min(tokio::time::Instant::now() + retries.max_timeout);
        let acquired = async {
            let database = rusqlite::Connection::open(path).map_err(LockError::Sqlite)?;
            begin_exclusive(&database, per_connection_deadline).await?;
            Ok::<_, LockError>(database)
        }
        .await;
        match acquired {
            Ok(database) => {
                return Ok(OwnershipSafeLock {
                    database: Some(database),
                });
            }
            Err(error) => {
                reject_legacy_directory(path)?;
                if is_busy(&error) && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(
                        retries
                            .min_timeout
                            .min(deadline.saturating_duration_since(tokio::time::Instant::now()))
                            .max(Duration::from_millis(1)),
                    )
                    .await;
                } else {
                    return Err(error);
                }
            }
        }
    }
}

async fn begin_exclusive(
    database: &rusqlite::Connection,
    deadline: tokio::time::Instant,
) -> Result<(), LockError> {
    database
        .execute_batch("PRAGMA busy_timeout = 0;")
        .map_err(LockError::Sqlite)?;
    let mut wait_ms = 1u64;
    loop {
        match database.execute_batch("BEGIN EXCLUSIVE;") {
            Ok(()) => return Ok(()),
            Err(error) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if !is_busy_rusqlite(&error) || remaining <= Duration::ZERO {
                    return Err(LockError::Sqlite(error));
                }
                let delay = Duration::from_millis(wait_ms).min(remaining);
                tokio::time::sleep(delay).await;
                wait_ms = wait_ms.saturating_mul(2);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn immediate() -> LockRetries {
        LockRetries {
            retries: 0,
            min_timeout: Duration::ZERO,
            max_timeout: Duration::ZERO,
        }
    }

    #[tokio::test]
    async fn sqlite_exclusive_lock_blocks_contender_and_release_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("daemon.lock");
        let mut held = acquire_ownership_safe_lock(&path, immediate())
            .await
            .unwrap();
        assert!(matches!(
            acquire_ownership_safe_lock(&path, immediate()).await,
            Err(LockError::Sqlite(_))
        ));
        held.release().unwrap();
        held.release().unwrap();
        let mut successor = acquire_ownership_safe_lock(&path, immediate())
            .await
            .unwrap();
        successor.release().unwrap();
        assert!(path.exists());
    }

    #[tokio::test]
    async fn yields_on_a_busy_database_so_the_same_event_loop_can_release_the_holder() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("shared.lock");
        let mut release = acquire_ownership_safe_lock(&path, LockRetries::default())
            .await
            .unwrap();
        let waiting = tokio::spawn({
            let path = path.clone();
            async move { acquire_ownership_safe_lock(&path, LockRetries::default()).await }
        });
        tokio::task::yield_now().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            release.release().unwrap();
            let mut successor = waiting.await.expect("waiter task").expect("successor");
            successor.release().unwrap();
        })
        .await
        .expect("the waiter must yield so the holder can release");
    }

    #[tokio::test]
    async fn refuses_a_zero_retry_contender_without_disturbing_the_owner() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("once.lock");
        let mut release = acquire_ownership_safe_lock(&path, LockRetries::default())
            .await
            .unwrap();
        for _ in 0..2 {
            let refused = acquire_ownership_safe_lock(&path, immediate())
                .await
                .err()
                .expect("busy refusal");
            assert!(is_busy(&refused), "{refused}");
        }
        release.release().unwrap();
        let mut next = acquire_ownership_safe_lock(&path, immediate())
            .await
            .expect("free after release");
        next.release().unwrap();
    }

    #[tokio::test]
    async fn expires_a_contended_attempt_without_releasing_the_other_connection() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("expiry.lock");
        let mut release = acquire_ownership_safe_lock(&path, LockRetries::default())
            .await
            .unwrap();
        let contended = LockRetries {
            retries: 1,
            min_timeout: Duration::from_millis(20),
            max_timeout: Duration::from_millis(5),
        };
        let refused = acquire_ownership_safe_lock(&path, contended)
            .await
            .err()
            .expect("busy refusal");
        assert!(is_busy(&refused), "{refused}");
        let refused = acquire_ownership_safe_lock(&path, immediate())
            .await
            .err()
            .expect("still held");
        assert!(is_busy(&refused), "{refused}");
        release.release().unwrap();
        let mut next = acquire_ownership_safe_lock(&path, immediate())
            .await
            .expect("free after release");
        next.release().unwrap();
    }

    #[tokio::test]
    async fn directory_artifact_is_typed_and_never_removed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("legacy");
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            acquire_ownership_safe_lock(&path, immediate()).await,
            Err(LockError::LegacyLockArtifact(_))
        ));
        assert!(path.is_dir());
    }
}
