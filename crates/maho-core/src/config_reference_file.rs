//! Port of senpi packages/coding-agent/src/core/config-reference-file.ts.
//!
//! A `{"$file": ...}` reference is read only after walking the original spelling and every symlink target:
//! each entry must be owned by root or the current user, no writable-by-others ancestor may hold a
//! writable-by-others entry (a sticky directory excepted), the final file must be a regular file at most
//! 65,536 bytes, the opened file must be the walked one (dev/ino), and its UTF-8 text is trimmed.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};

use maho_ai::utils::config_reference_error::{ConfigReferenceError, ConfigReferenceReason};
use serde_json::{Value, json};

const MAX_BYTES: u64 = 65_536;

static READABLE_WARNINGS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub struct FileReference<'a> {
    pub field: &'a str,
    /// The declared `$file` path.
    pub file: &'a str,
    pub base_dir: &'a Path,
}

/// An owned file reference for readers that outlive one stack frame (senpi#9465 status reads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedFileReference {
    pub field: String,
    pub file: String,
    pub base_dir: PathBuf,
}

impl OwnedFileReference {
    pub fn as_ref(&self) -> FileReference<'_> {
        FileReference {
            field: &self.field,
            file: &self.file,
            base_dir: &self.base_dir,
        }
    }
}

/// Why a status file read did not supply a value: a refused reference, or a read that did not answer in time.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ConfigReferenceReadError {
    #[error("{0}")]
    Reference(#[from] ConfigReferenceError),
    #[error("{field}: configuration reference could not be checked in time")]
    TimedOut { field: String },
}

impl ConfigReferenceReadError {
    pub fn into_config_reference_error(self) -> ConfigReferenceError {
        match self {
            Self::Reference(error) => error,
            Self::TimedOut { field } => {
                ConfigReferenceError::new(field, json!({}), ConfigReferenceReason::Unreadable)
            }
        }
    }
}

/// A file reader a reference resolver awaits; the default reads synchronously.
#[allow(clippy::type_complexity)]
pub type ConfigReferenceFileReader = Arc<
    dyn Fn(
            OwnedFileReference,
        )
            -> Pin<Box<dyn Future<Output = Result<String, ConfigReferenceReadError>> + Send>>
        + Send
        + Sync,
>;

impl FileReference<'_> {
    fn fail(&self, reason: ConfigReferenceReason) -> ConfigReferenceError {
        ConfigReferenceError::new(self.field, json!({ "$file": self.file }), reason)
    }
}

/// `~/` names the home directory; any other relative path is relative to the declaring config.
pub fn config_reference_path(input: &FileReference<'_>) -> PathBuf {
    let declared = input.file;
    let from_home = declared.starts_with("~/") || (cfg!(windows) && declared.starts_with("~\\"));
    if from_home {
        return crate::config::home_dir_path().join(&declared[2..]);
    }
    let path = Path::new(declared);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        input.base_dir.join(path)
    }
}

#[cfg(unix)]
mod meta {
    use std::os::unix::fs::MetadataExt;

    pub fn uid(meta: &std::fs::Metadata) -> u32 {
        meta.uid()
    }
    pub fn mode(meta: &std::fs::Metadata) -> u32 {
        meta.mode()
    }
    pub fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
        left.dev() == right.dev() && left.ino() == right.ino()
    }
    pub fn current_uid() -> u32 {
        nix::unistd::getuid().as_raw()
    }
}

#[cfg(not(unix))]
mod meta {
    pub fn uid(_: &std::fs::Metadata) -> u32 {
        0
    }
    pub fn mode(_: &std::fs::Metadata) -> u32 {
        0
    }
    pub fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
        left.len() == right.len() && left.modified().ok() == right.modified().ok()
    }
    pub fn current_uid() -> u32 {
        0
    }
}

/// senpi#9823: a sandbox reports the same overflow uid for root and other unmapped users. An
/// overflow-owned directory is trusted only when OmO's launcher attested its host identity
/// (`OMO_ENGINE_TRUST_USERNS_ROOTS`) and the namespace maps exactly one user.
#[cfg(target_os = "linux")]
mod userns {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    const MAX_ATTESTED: usize = 64;

    /// A normalized absolute POSIX path: no trailing slash except the root, no empty, `.` or `..` part.
    pub(super) fn normalized_absolute(name: &str) -> bool {
        if !name.starts_with('/') {
            return false;
        }
        if name == "/" {
            return true;
        }
        !name.ends_with('/')
            && name[1..]
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
    }

