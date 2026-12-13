//! The macOS process table read in-process, without a `ps` child (senpi#8068, oh-my-openagent#16191: a `ps -A`
//! spawned on the engine's main thread froze the engine when its own spawn stalled).
//!
//! - rows: libproc `proc_listallpids`, then `proc_pidinfo(PROC_PIDT_SHORTBSDINFO)` per pid for ppid, pgid,
//!   effective uid and `comm`. XNU answers the short flavor without its same-user check; `PROC_PIDTBSDINFO` keeps
//!   that check, so it would drop root-owned ancestors (`launchd`, `login`) from the protected set.
//! - args: `sysctl(CTL_KERN, KERN_PROCARGS2, pid)`, the buffer `ps` reads; where the kernel refuses it (another
//!   user's process) the row's args are its `comm`.
//!
//! The assembly ([`darwin_rows`]) takes the kernel calls as a [`DarwinProcessSource`], so every parsing rule here
//! runs in tests on any host; [`kernel_source`] is the libc binding only a macOS build compiles.

use crate::kill_guard::ProcessEntry;

/// One process's `struct proc_bsdshortinfo` fields, plus the args the kernel keeps for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DarwinRow {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub uid: u32,
    pub comm: String,
    /// `KERN_PROCARGS2`'s argv words joined by spaces, as `ps -o args=` prints them; `comm` when refused.
    pub args: String,
}

/// `struct proc_bsdshortinfo`: its size and the fields a row needs.
const SHORT_BSD_INFO_BYTES: usize = 64;
const SHORT_PID_OFFSET: usize = 0;
const SHORT_PPID_OFFSET: usize = 4;
const SHORT_PGID_OFFSET: usize = 8;
const SHORT_COMM_OFFSET: usize = 16;
const SHORT_COMM_BYTES: usize = 16;
const SHORT_UID_OFFSET: usize = 36;

/// Every pid `proc_listallpids` reports, or `None` when the kernel call fails.
pub type PidsReader = Box<dyn Fn() -> Option<Vec<i32>>>;
/// One pid's short bsd info, or `None` when the kernel refuses the row.
pub type ShortInfoReader = Box<dyn Fn(i32) -> Option<DarwinRow>>;
/// One pid's `KERN_PROCARGS2` buffer, or `None` when the kernel refuses it (another user's process).
pub type ArgsReader = Box<dyn Fn(i32) -> Option<Vec<u8>>>;

/// The kernel calls a darwin table read makes, injected so the assembly and its self-check are testable.
pub struct DarwinProcessSource {
    pub pids: PidsReader,
    pub short_info: ShortInfoReader,
    pub args: ArgsReader,
}

/// This process's own identity, which the reader checks its pinned offsets against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnProcess {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
}

/// This process's identity as darwin reports it (only a macOS build asks the kernel for it).
#[cfg(target_os = "macos")]
pub fn own_process() -> OwnProcess {
    kernel::own_process()
}

/// Little-endian `u32` at `offset`, or `None` when the buffer is shorter.
fn read_le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let raw: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(raw))
}

/// The NUL-terminated text of `bytes[start..end]`, or the whole span when no NUL ends it.
fn c_string(bytes: &[u8], start: usize, end: usize) -> String {
    let end = end.min(bytes.len());
    let span = bytes.get(start..end).unwrap_or_default();
    let stop = span
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(span.len());
    String::from_utf8_lossy(&span[..stop]).into_owned()
}

/// One `struct proc_bsdshortinfo` buffer as its fields (the args column still empty).
pub fn short_info(bytes: &[u8]) -> Option<DarwinRow> {
    Some(DarwinRow {
        pid: read_le_u32(bytes, SHORT_PID_OFFSET)?,
        ppid: read_le_u32(bytes, SHORT_PPID_OFFSET)?,
        pgid: read_le_u32(bytes, SHORT_PGID_OFFSET)?,
        uid: read_le_u32(bytes, SHORT_UID_OFFSET)?,
        comm: c_string(
            bytes,
            SHORT_COMM_OFFSET,
            SHORT_COMM_OFFSET + SHORT_COMM_BYTES,
        ),
        args: String::new(),
    })
}

