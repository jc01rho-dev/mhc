use std::fmt;
use std::rc::Rc;

use crate::internal::posix_path::to_posix_path;
use crate::loader::paths::process_env;
use crate::loader::types::OmoConfigEnv;
use crate::writer::types::{FsError, OmoConfigEdit, OmoConfigWriteFileSystem, StdWriteFileSystem};

pub const DEFAULT_LEASE_DURATION_MS: i64 = 30_000;
pub const GUARD_LEASE_DURATION_MS: i64 = 1_000;
pub const LIVE_OWNER_STALE_LEASE_MULTIPLIER: i64 = 2;
pub const MUTATION_GUARD_RETRY_DELAYS_MS: [u64; 5] = [2, 4, 8, 16, 32];

pub type MigrationEnvironment = OmoConfigEnv;

pub trait MigrationClock {
    fn now(&self) -> i64;
    /// Waits between attempts; a test clock answers at once instead of sleeping.
    fn sleep(&self, milliseconds: u64) {
        std::thread::sleep(std::time::Duration::from_millis(milliseconds));
    }
}

impl<F: Fn() -> i64> MigrationClock for F {
    fn now(&self) -> i64 {
        self()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultMigrationClock;

impl MigrationClock for DefaultMigrationClock {
    fn now(&self) -> i64 {
        jiff::Timestamp::now().as_millisecond()
    }
}

pub trait ProcessLiveness {
    fn is_alive(&self, pid: u32) -> bool;
}

impl<F: Fn(u32) -> bool> ProcessLiveness for F {
    fn is_alive(&self, pid: u32) -> bool {
        self(pid)
    }
}

pub fn default_is_process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: FFI boundary: kill accepts an integer PID and signal 0 only probes existence.
        let result = unsafe { libc::kill(pid, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit_handle: i32, pid: u32) -> *mut c_void;
            fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
            fn GetLastError() -> u32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        // SAFETY: FFI boundary: OpenProcess accepts scalar arguments; null is checked below.
        let handle = unsafe { OpenProcess(0x1000, 0, pid) };
        if handle.is_null() {
            // SAFETY: FFI boundary: GetLastError takes no pointers and reads thread-local state.
            return unsafe { GetLastError() } != 87; // ERROR_INVALID_PARAMETER => ESRCH
        }
        let mut exit_code = 0u32;
        // SAFETY: FFI boundary: handle is open and exit_code is a live aligned u32 output.
        let queried = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
        // SAFETY: Double free: this owned OpenProcess handle is closed exactly once.
        unsafe { CloseHandle(handle) };
        queried == 0 || exit_code == 259 // STILL_ACTIVE
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

pub fn default_pid() -> u32 {
    std::process::id()
}

pub trait MigrationFileSystem: OmoConfigWriteFileSystem {
    fn replace_if_contents_match(
        &self,
        path: &str,
        expected: &str,
        content: &str,
    ) -> Result<bool, FsError>;
    fn remove_if_contents_match(&self, path: &str, expected: &str) -> Result<bool, FsError>;
}

/// Moves a file aside and puts it back unless the path was claimed meanwhile, so a lock is
/// never removed or replaced on the strength of a check that another writer has already passed.
/// The swap is one rename: a reader sees either the old file or none, never half of one.
fn take_aside(normalized: &str, tag: &str) -> Result<Option<String>, FsError> {
    let tombstone = format!("{normalized}.{tag}-{}", uuid::Uuid::new_v4());
    match std::fs::rename(normalized, &tombstone) {
        Ok(()) => Ok(Some(tombstone)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(FsError::from_io(error, normalized)),
    }
}
/// Creates the path with `content` only when it is free; `create_new` refuses an existing file
/// the way a hard link does, which keeps this working on filesystems without links.
fn create_exclusive(path: &str, content: &str) -> Result<bool, FsError> {
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            file.write_all(content.as_bytes())
                .map_err(|error| FsError::from_io(error, path))?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(FsError::from_io(error, path)),
    }
}
/// Publishes `content` at `path` unless the path was claimed meanwhile. A link is the direct
/// way; where the filesystem refuses links, an exclusive create says the same thing.
fn publish(tombstone: &str, path: &str, content: &str) -> Result<bool, FsError> {
    match std::fs::hard_link(tombstone, path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(_) => create_exclusive(path, content),
    }
}
/// Puts the file back when the path is still free. The moved-aside file is kept whenever it
/// could not be put back, so the content is never lost.
fn restore_unless_claimed(tombstone: &str, normalized: &str, content: &str) -> Result<(), FsError> {
    publish(tombstone, normalized, content)?;
    let _ = std::fs::remove_file(tombstone);
    Ok(())
}

impl MigrationFileSystem for StdWriteFileSystem {
    fn replace_if_contents_match(
        &self,
        path: &str,
        expected: &str,
        content: &str,
    ) -> Result<bool, FsError> {
        let normalized = to_posix_path(path);
        let Some(tombstone) = take_aside(&normalized, "replacing")? else {
            return Ok(false);
        };
        let current = match std::fs::read_to_string(&tombstone) {
            Ok(current) => current,
            Err(error) => {
                // The moved-aside file stays where it is: its content could not be read back.
                return Err(FsError::from_io(error, &tombstone));
            }
        };
        if current != expected {
            restore_unless_claimed(&tombstone, &normalized, &current)?;
            return Ok(false);
        }
        if let Err(error) = std::fs::write(&tombstone, content) {
            let _ = restore_unless_claimed(&tombstone, &normalized, &current);
            return Err(FsError::from_io(error, &tombstone));
        }
        let published = publish(&tombstone, &normalized, content)?;
        let _ = std::fs::remove_file(&tombstone);
        Ok(published)
    }

    fn remove_if_contents_match(&self, path: &str, expected: &str) -> Result<bool, FsError> {
        let normalized = to_posix_path(path);
        let Some(tombstone) = take_aside(&normalized, "removing")? else {
            return Ok(false);
        };
        let current = match std::fs::read_to_string(&tombstone) {
            Ok(current) => current,
            Err(error) => {
                // The moved-aside file stays where it is: its content could not be read back.
                return Err(FsError::from_io(error, &tombstone));
            }
        };
        if current == expected {
            let _ = std::fs::remove_file(&tombstone);
            return Ok(true);
        }
        restore_unless_claimed(&tombstone, &normalized, &current)?;
        Ok(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationSourceDescriptor {
    pub backup_path: Option<String>,
    pub path: String,
}

impl MigrationSourceDescriptor {
    pub fn new(path: impl Into<String>) -> Self {
        MigrationSourceDescriptor {
            backup_path: None,
            path: path.into(),
        }
    }

    pub fn with_backup(path: impl Into<String>, backup_path: impl Into<String>) -> Self {
        MigrationSourceDescriptor {
            backup_path: Some(backup_path.into()),
            path: path.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedMigrationSource {
    pub backup_path: Option<String>,
    pub path: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MigrationTransformResult {
    pub diagnostics: Vec<String>,
    pub document: serde_json::Value,
}

impl From<serde_json::Value> for MigrationTransformResult {
    fn from(document: serde_json::Value) -> Self {
        MigrationTransformResult {
            diagnostics: Vec::new(),
            document,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MigrationMode {
    #[default]
    Merge,
    ReplaceTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationBoundary {
    JournalWritten,
    TargetWritten,
    TargetRecorded,
    SourceMoved,
    SourceRecorded,
}

impl MigrationBoundary {
    pub const fn as_str(self) -> &'static str {
        match self {
            MigrationBoundary::JournalWritten => "journal-written",
            MigrationBoundary::TargetWritten => "target-written",
            MigrationBoundary::TargetRecorded => "target-recorded",
            MigrationBoundary::SourceMoved => "source-moved",
            MigrationBoundary::SourceRecorded => "source-recorded",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationStatus {
    Locked,
    Migrated,
    Planned,
    Skipped,
}

impl MigrationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            MigrationStatus::Locked => "locked",
            MigrationStatus::Migrated => "migrated",
            MigrationStatus::Planned => "planned",
            MigrationStatus::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationBatchStatus {
    Completed,
    Locked,
}

impl MigrationBatchStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            MigrationBatchStatus::Completed => "completed",
            MigrationBatchStatus::Locked => "locked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationBackupMove {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MigrationPreview {
    pub backup_moves: Vec<MigrationBackupMove>,
    pub target_path: String,
    pub transform: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MigrationRunResult {
    pub diagnostics: Vec<String>,
    pub journal_resumed: bool,
    pub target_backup_path: Option<String>,
    pub preview: Option<MigrationPreview>,
    pub status: MigrationStatus,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MigrationBatchRunResult {
    pub journal_resumed: bool,
    pub resumed_target_backup_path: Option<String>,
    pub results: Vec<MigrationRunResult>,
    pub status: MigrationBatchStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationError {
    Validation { target_path: String, detail: String },
    Transaction(String),
    Lock(String),
    Crash(String),
    Fs(String),
}

impl fmt::Display for MigrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrationError::Validation {
                target_path,
                detail,
            } => {
                write!(
                    formatter,
                    "Migration validation failed for {target_path}: {detail}"
                )
            }
            MigrationError::Transaction(message) => write!(formatter, "{message}"),
            MigrationError::Lock(message) => write!(formatter, "{message}"),
            MigrationError::Crash(message) => write!(formatter, "{message}"),
            MigrationError::Fs(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for MigrationError {}

impl From<FsError> for MigrationError {
    fn from(error: FsError) -> Self {
        MigrationError::Fs(error.message)
    }
}

impl MigrationError {
    pub fn validation(target_path: impl Into<String>, detail: impl Into<String>) -> Self {
        MigrationError::Validation {
            target_path: target_path.into(),
            detail: detail.into(),
        }
    }

    pub fn transaction(message: impl Into<String>) -> Self {
        MigrationError::Transaction(message.into())
    }

    pub fn lock(message: impl Into<String>) -> Self {
        MigrationError::Lock(message.into())
    }

    pub fn crash(message: impl Into<String>) -> Self {
        MigrationError::Crash(message.into())
    }
}

pub struct MigrationTargetWriterInput<'a> {
    pub backup_path: Option<&'a str>,
    pub edits: &'a [OmoConfigEdit],
    pub env: &'a MigrationEnvironment,
    pub file_system: &'a dyn MigrationFileSystem,
    pub target_path: &'a str,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationTargetWriteResult {
    pub backup_path: Option<String>,
}

pub type MigrationTargetWriter<'a> = dyn Fn(MigrationTargetWriterInput<'_>) -> Result<MigrationTargetWriteResult, MigrationError>
    + 'a;

pub type MigrationTransform<'a> =
    dyn Fn(&[LoadedMigrationSource]) -> Result<MigrationTransformResult, MigrationError> + 'a;

pub type MigrationBoundaryHook<'a> = dyn Fn(MigrationBoundary) -> Result<(), MigrationError> + 'a;

pub type AfterMigrationsHook<'a> = dyn Fn(&[MigrationRunResult]) + 'a;

pub type MigrationShouldRun<'a> = dyn Fn(&serde_json::Value) -> bool + 'a;

pub struct MigrationPlan<'a> {
    pub id: String,
    pub mode: MigrationMode,
    /// Content gate evaluated against the current target before anything is written. A plan that
    /// returns false is skipped whole: no journal, no backup, no target write, and no `_migrations`
    /// marker, so a config the migration has nothing to do to is left byte-identical.
    pub should_run: Option<Rc<MigrationShouldRun<'a>>>,
    pub sources: Vec<MigrationSourceDescriptor>,
    pub target_path: String,
    pub transform: Box<MigrationTransform<'a>>,
}

pub struct RunMigrationOptions<'a> {
    pub clock: Option<&'a dyn MigrationClock>,
    pub env: Option<MigrationEnvironment>,
    pub file_system: Option<&'a dyn MigrationFileSystem>,
    pub id: String,
    pub is_process_alive: Option<Box<dyn Fn(u32) -> bool + 'a>>,
    pub lease_duration_ms: Option<i64>,
    pub mode: MigrationMode,
    pub on_boundary: Option<Box<MigrationBoundaryHook<'a>>>,
    pub pid: Option<u32>,
    /// Content gate forwarded into the single discovered plan; see [`MigrationPlan::should_run`].
    pub should_run: Option<Rc<MigrationShouldRun<'a>>>,
    pub sources: Vec<MigrationSourceDescriptor>,
    pub target_path: String,
    pub transform: Box<MigrationTransform<'a>>,
    pub write_target: Option<&'a MigrationTargetWriter<'a>>,
}

pub struct RunMigrationsOptions<'a> {
    pub after_migrations: Option<Box<AfterMigrationsHook<'a>>>,
    pub clock: Option<&'a dyn MigrationClock>,
    pub discover: Box<dyn Fn() -> Vec<MigrationPlan<'a>> + 'a>,
    pub dry_run: bool,
    pub env: Option<MigrationEnvironment>,
    pub file_system: Option<&'a dyn MigrationFileSystem>,
    pub is_process_alive: Option<Box<dyn Fn(u32) -> bool + 'a>>,
    pub lease_duration_ms: Option<i64>,
    pub on_boundary: Option<Box<MigrationBoundaryHook<'a>>>,
    pub pid: Option<u32>,
    pub write_target: Option<&'a MigrationTargetWriter<'a>>,
}

pub fn default_migration_env() -> MigrationEnvironment {
    process_env()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claim_between_take_aside_and_restore_wins_and_keeps_the_other_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = format!("{}/lock", dir.path().to_string_lossy());
        std::fs::write(&path, "old").expect("write");
        let tombstone = take_aside(&path, "removing")
            .expect("take aside")
            .expect("moved aside");
        assert!(!std::path::Path::new(&path).exists());

        // Another writer claims the path while the file sits aside.
        std::fs::write(&path, "new").expect("claim");
        restore_unless_claimed(&tombstone, &path, "old").expect("restore");

        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "new",
            "the file that claimed the path is left alone"
        );
        assert!(
            !std::path::Path::new(&tombstone).exists(),
            "the moved-aside file is gone once it could not be put back"
        );
    }
}
