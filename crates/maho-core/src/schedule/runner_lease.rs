//! coding-agent/src/core/extensions/builtin/schedule/runner-lease.ts.
use super::{Result, ScheduleError, store::*};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::UNIX_EPOCH,
};

pub const RUNNER_HEARTBEAT_STALE_MS: u64 = 120_000;
pub const RUNNER_HEARTBEAT_INTERVAL_MS: u64 = 30_000;
pub const DEFAULT_MAX_DELIVERY_MS: u64 = 900_000;
const MOVE_LOCK_STALE_MS: u64 = 30_000;

#[async_trait::async_trait]
pub trait ProcessProbes: Sync {
    fn own_identity(&self) -> RunnerIdentity;
    fn boot_at_ms(&self) -> u64;
    fn own_boot_at_ms(&self, fresh: bool) -> u64 {
        let _ = fresh;
        self.boot_at_ms()
    }
    fn now(&self) -> u64;
    fn pid_alive(&self, pid: u32) -> Result<bool>;
    fn delivery_group_alive(&self, pid: u32) -> Result<bool>;
    async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>>;
}
pub fn same_process_start(left: u64, right: u64) -> bool {
    left.abs_diff(right) <= 3_000
}
pub(crate) fn same_boot(left: u64, right: u64) -> bool {
    left.abs_diff(right) <= 120_000
}
pub(crate) fn same_boot_as_own(other_boot_at_ms: u64, probes: &dyn ProcessProbes) -> bool {
    if same_boot(other_boot_at_ms, probes.own_boot_at_ms(false)) {
        return true;
    }
    same_boot(other_boot_at_ms, probes.own_boot_at_ms(true))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunnerHolder {
    /// A live session holding the lease while it delivers its own jobs (senpi#4130).
    Session,
    #[default]
    Runner,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveRunner {
    pub pid: u32,
    pub process_started_at_ms: u64,
    pub beat_at: u64,
    #[serde(default)]
    pub watch: bool,
    pub exec: Option<String>,
    /// `session`: an open session holding the lease while it delivers its own jobs (senpi#4130); else a runner.
    #[serde(default = "default_holder_kind")]
    pub holder: RunnerHolder,
}
fn default_holder_kind() -> RunnerHolder {
    RunnerHolder::Runner
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Holder {
    pub(crate) pid: u32,
    pub(crate) boot_at_ms: u64,
    pub(crate) process_started_at_ms: u64,
    /// The kernel's per-boot identifier (`/proc/sys/kernel/random/boot_id` on Linux), which a
    /// wall-clock step does not move (senpi#9680); absent in records of older builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot_id: Option<String>,
}

fn read_native_boot_at_ms() -> std::result::Result<u64, String> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string("/proc/stat").map_err(|error| error.to_string())?;
        stat.lines()
            .find_map(|line| {
                line.strip_prefix("btime ")
                    .and_then(|value| value.parse::<u64>().ok())
            })
            .and_then(|seconds| seconds.checked_mul(1000))
            .ok_or_else(|| "cannot read boot instant".into())
    }
    #[cfg(target_os = "macos")]
    {
        // In process: spawning /usr/sbin/sysctl fails with EPERM inside the macOS sandbox.
        darwin_boot_at_ms()
    }
    #[cfg(windows)]
    {
        let now = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| error.to_string())?
                .as_millis(),
        )
        .map_err(|error| error.to_string())?;
        now.checked_sub(winsafe::GetTickCount64())
            .ok_or_else(|| "cannot read boot instant".into())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Err("session holder identity is unsupported on this platform".into())
    }
}

fn read_native_own_start_ms(boot: u64) -> std::result::Result<u64, String> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string("/proc/self/stat").map_err(|error| error.to_string())?;
        let ticks = stat
            .rsplit_once(") ")
            .and_then(|(_, fields)| fields.split_whitespace().nth(19))
            .and_then(|ticks| ticks.parse::<u64>().ok())
            .ok_or("cannot read process start")?;
        let hz = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
            .map_err(|error| error.to_string())?
            .and_then(|hz| u64::try_from(hz).ok())
            .filter(|hz| *hz > 0)
            .ok_or("cannot read clock ticks")?;
        let start = ticks
            .checked_mul(1000)
            .and_then(|ticks| boot.checked_add(ticks / hz))
            .ok_or("process start overflow")?;
        Ok(start / 1000 * 1000)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = boot;
        // In process via libproc: spawning /bin/ps fails with EPERM inside the macOS sandbox, and a
        // cached failure here makes every session write lose its hold. Second precision, matching
        // the `ps -o lstart=` values older binaries wrote.
        let pid = i32::try_from(std::process::id()).map_err(|error| error.to_string())?;
        let info = libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(pid, 0)?;
        info.pbi_start_tvsec
            .checked_mul(1000)
            .ok_or_else(|| "cannot read process start".into())
    }
    #[cfg(windows)]
    {
        let _ = boot;
        // In process, never a `powershell`/WMI probe: that fork ran on every session open before the
        // first write and took up to a minute on a loaded machine. Boot is wall clock minus uptime
        // (`same_boot` tolerates the jitter); start is this process's creation FILETIME.
        const FILETIME_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
        let (created, _, _, _) = winsafe::HPROCESS::GetCurrentProcess()
            .GetProcessTimes()
            .map_err(|error| format!("process identity: {error}"))?;
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        let start = ticks
            .checked_sub(FILETIME_UNIX_EPOCH_TICKS)
            .ok_or("invalid process start")?
            / 10_000;
        Ok(start / 1000 * 1000)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = boot;
        Err("session holder identity is unsupported on this platform".into())
    }
}

