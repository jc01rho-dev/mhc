//! Filesystem questions under a deadline each (senpi `lookups.ts`, `breadcrumb-trust.ts`). A lookup that does
//! not answer within [`Lookups::deadline`] refuses the call; a call has no limit of its own (senpi#9549).
//!
//! Each lookup runs on a detached thread, so a wedged mount costs only the lookups that reach it and never
//! holds runtime shutdown. senpi's helper process and one-lookup gate guard Node's four file threads and have
//! no Rust counterpart.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use maho_machine_ops::{MachineOpError, OpErrorCode, automount_trigger_path_sync};
use serde_json::Value;

use crate::breadcrumb::BREADCRUMB_FILE;

pub(crate) const LOOKUP_DEADLINE: Duration = Duration::from_millis(2000);
/// A breadcrumb or marker is a few hundred bytes; anything larger is not one and is never read.
const MAX_TRUST_FILE_BYTES: u64 = 64 * 1024;

/// A trusted file's parsed JSON and which file it was, so a later step can require the same file.
pub(crate) struct TrustedJson {
    pub(crate) value: Value,
    identity: (u64, u64),
}

/// Runs on the lookup's thread before it, so a test can hold one as a wedged mount would.
#[cfg(test)]
pub(crate) type BeforeLookup = Arc<dyn Fn(&Path) + Send + Sync>;

/// The unfinished lookups of each path, the oldest first: ids rise as lookups start.
type InFlight = Arc<Mutex<HashMap<PathBuf, BTreeMap<u64, Instant>>>>;

/// One unfinished lookup. Dropping it, also while its thread unwinds, forgets that lookup and no other one.
struct Waiting {
    in_flight: InFlight,
    path: PathBuf,
    id: u64,
}

impl Waiting {
    /// A closure that calls this takes the whole record, so it lives exactly as long as the lookup.
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(lookups) = in_flight.get_mut(&self.path) {
            lookups.remove(&self.id);
            if lookups.is_empty() {
                in_flight.remove(&self.path);
            }
        }
    }
}

pub(crate) struct Lookups {
    pub(crate) deadline: Duration,
    in_flight: InFlight,
    next_id: AtomicU64,
    #[cfg(test)]
    pub(crate) before: Option<BeforeLookup>,
}

impl Default for Lookups {
    fn default() -> Self {
        Self {
            deadline: LOOKUP_DEADLINE,
            in_flight: Arc::default(),
            next_id: AtomicU64::new(0),
            #[cfg(test)]
            before: None,
        }
    }
}

impl Lookups {
    #[cfg(test)]
    pub(crate) fn is_waiting_for(&self, path: &Path) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(path)
    }

    pub(crate) fn timed_out(&self, path: &Path) -> MachineOpError {
        MachineOpError::policy_denied(format!(
            "the lookup of {} did not finish within {} seconds, and the same call can be sent again",
            path.display(),
            self.deadline.as_secs_f32()
        ))
    }

    /// Records a lookup of `path`. A path whose earlier lookup is still hanging is refused without losing
    /// another thread to it.
    fn start(&self, path: &Path) -> Result<Waiting, MachineOpError> {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let lookups = in_flight.entry(path.to_path_buf()).or_default();
        if lookups
            .values()
            .next()
            .is_some_and(|since| since.elapsed() >= self.deadline)
        {
            return Err(self.timed_out(path));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        lookups.insert(id, Instant::now());
        Ok(Waiting {
            in_flight: Arc::clone(&self.in_flight),
            path: path.to_path_buf(),
            id,
        })
    }

    pub(crate) async fn ask<T: Send + 'static>(
        &self,
        path: &Path,
        lookup: impl FnOnce(&Path) -> io::Result<T> + Send + 'static,
    ) -> Result<T, MachineOpError> {
        let waiting = self.start(path)?;
        let (send, receive) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let before = self.before.clone();
        // The record goes with this closure, also when it unwinds: before the caller sees an answer, or the
        // lack of one, and asks again.
        let work = move || {
            #[cfg(test)]
            if let Some(before) = before {
                before(waiting.path());
            }
            lookup(waiting.path())
        };
        let spawned = std::thread::Builder::new()
            .name("moved-path-lookup".to_owned())
            .spawn(move || {
                // The receiver is gone when the call already gave up on this lookup.
                drop(send.send(work()));
            });
        // A thread that did not start dropped its closure, and with it the record.
        if let Err(error) = spawned {
            return Err(error.into());
        }
        match tokio::time::timeout(self.deadline, receive).await {
            Ok(Ok(answer)) => answer.map_err(MachineOpError::from),
            Ok(Err(_)) => Err(MachineOpError::policy_denied(format!(
                "the lookup of {} ended without an answer",
                path.display()
            ))),
            Err(_) => Err(self.timed_out(path)),
        }
    }
}

