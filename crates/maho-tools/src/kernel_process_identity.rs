//! Port of senpi `core/kernel-process-identity.ts`: who a pid is, as the kernel reports it, its parent
//! and when it started. An unreadable pid is an unidentified pid.
//!
//! - Linux: `/proc/<pid>/stat`, fields 4 (ppid), 3 (state) and 22 (start in clock ticks since boot),
//!   kept boot-relative so a stepped wall clock (an NTP step, a VM resume) never changes it, plus
//!   `/proc/sys/kernel/random/boot_id`;
//! - macOS: shared `sysctl(CTL_KERN, KERN_PROC, KERN_PROC_PID, pid)` reader over 64-bit
//!   `struct kinfo_proc` (senpi#8593, self-checked once against this process so a shifted layout reads
//!   nothing rather than a wrong parent); `parse_ps_identity` / `run_bounded_stdout` stay as helpers.
//! - anything else: `None`.
//!
//! `started_at_ms` is derived the same way on every read on one boot, so two reads of one process
//! compare equal; a different process wearing the same pid compares unequal.

use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelProcessIdentity {
    pub ppid: u32,
    /// Milliseconds since boot on Linux, scoped by `boot_id`; the kernel's wall-clock start stamp in
    /// whole seconds on macOS.
    pub started_at_ms: u64,
    /// The boot `started_at_ms` is relative to (Linux); `None` where it is a wall-clock stamp.
    pub boot_id: Option<String>,
    /// Exited but not yet reaped: the pid is still taken, but nothing runs under it.
    pub zombie: bool,
}

/// The Linux USER_HZ every supported kernel exports to userspace.
const LINUX_CLOCK_TICKS_PER_SECOND: u64 = 100;

/// The bound on one POSIX `ps` identity read (senpi#7823). Unbounded, a `ps` that never returns held whatever
/// awaited it - an engine start, a key publication - forever; a read that runs out is an unidentified pid.
pub const POSIX_IDENTITY_READ_TIMEOUT_MS: u64 = 5_000;

/// Runs `program args` with its stdout captured, and gives up - killing it - once `timeout` passed without it
/// exiting. `None` when it could not start, ran out of time or exited unsuccessfully.
#[cfg(unix)]
pub fn run_bounded_stdout(
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
    timeout: std::time::Duration,
) -> Option<String> {
    use std::io::Read;
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    // The pipe reaches EOF when the child exits (or closes it): that is the event this read waits for.
    std::thread::spawn(move || {
        let mut text = String::new();
        let read = stdout.read_to_string(&mut text).map(|_| text);
        let _sent = sender.send(read);
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(text)) => {
            let status = child.wait().ok()?;
            status.success().then_some(text)
        }
        _ => {
            let _killed = child.kill();
            let _waited = child.wait();
            None
        }
    }
}

#[cfg(target_os = "linux")]
pub fn read_kernel_process_identity(pid: u32) -> Option<KernelProcessIdentity> {
    read_linux_identity(Path::new("/proc"), pid)
}

#[cfg(target_os = "macos")]
pub fn read_kernel_process_identity(pid: u32) -> Option<KernelProcessIdentity> {
    if pid == 0 {
        return None;
    }
    let record = read_darwin_kinfo_proc(pid)?;
    Some(KernelProcessIdentity {
        ppid: record.ppid,
        started_at_ms: record.started_at_ms()?,
        boot_id: None,
        zombie: record.zombie,
    })
}

/// `struct kinfo_proc` (darwin, 64-bit): its size, `p_starttime` (`tv_sec`, `tv_usec`), `p_stat`,
/// `p_pid` and `e_ppid` (senpi#8593).
pub const DARWIN_KINFO_PROC_BYTES: usize = 648;
const DARWIN_KINFO_STARTTIME_SEC_OFFSET: usize = 0;
const DARWIN_KINFO_STARTTIME_USEC_OFFSET: usize = 8;
const DARWIN_KINFO_STAT_OFFSET: usize = 36;
const DARWIN_KINFO_PID_OFFSET: usize = 40;
const DARWIN_KINFO_PPID_OFFSET: usize = 560;
const DARWIN_SZOMB: u8 = 5;
/// Upper bound matching JS `Date` max timestamp (`8.64e15 ms`) so corrupted `tv_sec` values are rejected.
const DARWIN_MAX_STARTTIME_SEC: u64 = 8_640_000_000_000;