/// The kernel's boot record in ms, read once per process unless `fresh` asks for a new read. A failed
/// read is not remembered so the next call retries (senpi#3152).
pub(crate) fn native_boot_at_ms(fresh: bool) -> std::result::Result<u64, String> {
    static BOOT: OnceLock<Mutex<Option<u64>>> = OnceLock::new();
    let mut cached = BOOT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if fresh {
        *cached = None;
    }
    if let Some(boot) = *cached {
        return Ok(boot);
    }
    let boot = read_native_boot_at_ms()?;
    *cached = Some(boot);
    Ok(boot)
}

pub(crate) fn native_identity() -> std::result::Result<(u64, u64), String> {
    static START: OnceLock<Mutex<Option<u64>>> = OnceLock::new();
    let boot = native_boot_at_ms(false)?;
    let mut cached = START
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(start) = *cached {
        return Ok((boot, start));
    }
    let start = read_native_own_start_ms(boot)?;
    *cached = Some(start);
    Ok((boot, start))
}

/// darwin process start instant (ms, second precision) via `libproc` (arg 1 includes zombies,
/// matching `ps`), read in process without spawning `/bin/ps` (EPERM inside the macOS sandbox).
#[cfg(target_os = "macos")]
pub fn darwin_process_start_ms(pid: u32) -> Option<u64> {
    let pid = i32::try_from(pid).ok()?;
    libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(pid, 1)
        .ok()
        .and_then(|info| info.pbi_start_tvsec.checked_mul(1000))
}

/// darwin boot instant (ms, second precision) from `kern.boottime`, read in process without a
/// `sysctl` spawn so it also works inside the macOS sandbox.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn darwin_boot_at_ms() -> std::result::Result<u64, String> {
    let mut boot = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of::<libc::timeval>();
    // SAFETY: the name is a NUL-terminated literal, and `boot`/`size` are live locals describing
    // a buffer of exactly `size` bytes; no new value is written (null/0).
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            std::ptr::from_mut(&mut boot).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return Err(format!(
            "kern.boottime: {}",
            std::io::Error::last_os_error()
        ));
    }
    u64::try_from(boot.tv_sec)
        .ok()
        .filter(|seconds| *seconds > 0)
        .and_then(|seconds| seconds.checked_mul(1000))
        .ok_or_else(|| "cannot read boot instant".into())
}