    fn valid_identity(identity: &str) -> bool {
        match identity.split_once(':') {
            Some((dev, ino)) => {
                !dev.is_empty()
                    && !ino.is_empty()
                    && dev.bytes().all(|byte| byte.is_ascii_digit())
                    && ino.bytes().all(|byte| byte.is_ascii_digit())
            }
            None => false,
        }
    }

    /// senpi `attestsDirectory`: the launcher's manifest names this exact directory with its `dev:ino`.
    pub(super) fn attests_directory(raw: &str, path: &str, identity: &str) -> bool {
        let Ok(serde_json::Value::Array(entries)) = serde_json::from_str::<serde_json::Value>(raw)
        else {
            return false;
        };
        if entries.len() > MAX_ATTESTED {
            return false;
        }
        let mut seen = std::collections::HashSet::new();
        let mut found = false;
        for entry in &entries {
            let Some(pair) = entry.as_array().filter(|pair| pair.len() == 2) else {
                return false;
            };
            let (Some(name), Some(attested)) = (pair[0].as_str(), pair[1].as_str()) else {
                return false;
            };
            if !normalized_absolute(name) || !valid_identity(attested) {
                return false;
            }
            if !seen.insert(name) {
                return false;
            }
            if name == path {
                if attested != identity {
                    return false;
                }
                found = true;
            }
        }
        found
    }

    /// senpi `/^\s*\d+\s+\d+\s+1\s*$/`: a namespace that maps exactly one user.
    pub(super) fn maps_one_user(uid_map: &str) -> bool {
        let mut fields = uid_map.split_whitespace();
        let (Some(inside), Some(outside), Some(count), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        count == "1"
            && inside.bytes().all(|byte| byte.is_ascii_digit())
            && outside.bytes().all(|byte| byte.is_ascii_digit())
    }

    pub(super) fn overflow_uid_matches(overflow: &str, uid: u32) -> bool {
        overflow.trim() == uid.to_string()
    }

    /// The attestation, one-user mapping and overflow-uid decision with the procfs values passed in,
    /// so the ancestor and directory boundaries are testable without a user namespace.
    pub(super) fn attested_overflow_owner(
        raw_roots: &str,
        ancestor: Option<&Path>,
        stat: &std::fs::Metadata,
        uid_map: &str,
        overflow: &str,
    ) -> bool {
        let (Some(path), true) = (ancestor.and_then(Path::to_str), stat.is_dir()) else {
            return false;
        };
        let identity = format!("{}:{}", stat.dev(), stat.ino());
        attests_directory(raw_roots, path, &identity)
            && maps_one_user(uid_map)
            && overflow_uid_matches(overflow, stat.uid())
    }

    /// senpi `attestsDirectory` plus the two procfs reads: the launcher attested this directory's host
    /// identity, the namespace maps one user, and the file owner is that namespace's overflow uid.
    pub(super) fn trusted_overflow_owner(
        raw_roots: &str,
        path: &Path,
        stat: &std::fs::Metadata,
    ) -> bool {
        let (Ok(uid_map), Ok(overflow)) = (
            std::fs::read_to_string("/proc/self/uid_map"),
            std::fs::read_to_string("/proc/sys/kernel/overflowuid"),
        ) else {
            return false;
        };
        attested_overflow_owner(raw_roots, Some(path), stat, &uid_map, &overflow)
    }
}

fn check_owner(
    input: &FileReference<'_>,
    stat: &std::fs::Metadata,
    ancestor: Option<&Path>,
) -> Result<(), ConfigReferenceError> {
    if cfg!(unix) && meta::uid(stat) != 0 && meta::uid(stat) != meta::current_uid() {
        #[cfg(target_os = "linux")]
        if let (Some(ancestor), Some(raw)) = (
            ancestor,
            std::env::var("OMO_ENGINE_TRUST_USERNS_ROOTS")
                .ok()
                .filter(|raw| !raw.is_empty()),
        ) && userns::trusted_overflow_owner(&raw, ancestor, stat)
        {
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        let _ = ancestor;
        return Err(input.fail(ConfigReferenceReason::UnsafeOwner));
    }
    Ok(())
}

fn check_writable(
    input: &FileReference<'_>,
    stat: &std::fs::Metadata,
    ancestor: bool,
) -> Result<(), ConfigReferenceError> {
    if !cfg!(unix) || stat.file_type().is_symlink() || meta::mode(stat) & 0o022 == 0 {
        return Ok(());
    }
    if ancestor && stat.is_dir() && meta::mode(stat) & 0o1000 != 0 {
        return Ok(());
    }
    Err(input.fail(ConfigReferenceReason::UnsafePermissions))
}

fn io_reason(error: &std::io::Error) -> ConfigReferenceReason {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            ConfigReferenceReason::Missing
        }
        _ => ConfigReferenceReason::Unreadable,
    }
}

