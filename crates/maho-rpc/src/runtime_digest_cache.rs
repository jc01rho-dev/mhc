//! Per-file SHA-256 digests of the runtime files `runtimeBuildId` covers, remembered across host starts (senpi
//! `rpc/runtime-digest-cache.ts`, senpi#7810). A compiled host digests its whole executable on every start, a large
//! part of a cold host start. A file whose identity is unchanged keeps its digest; any change to it reads and digests
//! it again.
//!
//! Identity is the real path, size, modification and change time in nanoseconds, device and inode. ctime matters:
//! a same-size in-place rewrite that restores the old mtime (`tar`, `cp -p`, `rsync --inplace`) keeps size, mtime and
//! inode, but ctime moves on every write and cannot be set back from userland, so it is the one timestamp a
//! preserved-mtime replacement cannot fake.
//!
//! That identity alone does not prove the contents unchanged: a filesystem stamps times from a coarse clock (a kernel
//! tick, or a whole second or two on some filesystems), so a same-size rewrite in place within one tick keeps every
//! field, inode included (senpi#7961). A digest is therefore only remembered, and only served, for a file whose later
//! of mtime and ctime is more than [`SETTLE_NS`] old (git's "racily clean" rule): any later write stamps a newer
//! ctime, so a settled identity can no longer hide a change. A freshly written file is simply digested every time
//! until it settles. The cache is one owner-only file; one that is missing, unreadable, foreign or malformed is
//! ignored and rewritten, never trusted.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const SCHEMA: u64 = 2;
/// Bounds the file: a cache entry per distinct runtime file identity, the oldest dropped past this.
const MAX_ENTRIES: usize = 4_096;
/// Older than the coarsest common timestamp granularity (2 s on FAT), so a settled file's next write moves its ctime.
const SETTLE_NS: i128 = 2_000_000_000;

pub struct RuntimeDigestCache {
    path: PathBuf,
    /// The entries read at open, in file order.
    known: Vec<(String, String)>,
    known_index: HashMap<String, String>,
    /// The entries this run used or learned, in first-use order.
    fresh: Vec<(String, String)>,
    fresh_keys: HashSet<String>,
    changed: bool,
    /// Judges whether a file has settled; tests pass a later clock to stand for a later host start.
    now: fn() -> std::time::SystemTime,
}

struct Identity {
    key: String,
    /// Last changed before the racy window, so its key cannot outlive a change to its contents.
    settled: bool,
}

fn identity_of(file: &Path, now: std::time::SystemTime) -> std::io::Result<Identity> {
    let real = std::fs::canonicalize(file)?;
    let metadata = std::fs::metadata(&real)?;
    #[cfg(unix)]
    let (mtime_ns, ctime_ns, dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        let stamp =
            |seconds: i64, nanos: i64| i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
        (
            stamp(metadata.mtime(), metadata.mtime_nsec()),
            stamp(metadata.ctime(), metadata.ctime_nsec()),
            metadata.dev(),
            metadata.ino(),
        )
    };
    #[cfg(not(unix))]
    let (mtime_ns, ctime_ns, dev, ino) = (
        metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_nanos() as i128),
        metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_nanos() as i128),
        0u64,
        0u64,
    );
    let key = json!([
        real.to_string_lossy(),
        metadata.len().to_string(),
        mtime_ns.to_string(),
        ctime_ns.to_string(),
        dev.to_string(),
        ino.to_string(),
    ])
    .to_string();
    let now_ns = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i128::try_from(elapsed.as_nanos()).unwrap_or(i128::MAX)
        });
    Ok(Identity {
        key,
        settled: mtime_ns.max(ctime_ns) < now_ns - SETTLE_NS,
    })
}

fn is_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_entries(raw: Option<Value>) -> Vec<(String, String)> {
    let Some(raw) = raw.filter(Value::is_object) else {
        return Vec::new();
    };
    if raw["schema"].as_u64() != Some(SCHEMA) {
        return Vec::new();
    }
    let Some(entries) = raw["entries"].as_array() else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let key = entry.get("key")?.as_str()?;
            let digest = entry.get("digest")?.as_str()?;
            is_digest(digest).then(|| (key.to_owned(), digest.to_owned()))
        })
        .collect()
}

/// A file's digest, streamed: a compiled runtime is its own (large) executable, never held in memory whole.
fn file_sha256(path: &Path) -> std::io::Result<String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(chunk.get(..read).unwrap_or_default());
    }
}

impl RuntimeDigestCache {
    /// The cache kept at `path`; anything there that is not this schema is ignored.
    pub fn open(path: &Path) -> Self {
        Self::open_with_clock(path, std::time::SystemTime::now)
    }

    /// [`Self::open`] with the clock that judges whether a file has settled.
    pub fn open_with_clock(path: &Path, now: fn() -> std::time::SystemTime) -> Self {
        let raw = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let known = parse_entries(raw);
        let known_index = known.iter().cloned().collect();
        Self {
            path: path.to_path_buf(),
            known,
            known_index,
            fresh: Vec::new(),
            fresh_keys: HashSet::new(),
            changed: false,
            now,
        }
    }