#[derive(Debug)]
struct HolderRecord {
    path: PathBuf,
    mine: String,
}
fn holder_records() -> &'static Mutex<HashMap<PathBuf, Weak<HolderRecord>>> {
    static RECORDS: OnceLock<Mutex<HashMap<PathBuf, Weak<HolderRecord>>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
}
impl Drop for HolderRecord {
    fn drop(&mut self) {
        crate::session_holder_republish::stop_keeping_holder_record(&self.path);
        let _records = holder_records()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = (|| -> Result<()> {
            if read_lease_text(&self.path)?.as_deref() == Some(self.mine.as_str()) {
                unlink_if_present(&self.path)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!(
                "cannot release session holder {}: {error}",
                self.path.display()
            );
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SessionHold {
    _record: Arc<HolderRecord>,
}

/// The host endpoint a holder record names (senpi `SessionHolderEndpoint`), so a foreign process can
/// tell which host generation holds the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionHolderEndpoint {
    pub host_instance: Option<String>,
    pub host_socket: Option<String>,
    pub host_daemon_dir: Option<String>,
}

pub(crate) fn hold_session_file(
    session_file: &Path,
    session_id: &str,
    cwd: &str,
    expect_existing: bool,
) -> Result<SessionHold> {
    hold_session_file_with_endpoint(session_file, session_id, cwd, expect_existing, None)
}

pub(crate) fn hold_session_file_with_endpoint(
    session_file: &Path,
    session_id: &str,
    cwd: &str,
    expect_existing: bool,
    endpoint: Option<&SessionHolderEndpoint>,
) -> Result<SessionHold> {
    let (boot, start) = native_identity().map_err(ScheduleError::Invalid)?;
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| ScheduleError::Invalid(error.to_string()))?
            .as_millis(),
    )
    .map_err(|error| ScheduleError::Invalid(error.to_string()))?;
    hold_session_file_with_identity(
        session_file,
        session_id,
        cwd,
        expect_existing,
        Holder {
            pid: std::process::id(),
            boot_at_ms: boot,
            process_started_at_ms: start,
            boot_id: maho_support::process_probe::boot_id(),
        },
        now,
        endpoint,
    )
}

pub(crate) fn hold_session_file_with_identity(
    session_file: &Path,
    session_id: &str,
    cwd: &str,
    expect_existing: bool,
    identity: Holder,
    now: u64,
    endpoint: Option<&SessionHolderEndpoint>,
) -> Result<SessionHold> {
    let (directory, resolved_file) = holders_dir(session_file, session_id)?;
    ensure_dir(&directory)?;
    let admission = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("move-admission"))?;
    admission
        .try_lock_shared()
        .map_err(|error| ScheduleError::Invalid(format!("session is being moved: {error}")))?;
    let path = directory.join(format!("{}.json", identity.pid));
    let mut records = holder_records()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    records.retain(|_, record| record.strong_count() > 0);
    let record = match records.get(&path).and_then(Weak::upgrade) {
        Some(record) => record,
        None => {
            ensure_dir(&directory)?;
            let mut record_json = serde_json::json!({"pid":identity.pid,"bootAtMs":identity.boot_at_ms,"processStartedAtMs":identity.process_started_at_ms,"cwd":cwd,"token":uuid::Uuid::new_v4().to_string()});
            if let (Some(boot_id), Some(object)) =
                (identity.boot_id.as_deref(), record_json.as_object_mut())
            {
                object.insert(
                    "bootId".to_owned(),
                    serde_json::Value::String(boot_id.to_owned()),
                );
            }
            if let (Some(endpoint), Some(object)) = (endpoint, record_json.as_object_mut()) {
                for (key, value) in [
                    ("host_instance", &endpoint.host_instance),
                    ("host_socket", &endpoint.host_socket),
                    ("host_daemon_dir", &endpoint.host_daemon_dir),
                ] {
                    if let Some(value) = value {
                        object.insert(key.to_owned(), serde_json::Value::String(value.clone()));
                    }
                }
            }
            let mine = serde_json::to_string(&record_json)?;
            write_atomic(&path, &mine)?;
            crate::session_holder_republish::keep_holder_record_published(
                &path,
                &mine,
                &resolved_file,
            );
            let record = Arc::new(HolderRecord {
                path: path.clone(),
                mine,
            });
            records.insert(path, Arc::downgrade(&record));
            record
        }
    };
    drop(records);
    let hold = SessionHold { _record: record };
    if let Some(raw) = read_lease_text(&directory.join("move.lock"))? {
        let age = lock_age(&directory.join("move.lock"), now)?;
        if age <= MOVE_LOCK_STALE_MS {
            let pid = serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|value| value["pid"].as_u64())
                .and_then(|pid| u32::try_from(pid).ok());
            if pid.is_none_or(native_pid_alive) {
                return Err(ScheduleError::Invalid("session is being moved".into()));
            }
        }
    }
    if expect_existing && !session_file.try_exists()? {
        return Err(ScheduleError::Invalid(format!(
            "session file was moved: {}",
            session_file.display()
        )));
    }
    Ok(hold)
}