/// One decoded darwin 64-bit `struct kinfo_proc` record (senpi#8593).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DarwinKinfoRecord {
    pub pid: u32,
    pub ppid: u32,
    pub start_tv_sec: u64,
    pub start_tv_usec: u32,
    pub zombie: bool,
}

impl DarwinKinfoRecord {
    /// Whole-second UTC start timestamp in milliseconds.
    pub fn started_at_ms(self) -> Option<u64> {
        self.start_tv_sec.checked_mul(1_000)
    }

    /// `<sec>.<usec>` start string matching `libproc::bsd_info::BSDInfo`'s `pbi_start_tvsec`/`tvusec`.
    pub fn libproc_start_string(self) -> String {
        format!("{}.{:06}", self.start_tv_sec, self.start_tv_usec)
    }
}

/// Parses one 64-bit darwin `struct kinfo_proc` buffer and rejects wrong length, mismatched `p_pid`,
/// or invalid `p_starttime` (senpi#8593).
pub fn parse_darwin_kinfo_proc(bytes: &[u8], expected_pid: u32) -> Option<DarwinKinfoRecord> {
    if bytes.len() != DARWIN_KINFO_PROC_BYTES {
        return None;
    }
    let expected_i32 = i32::try_from(expected_pid).ok()?;
    if expected_i32 <= 0 {
        return None;
    }
    let pid = i32::from_le_bytes(
        bytes
            .get(DARWIN_KINFO_PID_OFFSET..DARWIN_KINFO_PID_OFFSET + 4)?
            .try_into()
            .ok()?,
    );
    if pid != expected_i32 {
        return None;
    }
    let tv_sec = i64::from_le_bytes(
        bytes
            .get(DARWIN_KINFO_STARTTIME_SEC_OFFSET..DARWIN_KINFO_STARTTIME_SEC_OFFSET + 8)?
            .try_into()
            .ok()?,
    );
    let tv_usec = i32::from_le_bytes(
        bytes
            .get(DARWIN_KINFO_STARTTIME_USEC_OFFSET..DARWIN_KINFO_STARTTIME_USEC_OFFSET + 4)?
            .try_into()
            .ok()?,
    );
    let start_tv_sec = u64::try_from(tv_sec)
        .ok()
        .filter(|&sec| sec > 0 && sec <= DARWIN_MAX_STARTTIME_SEC)?;
    let start_tv_usec = u32::try_from(tv_usec)
        .ok()
        .filter(|&usec| usec < 1_000_000)?;
    let ppid_raw = i32::from_le_bytes(
        bytes
            .get(DARWIN_KINFO_PPID_OFFSET..DARWIN_KINFO_PPID_OFFSET + 4)?
            .try_into()
            .ok()?,
    );
    let ppid = u32::try_from(ppid_raw).ok()?;
    let zombie = bytes.get(DARWIN_KINFO_STAT_OFFSET).copied()? == DARWIN_SZOMB;
    Some(DarwinKinfoRecord {
        pid: expected_pid,
        ppid,
        start_tv_sec,
        start_tv_usec,
        zombie,
    })
}

/// Layout self-check for the pinned `struct kinfo_proc` offsets: reading this process must yield its
/// own pid, parent pid and a non-zombie state (senpi#8593).
pub fn darwin_kinfo_self_check(
    read: impl FnOnce(u32) -> Option<DarwinKinfoRecord>,
    own_pid: u32,
    own_ppid: u32,
) -> bool {
    matches!(
        read(own_pid),
        Some(record) if record.pid == own_pid && record.ppid == own_ppid && !record.zombie
    )
}

/// Reads one darwin `struct kinfo_proc` record via `sysctl(CTL_KERN, KERN_PROC, KERN_PROC_PID, pid)`,
/// gated by a once-per-process layout self-check against this process (senpi#8593).
#[cfg(target_os = "macos")]
pub fn read_darwin_kinfo_proc(pid: u32) -> Option<DarwinKinfoRecord> {
    darwin_sysctl::read(pid)
}