    fn remember(&mut self, key: String, digest: &str) {
        if self.fresh_keys.insert(key.clone()) {
            self.fresh.push((key, digest.to_owned()));
        }
    }

    /// The SHA-256 hex digest of `file`'s contents, from the cache while its identity is unchanged.
    pub fn digest(&mut self, file: &Path) -> std::io::Result<String> {
        let Identity { key, settled } = identity_of(file, (self.now)())?;
        let cached = if settled {
            self.known_index.get(&key).cloned().or_else(|| {
                self.fresh
                    .iter()
                    .find(|(fresh, _)| *fresh == key)
                    .map(|(_, digest)| digest.clone())
            })
        } else {
            None
        };
        if let Some(cached) = cached {
            self.remember(key, &cached);
            return Ok(cached);
        }
        let digest = file_sha256(file)?;
        // A file that moved while it was read is digested again on the next start, never cached here.
        if settled && identity_of(file, (self.now)())?.key == key {
            self.remember(key, &digest);
            self.changed = true;
        }
        Ok(digest)
    }

    /// Writes what was learned, owner-only and atomically; `false` when nothing was written. Only the next start's
    /// speed depends on it, so a failed write is not an error.
    pub fn save(&self) -> bool {
        if !self.changed {
            return false;
        }
        let entries: Vec<Value> = self
            .fresh
            .iter()
            .chain(
                self.known
                    .iter()
                    .filter(|(key, _)| !self.fresh_keys.contains(key)),
            )
            .take(MAX_ENTRIES)
            .map(|(key, digest)| json!({"key": key, "digest": digest}))
            .collect();
        let content = json!({"schema": SCHEMA, "entries": entries}).to_string();
        let temporary = PathBuf::from(format!(
            "{}.{}.{}.tmp",
            self.path.display(),
            std::process::id(),
            &uuid::Uuid::new_v4().to_string()[..8]
        ));
        let written = (|| -> std::io::Result<()> {
            if let Some(parent) = self.path.parent() {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(parent)?;
            }
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            std::io::Write::write_all(&mut options.open(&temporary)?, content.as_bytes())?;
            std::fs::rename(&temporary, &self.path)
        })();
        if written.is_err() {
            // Nothing to keep: the temporary file is removed when it exists, and its absence is no error.
            drop(std::fs::remove_file(&temporary));
        }
        written.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch {
        _root: tempfile::TempDir,
        file: PathBuf,
        cache: PathBuf,
    }

    fn scratch() -> Scratch {
        let root = tempfile::tempdir().expect("tempdir");
        let file = root.path().join("omo");
        let cache = root.path().join("state").join("runtime-digests.json");
        Scratch {
            _root: root,
            file,
            cache,
        }
    }

    fn sha(text: &str) -> String {
        hex::encode(Sha256::digest(text.as_bytes()))
    }

    /// A host start an hour after the files were written: long past any filesystem's timestamp granularity.
    fn an_hour_later() -> std::time::SystemTime {
        std::time::SystemTime::now() + std::time::Duration::from_secs(3_600)
    }

    /// A host start at the epoch: no file has settled by then, so every file stands inside the racy window.
    #[cfg(unix)]
    fn inside_the_racy_window() -> std::time::SystemTime {
        std::time::UNIX_EPOCH
    }

    /// A cache whose digests are only ever served from the file: proves a hit read nothing.
    fn poison(cache: &Path) {
        let mut raw: Value =
            serde_json::from_slice(&std::fs::read(cache).expect("read cache")).expect("json");
        if let Some(entries) = raw["entries"].as_array_mut() {
            for entry in entries {
                entry["digest"] = "f".repeat(64).into();
            }
        }
        std::fs::write(cache, raw.to_string()).expect("poison");
    }

    #[test]
    fn a_file_whose_identity_is_unchanged_is_served_from_the_cache_without_reading_it_again() {
        let scratch = scratch();
        std::fs::write(&scratch.file, "build one").expect("write");
        let mut first = RuntimeDigestCache::open_with_clock(&scratch.cache, an_hour_later);
        assert_eq!(
            first.digest(&scratch.file).expect("digest"),
            sha("build one")
        );
        assert!(first.save());

        poison(&scratch.cache);
        assert_eq!(
            RuntimeDigestCache::open_with_clock(&scratch.cache, an_hour_later)
                .digest(&scratch.file)
                .expect("digest"),
            "f".repeat(64)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&scratch.cache)
                    .expect("stat")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_replace_in_place_with_the_same_size_is_digested_again() {
        let scratch = scratch();
        std::fs::write(&scratch.file, "build one").expect("write");
        let mut first = RuntimeDigestCache::open_with_clock(&scratch.cache, an_hour_later);
        first.digest(&scratch.file).expect("digest");
        assert!(first.save());
        poison(&scratch.cache);

        std::fs::write(&scratch.file, "build two").expect("write");
        std::fs::File::options()
            .write(true)
            .open(&scratch.file)
            .expect("open")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .expect("set mtime");
        assert_eq!(
            RuntimeDigestCache::open_with_clock(&scratch.cache, an_hour_later)
                .digest(&scratch.file)
                .expect("digest"),
            sha("build two")
        );
    }

    // senpi#7961: a coarse-clock filesystem stamps both writes with the same mtime, and a truncating write in place
    // keeps path, size, device and inode too. Pinning the mtime reproduces that tick on any filesystem; the ctime
    // cannot be pinned, so this holds by the racy window, not by the ctime key.
    #[cfg(unix)]
    #[test]
    fn a_same_size_rewrite_within_one_timestamp_tick_is_digested_again() {
        use std::os::unix::fs::MetadataExt;
        let scratch = scratch();
        let tick = std::time::SystemTime::now();
        let write_at_tick = |text: &str| {
            std::fs::write(&scratch.file, text).expect("write");
            std::fs::File::options()
                .write(true)
                .open(&scratch.file)
                .expect("open")
                .set_modified(tick)
                .expect("pin mtime");
        };
        write_at_tick("build one");
        let mut running =
            RuntimeDigestCache::open_with_clock(&scratch.cache, inside_the_racy_window);
        assert_eq!(
            running.digest(&scratch.file).expect("digest"),
            sha("build one")
        );
        assert!(
            !running.save(),
            "a file inside the racy window is never remembered"
        );
        let before = std::fs::metadata(&scratch.file).expect("stat");

        write_at_tick("build two");
        let after = std::fs::metadata(&scratch.file).expect("stat");
        assert_eq!(
            (after.ino(), after.len(), after.mtime(), after.mtime_nsec()),
            (
                before.ino(),
                before.len(),
                before.mtime(),
                before.mtime_nsec()
            )
        );

        assert_eq!(
            running.digest(&scratch.file).expect("digest"),
            sha("build two")
        );
        // A later start, whose window has closed, also digests it again: the first run never remembered it.
        assert_eq!(
            RuntimeDigestCache::open_with_clock(&scratch.cache, an_hour_later)
                .digest(&scratch.file)
                .expect("digest"),
            sha("build two")
        );
    }

    // A same-size in-place rewrite that RESTORES the old mtime (tar / cp -p / rsync --inplace) keeps size, mtime and
    // inode identical: only ctime, which no userland call can set back, betrays it. The poisoned cache proves the
    // entry was not served.
    #[cfg(unix)]
    #[test]
    fn a_preserved_mtime_rewrite_is_digested_again_because_ctime_moved() {
        let scratch = scratch();
        std::fs::write(&scratch.file, "build one").expect("write");
        let original_mtime = std::fs::metadata(&scratch.file)
            .expect("stat")
            .modified()
            .expect("mtime");
        let mut first = RuntimeDigestCache::open_with_clock(&scratch.cache, an_hour_later);
        first.digest(&scratch.file).expect("digest");
        assert!(first.save());
        poison(&scratch.cache);

        std::fs::write(&scratch.file, "build two").expect("write");
        std::fs::File::options()
            .write(true)
            .open(&scratch.file)
            .expect("open")
            .set_modified(original_mtime)
            .expect("restore mtime");
        use std::os::unix::fs::MetadataExt;
        let restored = std::fs::metadata(&scratch.file).expect("stat");
        assert_eq!(restored.len(), 9);
        assert_eq!(
            restored.mtime_nsec(),
            original_mtime
                .duration_since(std::time::UNIX_EPOCH)
                .expect("epoch")
                .subsec_nanos() as i64
        );

        assert_eq!(
            RuntimeDigestCache::open_with_clock(&scratch.cache, an_hour_later)
                .digest(&scratch.file)
                .expect("digest"),
            sha("build two"),
            "a preserved-mtime rewrite must not reuse the poisoned digest"
        );
    }

    #[test]
    fn a_corrupt_or_foreign_cache_file_is_ignored_and_the_file_digested_itself() {
        let scratch = scratch();
        std::fs::write(&scratch.file, "build one").expect("write");
        let mut seed = RuntimeDigestCache::open_with_clock(&scratch.cache, an_hour_later);
        seed.digest(&scratch.file).expect("digest");
        assert!(seed.save());

        for content in [
            "not json".to_owned(),
            json!({"schema": 99, "entries": []}).to_string(),
            json!([1, 2]).to_string(),
        ] {
            std::fs::write(&scratch.cache, content).expect("write cache");
            assert_eq!(
                RuntimeDigestCache::open_with_clock(&scratch.cache, an_hour_later)
                    .digest(&scratch.file)
                    .expect("digest"),
                sha("build one")
            );
        }
    }
}
