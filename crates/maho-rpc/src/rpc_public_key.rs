//! Per-launch public endpoint keys (senpi `rpc-public-key.ts`, #3795). A POSIX public host owns one in-memory key per
//! launch, publishes it once after bind as `<agentDir>/rpc/keys/<launchId>` (0600, in a 0700 directory), removes it
//! on dispose, and `host gc` collects records whose process is provably gone. Reading a record is
//! `socket_auth::read_key`.
#![cfg(unix)]
use crate::socket_auth::RpcIdentityError;
use serde_json::{Value, json};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn unsafe_record(path: &Path, detail: impl Into<String>) -> RpcIdentityError {
    RpcIdentityError {
        code: "unsafe_key_record",
        location: path.display().to_string(),
        detail: detail.into(),
        retry_after_ms: None,
    }
}

/// senpi `RPC_LAUNCH_ID`: a lowercase v4 uuid.
pub fn is_launch_id(value: &str) -> bool {
    uuid::Uuid::parse_str(value)
        .is_ok_and(|id| id.get_version_num() == 4 && id.hyphenated().to_string() == value)
}

/// senpi `checkRpcKeyDirectory`: `<root>` and `<root>/rpc` at their realpath, owned by this user without group/other
/// write; `<root>/rpc/keys` itself a real directory owned by this user with mode exactly 0700.
fn check_directory(path: &Path, private_keys: bool) -> Result<(), RpcIdentityError> {
    let checked = if private_keys {
        path.to_path_buf()
    } else {
        std::fs::canonicalize(path).map_err(|error| unsafe_record(path, error.to_string()))?
    };
    let info = std::fs::symlink_metadata(&checked)
        .map_err(|error| unsafe_record(&checked, error.to_string()))?;
    let shown = checked.display();
    if !info.is_dir() {
        return Err(unsafe_record(
            &checked,
            format!("{shown} is not a directory"),
        ));
    }
    if info.uid() != rustix::process::getuid().as_raw() {
        return Err(unsafe_record(
            &checked,
            format!("{shown} is not owned by this user"),
        ));
    }
    let mode = info.mode() & 0o7777;
    if private_keys && mode != 0o700 {
        return Err(unsafe_record(
            &checked,
            format!("{shown} must be mode 0700 (is 0{mode:o}); run: chmod 700 {shown}"),
        ));
    }
    if !private_keys && mode & 0o022 != 0 {
        return Err(unsafe_record(
            &checked,
            format!("{shown} is writable by group or others; run: chmod go-w {shown}"),
        ));
    }
    Ok(())
}

fn check_parents(root: &Path) -> Result<(), RpcIdentityError> {
    check_directory(root, false)?;
    check_directory(&root.join("rpc"), false)
}

/// Creates a file that must not exist yet, and returns once the record in it is synced and its mode is checked. A file
/// that fails after its creation is removed again.
fn create_record(path: &Path, record: &str) -> Result<(), RpcIdentityError> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| unsafe_record(path, error.to_string()))?;
    let written = file
        .write_all(record.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| file.metadata());
    let checked = match written {
        Ok(info)
            if info.is_file()
                && info.uid() == rustix::process::getuid().as_raw()
                && info.mode() & 0o7777 == 0o600 =>
        {
            return Ok(());
        }
        Ok(_) => "not a 0600 regular file owned by this user".to_owned(),
        Err(error) => error.to_string(),
    };
    let _ = std::fs::remove_file(path);
    Err(unsafe_record(path, checked))
}

/// The pid in the name of a staged record, `.<launch id>.<pid>.tmp`.
fn staged_record_writer(name: &str) -> Option<u32> {
    let (launch_id, pid) = name
        .strip_prefix('.')?
        .strip_suffix(".tmp")?
        .split_once('.')?;
    if !is_launch_id(launch_id) {
        return None;
    }
    pid.parse().ok()
}

