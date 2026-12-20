//! Per-attempt deadline evidence shared by the supervisor and the child bootstrap
//! (upstream `supervisor-deadline.ts`).
//!
//! The run directory is unique to the run, but retries reuse it, so the marker names the
//! attempt and its hard deadline. Either clock can fire first. Publish before signalling: an
//! empty file is complete at exclusive creation, even if the writer dies before the other
//! process gets CPU. The marker contains no PID or signal target.

use super::run_artifacts::RunLaunchManifest;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Debug)]
pub struct SupervisorDeadline {
    path: PathBuf,
    observed: Arc<AtomicBool>,
}

impl SupervisorDeadline {
    pub fn new(run_dir: &Path, attempt: u32, hard_deadline_at: f64) -> Self {
        Self {
            path: run_dir.join(format!("deadline-{attempt}-{hard_deadline_at}.reached")),
            observed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The marker path, for test fixtures that stand in for one enforcer.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Records that this attempt's deadline was reached. Idempotent across both enforcers:
    /// an existing marker is the same evidence. An inaccessible path is an error.
    pub fn record(&self) -> std::io::Result<()> {
        if self.observed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&self.path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        self.observed.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Whether either enforcer recorded this attempt's deadline. An unreadable marker path is
    /// an error, never evidence of an in-time exit.
    pub fn fired(&self) -> std::io::Result<bool> {
        if self.observed.load(Ordering::SeqCst) {
            return Ok(true);
        }
        match std::fs::symlink_metadata(&self.path) {
            Ok(_) => {
                self.observed.store(true, Ordering::SeqCst);
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// The deadline evidence for the manifest's admitted attempt (upstream `supervisorDeadline`).
pub fn supervisor_deadline(run_dir: &Path, manifest: &RunLaunchManifest) -> SupervisorDeadline {
    SupervisorDeadline::new(run_dir, manifest.attempt, manifest.hard_deadline_at)
}

#[cfg(test)]
#[path = "supervisor_deadline_tests.rs"]
mod tests;
