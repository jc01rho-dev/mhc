//! Port of senpi packages/coding-agent/src/core/install-salt.ts.

use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

const SALT_BYTES: usize = 32;
type SaltSlot = Arc<OnceLock<[u8; SALT_BYTES]>>;
static SALTS: OnceLock<Mutex<HashMap<PathBuf, SaltSlot>>> = OnceLock::new();

fn random_salt() -> [u8; SALT_BYTES] {
    // UUID v4 uses the operating system CSPRNG. Hashing three UUIDs restores
    // a full 256-bit key despite the reserved version/variant bits.
    let mut hash = Sha256::new();
    for _ in 0..3 {
        hash.update(uuid::Uuid::new_v4().as_bytes());
    }
    hash.finalize().into()
}

fn private_file(path: &Path, salt: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(salt)
}

fn read_salt(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("expected a regular salt file"));
    }
    let mut bytes = Vec::with_capacity(SALT_BYTES + 1);
    file.take((SALT_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The stored salt, or `None` after removing a file of the wrong length. A file another process has
/// already replaced is read again instead of removed.
fn read_stored_salt(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&fs::metadata(path)?);
    let stored = read_salt(path)?;
    if stored.len() == SALT_BYTES {
        return Ok(Some(stored));
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::ino(&fs::metadata(path)?) != inode {
        return read_salt(path).map(Some);
    }
    fs::remove_file(path)?;
    Ok(None)
}

fn read_or_create_salt(path: &Path) -> std::io::Result<Vec<u8>> {
    match read_stored_salt(path) {
        Ok(Some(stored)) => return Ok(stored),
        Ok(None) => (),
        // Absent from the start, or removed by a process repairing it at the same moment.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let parent = path.parent().expect("salt parent");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)?;
    let staged = path.with_extension(format!("{}.{}", std::process::id(), uuid::Uuid::new_v4()));
    let salt = random_salt();
    let result = (|| {
        private_file(&staged, &salt)?;
        match fs::hard_link(&staged, path) {
            Ok(()) => Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::Unsupported
                    || error.kind() == std::io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(38) =>
            {
                private_file(path, &salt)
            }
            Err(error) => Err(error),
        }
    })();
    // Cleanup is best effort; the final salt is already atomically published.
    let _ = fs::remove_file(staged);
    match result {
        Ok(()) => Ok(salt.to_vec()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_salt(path),
        Err(error) => Err(error),
    }
}

/// A random 32-byte salt created once per install at `<agent_dir>/<relative_path>` (mode 0600). Its
/// users are diagnostics and routing keys, which must never fail a turn: an unreadable, unwritable or
/// half-written salt file falls back to a salt for this process only, so keyed values stay
/// unguessable and merely stop matching across restarts.
pub fn install_salt(agent_dir: &Path, relative_path: &str) -> [u8; SALT_BYTES] {
    let path = agent_dir.join(relative_path);
    let slot = SALTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("install salts")
        .entry(path.clone())
        .or_default()
        .clone();
    *slot.get_or_init(|| {
        read_or_create_salt(&path)
            .ok()
            .and_then(|stored| stored.try_into().ok())
            .unwrap_or_else(random_salt)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SALT_FILE: &str = "nested/test-salt";

    fn forget(path: &Path) {
        SALTS
            .get()
            .expect("cache")
            .lock()
            .expect("cache")
            .remove(path);
    }

    #[test]
    fn salt_is_private_persisted_and_scoped_to_its_file() {
        let a = tempfile::tempdir().expect("directory");
        let b = tempfile::tempdir().expect("directory");
        let salt = install_salt(a.path(), SALT_FILE);
        assert_ne!(salt, install_salt(b.path(), SALT_FILE));
        assert_ne!(salt, install_salt(a.path(), "other-salt"));
        let path = a.path().join(SALT_FILE);
        assert_eq!(fs::read(&path).expect("salt"), salt);
        forget(&path);
        assert_eq!(salt, install_salt(a.path(), SALT_FILE));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).expect("metadata").permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn damaged_salt_is_replaced_and_unwritable_salt_falls_back() {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join(SALT_FILE);
        fs::create_dir_all(path.parent().expect("parent")).expect("parent");
        fs::write(&path, b"short").expect("damaged");
        let salt = install_salt(directory.path(), SALT_FILE);
        assert_eq!(fs::read(path).expect("salt"), salt);
        let blocked = directory.path().join("file");
        fs::write(&blocked, b"x").expect("file");
        assert_eq!(
            install_salt(&blocked, SALT_FILE),
            install_salt(&blocked, SALT_FILE)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_neither_read_nor_removed_as_a_damaged_salt() {
        use std::os::unix::fs::FileTypeExt;
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("salt");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRUSR).expect("fifo");
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_path = path.clone();
        let worker = std::thread::spawn(move || {
            tx.send(read_or_create_salt(&worker_path)).expect("reader");
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .expect("bounded read")
                .is_err()
        );
        worker.join().expect("worker");
        assert!(
            fs::symlink_metadata(path)
                .expect("metadata")
                .file_type()
                .is_fifo()
        );
    }

    #[test]
    fn simultaneous_creators_converge_without_partial_files() {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join(SALT_FILE);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(12));
        let workers: Vec<_> = (0..12)
            .map(|_| {
                let barrier = barrier.clone();
                let path = path.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    read_or_create_salt(&path).expect("salt")
                })
            })
            .collect();
        let salts: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().expect("worker"))
            .collect();
        assert!(
            salts
                .iter()
                .all(|salt| salt.len() == 32 && salt == &salts[0])
        );
        assert_eq!(
            fs::read_dir(path.parent().expect("parent"))
                .expect("entries")
                .count(),
            1
        );
    }
}