/// One public binder owns one in-memory key; it never reads a key back from disk (senpi `RpcPublicEndpoint`).
pub struct RpcPublicEndpoint {
    pub key: [u8; 32],
    pub launch_id: String,
    pub record_path: PathBuf,
    agent_dir: PathBuf,
    endpoint: String,
    created: std::sync::atomic::AtomicBool,
}

impl RpcPublicEndpoint {
    pub fn new(agent_dir: &Path, endpoint: &str) -> Result<Self, RpcIdentityError> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|error| RpcIdentityError {
            code: "key_publication_failed",
            location: endpoint.to_owned(),
            detail: error.to_string(),
            retry_after_ms: None,
        })?;
        let launch_id = uuid::Uuid::new_v4().hyphenated().to_string();
        Ok(Self {
            key,
            record_path: agent_dir.join("rpc").join("keys").join(&launch_id),
            launch_id,
            agent_dir: agent_dir.to_path_buf(),
            endpoint: endpoint.to_owned(),
            created: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The public endpoint this key authenticates (senpi `endpoint`).
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Writes the key record once, only after the listener is bound (senpi `publish`); every failure is
    /// `key_publication_failed` naming what was unsafe.
    pub fn publish(&self) -> Result<(), RpcIdentityError> {
        self.write_record().map_err(|cause| RpcIdentityError {
            code: "key_publication_failed",
            location: cause.location.clone(),
            detail: cause.to_string(),
            retry_after_ms: None,
        })
    }

    fn write_record(&self) -> Result<(), RpcIdentityError> {
        fn io(path: &Path) -> impl FnOnce(std::io::Error) -> RpcIdentityError + '_ {
            move |error| unsafe_record(path, error.to_string())
        }
        let rpc = self.agent_dir.join("rpc");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&rpc)
            .map_err(io(&rpc))?;
        check_parents(&self.agent_dir)?;
        let keys = rpc.join("keys");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&keys)
            .map_err(io(&keys))?;
        // An existing keys directory this user owns is tightened; a symlink or a foreign one is refused.
        let directory = std::fs::symlink_metadata(&keys).map_err(io(&keys))?;
        if !directory.is_dir() || directory.uid() != rustix::process::getuid().as_raw() {
            return Err(unsafe_record(&keys, "not a directory owned by this user"));
        }
        if directory.mode() & 0o7777 != 0o700 {
            std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o700))
                .map_err(io(&keys))?;
        }
        check_directory(&keys, true)?;
        let record = json!({
            "version": 1,
            "launch_id": self.launch_id,
            "key": hex::encode(self.key),
            "pid": std::process::id(),
            "process_start": crate::host_reservations::read_process_start_time(std::process::id()),
            "endpoint": self.endpoint,
            "created_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        })
        .to_string();
        self.place(&keys, &record)?;
        self.created
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Some file systems refuse to sync a directory; every running reader sees the record either way.
        let _ = std::fs::File::open(&keys).and_then(|directory| directory.sync_all());
        Ok(())
    }

    /// Gives the record its name in one step, so a reader of `rpc/keys` finds all of it or nothing (senpi#7739). The
    /// link never replaces a file that is already there. A file system without hard links gets the record created in
    /// place.
    fn place(&self, keys: &Path, record: &str) -> Result<(), RpcIdentityError> {
        let path = &self.record_path;
        let staged = keys.join(format!(".{}.{}.tmp", self.launch_id, std::process::id()));
        create_record(&staged, record)?;
        let placed = match std::fs::hard_link(&staged, path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(unsafe_record(path, error.to_string()))
            }
            Err(_) => create_record(path, record),
        };
        // A staged file that cannot be removed now is left to gc.
        let _ = std::fs::remove_file(&staged);
        placed
    }

    /// Removes this launch's own record (senpi `dispose`); a record already gone is fine.
    pub fn dispose(&self) -> std::io::Result<()> {
        if !self
            .created
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(());
        }
        match std::fs::remove_file(&self.record_path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

impl Drop for RpcPublicEndpoint {
    /// senpi's `process.once("exit")` cleanup: the record never outlives its binder.
    fn drop(&mut self) {
        if self.dispose().is_err() {
            eprintln!("senpi rpc host: could not remove own endpoint key record");
        }
    }
}

/// How far one gc pass may go (senpi `{ deadline, maxRecords }`).
#[derive(Debug, Clone, Copy, Default)]
pub struct KeyGcBudget {
    pub deadline: Option<std::time::Instant>,
    pub max_records: Option<usize>,
}

/// The liveness and endpoint probes a gc pass may use (senpi `RpcKeyGcProbes`), injectable so the keep rule is
/// testable without a live host on the machine.
#[derive(Clone, Copy)]
pub struct KeyGcProbes {
    /// senpi `processIsLive`.
    pub is_live: fn(u32) -> bool,
    /// senpi `endpointAnswers`: whether something accepts a connection on the record's endpoint within the bound;
    /// nothing is sent.
    pub endpoint_answers: fn(&str) -> bool,
}

impl Default for KeyGcProbes {
    fn default() -> Self {
        Self {
            is_live: crate::host_reservations::process_is_live,
            endpoint_answers,
        }
    }
}

/// senpi `ENDPOINT_ANSWER_TIMEOUT_MS`.
const ENDPOINT_ANSWER_TIMEOUT_MS: u64 = 1_000;

/// Whether something accepts a connection on this endpoint within the bound; nothing is sent.
/// The connect is non-blocking and bounded by its deadline, so a socket whose listener never accepts cannot
/// strand a probe past the bound.
fn endpoint_answers(endpoint: &str) -> bool {
    endpoint_answers_at(endpoint, ENDPOINT_ANSWER_TIMEOUT_MS)
}

/// Non-blocking unix connect bounded by its timeout: a listener that never accepts returns false at the bound,
/// with no probe thread left behind. std has no non-blocking unix connect, so this goes through libc directly.
#[allow(unsafe_code)]
fn endpoint_answers_at(endpoint: &str, timeout_ms: u64) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::path::Path::new(endpoint);
    let bytes = path.as_os_str().as_bytes();
    let capacity = {
        let probe: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        probe.sun_path.len()
    };
    if bytes.is_empty() || bytes.len() >= capacity {
        return false;
    }
    // SAFETY: `socket` takes plain ints; the result is checked before use and closed exactly once below.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return false;
    }
    let answered = endpoint_connect_bounded(fd, bytes, timeout_ms);
    // SAFETY: `fd` is the socket opened above and no other owner exists.
    unsafe { libc::close(fd) };
    answered
}