/// Nothing exists there, or a file stands where a folder would have to be (senpi#9424).
pub(crate) fn is_absent(error: &MachineOpError) -> bool {
    error.code == OpErrorCode::NotFound
}

pub(crate) fn is_closed(error: &MachineOpError) -> bool {
    error.code == OpErrorCode::PermissionDenied
}

pub(crate) fn is_too_long(error: &MachineOpError) -> bool {
    #[cfg(unix)]
    let too_long = nix::libc::ENAMETOOLONG;
    // `ERROR_FILENAME_EXCED_RANGE`.
    #[cfg(not(unix))]
    let too_long = 206;
    error.raw_os_error == Some(too_long)
}

fn absent_as_none<T>(answer: io::Result<T>) -> io::Result<Option<T>> {
    match answer {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// On POSIX a file or folder is believed only when this user owns it and nobody else can write it.
#[cfg(unix)]
fn owned(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.uid() == nix::unistd::Uid::current().as_raw() && metadata.mode() & 0o022 == 0
}
#[cfg(not(unix))]
fn owned(_metadata: &std::fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn identity(metadata: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}
#[cfg(not(unix))]
fn identity(_metadata: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Opens a regular file without following a link or waiting for a FIFO's writer; `None` for anything else.
fn open_regular(path: &Path) -> io::Result<Option<(std::fs::File, std::fs::Metadata)>> {
    let Some(own) = absent_as_none(std::fs::symlink_metadata(path))? else {
        return Ok(None);
    };
    if !own.is_file() {
        return Ok(None);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let Some(file) = absent_as_none(options.open(path))? else {
        return Ok(None);
    };
    let metadata = file.metadata()?;
    Ok(metadata.is_file().then_some((file, metadata)))
}

/// One small JSON file the guard may trust; `None` when absent, untrusted or not JSON.
pub(crate) fn read_trusted(path: &Path) -> io::Result<Option<TrustedJson>> {
    use std::io::Read;
    if automount_trigger_path_sync(path).is_some() {
        return Ok(None);
    }
    let Some((file, metadata)) = open_regular(path)? else {
        return Ok(None);
    };
    if metadata.len() > MAX_TRUST_FILE_BYTES || !owned(&metadata) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(MAX_TRUST_FILE_BYTES).read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)
        .ok()
        .map(|value| TrustedJson {
            value,
            identity: identity(&metadata),
        }))
}

/// Whether the folder holding a matched breadcrumb may hold one, and holds the very file that was read
/// (senpi#2934). `follow` is set only for a legacy root directly under the home.
pub(crate) fn trusted_folder(
    folder: &Path,
    follow: bool,
    breadcrumb: (u64, u64),
) -> io::Result<bool> {
    let own = if follow {
        std::fs::metadata(folder)?
    } else {
        std::fs::symlink_metadata(folder)?
    };
    if !own.is_dir() {
        return Ok(false);
    }
    if cfg!(not(unix)) {
        return Ok(true);
    }
    let real = std::fs::canonicalize(folder)?;
    let found = open_regular(&real.join(BREADCRUMB_FILE))?.map(|(_, file)| identity(&file));
    let checked = std::fs::symlink_metadata(&real)?;
    Ok(checked.is_dir() && owned(&checked) && found == Some(breadcrumb))
}

impl TrustedJson {
    pub(crate) fn identity(&self) -> (u64, u64) {
        self.identity
    }
}
