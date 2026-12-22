//! Port of `packages/memory-core/src/reflection/park-file.ts`.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::machine::{ReflectionOutcome, ReservedRun};
use super::park::{
    ReflectionFailureSignal, ReflectionParkState, ReflectionParkStateError,
    apply_reflection_park_failure, is_automatic_reflection_request, parse_reflection_park_state,
};

pub const PARK_FILENAME: &str = "park.json";

#[derive(Debug, Clone, PartialEq)]
pub struct ReflectionParkTransition {
    pub state: ReflectionParkState,
    pub parked: bool,
    pub just_parked: bool,
}

#[derive(Debug)]
pub enum ReflectionParkFileError {
    Io(io::Error),
    InvalidJson(serde_json::Error),
    InvalidState(ReflectionParkStateError),
}

impl std::fmt::Display for ReflectionParkFileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::InvalidJson(error) => error.fmt(formatter),
            Self::InvalidState(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ReflectionParkFileError {}

pub fn is_unreadable_reflection_park_state(error: &ReflectionParkFileError) -> bool {
    matches!(
        error,
        ReflectionParkFileError::InvalidJson(_) | ReflectionParkFileError::InvalidState(_)
    )
}

pub fn read_reflection_park_file(
    reflection_dir: &Path,
) -> Result<ReflectionParkState, ReflectionParkFileError> {
    let bytes = match std::fs::read(reflection_dir.join(PARK_FILENAME)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ReflectionParkState::default());
        }
        Err(error) => return Err(ReflectionParkFileError::Io(error)),
    };
    let value: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&bytes))
        .map_err(ReflectionParkFileError::InvalidJson)?;
    if value.is_null() {
        return Ok(ReflectionParkState::default());
    }
    parse_reflection_park_state(&value).map_err(ReflectionParkFileError::InvalidState)
}

/// Writers must hold the reflection scheduler lock; atomic reads need no lock.
pub struct ReflectionParkFile {
    reflection_dir: PathBuf,
}

impl ReflectionParkFile {
    pub fn new(reflection_dir: &Path) -> Self {
        Self {
            reflection_dir: reflection_dir.to_owned(),
        }
    }

    pub fn read(&self) -> io::Result<ReflectionParkState> {
        match read_reflection_park_file(&self.reflection_dir) {
            Ok(state) => Ok(state),
            Err(
                ReflectionParkFileError::InvalidJson(_) | ReflectionParkFileError::InvalidState(_),
            ) => Ok(ReflectionParkState::default()),
            Err(ReflectionParkFileError::Io(error)) => Err(error),
        }
    }

    pub fn write(&self, state: &ReflectionParkState) -> io::Result<()> {
        let path = self.reflection_dir.join(PARK_FILENAME);
        if state.parked_at.is_none() && state.streak == 0.0 {
            return unlink_if_present(&path);
        }
        write_private_json_atomic(&path, state)
    }

    pub fn transition(
        &self,
        active: Option<&ReservedRun>,
        run_id: &str,
        outcome: ReflectionOutcome,
        failure: Option<&ReflectionFailureSignal>,
        now: &str,
    ) -> io::Result<ReflectionParkTransition> {
        self.transition_with_drop(active, run_id, outcome, failure, false, now)
    }

    pub fn transition_with_drop(
        &self,
        active: Option<&ReservedRun>,
        run_id: &str,
        outcome: ReflectionOutcome,
        failure: Option<&ReflectionFailureSignal>,
        all_entries_dropped: bool,
        now: &str,
    ) -> io::Result<ReflectionParkTransition> {
        let before = self.read()?;
        if outcome == ReflectionOutcome::NoChanges && all_entries_dropped {
            return Ok(ReflectionParkTransition {
                parked: before.parked_at.is_some(),
                just_parked: false,
                state: before,
            });
        }
        if matches!(
            outcome,
            ReflectionOutcome::Merged | ReflectionOutcome::NoChanges
        ) {
            if before.parked_at.is_some() || before.streak > 0.0 {
                self.write(&ReflectionParkState::default())?;
            }
            return Ok(ReflectionParkTransition {
                state: ReflectionParkState::default(),
                parked: false,
                just_parked: false,
            });
        }
        let automatic = active.is_some_and(|run| is_automatic_reflection_request(&run.request));
        if outcome == ReflectionOutcome::ParentDirty || !automatic {
            return Ok(ReflectionParkTransition {
                parked: before.parked_at.is_some(),
                just_parked: false,
                state: before,
            });
        }
        let fallback = ReflectionFailureSignal {
            fingerprint: format!("{}:", outcome_name(outcome)),
            retryable: true,
            definitive: false,
            reason: None,
            detail: None,
        };
        let after =
            apply_reflection_park_failure(&before, run_id, now, failure.unwrap_or(&fallback));
        self.write(&after)?;
        Ok(ReflectionParkTransition {
            parked: after.parked_at.is_some(),
            just_parked: after.parked_at.is_some() && before.parked_at.is_none(),
            state: after,
        })
    }
}

fn outcome_name(outcome: ReflectionOutcome) -> &'static str {
    match outcome {
        ReflectionOutcome::Merged => "merged",
        ReflectionOutcome::NoChanges => "no_changes",
        ReflectionOutcome::ParentDirty => "parent_dirty",
        ReflectionOutcome::MergeConflict => "merge_conflict",
        ReflectionOutcome::DirtyUncommitted => "dirty_uncommitted",
        ReflectionOutcome::Failed => "failed",
        ReflectionOutcome::TimedOut => "timed_out",
    }
}

pub(super) fn unlink_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn write_private_json_atomic(path: &Path, state: &ReflectionParkState) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }
    let temporary = path.with_file_name(format!(
        "{PARK_FILENAME}.tmp-{}",
        crate::support::random::random_uuid()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = (|| {
        serde_json::to_writer_pretty(&mut file, state)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    match result {
        Ok(()) => Ok(()),
        Err(error) => match unlink_if_present(&temporary) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(io::Error::new(
                cleanup.kind(),
                format!("{error}; temporary park file cleanup failed: {cleanup}"),
            )),
        },
    }
}

#[cfg(test)]
#[path = "park_file_tests.rs"]
mod tests;