#[allow(unsafe_code)]
fn endpoint_connect_bounded(fd: libc::c_int, path: &[u8], timeout_ms: u64) -> bool {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return false;
    }
    // SAFETY: `fcntl` with F_SETFL and the current flags plus O_NONBLOCK on a live socket fd.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return false;
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in addr.sun_path[..path.len()].iter_mut().zip(path) {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: `addr` is zero-initialised with family and path set, and len is exactly its used size.
    // `sun_path` starts after `sun_len` + `sun_family` on macOS (2 bytes) but `sa_family_t` is 1 byte there, so the
    // used size is the field's real offset, not the family type's size.
    let len =
        libc::socklen_t::try_from(std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len())
            .unwrap_or(0);
    let started = unsafe { libc::connect(fd, std::ptr::addr_of!(addr).cast(), len) };
    if started == 0 {
        return true;
    }
    let first = std::io::Error::last_os_error();
    if first.raw_os_error() != Some(libc::EINPROGRESS) {
        return false;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        // getsockopt(SO_ERROR) on a live fd reports the pending connect result.
        let mut pending: libc::c_int = 0;
        let mut pending_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let status = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                std::ptr::addr_of_mut!(pending).cast(),
                &mut pending_len,
            )
        };
        if status == 0 {
            match pending {
                0 => return true,
                libc::EINPROGRESS => {}
                _ => return false,
            }
        } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return false;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// senpi `gcRpcPublicKeys`: unknown process identity keeps a record; only death or observed pid reuse permits
