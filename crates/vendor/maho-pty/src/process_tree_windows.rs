//! Windows process-tree termination.
//!
//! A PTY child on Windows is rarely the process doing the work: Git Bash's `bash.exe` is a launcher
//! for `usr\bin\bash.exe`, and a shell runs each command as a separate Windows process. Terminating
//! only the direct child leaves those descendants attached to the pseudoconsole, and the ConPTY
//! output pipe reaches EOF only after every console client is gone, so the reader (and with it the
//! exit wait) would block until a grandchild such as `sleep 30` exits on its own.

use std::ffi::c_void;

type Handle = *mut c_void;

const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_OBJECT_0: u32 = 0;
/// How long a process whose termination was refused may take to end before it counts as still running: a process
/// that is already ending refuses it too.
const ENDING_WAIT_MS: u32 = 500;
/// Passes over the process table; each pass adopts children spawned since the previous one. The
/// cap only bounds a tree that keeps spawning faster than it is terminated.
const MAX_PASSES: usize = 16;

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTime {
    low: u32,
    high: u32,
}

unsafe extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
    fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
    fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
    fn GetProcessTimes(
        process: Handle,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn WaitForSingleObject(object: Handle, milliseconds: u32) -> u32;
    fn CloseHandle(object: Handle) -> i32;
}

/// An open process handle; holding it keeps the pid from being reused while the tree is walked.
struct Process {
    pid: u32,
    handle: Handle,
    created: u64,
}

impl Process {
    /// Opens `pid` and reads its start time; the error names the step that failed.
    fn open(pid: u32) -> Result<Self, String> {
        let access = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE;
        // SAFETY: OpenProcess takes plain integers; a null handle is checked before any use.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            let error = std::io::Error::last_os_error();
            return Err(format!("opening process {pid} failed: {error}"));
        }
        let mut process = Self {
            pid,
            handle,
            created: 0,
        };
        let mut times = [FileTime::default(); 4];
        let [creation, exit, kernel, user] = &mut times;
        // SAFETY: `handle` is a live process handle and every out-pointer outlives the call.
        if unsafe { GetProcessTimes(handle, creation, exit, kernel, user) } == 0 {
            let error = std::io::Error::last_os_error();
            return Err(format!("reading the start time of process {pid} failed: {error}"));
        }
        process.created = (u64::from(times[0].high) << 32) | u64::from(times[0].low);
        Ok(process)
    }

    /// Ends the process; the reason when it may still be running.
    fn terminate(&self) -> Result<(), String> {
        // SAFETY: `handle` is a live process handle opened with PROCESS_TERMINATE.
        if unsafe { TerminateProcess(self.handle, 1) } != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        // SAFETY: `handle` is a live process handle opened with SYNCHRONIZE.
        if unsafe { WaitForSingleObject(self.handle, ENDING_WAIT_MS) } == WAIT_OBJECT_0 {
            return Ok(());
        }
        Err(format!("ending process {} failed: {error}", self.pid))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: `handle` came from OpenProcess and is closed exactly once, here.
        unsafe { CloseHandle(self.handle) };
    }
}

/// `(pid, parent pid)` for every process in the system.
pub(crate) fn process_table() -> Result<Vec<(u32, u32)>, String> {
    // SAFETY: CreateToolhelp32Snapshot takes plain integers; the result is checked before use.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    // INVALID_HANDLE_VALUE is -1.
    if snapshot.is_null() || snapshot as isize == -1 {
        let error = std::io::Error::last_os_error();
        return Err(format!("listing the running programs failed: {error}"));
    }
    let mut table = Vec::new();
    // SAFETY: ProcessEntry32W is plain data; all-zero is a valid value before dw_size is set.
    let mut entry: ProcessEntry32W = unsafe { std::mem::zeroed() };
    entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
    // SAFETY: `snapshot` is a live snapshot handle and `entry` is a sized, writable entry.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        table.push((entry.th32_process_id, entry.th32_parent_process_id));
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: `snapshot` came from CreateToolhelp32Snapshot and is closed exactly once.
    unsafe { CloseHandle(snapshot) };
    if table.is_empty() {
        return Err("Windows listed no processes".to_owned());
    }
    Ok(table)
}

/// `taskkill /T /F` without the subprocess: terminate `root`, then every descendant. Descendants
/// are terminated even when `root` had already exited, since they may still hold the console open.
///
/// `None` when every process found in the tree was ended; otherwise the first step that failed and
/// why, because programs the root started may then still be running (senpi#9454, senpi#9474).
///
/// A forced stop signals the owned child before any CIM query: the identity lookup and the process
/// listing can take seconds, and a caller's forced grace may expire with the child never signalled.
/// Descendant cleanup is anchored on the root's recorded creation time, so it still runs after the
/// root exits and never adopts a pid that was reused in the meantime.
///
/// A process counts as a child only if it was created no earlier than its parent, so a stale
/// parent pid that now names a reused process never pulls an unrelated process into the tree.
pub fn terminate_process_tree(root: u32) -> Option<String> {
    let root = match Process::open(root) {
        Ok(root) => root,
        Err(reason) => return Some(reason),
    };
    let mut doubt = root.terminate().err();
    let mut tree = vec![root];
    for _ in 0..MAX_PASSES {
        let table = match process_table() {
            Ok(table) => table,
            Err(reason) => return doubt.or(Some(reason)),
        };
        let mut adopted: Vec<Process> = Vec::new();
        for (pid, parent) in table {
            if tree.iter().chain(&adopted).any(|known| known.pid == pid) {
                continue;
            }
            let Some(parent) = tree.iter().chain(&adopted).find(|known| known.pid == parent) else {
                continue;
            };
            let parent_created = parent.created;
            let failure = match Process::open(pid) {
                Ok(child) if child.created >= parent_created => {
                    let failure = child.terminate().err();
                    adopted.push(child);
                    failure
                }
                Ok(_) => None,
                // One that ended since the listing cannot be opened either, and leaves no doubt.
                Err(reason) => crate::signals::process_alive(pid).then_some(reason),
            };
            doubt = doubt.or(failure);
        }
        if adopted.is_empty() {
            return doubt;
        }
        tree.extend(adopted);
    }
    doubt.or_else(|| Some("programs kept starting faster than they were ended".to_owned()))
}