/// `KERN_PROCARGS2`: `int argc`, the executable path, NUL padding, then `argc` NUL-terminated words and the
/// environment. The args are the words joined by spaces, as `ps -o args=` prints them; the environment is never read.
/// `length` is what the kernel reported, which may cut the last word.
pub fn parse_proc_args(buffer: &[u8], length: usize) -> Option<String> {
    let end = length.min(buffer.len());
    if end < 4 {
        return None;
    }
    let argc = i32::from_le_bytes(buffer.get(0..4)?.try_into().ok()?);
    let mut at = buffer.iter().skip(4).position(|byte| *byte == 0)? + 4;
    if at >= end {
        return None;
    }
    while at < end && buffer.get(at) == Some(&0) {
        at += 1;
    }
    let wanted = usize::try_from(argc).unwrap_or(0);
    let mut words: Vec<&[u8]> = Vec::new();
    while words.len() < wanted && at < end {
        let stop = buffer
            .iter()
            .skip(at)
            .position(|byte| *byte == 0)
            .map(|index| index + at);
        let word_end = stop.filter(|stop| *stop <= end).unwrap_or(end);
        words.push(buffer.get(at..word_end).unwrap_or_default());
        at = word_end + 1;
    }
    let text: Vec<String> = words
        .iter()
        .map(|word| String::from_utf8_lossy(word).into_owned())
        .collect();
    let text = text.join(" ");
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

/// Every process's row, or `None` when the kernel cannot be read (the caller then reads `ps`). The offsets are
/// pinned by layout: a build that misreads this process's own parent or uid reads nothing at all.
pub fn darwin_rows(source: &DarwinProcessSource, own: OwnProcess) -> Option<Vec<DarwinRow>> {
    darwin_rows_within(source, own, &|| false)
}

/// [`darwin_rows`] bounded by `expired`: a read that passes the deadline answers nothing, so a stalled table read
/// falls back to `ps` instead of holding the judge (senpi `readDarwinRows`).
pub fn darwin_rows_within(
    source: &DarwinProcessSource,
    own: OwnProcess,
    expired: &dyn Fn() -> bool,
) -> Option<Vec<DarwinRow>> {
    let mine = i32::try_from(own.pid).ok()?;
    let me = (source.short_info)(mine)?;
    if me.ppid != own.ppid || me.uid != own.uid {
        return None;
    }
    let mut rows = Vec::new();
    for pid in (source.pids)()? {
        // pid 0 is the kernel task, which `ps -A` does not list either.
        let Ok(raw) = u32::try_from(pid) else {
            continue;
        };
        if raw == 0 {
            continue;
        }
        if expired() {
            return None;
        }
        let Some(mut row) = (source.short_info)(pid) else {
            continue;
        };
        row.args = (source.args)(pid)
            .and_then(|buffer| parse_proc_args(&buffer, buffer.len()))
            .unwrap_or_else(|| row.comm.clone());
        rows.push(row);
    }
    (!rows.is_empty()).then_some(rows)
}

/// [`darwin_rows`] as the bash tool's judge wants them.
pub fn darwin_entries(source: &DarwinProcessSource, own: OwnProcess) -> Option<Vec<ProcessEntry>> {
    darwin_entries_within(source, own, &|| false)
}

/// [`darwin_entries`] bounded by `expired`: a stalled read answers nothing and the caller reads `ps` instead.
pub fn darwin_entries_within(
    source: &DarwinProcessSource,
    own: OwnProcess,
    expired: &dyn Fn() -> bool,
) -> Option<Vec<ProcessEntry>> {
    Some(
        darwin_rows_within(source, own, expired)?
            .into_iter()
            .map(|row| ProcessEntry {
                pid: row.pid,
                name: row.comm,
                args: row.args,
            })
            .collect(),
    )
}

/// The libproc and `sysctl` binding; only a macOS build compiles it.
#[cfg(target_os = "macos")]
pub fn kernel_source() -> DarwinProcessSource {
    kernel::source()
}

#[cfg(target_os = "macos")]
mod kernel {
    #![allow(unsafe_code)]
    //! `libc`'s libproc and `sysctl` declarations (reached through `nix`); every call is a buffer read, each behind a
    //! SAFETY note.

    use super::{DarwinProcessSource, DarwinRow, OwnProcess, SHORT_BSD_INFO_BYTES, short_info};
    use nix::libc;

    /// `PROC_PIDT_SHORTBSDINFO` from `<libproc.h>`.
    const PROC_PIDT_SHORTBSDINFO: i32 = 13;
    /// `CTL_KERN`, `KERN_PROCARGS2` and `KERN_ARGMAX` from `<sys/sysctl.h>`.
    const CTL_KERN: i32 = 1;
    const KERN_PROCARGS2: i32 = 49;
    const KERN_ARGMAX: i32 = 8;
    /// macOS's `ARG_MAX`, used when `kern.argmax` cannot be read.
    const DEFAULT_ARGMAX: usize = 1 << 20;
    const FIRST_PID_CAPACITY: usize = 4_096;
    const MAX_PID_CAPACITY: usize = 1 << 20;

    pub(super) fn source() -> DarwinProcessSource {
        DarwinProcessSource {
            pids: Box::new(list_all_pids),
            short_info: Box::new(pid_short_info),
            args: Box::new(proc_args),
        }
    }

    /// This process's own identity, the row the pinned offsets are checked against.
    pub(super) fn own_process() -> OwnProcess {
        // SAFETY: `geteuid` takes no arguments and only returns the caller's effective uid.
        let uid = unsafe { libc::geteuid() };
        OwnProcess {
            pid: std::process::id(),
            ppid: u32::try_from(std::os::unix::process::parent_id()).unwrap_or(0),
            uid,
        }
    }
    /// Every pid `proc_listallpids` reports. A full buffer may have cut the list short, so it grows and re-lists.
    fn list_all_pids() -> Option<Vec<i32>> {
        let mut pids = vec![0_i32; FIRST_PID_CAPACITY];
        loop {
            let capacity = i32::try_from(pids.len() * std::mem::size_of::<i32>()).ok()?;
            // SAFETY: `pids` is a writable array and `capacity` is exactly its byte length.
            let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), capacity) };
            let count = usize::try_from(count).ok()?;
            if count == 0 {
                return None;
            }
            if count < pids.len() {
                pids.truncate(count);
                return Some(pids);
            }
            if pids.len() >= MAX_PID_CAPACITY {
                return None;
            }
            pids.resize(pids.len() * 2, 0);
        }
    }

    /// One pid's `PROC_PIDT_SHORTBSDINFO` row; the kernel writes the whole struct or nothing useful.
    fn pid_short_info(pid: i32) -> Option<DarwinRow> {
        let raw = u32::try_from(pid).ok()?;
        let size = i32::try_from(SHORT_BSD_INFO_BYTES).ok()?;
        let mut buffer = [0_u8; SHORT_BSD_INFO_BYTES];
        // SAFETY: `buffer` is a writable array of exactly `size` bytes, the size `PROC_PIDT_SHORTBSDINFO` fills.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDT_SHORTBSDINFO,
                0,
                buffer.as_mut_ptr().cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        short_info(&buffer).filter(|row| row.pid == raw)
    }

    thread_local! {
        /// The one `KERN_PROCARGS2` read buffer of this thread, allocated and zeroed once at `kern.argmax` and reused
        /// for every pid of a table read, instead of a fresh megabyte per process.
        static ARGS_SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// One pid's `KERN_PROCARGS2` buffer, truncated to what the kernel reported.
    fn proc_args(pid: i32) -> Option<Vec<u8>> {
        let mut mib = [CTL_KERN, KERN_PROCARGS2, pid];
        ARGS_SCRATCH.with(|scratch| {
            let mut buffer = scratch.borrow_mut();
            let capacity = arg_max();
            if buffer.len() != capacity {
                buffer.resize(capacity, 0);
            }
            let mut length = buffer.len();
            // SAFETY: `mib` names `KERN_PROCARGS2` for `pid`, `buffer` is a writable array of `length` bytes, and no
            // new value is supplied (`newp` is null, `newlen` is 0).
            let status = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    3,
                    buffer.as_mut_ptr().cast(),
                    &mut length,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if status != 0 || length == 0 || length > buffer.len() {
                return None;
            }
            Some(buffer[..length].to_vec())
        })
    }

    /// `kern.argmax`, read once per process.
    fn arg_max() -> usize {
        static ARG_MAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *ARG_MAX.get_or_init(read_arg_max)
    }

    /// `kern.argmax`, the largest argv+environment buffer macOS keeps; `DEFAULT_ARGMAX` when it cannot be read.
    fn read_arg_max() -> usize {
        let mut mib = [CTL_KERN, KERN_ARGMAX];
        let mut value: i32 = 0;
        let mut length = std::mem::size_of::<i32>();
        // SAFETY: `mib` names `KERN_ARGMAX`, `value` is a writable `int` and `length` is exactly its size.
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                std::ptr::from_mut(&mut value).cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        match usize::try_from(value) {
            Ok(argmax) if status == 0 && length == std::mem::size_of::<i32>() && argmax > 0 => {
                argmax
            }
            _ => DEFAULT_ARGMAX,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// `KERN_PROCARGS2`: argc, the executable path, NUL padding, the argv words, then the environment.
    fn proc_args_buffer(argc: i32, exec: &str, words: &[&str], env: &[&str]) -> Vec<u8> {
        let mut body = exec.as_bytes().to_vec();
        body.extend_from_slice(&[0, 0, 0]);
        for word in words.iter().chain(env) {
            body.extend_from_slice(word.as_bytes());
            body.push(0);
        }
        let mut buffer = argc.to_le_bytes().to_vec();
        buffer.extend_from_slice(&body);
        buffer
    }

    fn table_row(pid: u32, ppid: u32, uid: u32, comm: &str) -> DarwinRow {
        DarwinRow {
            pid,
            ppid,
            pgid: pid,
            uid,
            comm: comm.to_owned(),
            args: String::new(),
        }
    }

    /// A source over a fixed table, recording whether the args call was made.
    fn fake_source(
        pids: Vec<i32>,
        table: Vec<DarwinRow>,
        args: Vec<(i32, Vec<u8>)>,
    ) -> (DarwinProcessSource, Arc<AtomicBool>) {
        let listing = pids.clone();
        let rows = table.clone();
        let buffers = args.clone();
        let asked = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&asked);
        (
            DarwinProcessSource {
                pids: Box::new(move || Some(listing.clone())),
                short_info: Box::new(move |pid| {
                    rows.iter()
                        .find(|row| i32::try_from(row.pid).ok() == Some(pid))
                        .cloned()
                }),
                args: Box::new(move |pid| {
                    flag.store(true, Ordering::SeqCst);
                    buffers
                        .iter()
                        .find(|(candidate, _)| *candidate == pid)
                        .map(|(_, buffer)| buffer.clone())
                }),
            },
            asked,
        )
    }

    #[test]
    fn proc_args_reads_the_argv_words_and_never_the_environment() {
        let cases: Vec<(&str, Vec<u8>, usize, Option<&str>)> = vec![
            ("an empty buffer", Vec::new(), 0, None),
            ("a buffer shorter than argc", vec![1, 0], 2, None),
            (
                "argc 0 with only the executable path",
                proc_args_buffer(0, "/bin/zsh", &[], &["PATH=/bin"]),
                usize::MAX,
                None,
            ),
            (
                "one word",
                proc_args_buffer(1, "/bin/zsh", &["-zsh"], &[]),
                usize::MAX,
                Some("-zsh"),
            ),
            (
                "many words, never the environment",
                proc_args_buffer(
                    3,
                    "/usr/bin/python3",
                    &["python3", "-m", "http.server"],
                    &["SECRET=x", "HOME=/h"],
                ),
                usize::MAX,
                Some("python3 -m http.server"),
            ),
            (
                "a length that cuts the last word",
                proc_args_buffer(2, "/bin/sleep", &["sleep", "30"], &[]),
                24,
                Some("sleep 3"),
            ),
            (
                "a negative argc reads no word",
                proc_args_buffer(-1, "/bin/zsh", &["-zsh"], &[]),
                usize::MAX,
                None,
            ),
        ];
        for (label, buffer, length, expected) in cases {
            let length = if length == usize::MAX {
                buffer.len()
            } else {
                length
            };
            assert_eq!(
                parse_proc_args(&buffer, length).as_deref(),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn a_short_bsd_info_row_reads_its_fields_and_a_nul_terminated_comm() {
        let mut buffer = [0_u8; SHORT_BSD_INFO_BYTES];
        buffer[SHORT_PID_OFFSET..SHORT_PID_OFFSET + 4].copy_from_slice(&4242_u32.to_le_bytes());
        buffer[SHORT_PPID_OFFSET..SHORT_PPID_OFFSET + 4].copy_from_slice(&7_u32.to_le_bytes());
        buffer[SHORT_PGID_OFFSET..SHORT_PGID_OFFSET + 4].copy_from_slice(&9_u32.to_le_bytes());
        buffer[SHORT_UID_OFFSET..SHORT_UID_OFFSET + 4].copy_from_slice(&501_u32.to_le_bytes());
        buffer[SHORT_COMM_OFFSET..SHORT_COMM_OFFSET + 5].copy_from_slice(b"sleep");
        assert_eq!(
            short_info(&buffer),
            Some(DarwinRow {
                pid: 4242,
                ppid: 7,
                pgid: 9,
                uid: 501,
                comm: "sleep".to_owned(),
                args: String::new(),
            })
        );
        // A comm that fills all sixteen bytes without a NUL is read to the end of the field.
        let mut full = [0_u8; SHORT_BSD_INFO_BYTES];
        full[SHORT_COMM_OFFSET..SHORT_COMM_OFFSET + SHORT_COMM_BYTES]
            .copy_from_slice(b"0123456789abcdef");
        assert_eq!(
            short_info(&full).map(|row| row.comm),
            Some("0123456789abcdef".to_owned())
        );
        assert_eq!(short_info(&buffer[..16]), None, "a truncated buffer");
    }

    #[test]
    fn every_row_comes_from_the_kernel_and_args_fall_back_to_comm() {
        let own = OwnProcess {
            pid: 900,
            ppid: 1,
            uid: 501,
        };
        let sleeper_args = proc_args_buffer(2, "/bin/sleep", &["sleep", "30"], &["TERM=xterm"]);
        let (source, asked) = fake_source(
            // pid 0 is the kernel task and never a row.
            vec![0, 1, 900, 4242],
            vec![
                table_row(1, 0, 0, "launchd"),
                table_row(900, 1, 501, "mhc"),
                table_row(4242, 900, 501, "sleep"),
            ],
            vec![(4242, sleeper_args)],
        );
        assert_eq!(
            darwin_entries(&source, own),
            Some(vec![
                ProcessEntry {
                    pid: 1,
                    name: "launchd".to_owned(),
                    args: "launchd".to_owned(),
                },
                ProcessEntry {
                    pid: 900,
                    name: "mhc".to_owned(),
                    args: "mhc".to_owned(),
                },
                ProcessEntry {
                    pid: 4242,
                    name: "sleep".to_owned(),
                    args: "sleep 30".to_owned(),
                },
            ])
        );
        assert!(asked.load(Ordering::SeqCst), "the args were asked for");
    }

    #[test]
    fn a_read_that_passes_its_deadline_answers_nothing_so_the_caller_reads_ps() {
        let own = OwnProcess {
            pid: 900,
            ppid: 1,
            uid: 501,
        };
        let (source, _) = fake_source(
            vec![900, 901],
            vec![
                table_row(900, 1, 501, "mhc"),
                table_row(901, 900, 501, "sleep"),
            ],
            Vec::new(),
        );
        assert!(darwin_rows_within(&source, own, &|| false).is_some());
        assert_eq!(darwin_rows_within(&source, own, &|| true), None);
    }

    #[test]
    fn a_reader_that_misreads_this_process_answers_nothing() {
        let own = OwnProcess {
            pid: 900,
            ppid: 1,
            uid: 501,
        };
        // The self row's parent disagrees with the kernel's own answer: the pinned offsets are wrong.
        let (source, _) = fake_source(vec![900], vec![table_row(900, 2, 501, "mhc")], Vec::new());
        assert_eq!(darwin_rows(&source, own), None);
        // A kernel that never answers this process reads nothing either.
        let (source, _) = fake_source(vec![1], vec![table_row(1, 0, 0, "launchd")], Vec::new());
        assert_eq!(darwin_rows(&source, own), None);
    }
}