fn split(path: &Path) -> (PathBuf, Vec<String>) {
    let mut root = PathBuf::new();
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => root.push(prefix.as_os_str()),
            Component::RootDir => root.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_owned()),
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
        }
    }
    (root, parts)
}

/// Walk the original spelling and every symlink target before opening any bytes.
fn walk(input: &FileReference<'_>) -> Result<(PathBuf, std::fs::Metadata), ConfigReferenceError> {
    let lstat = |path: &Path| {
        std::fs::symlink_metadata(path).map_err(|error| input.fail(io_reason(&error)))
    };
    let absolute = config_reference_path(input);
    let (mut current, pending) = split(&absolute);
    let mut pending: std::collections::VecDeque<String> = pending.into();
    let mut stat = lstat(&current)?;
    let mut links = 0;
    check_owner(input, &stat, Some(&current))?;
    check_writable(input, &stat, true)?;
    while let Some(part) = pending.pop_front() {
        if part == "." {
            continue;
        }
        if !stat.is_dir() {
            return Err(input.fail(ConfigReferenceReason::NonRegular));
        }
        let next = if part == ".." {
            current
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| current.clone())
        } else {
            current.join(&part)
        };
        let next_stat = lstat(&next)?;
        check_owner(
            input,
            &next_stat,
            (!pending.is_empty()).then_some(next.as_path()),
        )?;
        if cfg!(unix)
            && meta::mode(&stat) & 0o022 != 0
            && !next_stat.file_type().is_symlink()
            && meta::mode(&next_stat) & 0o022 != 0
        {
            return Err(input.fail(ConfigReferenceReason::UnsafePermissions));
        }
        check_writable(input, &next_stat, !pending.is_empty())?;
        // A sticky writable parent is safe only while its next entry cannot be modified by another user;
        // check_owner and check_writable enforce that.
        if next_stat.file_type().is_symlink() {
            links += 1;
            if links > 40 {
                return Err(input.fail(ConfigReferenceReason::Unreadable));
            }
            let target =
                std::fs::read_link(&next).map_err(|error| input.fail(io_reason(&error)))?;
            if !meta::same_file(&next_stat, &lstat(&next)?) {
                return Err(input.fail(ConfigReferenceReason::Changed));
            }
            let target_path = if target.is_absolute() {
                target
            } else {
                current.join(target)
            };
            let (root, parts) = split(&target_path);
            current = root;
            for part in parts.into_iter().rev() {
                pending.push_front(part);
            }
            stat = lstat(&current)?;
            check_owner(input, &stat, Some(&current))?;
            check_writable(input, &stat, true)?;
        } else {
            current = next;
            stat = next_stat;
        }
    }
    if !stat.is_file() {
        return Err(input.fail(ConfigReferenceReason::NonRegular));
    }
    Ok((current, stat))
}

fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    options.open(path)
}

/// senpi `readConfigReferenceFile`.
pub fn read_config_reference_file(
    input: &FileReference<'_>,
) -> Result<String, ConfigReferenceError> {
    use std::io::Read;
    let (path, walked) = walk(input)?;
    let file = open_no_follow(&path).map_err(|error| input.fail(io_reason(&error)))?;
    let stat = file
        .metadata()
        .map_err(|error| input.fail(io_reason(&error)))?;
    if !meta::same_file(&walked, &stat) {
        return Err(input.fail(ConfigReferenceReason::Changed));
    }
    if !stat.is_file() {
        return Err(input.fail(ConfigReferenceReason::NonRegular));
    }
    check_owner(input, &stat, None)?;
    check_writable(input, &stat, false)?;
    if stat.len() > MAX_BYTES {
        return Err(input.fail(ConfigReferenceReason::Oversize));
    }
    let mut buffer = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut buffer)
        .map_err(|error| input.fail(io_reason(&error)))?;
    if buffer.len() as u64 > MAX_BYTES {
        return Err(input.fail(ConfigReferenceReason::Oversize));
    }
    let text =
        String::from_utf8(buffer).map_err(|_| input.fail(ConfigReferenceReason::InvalidUtf8))?;
    // JS `String.prototype.trim`: Unicode white space and line terminators.
    let value = text.trim().to_owned();
    if value.is_empty() {
        return Err(input.fail(ConfigReferenceReason::Empty));
    }
    if cfg!(unix)
        && meta::mode(&stat) & 0o044 != 0
        && READABLE_WARNINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path.clone())
    {
        crate::output_guard::maho_write_stderr(&format!(
            "{}: reference file is readable by other users\n",
            input.field
        ));
    }
    Ok(value)
}