#[cfg(target_os = "macos")]
mod darwin_sysctl {
    #![allow(unsafe_code)]
    //! `sysctl(CTL_KERN, KERN_PROC, KERN_PROC_PID, pid)` binding through `nix::libc` (senpi#8593).
    //! Seatbelt allows `proc_pidinfo` on self but can deny it on a child after `exec`; querying one
    //! pid through `sysctl` works under the engine Seatbelt profile.

    use super::{
        DARWIN_KINFO_PROC_BYTES, DarwinKinfoRecord, darwin_kinfo_self_check,
        parse_darwin_kinfo_proc,
    };
    use nix::libc;
    use std::sync::OnceLock;

    const CTL_KERN: i32 = 1;
    const KERN_PROC: i32 = 14;
    const KERN_PROC_PID: i32 = 1;

    fn read_raw(pid: u32) -> Option<DarwinKinfoRecord> {
        let pid_i32 = i32::try_from(pid).ok()?;
        if pid_i32 <= 0 {
            return None;
        }
        let mut mib = [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid_i32];
        let mut buffer = [0_u8; DARWIN_KINFO_PROC_BYTES];
        let mut length = buffer.len();
        // SAFETY: `mib` holds 4 `i32` entries (`CTL_KERN`, `KERN_PROC`, `KERN_PROC_PID`, `pid`),
        // `buffer` is a writable array of `length` bytes, and no new value is supplied (`newp` is
        // null and `newlen` is 0).
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                4,
                buffer.as_mut_ptr().cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != 0 || length != DARWIN_KINFO_PROC_BYTES {
            return None;
        }
        parse_darwin_kinfo_proc(&buffer, pid)
    }

    fn reader_is_sane() -> bool {
        static SANE: OnceLock<bool> = OnceLock::new();
        *SANE.get_or_init(|| {
            darwin_kinfo_self_check(
                read_raw,
                std::process::id(),
                std::os::unix::process::parent_id(),
            )
        })
    }

