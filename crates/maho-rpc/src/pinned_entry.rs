//! One directory entry held by a second name, so that a check and a removal mean the same file.
//!
//! A file system may give a new file the inode number of a deleted one, and on XFS the change time too when both happen
//! within one clock tick. So equal numbers prove "still the same entry" only while something keeps the first inode
//! alive. The hard link made here does that.
use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const PIN: &str = "pin";
const ASIDE: &str = "aside";

/// What the name of a [`PinnedEntry`] refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinnedEntryState {
    Pinned,
    Gone,
    Replaced,
}

/// The entry that was at `path` when it was pinned. Dropping it removes the private folder, never the entry.
#[derive(Debug)]
pub(crate) struct PinnedEntry {
    path: PathBuf,
    /// A private folder beside the entry, so on the same file system.
    dir: tempfile::TempDir,
}

impl PinnedEntry {
    /// Pins the entry at `path`; `None` when there is none. A symlink is pinned itself, not its target; a directory
    /// cannot be pinned.
    pub(crate) fn new(path: &Path) -> io::Result<Option<Self>> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let pin = || -> io::Result<tempfile::TempDir> {
            let dir = tempfile::Builder::new()
                .prefix(".mhc-pin-")
                .tempdir_in(parent)?;
            std::fs::hard_link(path, dir.path().join(PIN))?;
            Ok(dir)
        };
        match pin() {
            Ok(dir) => Ok(Some(Self {
                path: path.to_owned(),
                dir,
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("{}: cannot be held for a check: {error}", path.display()),
            )),
        }
    }

    /// The pinned entry itself: what the link refers to, never what it points at.
    pub(crate) fn metadata(&self) -> io::Result<Metadata> {
        std::fs::symlink_metadata(self.dir.path().join(PIN))
    }

    /// Whether the name still refers to the pinned entry.
    pub(crate) fn state(&self) -> io::Result<PinnedEntryState> {
        match std::fs::symlink_metadata(&self.path) {
            Ok(current) => self.compare(&current),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(PinnedEntryState::Gone),
            Err(error) => Err(error),
        }
    }

    /// Removes the pinned entry's name and answers what was there. An entry that took the name is never moved: the
    /// name is checked first, and what was moved is checked again before it is deleted and put back when it was not
    /// the pinned entry.
    pub(crate) fn remove(self) -> io::Result<PinnedEntryState> {
        let state = self.state()?;
        if state != PinnedEntryState::Pinned {
            return Ok(state);
        }
        let aside = self.dir.path().join(ASIDE);
        match std::fs::rename(&self.path, &aside) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(PinnedEntryState::Gone);
            }
            Err(error) => return Err(error),
        }
        let moved = std::fs::symlink_metadata(&aside).and_then(|moved| self.compare(&moved));
        if matches!(moved, Ok(PinnedEntryState::Pinned)) {
            return Ok(PinnedEntryState::Pinned);
        }
        if let Err(error) = put_back(&aside, &self.path) {
            // The folder now holds the only name of somebody's entry, so it stays.
            let _ = self.dir.keep();
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "{}: replaced during its removal; the new entry is at {}: {error}",
                    self.path.display(),
                    aside.display()
                ),
            ));
        }
        moved
    }

    fn compare(&self, entry: &Metadata) -> io::Result<PinnedEntryState> {
        let pinned = self.metadata()?;
        Ok(
            if (pinned.dev(), pinned.ino()) == (entry.dev(), entry.ino()) {
                PinnedEntryState::Pinned
            } else {
                PinnedEntryState::Replaced
            },
        )
    }
}

/// Gives `aside` its name back. A link never overwrites: when a still newer entry took the name meanwhile, that is an
/// error, and the entry moved aside keeps its name in the private folder.
fn put_back(aside: &Path, path: &Path) -> io::Result<()> {
    std::fs::hard_link(aside, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn a_listener_that_took_the_name_is_told_apart_and_survives_the_removal() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("s.sock");
        drop(UnixListener::bind(&path).expect("stale"));
        let pinned = PinnedEntry::new(&path).expect("pin").expect("present");
        std::fs::remove_file(&path).expect("unlink");
        let _listener = UnixListener::bind(&path).expect("rebind");
        assert_eq!(pinned.state().expect("state"), PinnedEntryState::Replaced);
        assert_eq!(pinned.remove().expect("remove"), PinnedEntryState::Replaced);
        UnixStream::connect(&path).expect("still served");
        assert_eq!(std::fs::read_dir(root.path()).expect("list").count(), 1);
    }

    #[test]
    fn the_pinned_entry_is_removed_and_a_missing_one_is_no_error() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("s.sock");
        assert!(PinnedEntry::new(&path).expect("pin").is_none());
        drop(UnixListener::bind(&path).expect("stale"));
        let pinned = PinnedEntry::new(&path).expect("pin").expect("present");
        assert_eq!(pinned.remove().expect("remove"), PinnedEntryState::Pinned);
        drop(UnixListener::bind(&path).expect("stale"));
        let pinned = PinnedEntry::new(&path).expect("pin").expect("present");
        std::fs::remove_file(&path).expect("unlink");
        assert_eq!(pinned.remove().expect("remove"), PinnedEntryState::Gone);
        assert_eq!(std::fs::read_dir(root.path()).expect("list").count(), 0);
    }

    /// An entry that took the name while the pinned one was being moved aside is neither overwritten nor lost.
    #[test]
    fn putting_an_entry_back_never_overwrites_a_newer_one() {
        let root = tempfile::tempdir().expect("tempdir");
        let (aside, path) = (root.path().join("aside"), root.path().join("name"));
        std::fs::write(&aside, "older").expect("write");
        std::fs::write(&path, "newest").expect("write");
        assert_eq!(
            put_back(&aside, &path).expect_err("not replaced").kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&path).expect("read"), b"newest");
        assert_eq!(std::fs::read(&aside).expect("read"), b"older");
        std::fs::remove_file(&path).expect("unlink");
        put_back(&aside, &path).expect("restored");
        assert_eq!(std::fs::read(&path).expect("read"), b"older");
    }
}