/// A synchronous file read in the reader shape, for callers with no status reader.
pub fn read_config_reference_file_owned(
    input: &OwnedFileReference,
) -> Result<String, ConfigReferenceReadError> {
    read_config_reference_file(&input.as_ref()).map_err(ConfigReferenceReadError::Reference)
}

/// The declared `$file` reference as JSON (for errors raised outside this module).
pub fn file_reference_value(file: &str) -> Value {
    json!({ "$file": file })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn read(dir: &Path, file: &str) -> Result<String, ConfigReferenceReason> {
        read_config_reference_file(&FileReference {
            field: "providers.p.apiKey",
            file,
            base_dir: dir,
        })
        .map_err(|error| error.reason)
    }

    /// senpi test/suite/regressions/3858-reference-files.test.ts.
    #[test]
    fn reads_a_private_file_relative_to_its_config_and_trims_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("cfg");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod");
        std::fs::write(dir.join("key"), "  secret-value\n").expect("write");
        std::fs::set_permissions(dir.join("key"), std::fs::Permissions::from_mode(0o600))
            .expect("chmod");
        assert_eq!(read(&dir, "key").as_deref(), Ok("secret-value"));
        assert_eq!(read(&dir, "missing"), Err(ConfigReferenceReason::Missing));
    }

    #[test]
    fn refuses_writable_oversize_empty_and_non_regular_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        std::fs::write(dir.join("open"), "value").expect("write");
        std::fs::set_permissions(dir.join("open"), std::fs::Permissions::from_mode(0o666))
            .expect("chmod");
        assert_eq!(
            read(&dir, "open"),
            Err(ConfigReferenceReason::UnsafePermissions)
        );
        std::fs::write(dir.join("big"), vec![b'a'; 65_537]).expect("write");
        std::fs::set_permissions(dir.join("big"), std::fs::Permissions::from_mode(0o600))
            .expect("chmod");
        assert_eq!(read(&dir, "big"), Err(ConfigReferenceReason::Oversize));
        std::fs::write(dir.join("blank"), " \n").expect("write");
        std::fs::set_permissions(dir.join("blank"), std::fs::Permissions::from_mode(0o600))
            .expect("chmod");
        assert_eq!(read(&dir, "blank"), Err(ConfigReferenceReason::Empty));
        std::fs::create_dir(dir.join("sub")).expect("mkdir");
        assert_eq!(read(&dir, "sub"), Err(ConfigReferenceReason::NonRegular));
        std::fs::write(dir.join("bad"), [0xff, 0xfe]).expect("write");
        std::fs::set_permissions(dir.join("bad"), std::fs::Permissions::from_mode(0o600))
            .expect("chmod");
        assert_eq!(read(&dir, "bad"), Err(ConfigReferenceReason::InvalidUtf8));
    }

    /// senpi#9823 test/suite/regressions/3858-reference-files.test.ts: a sandbox reports the same
    /// overflow uid for root and other unmapped users, so an attested directory in a one-user namespace
    /// is trusted and every other claim keeps the refusal.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_overflow_owned_directory_needs_a_launcher_attestation_and_one_mapped_user() {
        use super::userns::{
            attests_directory, maps_one_user, normalized_absolute, overflow_uid_matches,
        };
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let stat = std::fs::symlink_metadata(dir).expect("stat");
        let identity = format!("{}:{}", stat.dev(), stat.ino());
        let path = dir.to_str().expect("utf8 path");
        let attested = identity.as_str();
        let proof = serde_json::json!([[path, attested]]).to_string();
        assert!(attests_directory(&proof, path, attested));
        for refused in [
            "[]".to_owned(),
            serde_json::json!([[path, "0:0"]]).to_string(),
            serde_json::json!([["/other", attested]]).to_string(),
            serde_json::json!([[path, attested], null]).to_string(),
            serde_json::json!([[path, attested], [path, attested]]).to_string(),
            serde_json::json!([["/other", attested], ["/other", "1:2"], [path, attested]])
                .to_string(),
            serde_json::json!([["relative", attested]]).to_string(),
            serde_json::json!([["/a//b", attested]]).to_string(),
            serde_json::json!([["/a/", attested]]).to_string(),
            serde_json::json!([[path, "1:2:3"]]).to_string(),
            serde_json::json!([[path, "1:x"]]).to_string(),
            serde_json::Value::Array(
                (0..65)
                    .map(|index| serde_json::json!([format!("/d{index}"), attested]))
                    .collect(),
            )
            .to_string(),
        ] {
            assert!(!attests_directory(&refused, path, attested), "{refused}");
        }
        assert!(normalized_absolute("/"));
        assert!(!normalized_absolute(""));
        assert!(!normalized_absolute("/a/"));
        assert!(!normalized_absolute("/a//b"));
        assert!(!normalized_absolute("/a/./b"));
        assert!(maps_one_user("1000 1000 1\n"));
        assert!(!maps_one_user("0 0 4294967295"));
        assert!(!maps_one_user(""));
        assert!(!maps_one_user("1000 1000 2"));
        assert!(!maps_one_user("1000 1000 1 5"));
        assert!(overflow_uid_matches("65534\n", 65534));
        assert!(!overflow_uid_matches("65533\n", 65534));
    }

    /// senpi#9823: only an attested directory owned by the overflow uid of a one-user namespace is
    /// trusted; a regular file, a missing ancestor and each unmet condition keep the refusal.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_overflow_owner_is_trusted_only_for_an_attested_directory() {
        use super::userns::{attested_overflow_owner, trusted_overflow_owner};
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("cfg");
        std::fs::create_dir(&dir).expect("mkdir");
        let file = dir.join("key");
        std::fs::write(&file, "value").expect("write");
        let dir_stat = std::fs::symlink_metadata(&dir).expect("stat");
        let file_stat = std::fs::symlink_metadata(&file).expect("stat");
        let dir_path = dir.to_str().expect("utf8 path");
        let file_path = file.to_str().expect("utf8 path");
        let dir_identity = format!("{}:{}", dir_stat.dev(), dir_stat.ino());
        let file_identity = format!("{}:{}", file_stat.dev(), file_stat.ino());
        let dir_proof = serde_json::json!([[dir_path, dir_identity]]).to_string();
        let file_proof = serde_json::json!([[file_path, file_identity]]).to_string();
        let uid_map = "1000 1000 1\n";
        let overflow = dir_stat.uid().to_string();
        let other_uid = dir_stat.uid().wrapping_add(1).to_string();
        assert!(attested_overflow_owner(
            &dir_proof,
            Some(&dir),
            &dir_stat,
            uid_map,
            &overflow
        ));
        assert!(!attested_overflow_owner(
            &dir_proof, None, &dir_stat, uid_map, &overflow
        ));
        assert!(!attested_overflow_owner(
            &dir_proof,
            Some(&dir),
            &dir_stat,
            "0 0 4294967295",
            &overflow
        ));
        assert!(!attested_overflow_owner(
            &dir_proof,
            Some(&dir),
            &dir_stat,
            uid_map,
            &other_uid
        ));
        assert!(!attested_overflow_owner(
            &file_proof,
            Some(&file),
            &file_stat,
            uid_map,
            &file_stat.uid().to_string()
        ));
        assert!(!trusted_overflow_owner(&file_proof, &file, &file_stat));
        assert!(!trusted_overflow_owner(&dir_proof, &dir, &file_stat));
    }

    #[test]
    fn follows_a_symlink_to_a_private_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        std::fs::write(dir.join("target"), "linked").expect("write");
        std::fs::set_permissions(dir.join("target"), std::fs::Permissions::from_mode(0o600))
            .expect("chmod");
        std::os::unix::fs::symlink(dir.join("target"), dir.join("link")).expect("symlink");
        assert_eq!(read(&dir, "link").as_deref(), Ok("linked"));
    }
}