pub(crate) fn native_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
            Ok(()) | Err(nix::errno::Errno::EPERM) => true,
            Err(nix::errno::Errno::ESRCH) => false,
            Err(_) => true,
        }
    }
    #[cfg(windows)]
    {
        // In process: PATH may lack PowerShell (senpi#9446), and the probe's answer is the same
        // whole-microsecond FILETIME text older records hold (senpi#3070).
        maho_support::process_probe::probe(pid) != maho_support::process_probe::ProcessProbe::Dead
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

pub(crate) fn session_holders_dir(session_file: &Path, session_id: &str) -> Result<PathBuf> {
    Ok(holders_dir(session_file, session_id)?.0)
}

/// The holder directory of `session_file` plus the moved-path resolved session file it was built from
/// (senpi#2898), so a record's put-back resolves the path once and cannot disagree with its directory.
fn holders_dir(session_file: &Path, session_id: &str) -> Result<(PathBuf, String)> {
    let resolved = super::moved_paths::resolve(&session_file.to_string_lossy());
    let parent = Path::new(&resolved)
        .parent()
        .ok_or_else(|| ScheduleError::Invalid("session file has no parent".into()))?;
    Ok((
        parent
            .join("session-holders")
            .join(encode_session_id(session_id)),
        resolved,
    ))
}
pub(crate) enum LockState {
    Free,
    /// `unproven`: the holder pid is alive but its start time could not be read, so a caller with
    /// positive evidence that the holder's host generation ended may still reclaim it.
    Held(Option<Holder>, bool),
    Stale(String),
}
pub fn read_lease_text(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
fn temp_path(path: &Path, extension: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".{}.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4(),
        extension
    ));
    PathBuf::from(name)
}
fn publish_exclusive(path: &Path, text: &str) -> Result<()> {
    let temp = temp_path(path, "tmp");
    let result = (|| -> Result<()> {
        private_file(&temp)?.write_all(text.as_bytes())?;
        match fs::hard_link(&temp, path) {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                private_file(path)?.write_all(text.as_bytes())?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    })();
    unlink_if_present(&temp)?;
    result
}
fn lock_age(path: &Path, now: u64) -> Result<u64> {
    match fs::metadata(path) {
        Ok(info) => {
            let modified = info
                .modified()?
                .duration_since(UNIX_EPOCH)
                .map_err(|error| ScheduleError::Invalid(error.to_string()))?;
            let ms = u64::try_from(modified.as_millis())
                .map_err(|error| ScheduleError::Invalid(error.to_string()))?;
            Ok(now.saturating_sub(ms))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}
pub(crate) async fn reclaim_lock_state(
    path: &Path,
    probes: &dyn ProcessProbes,
) -> Result<LockState> {
    let Some(raw) = read_lease_text(path)? else {
        return Ok(LockState::Free);
    };
    let holder: Holder = match serde_json::from_str(&raw) {
        Ok(holder) => holder,
        Err(_) => {
            return Ok(if lock_age(path, probes.now())? > 30_000 {
                LockState::Stale(raw)
            } else {
                LockState::Held(None, false)
            });
        }
    };
    // The per-boot identifier decides whenever both sides have one, so a real reboot is never read
    // as the same boot even if the boot instants land inside the tolerance; a legacy record
    // without one keeps the boot-instant rule (senpi#9680). A record from another boot is stale at
    // once: no probe below can make it the holder of this boot.
    let current_boot_id = maho_support::process_probe::boot_id();
    let same_boot_id = matches!(
        (holder.boot_id.as_deref(), current_boot_id.as_deref()),
        (Some(recorded), Some(current)) if recorded == current
    );
    let this_boot = match (holder.boot_id.as_deref(), current_boot_id.as_deref()) {
        (Some(recorded), Some(current)) => recorded == current,
        (Some(_), None) => false,
        (None, _) => same_boot_as_own(holder.boot_at_ms, probes),
    };
    if !this_boot {
        return Ok(LockState::Stale(raw));
    }
    let own = probes.own_identity();
    if holder.pid == own.pid {
        return Ok(
            if same_process_start(holder.process_started_at_ms, own.process_started_at_ms) {
                LockState::Held(Some(holder), false)
            } else {
                LockState::Stale(raw)
            },
        );
    }
    if !probes.pid_alive(holder.pid)? {
        return Ok(LockState::Stale(raw));
    }
    match probes.process_start_ms(holder.pid).await? {
        None => Ok(LockState::Held(Some(holder), true)),
        Some(observed) => {
            // Setting the clock on Linux moves the boot instant and an observed start alike: only
            // the start since the boot stays, so a record from before the step is still the holder
            // (senpi#9680). Only a matching per-boot identifier bridges that step; a legacy record
            // without one keeps the plain start comparison.
            let same = same_process_start(holder.process_started_at_ms, observed)
                || (same_boot_id
                    && same_start_since_boot(
                        holder.process_started_at_ms,
                        holder.boot_at_ms,
                        observed,
                        probes.own_boot_at_ms(true),
                    ));
            Ok(if same {
                LockState::Held(Some(holder), false)
            } else {
                LockState::Stale(raw)
            })
        }
    }
}

/// The start measured from the boot alone, for a record whose boot instant is not this boot's
/// (senpi#9680). Setting the clock on Linux moves both instants and the boot alike, so the
/// difference between them stays.
pub(crate) fn same_start_since_boot(
    recorded_started_at_ms: u64,
    recorded_boot_at_ms: u64,
    observed_started_at_ms: u64,
    boot_at_ms: u64,
) -> bool {
    let recorded = i128::from(recorded_started_at_ms) - i128::from(recorded_boot_at_ms);
    let observed = i128::from(observed_started_at_ms) - i128::from(boot_at_ms);
    (recorded - observed).abs() <= 3_000
}
pub(crate) fn break_stale_lock(path: &Path, inspected: &str) -> Result<()> {
    let aside = temp_path(path, "broken");
    match fs::rename(path, &aside) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let restored = match fs::read_to_string(&aside) {
        Ok(moved) if moved != inspected => match publish_exclusive(path, &moved) {
            Err(ScheduleError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Ok(())
            }
            result => result,
        },
        Ok(_) => Ok(()),
        // Only a dead owner's aside is swept as an orphan (senpi#9306), so there is nothing to put back.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    };
    // The aside goes on every path, a failed restore included (senpi#9306); the restore's error wins.
    let removed = unlink_if_present(&aside);
    restored.and(removed)
}
pub fn write_runner_lease(
    dir: &Path,
    probes: &dyn ProcessProbes,
    started_at: u64,
    watch: bool,
    exec: Option<&str>,
) -> Result<()> {
    write_runner_lease_as(dir, probes, started_at, watch, exec, RunnerHolder::Runner)
}

/// `write_runner_lease` with an explicit holder: a live session records `holder: "session"` (senpi#4130).
pub fn write_runner_lease_as(
    dir: &Path,
    probes: &dyn ProcessProbes,
    started_at: u64,
    watch: bool,
    exec: Option<&str>,
    holder: RunnerHolder,
) -> Result<()> {
    ensure_dir(&runners_dir(dir))?;
    let owner = probes.own_identity();
    let value = serde_json::json!({"pid":owner.pid,"processStartedAtMs":owner.process_started_at_ms,
        "bootAtMs":probes.boot_at_ms(),"beatAt":probes.now(),"startedAt":started_at,"watch":watch,"exec":exec,"holder":holder});
    write_atomic(
        &runners_dir(dir).join(format!("{}.json", owner.pid)),
        &serde_json::to_string(&value)?,
    )
}
pub fn remove_runner_lease(dir: &Path, owner: &RunnerIdentity) -> Result<()> {
    unlink_if_present(&runners_dir(dir).join(format!("{}.json", owner.pid)))
}
pub async fn live_runners(dir: &Path, probes: &dyn ProcessProbes) -> Result<Vec<LiveRunner>> {
    let mut runners = Vec::new();
    for name in names(&runners_dir(dir))? {
        if !name
            .strip_suffix(".json")
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let path = runners_dir(dir).join(name);
        match reclaim_lock_state(&path, probes).await? {
            LockState::Stale(raw) => break_stale_lock(&path, &raw)?,
            LockState::Held(Some(holder), _) => {
                if let Some(raw) = read_lease_text(&path)?
                    && let Ok(mut runner) = serde_json::from_str::<LiveRunner>(&raw)
                {
                    runner.pid = holder.pid;
                    runner.process_started_at_ms = holder.process_started_at_ms;
                    runners.push(runner);
                }
            }
            LockState::Free | LockState::Held(None, _) => {}
        }
    }
    Ok(runners)
}
pub async fn is_watch_runner_available(dir: &Path, probes: &dyn ProcessProbes) -> Result<bool> {
    Ok(live_runners(dir, probes).await?.iter().any(|runner| {
        runner.watch && probes.now().saturating_sub(runner.beat_at) <= RUNNER_HEARTBEAT_STALE_MS
    }))
}
pub fn is_owner_among(owner: &RunnerIdentity, runners: &[LiveRunner]) -> bool {
    runners.iter().any(|runner| {
        runner.pid == owner.pid
            && same_process_start(runner.process_started_at_ms, owner.process_started_at_ms)
    })
}
pub fn encode_session_id(id: &str) -> String {
    let mut encoded = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}
pub enum SessionDeliveryLock {
    Acquired(DeliveryLock),
    Held { held_by_pid: Option<u32> },
}
pub struct DeliveryLock {
    path: PathBuf,
    mine: String,
    identity: serde_json::Value,
}
impl DeliveryLock {
    pub fn attach_delivery(&mut self, pid: u32, now: u64) -> Result<()> {
        if read_lease_text(&self.path)?.as_deref() != Some(&self.mine) {
            return Err(ScheduleError::Invalid(
                "session delivery lock was lost".into(),
            ));
        }
        let mut next = self.identity.clone();
        next["deliveryPid"] = pid.into();
        next["deliveryStartedAtMs"] = (now / 1000 * 1000).into();
        let next = serde_json::to_string(&next)?;
        write_atomic(&self.path, &next)?;
        self.mine = next;
        Ok(())
    }
    pub fn release(self) -> Result<()> {
        if read_lease_text(&self.path)?.as_deref() == Some(&self.mine) {
            unlink_if_present(&self.path)?;
        }
        Ok(())
    }
}
async fn orphaned_delivery(raw: &str, age: u64, probes: &dyn ProcessProbes) -> Result<Option<u32>> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(None);
    };
    if !value["bootAtMs"]
        .as_u64()
        .is_some_and(|boot| same_boot_as_own(boot, probes))
    {
        return Ok(None);
    }
    let pid = value["deliveryPid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok());
    let start = value["deliveryStartedAtMs"].as_u64();
    let (Some(pid), Some(start)) = (pid, start) else {
        return Ok(
            if value["gated"] == false
                && value["maxDeliveryMs"]
                    .as_u64()
                    .is_some_and(|max| age <= max)
            {
                value["pid"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
            } else {
                None
            },
        );
    };
    if !probes.delivery_group_alive(pid)? {
        return Ok(None);
    }
    if !probes.pid_alive(pid)? {
        return Ok(Some(pid));
    }
    Ok(probes
        .process_start_ms(pid)
        .await?
        .filter(|observed| same_process_start(start, *observed))
        .map(|_| pid))
}
pub async fn acquire_session_delivery_lock(
    dir: &Path,
    session_id: &str,
    probes: &dyn ProcessProbes,
    gated: bool,
    max_delivery_ms: u64,
) -> Result<SessionDeliveryLock> {
    let path = dir
        .join("sessions")
        .join(format!("{}.lock", encode_session_id(session_id)));
    let owner = probes.own_identity();
    let mut identity = serde_json::json!({"pid":owner.pid,"bootAtMs":probes.boot_at_ms(),
        "processStartedAtMs":owner.process_started_at_ms,
        "gated":gated,"maxDeliveryMs":max_delivery_ms});
    if let (Some(boot_id), Some(object)) = (
        maho_support::process_probe::boot_id(),
        identity.as_object_mut(),
    ) {
        object.insert("bootId".to_owned(), serde_json::Value::String(boot_id));
    }
    let mine = serde_json::to_string(&identity)?;
    for _ in 0..3 {
        match publish_exclusive(&path, &mine) {
            Ok(()) => {
                return Ok(SessionDeliveryLock::Acquired(DeliveryLock {
                    path,
                    mine,
                    identity,
                }));
            }
            Err(ScheduleError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                ensure_dir(&dir.join("sessions"))?;
                continue;
            }
            Err(ScheduleError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        match reclaim_lock_state(&path, probes).await? {
            LockState::Held(holder, _) => {
                return Ok(SessionDeliveryLock::Held {
                    held_by_pid: holder.map(|holder| holder.pid),
                });
            }
            LockState::Stale(raw) => {
                if let Some(pid) =
                    orphaned_delivery(&raw, lock_age(&path, probes.now())?, probes).await?
                {
                    return Ok(SessionDeliveryLock::Held {
                        held_by_pid: Some(pid),
                    });
                }
                break_stale_lock(&path, &raw)?;
            }
            LockState::Free => {}
        }
    }
    Ok(SessionDeliveryLock::Held { held_by_pid: None })
}

/// Lets plain `ProcessProbes` serve the holder-record reader (no host-generation evidence).
struct PlainHolderProbes<'a>(&'a dyn ProcessProbes);

#[async_trait::async_trait]
impl ProcessProbes for PlainHolderProbes<'_> {
    fn own_identity(&self) -> RunnerIdentity {
        self.0.own_identity()
    }
    fn boot_at_ms(&self) -> u64 {
        self.0.boot_at_ms()
    }
    fn own_boot_at_ms(&self, fresh: bool) -> u64 {
        self.0.own_boot_at_ms(fresh)
    }
    fn now(&self) -> u64 {
        self.0.now()
    }
    fn pid_alive(&self, pid: u32) -> Result<bool> {
        self.0.pid_alive(pid)
    }
    fn delivery_group_alive(&self, pid: u32) -> Result<bool> {
        self.0.delivery_group_alive(pid)
    }
    async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>> {
        self.0.process_start_ms(pid).await
    }
}
impl crate::session_holder_records::SessionHolderProbes for PlainHolderProbes<'_> {}

pub async fn live_session_holder_pids(
    session_file: &Path,
    session_id: &str,
    probes: &dyn ProcessProbes,
) -> Result<Vec<u32>> {
    let holders = crate::session_holder_records::live_session_holders(
        session_file,
        session_id,
        &PlainHolderProbes(probes),
    )
    .await?;
    Ok(holders.into_iter().map(|holder| holder.pid).collect())
}

#[cfg(test)]
mod holder_tests {
    use super::*;

    /// senpi#9306: a restore that fails leaves no aside behind and reports why it failed.
    #[test]
    fn a_failed_restore_removes_the_aside_and_returns_its_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = dir.path().join("s.lock");
        std::fs::write(&lock, [0xff, 0xfe]).expect("unreadable lock");

        let error = break_stale_lock(&lock, "inspected").expect_err("restore fails");

        assert!(
            matches!(&error, ScheduleError::Io(error) if error.kind() == std::io::ErrorKind::InvalidData),
            "{error}"
        );
        assert_eq!(std::fs::read_dir(dir.path()).expect("read dir").count(), 0);
    }

    struct Probes;
    #[async_trait::async_trait]
    impl ProcessProbes for Probes {
        fn own_identity(&self) -> RunnerIdentity {
            RunnerIdentity {
                pid: 101,
                process_started_at_ms: 1_000_000,
            }
        }
        fn boot_at_ms(&self) -> u64 {
            100_000
        }
        fn now(&self) -> u64 {
            2_000_000
        }
        fn pid_alive(&self, pid: u32) -> Result<bool> {
            Ok(pid == 101)
        }
        fn delivery_group_alive(&self, _: u32) -> Result<bool> {
            Ok(false)
        }
        async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>> {
            Ok((pid == 101).then_some(1_000_000))
        }
    }
    fn identity() -> Holder {
        Holder {
            pid: 101,
            boot_at_ms: 100_000,
            process_started_at_ms: 1_000_000,
            boot_id: None,
        }
    }

    #[tokio::test]
    async fn holder_remains_until_last_same_process_owner_releases() -> Result<()> {
        // Given
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let first =
            hold_session_file_with_identity(&file, "session", "/work", false, identity(), 0, None)?;
        let second =
            hold_session_file_with_identity(&file, "session", "/work", false, identity(), 0, None)?;
        // When
        drop(first);
        // Then
        assert_eq!(
            live_session_holder_pids(&file, "session", &Probes).await?,
            vec![101]
        );
        drop(second);
        assert!(
            live_session_holder_pids(&file, "session", &Probes)
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn holder_stands_after_a_wall_clock_step_when_a_fresh_boot_read_matches() -> Result<()> {
        struct SteppedBootProbes {
            cached_before_step: u64,
            moved_boot: u64,
        }
        #[async_trait::async_trait]
        impl ProcessProbes for SteppedBootProbes {
            fn own_identity(&self) -> RunnerIdentity {
                RunnerIdentity {
                    pid: 202,
                    process_started_at_ms: 2_000_000,
                }
            }
            fn boot_at_ms(&self) -> u64 {
                self.cached_before_step
            }
            fn own_boot_at_ms(&self, fresh: bool) -> u64 {
                if fresh {
                    self.moved_boot
                } else {
                    self.cached_before_step
                }
            }
            fn now(&self) -> u64 {
                2_300_000
            }
            fn pid_alive(&self, pid: u32) -> Result<bool> {
                Ok(pid == 101)
            }
            fn delivery_group_alive(&self, _: u32) -> Result<bool> {
                Ok(false)
            }
            async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>> {
                Ok((pid == 101).then_some(1_000_000))
            }
        }

        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let moved_holder = Holder {
            pid: 101,
            boot_at_ms: 400_000,
            process_started_at_ms: 1_000_000,
            boot_id: None,
        };
        let _hold = hold_session_file_with_identity(
            &file,
            "session",
            "/work",
            false,
            moved_holder,
            0,
            None,
        )?;
        let probes = SteppedBootProbes {
            cached_before_step: 100_000,
            moved_boot: 400_000,
        };
        assert_eq!(
            live_session_holder_pids(&file, "session", &probes).await?,
            vec![101]
        );
        Ok(())
    }

    #[test]
    fn start_since_boot_stays_when_a_clock_step_moves_both_instants() {
        assert!(same_start_since_boot(
            1_200_000, 1_000_000, 1_500_000, 1_300_000
        ));
        assert!(!same_start_since_boot(
            1_200_000, 1_000_000, 1_600_000, 1_300_000
        ));
    }

    /// senpi#9680: a holder wrote its record before the clock was set forward, so its recorded
    /// boot and start are both older than this boot's; on Linux the start since the boot still
    /// names it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn holder_survives_a_clock_step_that_moved_the_boot_it_recorded() -> Result<()> {
        struct SteppedClockProbes;
        #[async_trait::async_trait]
        impl ProcessProbes for SteppedClockProbes {
            fn own_identity(&self) -> RunnerIdentity {
                RunnerIdentity {
                    pid: 202,
                    process_started_at_ms: 2_300_000,
                }
            }
            fn boot_at_ms(&self) -> u64 {
                400_000
            }
            fn own_boot_at_ms(&self, _fresh: bool) -> u64 {
                400_000
            }
            fn now(&self) -> u64 {
                2_300_000
            }
            fn pid_alive(&self, pid: u32) -> Result<bool> {
                Ok(pid == 101)
            }
            fn delivery_group_alive(&self, _: u32) -> Result<bool> {
                Ok(false)
            }
            async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>> {
                Ok((pid == 101).then_some(1_300_000))
            }
        }

        let Some(boot_id) = maho_support::process_probe::boot_id() else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let before_step = Holder {
            pid: 101,
            boot_at_ms: 100_000,
            process_started_at_ms: 1_000_000,
            boot_id: Some(boot_id),
        };
        let _hold = hold_session_file_with_identity(
            &file,
            "session",
            "/work",
            false,
            before_step,
            0,
            None,
        )?;
        assert_eq!(
            live_session_holder_pids(&file, "session", &SteppedClockProbes).await?,
            vec![101]
        );
        Ok(())
    }

    /// senpi#9680: a record from another boot whose relative start happens to match must not hold
    /// the lock; only a matching per-boot identifier bridges a clock step.
    #[tokio::test]
    async fn holder_from_another_boot_with_the_same_start_since_boot_is_stale() -> Result<()> {
        struct SameRelativeStartProbes;
        #[async_trait::async_trait]
        impl ProcessProbes for SameRelativeStartProbes {
            fn own_identity(&self) -> RunnerIdentity {
                RunnerIdentity {
                    pid: 202,
                    process_started_at_ms: 2_300_000,
                }
            }
            fn boot_at_ms(&self) -> u64 {
                400_000
            }
            fn own_boot_at_ms(&self, _fresh: bool) -> u64 {
                400_000
            }
            fn now(&self) -> u64 {
                2_300_000
            }
            fn pid_alive(&self, pid: u32) -> Result<bool> {
                Ok(pid == 101)
            }
            fn delivery_group_alive(&self, _: u32) -> Result<bool> {
                Ok(false)
            }
            async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>> {
                Ok((pid == 101).then_some(1_300_000))
            }
        }

        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let previous_boot = Holder {
            pid: 101,
            boot_at_ms: 100_000,
            process_started_at_ms: 1_000_000,
            boot_id: Some("previous-boot".into()),
        };
        let _hold = hold_session_file_with_identity(
            &file,
            "session",
            "/work",
            false,
            previous_boot,
            0,
            None,
        )?;
        assert!(
            live_session_holder_pids(&file, "session", &SameRelativeStartProbes)
                .await?
                .is_empty()
        );
        Ok(())
    }

    /// senpi#9680: a mismatched per-boot identifier is decisive even when the boot instants and
    /// the process start both match.
    #[tokio::test]
    async fn holder_with_a_different_boot_id_is_stale_even_when_the_boot_instant_matches()
    -> Result<()> {
        struct MatchingInstantProbes;
        #[async_trait::async_trait]
        impl ProcessProbes for MatchingInstantProbes {
            fn own_identity(&self) -> RunnerIdentity {
                RunnerIdentity {
                    pid: 202,
                    process_started_at_ms: 2_000_000,
                }
            }
            fn boot_at_ms(&self) -> u64 {
                100_000
            }
            fn own_boot_at_ms(&self, _fresh: bool) -> u64 {
                100_000
            }
            fn now(&self) -> u64 {
                2_000_000
            }
            fn pid_alive(&self, pid: u32) -> Result<bool> {
                Ok(pid == 101)
            }
            fn delivery_group_alive(&self, _: u32) -> Result<bool> {
                Ok(false)
            }
            async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>> {
                Ok((pid == 101).then_some(1_000_000))
            }
        }

        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let other_boot = Holder {
            pid: 101,
            boot_at_ms: 100_000,
            process_started_at_ms: 1_000_000,
            boot_id: Some("previous-boot".into()),
        };
        let _hold =
            hold_session_file_with_identity(&file, "session", "/work", false, other_boot, 0, None)?;
        assert!(
            live_session_holder_pids(&file, "session", &MatchingInstantProbes)
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn holder_from_another_boot_with_an_unreadable_start_is_stale() -> Result<()> {
        struct OtherBootProbes;
        #[async_trait::async_trait]
        impl ProcessProbes for OtherBootProbes {
            fn own_identity(&self) -> RunnerIdentity {
                RunnerIdentity {
                    pid: 202,
                    process_started_at_ms: 2_300_000,
                }
            }
            fn boot_at_ms(&self) -> u64 {
                400_000
            }
            fn own_boot_at_ms(&self, _fresh: bool) -> u64 {
                400_000
            }
            fn now(&self) -> u64 {
                2_300_000
            }
            fn pid_alive(&self, pid: u32) -> Result<bool> {
                Ok(pid == 101)
            }
            fn delivery_group_alive(&self, _: u32) -> Result<bool> {
                Ok(false)
            }
            async fn process_start_ms(&self, _: u32) -> Result<Option<u64>> {
                Ok(None)
            }
        }

        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let before_step = Holder {
            pid: 101,
            boot_at_ms: 100_000,
            process_started_at_ms: 1_000_000,
            boot_id: None,
        };
        let _hold = hold_session_file_with_identity(
            &file,
            "session",
            "/work",
            false,
            before_step,
            0,
            None,
        )?;
        assert!(
            live_session_holder_pids(&file, "session", &OtherBootProbes)
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn missing_existing_session_releases_failed_open_holder() -> Result<()> {
        // Given
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("missing.jsonl");
        // When
        let result =
            hold_session_file_with_identity(&file, "session", "/work", true, identity(), 0, None);
        // Then
        assert!(result.is_err());
        assert!(
            !session_holders_dir(&file, "session")?
                .join("101.json")
                .exists()
        );
        Ok(())
    }

    #[test]
    fn active_move_lock_prevents_holder_admission() -> Result<()> {
        // Given
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let holders = session_holders_dir(&file, "session")?;
        ensure_dir(&holders)?;
        write_atomic(
            &holders.join("move.lock"),
            &serde_json::json!({"pid": std::process::id()}).to_string(),
        )?;
        // When
        let result =
            hold_session_file_with_identity(&file, "session", "/work", false, identity(), 0, None);
        // Then
        assert!(result.is_err());
        assert!(!holders.join("101.json").try_exists()?);
        Ok(())
    }

    #[test]
    fn stale_move_lock_does_not_block_holder_admission() -> Result<()> {
        // Given: a move.lock written by a mover whose pid is still absent-or-alive, but the lock
        // itself is older than MOVE_LOCK_STALE_MS (crashed mover never cleaned it up).
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let holders = session_holders_dir(&file, "session")?;
        ensure_dir(&holders)?;
        write_atomic(
            &holders.join("move.lock"),
            &serde_json::json!({"pid": std::process::id()}).to_string(),
        )?;
        // When: admission runs with `now` far enough past the lock's mtime to exceed the staleness
        // window, driving the clock through the same `now` seam production uses instead of
        // sleeping past the real 30s threshold.
        let result = hold_session_file_with_identity(
            &file,
            "session",
            "/work",
            false,
            identity(),
            u64::MAX,
            None,
        );
        // Then: the stale lock no longer blocks admission.
        assert!(result.is_ok());
        assert!(holders.join("101.json").try_exists()?);
        Ok(())
    }

    /// The macOS identity is read in process (libproc + sysctl), so it must succeed and agree with
    /// the wall clock: boot before start, start no later than now and within this test's lifetime.
    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_native_identity_is_read_in_process() -> std::result::Result<(), String> {
        let now = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| error.to_string())?
                .as_millis(),
        )
        .map_err(|error| error.to_string())?;
        let (boot, start) = native_identity()?;
        assert_eq!(boot, darwin_boot_at_ms()?);
        assert!(boot > 0 && boot <= start, "boot {boot} start {start}");
        assert!(start <= now + 1_000, "start {start} now {now}");
        assert!(
            now - start < 3_600_000,
            "start {start} is not this test process (now {now})"
        );
        assert_eq!(start % 1000, 0);
        Ok(())
    }
}