/// collection. A start time that drifted (a Linux `ps lstart` moves with the boot clock, senpi#8005) does not prove
/// reuse while the pid is alive and the record's endpoint still accepts connections: that host is serving, and
/// deleting its record strands its clients with "The task host is unavailable." An unsafe key root is left alone.
pub fn gc_rpc_public_keys(agent_dir: &Path, budget: KeyGcBudget) -> std::io::Result<()> {
    gc_rpc_public_keys_with(agent_dir, budget, KeyGcProbes::default())
}

/// [`gc_rpc_public_keys`] with the liveness and endpoint probes supplied.
pub fn gc_rpc_public_keys_with(
    agent_dir: &Path,
    budget: KeyGcBudget,
    probes: KeyGcProbes,
) -> std::io::Result<()> {
    let keys = agent_dir.join("rpc").join("keys");
    if check_parents(agent_dir).is_err() || check_directory(&keys, true).is_err() {
        return Ok(());
    }
    let names = match std::fs::read_dir(&keys) {
        Ok(names) => names,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut examined = 0usize;
    for name in names {
        let name = name?.file_name().to_string_lossy().into_owned();
        if budget
            .deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            || budget.max_records.is_some_and(|max| examined >= max)
        {
            break;
        }
        // A host killed while it published leaves its staged file behind.
        if staged_record_writer(&name).is_some_and(|writer| !(probes.is_live)(writer)) {
            match std::fs::remove_file(keys.join(&name)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        if !is_launch_id(&name) {
            continue;
        }
        examined += 1;
        let Some(record) = read_record(&keys.join(&name)) else {
            continue;
        };
        let Some(pid) = record["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
        else {
            continue;
        };
        let recorded = match &record["process_start"] {
            Value::Null => None,
            Value::String(start) => Some(start.as_str()),
            _ => continue,
        };
        if process_may_match(pid, recorded) {
            continue;
        }
        // senpi#8005: a live pid whose record still names an endpoint something answers is that host serving; only
        // death or a proven reuse collects it. The endpoint path is per host and per record, so a process holding
        // exactly that path is the host the record names.
        if (probes.is_live)(pid)
            && let Some(endpoint) = record["endpoint"].as_str()
            && (probes.endpoint_answers)(endpoint)
        {
            continue;
        }
        match std::fs::remove_file(keys.join(&name)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// The record behind a launch id, read the way `socket_auth::read_key` checks it; `None` when unsafe or unreadable.
fn read_record(path: &Path) -> Option<Value> {
    let launch = path.file_name()?.to_str()?;
    let root = path.parent()?.parent()?.parent()?;
    crate::socket_auth::read_key(root, launch).ok()??;
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// senpi `processMatchesPidFile`: a dead pid never matches; a live one matches unless its observed start differs from
/// the recorded one by more than `PROCESS_START_TOLERANCE_MS` (`sameProcessStartMs`, so two renderings of one instant
/// agree while a recycled pid does not). Unknown identity (no record, or either side unparseable) keeps the record.
fn process_may_match(pid: u32, recorded: Option<&str>) -> bool {
    if !crate::host_reservations::process_is_running(pid) {
        return false;
    }
    use maho_tool_child::group_ownership::{process_start_time_ms, same_process_start_ms};
    let recorded = recorded.and_then(process_start_time_ms);
    let observed = crate::host_reservations::read_process_start_time(pid);
    let observed = observed.as_deref().and_then(process_start_time_ms);
    if recorded.is_none() || observed.is_none() {
        return true;
    }
    same_process_start_ms(recorded, observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn root() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        temp
    }
    #[test]
    fn publish_writes_a_private_record_that_reads_back_and_dispose_removes_it() {
        let temp = root();
        let endpoint = RpcPublicEndpoint::new(temp.path(), "/tmp/host.sock").unwrap();
        assert!(is_launch_id(&endpoint.launch_id));
        endpoint.publish().unwrap();
        let mode = std::fs::metadata(&endpoint.record_path).unwrap().mode() & 0o7777;
        assert_eq!(mode, 0o600);
        let key = crate::socket_auth::read_key(temp.path(), &endpoint.launch_id)
            .unwrap()
            .unwrap();
        assert_eq!(key, endpoint.key);
        // A live record of this very process is never collected.
        gc_rpc_public_keys(temp.path(), KeyGcBudget::default()).unwrap();
        assert!(endpoint.record_path.exists());
        endpoint.dispose().unwrap();
        assert!(!endpoint.record_path.exists());
    }
    fn names(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(root.join("rpc/keys"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
    #[test]
    fn publication_never_replaces_a_file_and_leaves_no_staged_one() {
        let temp = root();
        let endpoint = RpcPublicEndpoint::new(temp.path(), "/tmp/host.sock").unwrap();
        endpoint.publish().unwrap();
        assert_eq!(
            names(temp.path()),
            std::slice::from_ref(&endpoint.launch_id)
        );

        let taken = RpcPublicEndpoint::new(temp.path(), "/tmp/other.sock").unwrap();
        std::fs::write(&taken.record_path, "sentinel").unwrap();
        assert_eq!(taken.publish().unwrap_err().code, "key_publication_failed");
        taken.dispose().unwrap();
        assert_eq!(
            std::fs::read_to_string(&taken.record_path).unwrap(),
            "sentinel"
        );
        let mut expected = [endpoint.launch_id.clone(), taken.launch_id.clone()];
        expected.sort();
        assert_eq!(names(temp.path()), expected);
    }
    /// A host killed while it published leaves its staged file; one whose writer still runs is about to be linked.
    #[test]
    fn gc_removes_a_staged_record_only_once_its_writer_is_gone() {
        let temp = root();
        let endpoint = RpcPublicEndpoint::new(temp.path(), "/tmp/host.sock").unwrap();
        endpoint.publish().unwrap();
        let launch_id = "00000000-0000-4000-8000-000000000007";
        let staging = format!(".{launch_id}.{}.tmp", std::process::id());
        // A pid no process holds.
        for name in [&staging, &format!(".{launch_id}.2147483646.tmp")] {
            std::fs::write(temp.path().join("rpc/keys").join(name), "").unwrap();
        }
        gc_rpc_public_keys(temp.path(), KeyGcBudget::default()).unwrap();
        assert_eq!(names(temp.path()), [staging, endpoint.launch_id.clone()]);
    }
    /// A recorded start that parses to a different instant from the live pid's (a recycled pid) still collects the
    /// record, while one that does not parse at all keeps it: unknown identity is never proof of reuse (senpi
    /// `processMatchesPidFile`).
    #[test]
    fn gc_collects_a_reused_pid_but_keeps_an_unparseable_start() {
        let temp = root();
        let endpoint = RpcPublicEndpoint::new(temp.path(), "/tmp/host.sock").unwrap();
        endpoint.publish().unwrap();
        let base: Value =
            serde_json::from_slice(&std::fs::read(&endpoint.record_path).unwrap()).unwrap();
        let unparseable = "00000000-0000-4000-8000-000000000002";
        let mut unknown_start = base.clone();
        unknown_start["launch_id"] = unparseable.into();
        unknown_start["process_start"] = "not-this-start".into();
        write_record(temp.path(), unparseable, &unknown_start);
        let reused = "00000000-0000-4000-8000-000000000006";
        let mut other_instant = base;
        other_instant["launch_id"] = reused.into();
        other_instant["process_start"] = "1".into();
        write_record(temp.path(), reused, &other_instant);
        // Nothing answers the record's endpoint, so a start that parses to another instant proves the pid was reused.
        gc_rpc_public_keys_with(
            temp.path(),
            KeyGcBudget::default(),
            KeyGcProbes {
                endpoint_answers: |_| false,
                ..Default::default()
            },
        )
        .unwrap();
        let keys = temp.path().join("rpc/keys");
        assert!(!keys.join(reused).exists());
        assert!(keys.join(unparseable).exists());
    }
    /// Write one key record (0600, owned by this user) into the keys directory.
    fn write_record(root: &Path, launch_id: &str, record: &Value) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let path = root.join("rpc/keys").join(launch_id);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(record.to_string().as_bytes()).unwrap();
    }
    /// rpc-public-auth-records.test.ts (senpi#8005/#8010): on Linux `ps lstart` moves with the boot clock, so a live
    /// host's start can drift past the tolerance. Its record is kept while its endpoint answers; a drifted record
    /// whose endpoint is silent, and a drifted record whose pid is dead, are still collected.
    #[test]
    fn keeps_a_live_hosts_record_whose_start_drifted_while_its_endpoint_answers() {
        let temp = root();
        let endpoint = RpcPublicEndpoint::new(temp.path(), "/tmp/host.sock").unwrap();
        endpoint.publish().unwrap();
        let live: Value =
            serde_json::from_slice(&std::fs::read(&endpoint.record_path).unwrap()).unwrap();
        let skewed = "1";
        let serving = "00000000-0000-4000-8000-000000000003";
        let silent = "00000000-0000-4000-8000-000000000004";
        let mut serving_record = live.clone();
        serving_record["launch_id"] = serving.into();
        serving_record["process_start"] = skewed.into();
        serving_record["endpoint"] = "/sockets/serving.sock".into();
        write_record(temp.path(), serving, &serving_record);
        let mut silent_record = live.clone();
        silent_record["launch_id"] = silent.into();
        silent_record["process_start"] = skewed.into();
        silent_record["endpoint"] = "/sockets/gone.sock".into();
        write_record(temp.path(), silent, &silent_record);
        gc_rpc_public_keys_with(
            temp.path(),
            KeyGcBudget::default(),
            KeyGcProbes {
                is_live: |_| true,
                endpoint_answers: |endpoint| endpoint == "/sockets/serving.sock",
            },
        )
        .unwrap();
        let keys = temp.path().join("rpc/keys");
        let mut left: Vec<String> = std::fs::read_dir(&keys)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let mut expected = vec![endpoint.launch_id.clone(), serving.to_owned()];
        expected.sort();
        assert_eq!(left, expected);
        assert!(!keys.join(silent).exists());
    }
    /// A dead pid permits collection even when something answers the record's endpoint: death is proof, a `drifted`
    /// start is not, and the keep rule needs both the pid and its endpoint.
    #[test]
    fn a_dead_pid_still_collects_its_record_when_the_endpoint_answers() {
        let temp = root();
        let endpoint = RpcPublicEndpoint::new(temp.path(), "/tmp/host.sock").unwrap();
        endpoint.publish().unwrap();
        let dead = "00000000-0000-4000-8000-000000000005";
        let mut record: Value =
            serde_json::from_slice(&std::fs::read(&endpoint.record_path).unwrap()).unwrap();
        record["launch_id"] = dead.into();
        // A pid no process holds: the record copied from the live endpoint would otherwise name this very test process.
        record["pid"] = 2_147_483_646_u32.into();
        write_record(temp.path(), dead, &record);
        gc_rpc_public_keys_with(
            temp.path(),
            KeyGcBudget::default(),
            KeyGcProbes {
                is_live: |_| false,
                endpoint_answers: |_| true,
            },
        )
        .unwrap();
        assert!(!temp.path().join("rpc/keys").join(dead).exists());
    }
    /// The production endpoint probe: a bound Unix listener answers, a path with nothing on it does not.
    #[cfg(unix)]
    #[test]
    fn the_endpoint_probe_answers_a_bound_socket_and_refuses_a_missing_one() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("host.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(endpoint_answers(&socket.to_string_lossy()));
        drop(listener);
        assert!(!endpoint_answers(
            &temp.path().join("gone.sock").to_string_lossy()
        ));
    }
    #[test]
    fn a_group_writable_root_refuses_publication() {
        let temp = root();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
        let endpoint = RpcPublicEndpoint::new(temp.path(), "/tmp/host.sock").unwrap();
        let error = endpoint.publish().unwrap_err();
        assert_eq!(error.code, "key_publication_failed");
    }
}