    pub(super) fn read(pid: u32) -> Option<DarwinKinfoRecord> {
        if !reader_is_sane() {
            return None;
        }
        read_raw(pid)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn read_kernel_process_identity(_pid: u32) -> Option<KernelProcessIdentity> {
    None
}

/// The Linux reader over a `/proc` tree rooted at `proc_root`.
pub fn read_linux_identity(proc_root: &Path, pid: u32) -> Option<KernelProcessIdentity> {
    if pid == 0 {
        return None;
    }
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let boot_id = std::fs::read_to_string(proc_root.join("sys/kernel/random/boot_id")).ok()?;
    let boot_id = boot_id.trim();
    if boot_id.is_empty() {
        return None;
    }
    parse_linux_stat(&stat, boot_id)
}

/// One `/proc/<pid>/stat` line; `comm` (field 2) is parenthesised and may hold spaces, so the fields are
/// counted from its last `)`.
pub fn parse_linux_stat(stat: &str, boot_id: &str) -> Option<KernelProcessIdentity> {
    let rest = stat.get(stat.rfind(')')? + 2..)?;
    let fields: Vec<&str> = rest.split(' ').collect();
    let ppid = fields.get(1)?.parse::<u32>().ok()?;
    let start_ticks = fields.get(19)?.trim().parse::<u64>().ok()?;
    Some(KernelProcessIdentity {
        ppid,
        started_at_ms: start_ticks * (1000 / LINUX_CLOCK_TICKS_PER_SECOND),
        boot_id: Some(boot_id.to_owned()),
        zombie: fields.first() == Some(&"Z"),
    })
}

/// One `ps -o ppid=,stat=,lstart=` line printed under `TZ=UTC`; the start time is read as UTC whatever
/// the reader's zone.
pub fn parse_ps_identity(stdout: &str) -> Option<KernelProcessIdentity> {
    let mut parts = stdout.split_whitespace();
    let ppid = parts.next()?.parse::<u32>().ok()?;
    let stat = parts.next()?;
    let (_weekday, month, day, time, year) = (
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    );
    if parts.next().is_some() {
        return None;
    }
    Some(KernelProcessIdentity {
        ppid,
        started_at_ms: utc_epoch_ms(
            year.parse().ok()?,
            month_number(month)?,
            day.parse().ok()?,
            time,
        )?,
        boot_id: None,
        zombie: stat.starts_with('Z'),
    })
}

fn month_number(name: &str) -> Option<u32> {
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let index = months.iter().position(|month| *month == name)?;
    u32::try_from(index + 1).ok()
}

fn utc_epoch_ms(year: i64, month: u32, day: u32, time: &str) -> Option<u64> {
    let mut clock = time.split(':');
    let hours = clock.next()?.parse::<u64>().ok()?;
    let minutes = clock.next()?.parse::<u64>().ok()?;
    let seconds = clock.next()?.parse::<u64>().ok()?;
    if clock.next().is_some()
        || hours > 23
        || minutes > 59
        || seconds > 60
        || !(1..=31).contains(&day)
    {
        return None;
    }
    let days = u64::try_from(days_from_civil(year, month, day)).ok()?;
    Some((days * 86_400 + hours * 3_600 + minutes * 60 + seconds) * 1000)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_from_march = i64::from((month + 9) % 12);
    let day_of_year = (153 * month_from_march + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT_TAIL: &str = "S 1 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 12345678 1500 18446744073709551615";

    #[test]
    fn a_stat_line_yields_the_parent_and_the_boot_relative_start() {
        let identity =
            parse_linux_stat(&format!("1234 (node) {STAT_TAIL}"), "boot-1").expect("parsed");
        assert_eq!(
            identity,
            KernelProcessIdentity {
                ppid: 1,
                started_at_ms: 9_876_540,
                boot_id: Some("boot-1".to_owned()),
                zombie: false,
            }
        );
    }

    #[test]
    fn a_comm_with_spaces_and_parentheses_does_not_shift_the_fields() {
        let identity =
            parse_linux_stat(&format!("77 (my (odd) comm) {STAT_TAIL}"), "boot-1").expect("parsed");
        assert_eq!((identity.ppid, identity.started_at_ms), (1, 9_876_540));
    }

    #[test]
    fn a_zombie_state_is_reported() {
        let line = format!("1234 (defunct) Z{}", &STAT_TAIL[1..]);
        assert!(parse_linux_stat(&line, "boot-1").expect("parsed").zombie);
    }

    #[test]
    fn a_truncated_or_non_numeric_stat_line_is_unidentified() {
        assert_eq!(parse_linux_stat("1234 (node) S 1 2", "boot-1"), None);
        assert_eq!(parse_linux_stat("no parenthesis", "boot-1"), None);
        let line = "1234 (node) S x 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1";
        assert_eq!(parse_linux_stat(line, "boot-1"), None);
    }

    #[test]
    fn a_proc_tree_is_read_with_its_boot_id_and_a_missing_pid_or_boot_is_unidentified() {
        let root = tempfile::tempdir().expect("proc root");
        std::fs::create_dir_all(root.path().join("42")).expect("pid dir");
        std::fs::write(
            root.path().join("42/stat"),
            format!("42 (sleep) {STAT_TAIL}\n"),
        )
        .expect("stat");
        assert_eq!(read_linux_identity(root.path(), 42), None, "no boot id yet");
        std::fs::create_dir_all(root.path().join("sys/kernel/random")).expect("boot dir");
        std::fs::write(root.path().join("sys/kernel/random/boot_id"), "0a1b2c3d\n")
            .expect("boot id");

        let identity = read_linux_identity(root.path(), 42).expect("identified");
        assert_eq!(identity.boot_id.as_deref(), Some("0a1b2c3d"));
        assert_eq!(read_linux_identity(root.path(), 43), None);
        assert_eq!(read_linux_identity(root.path(), 0), None);
    }

    #[test]
    fn a_ps_line_is_read_as_utc_whole_seconds() {
        for (line, started_at_ms) in [
            ("    1 Ss   Thu Jan  1 00:00:01 1970\n", 1_000),
            ("  842 S+   Sat Nov 21 12:00:00 2026\n", 1_795_262_400_000),
            ("  842 S    Tue Feb 29 23:59:59 2028\n", 1_835_481_599_000),
            ("  842 S    Mon Mar  1 00:00:00 2100\n", 4_107_542_400_000),
        ] {
            let identity = parse_ps_identity(line).expect(line);
            assert_eq!(identity.started_at_ms, started_at_ms, "{line}");
            assert_eq!(identity.boot_id, None);
            assert!(!identity.zombie);
        }
        assert_eq!(
            parse_ps_identity("  842 Z  Sat Nov 21 12:00:00 2026").map(|identity| identity.zombie),
            Some(true)
        );
        assert_eq!(
            parse_ps_identity("  842 Z  Sat Nov 21 12:00:00 2026").map(|identity| identity.ppid),
            Some(842)
        );
    }

    #[test]
    fn a_malformed_ps_line_is_unidentified() {
        for line in [
            "",
            "842",
            "842 S Sat Nov 21 12:00:00",
            "842 S Sat Nov 21 12:00:00 2026 extra",
            "842 S Sat Nul 21 12:00:00 2026",
            "842 S Sat Nov 99 12:00:00 2026",
            "842 S Sat Nov 21 25:00:00 2026",
            "x S Sat Nov 21 12:00:00 2026",
        ] {
            assert_eq!(parse_ps_identity(line), None, "{line:?}");
        }
    }

    /// senpi#7823 process-identity.test.ts "a POSIX ps that never answers ends as an unknown identity at the
    /// default bound": the bound is the behaviour, so a child that never exits is cut at it and reads as nothing.
    #[cfg(unix)]
    #[test]
    fn a_read_that_never_answers_ends_unidentified_at_its_bound() {
        let hung = run_bounded_stdout(
            "sh",
            &["-c", "exec sleep 3600"],
            &[],
            std::time::Duration::from_millis(200),
        );
        assert_eq!(hung, None);
        let bound = std::time::Duration::from_millis(POSIX_IDENTITY_READ_TIMEOUT_MS);
        assert_eq!(
            run_bounded_stdout("sh", &["-c", "echo answered"], &[], bound).as_deref(),
            Some("answered\n")
        );
        assert_eq!(
            run_bounded_stdout("sh", &["-c", "exit 1"], &[], bound),
            None
        );
        assert_eq!(POSIX_IDENTITY_READ_TIMEOUT_MS, 5_000);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_running_process_and_its_child_are_identified_by_the_real_proc() {
        let me = read_kernel_process_identity(std::process::id()).expect("own identity");
        assert_eq!(me.ppid, std::os::unix::process::parent_id());
        assert!(!me.zombie);
        assert!(me.boot_id.is_some());

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep starts");
        let identity = read_kernel_process_identity(child.id()).expect("child identity");
        let _killed = child.kill();
        let _waited = child.wait();
        assert_eq!(identity.ppid, std::process::id());
        assert!(identity.started_at_ms >= me.started_at_ms);
        assert_eq!(identity.boot_id, me.boot_id);
    }

    fn kinfo_bytes(pid: i32, ppid: i32, tv_sec: i64, tv_usec: i32, stat: u8) -> Vec<u8> {
        let mut buf = vec![0_u8; DARWIN_KINFO_PROC_BYTES];
        buf[DARWIN_KINFO_STARTTIME_SEC_OFFSET..DARWIN_KINFO_STARTTIME_SEC_OFFSET + 8]
            .copy_from_slice(&tv_sec.to_le_bytes());
        buf[DARWIN_KINFO_STARTTIME_USEC_OFFSET..DARWIN_KINFO_STARTTIME_USEC_OFFSET + 4]
            .copy_from_slice(&tv_usec.to_le_bytes());
        buf[DARWIN_KINFO_STAT_OFFSET] = stat;
        buf[DARWIN_KINFO_PID_OFFSET..DARWIN_KINFO_PID_OFFSET + 4]
            .copy_from_slice(&pid.to_le_bytes());
        buf[DARWIN_KINFO_PPID_OFFSET..DARWIN_KINFO_PPID_OFFSET + 4]
            .copy_from_slice(&ppid.to_le_bytes());
        buf
    }

    #[test]
    fn a_darwin_kinfo_record_decodes_pid_ppid_start_and_zombie_state() {
        let bytes = kinfo_bytes(4242, 77, 1_795_262_400, 4_021, 2);
        let record = parse_darwin_kinfo_proc(&bytes, 4242).expect("valid kinfo_proc");
        assert_eq!(
            record,
            DarwinKinfoRecord {
                pid: 4242,
                ppid: 77,
                start_tv_sec: 1_795_262_400,
                start_tv_usec: 4_021,
                zombie: false,
            }
        );
        assert_eq!(record.started_at_ms(), Some(1_795_262_400_000));
        assert_eq!(record.libproc_start_string(), "1795262400.004021");

        let zombie_bytes = kinfo_bytes(4242, 77, 1_795_262_400, 0, DARWIN_SZOMB);
        assert!(
            parse_darwin_kinfo_proc(&zombie_bytes, 4242)
                .expect("zombie kinfo_proc")
                .zombie
        );
    }

    #[test]
    fn a_darwin_kinfo_record_with_bad_length_pid_or_start_is_rejected() {
        let valid = kinfo_bytes(42, 1, 1_795_262_400, 123, 2);
        assert_eq!(parse_darwin_kinfo_proc(&valid[..647], 42), None);
        let mut oversized = valid.clone();
        oversized.push(0);
        assert_eq!(parse_darwin_kinfo_proc(&oversized, 42), None);
        assert_eq!(parse_darwin_kinfo_proc(&valid, 43), None);
        assert_eq!(
            parse_darwin_kinfo_proc(&kinfo_bytes(0, 1, 100, 0, 2), 0),
            None
        );
        assert_eq!(
            parse_darwin_kinfo_proc(&kinfo_bytes(42, 1, 0, 0, 2), 42),
            None
        );
        assert_eq!(
            parse_darwin_kinfo_proc(&kinfo_bytes(42, 1, -5, 0, 2), 42),
            None
        );
        assert_eq!(
            parse_darwin_kinfo_proc(
                &kinfo_bytes(42, 1, (DARWIN_MAX_STARTTIME_SEC + 1) as i64, 0, 2),
                42
            ),
            None
        );
        assert_eq!(
            parse_darwin_kinfo_proc(&kinfo_bytes(42, 1, 100, -1, 2), 42),
            None
        );
        assert_eq!(
            parse_darwin_kinfo_proc(&kinfo_bytes(42, 1, 100, 1_000_000, 2), 42),
            None
        );
        assert_eq!(
            parse_darwin_kinfo_proc(&kinfo_bytes(42, -1, 100, 0, 2), 42),
            None
        );
    }

    #[test]
    fn darwin_kinfo_self_check_requires_matching_live_self_record() {
        let own = DarwinKinfoRecord {
            pid: 500,
            ppid: 100,
            start_tv_sec: 1_795_262_400,
            start_tv_usec: 10,
            zombie: false,
        };
        assert!(darwin_kinfo_self_check(|_| Some(own), 500, 100));
        assert!(!darwin_kinfo_self_check(|_| Some(own), 500, 101));
        assert!(!darwin_kinfo_self_check(|_| Some(own), 501, 100));
        assert!(!darwin_kinfo_self_check(
            |_| Some(DarwinKinfoRecord {
                zombie: true,
                ..own
            }),
            500,
            100
        ));
        assert!(!darwin_kinfo_self_check(|_| None, 500, 100));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_sysctl_identifies_this_process_and_its_child() {
        let me = read_kernel_process_identity(std::process::id()).expect("own identity");
        assert_eq!(me.ppid, std::os::unix::process::parent_id());
        assert!(!me.zombie);
        assert_eq!(me.boot_id, None);

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep starts");
        let pid = child.id();
        let identity = read_kernel_process_identity(pid).expect("child identity");
        let _killed = child.kill();
        let _waited = child.wait();
        assert_eq!(identity.ppid, std::process::id());
        assert!(identity.started_at_ms >= me.started_at_ms);
        assert!(!identity.zombie);
        assert_eq!(read_kernel_process_identity(pid), None);
    }
}
