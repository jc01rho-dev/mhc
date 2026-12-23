//! Port of senpi packages/coding-agent/src/core/session-file-identity.ts.
//!
//! The identity is read from the owning descriptor (`fstat`), never from a later file at its pathname.
//! senpi captures it asynchronously and keys loaded entries to it through a WeakMap; here `fstat` is
//! synchronous, so a loader returns the identity next to its entries instead.

use std::fs::File;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The file a persisted base was read from. A rewrite through rename, or any other file at that path, differs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub path: String,
    pub dev: String,
    pub ino: String,
}

/// Capture the owning descriptor's identity; `None` when the platform or the descriptor cannot say.
pub fn capture_file_identity(file: &File, path: &str) -> Option<FileIdentity> {
    identity_of(file, path)
}

/// Capture the identity, then close the descriptor (senpi `captureAndCloseFileIdentity`).
pub fn capture_and_close_file_identity(file: File, path: &str) -> Option<FileIdentity> {
    let identity = capture_file_identity(&file, path);
    drop(file);
    identity
}

#[cfg(unix)]
fn identity_of(file: &File, path: &str) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata().ok()?;
    Some(FileIdentity {
        path: path.to_owned(),
        dev: metadata.dev().to_string(),
        ino: metadata.ino().to_string(),
    })
}

/// Windows reports the same identity through `GetFileInformationByHandle`: the volume serial number
/// plus the file index. `std::fs::Metadata` does not expose them on stable, so the descriptor is
/// queried directly; the identity must stay tied to the handle this process opened.
#[cfg(windows)]
#[allow(unsafe_code)]
fn identity_of(file: &File, path: &str) -> Option<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` owns a live handle for the duration of the call, and `info` is a valid
    // out-pointer to one BY_HANDLE_FILE_INFORMATION.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return None;
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Some(FileIdentity {
        path: path.to_owned(),
        dev: info.dwVolumeSerialNumber.to_string(),
        ino: index.to_string(),
    })
}

#[cfg(not(any(unix, windows)))]
fn identity_of(_file: &File, _path: &str) -> Option<FileIdentity> {
    None
}

/// Whether the descriptor is still the file `identity` names.
pub fn same_file(file: &File, identity: &FileIdentity) -> bool {
    identity_of(file, &identity.path)
        .is_some_and(|current| current.dev == identity.dev && current.ino == identity.ino)
}

fn entry_field<'a>(entry: &'a Value, key: &str) -> &'a str {
    entry
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("undefined")
}

/// One entry's part of `id_fingerprint`; the recovery base scan hashes the same (senpi#8951).
pub fn fingerprint_line(entry: &Value) -> String {
    format!(
        "{}\u{0}{}\n",
        entry_field(entry, "type"),
        entry_field(entry, "id")
    )
}

/// The loaded/written entries described now; the owning descriptor supplies their identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedBase {
    pub count: usize,
    pub id_fingerprint: String,
    pub history: usize,
}

/// Feeds the id fingerprint and history count of every entry the loader keeps, during the read.
/// PERF-DIVERGENCE(senpi session-file-identity.ts): upstream batches the lines in a pending string; a
/// `Sha256::update` on a short slice is a memcpy here, so each entry is hashed as it is read.
#[derive(Default)]
struct EntryHash {
    hash: Sha256,
    history: usize,
}

impl EntryHash {
    fn add(&mut self, entry: &Value) {
        self.hash.update(fingerprint_line(entry));
        if entry.get("type").and_then(Value::as_str) != Some("session") {
            self.history += 1;
        }
    }

    fn finish(self, count: usize) -> CapturedBase {
        CapturedBase {
            count,
            id_fingerprint: hex::encode(self.hash.finalize()),
            history: self.history,
        }
    }
}

/// Fed with each entry a load keeps, in the same read. PERF-DIVERGENCE(senpi session-file-identity.ts): the
/// fork has no content fingerprint (`BaseContentHash`), so this holds the id hash only; a non-string type or
/// id hashes as `undefined`, as `entry_field` always did.
#[derive(Default)]
pub struct LoadedBaseHash {
    ids: EntryHash,
}

impl LoadedBaseHash {
    pub fn add(&mut self, entry: &Value) {
        self.ids.add(entry);
    }

    pub fn finish(self, count: usize) -> CapturedBase {
        self.ids.finish(count)
    }
}

/// Reuses the loader's digest only for the array that loader produced, while it still has its count;
/// otherwise walks `entries`.
pub fn capture_transcript_base(entries: &[Value], loaded: Option<CapturedBase>) -> CapturedBase {
    if let Some(loaded) = loaded.filter(|loaded| loaded.count == entries.len()) {
        return loaded;
    }
    let mut ids = EntryHash::default();
    for entry in entries {
        ids.add(entry);
    }
    ids.finish(entries.len())
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn a_rename_over_the_path_is_a_different_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "a\n").expect("write");
        let path_text = path.to_string_lossy().into_owned();
        let first = capture_and_close_file_identity(File::open(&path).expect("open"), &path_text)
            .expect("identity");
        assert_eq!(first.path, path_text);
        let replacement = dir.path().join("next");
        std::fs::write(&replacement, "a\n").expect("write");
        std::fs::rename(&replacement, &path).expect("rename");
        let reopened = File::open(&path).expect("open");
        assert!(!same_file(&reopened, &first));
        let second = capture_file_identity(&reopened, &path_text).expect("identity");
        assert!(same_file(&reopened, &second));
    }
}
