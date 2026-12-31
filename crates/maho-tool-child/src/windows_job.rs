//! The Windows containment handle for one tool child generation (senpi#3566, plan todo 4): a Job Object the server
//! creates and keeps, so the child's process tree can be terminated even after the child itself is gone.
//!
//! The job is created with `KILL_ON_JOB_CLOSE | BREAKAWAY_OK | SILENT_BREAKAWAY_OK`: closing the server's handle ends
//! every member, a launch that explicitly asked to be detached leaves with `CREATE_BREAKAWAY_FROM_JOB`, and every other
//! process a member starts is outside the job from creation (senpi#4230), so a daemon a CLI starts itself outlives the
//! job. The members are exactly the processes assigned to it: the tool child and each command it records - by the
//! server, or (a synchronous command, whose pid arrives only after it ended) by the launch shim, which opens the job by
//! its per-generation name and assigns the command before it runs. Upstream reaches kernel32 through `bun:ffi`; here
//! `RealKernel32Job` calls it through `windows-sys` (Windows builds only), and every other platform has no kernel
//! (`load_kernel32_job` is `None`), exactly as upstream on non-win32.
//!
//! senpi `modes/rpc/tool-child/windows-job.ts`. Handles are `usize` (0 is NULL), the Rust stand-in for FFI pointers.
// SAFETY (module-wide): the only `unsafe` is in `real`, one documented Win32 call per block; see there.
#![allow(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::windows_breakaway::utf16z;

pub const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0000_0800;
pub const JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK: u32 = 0x0000_1000;
pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
pub const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
pub const JOB_OBJECT_BASIC_PROCESS_ID_LIST_CLASS: i32 = 3;
/// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` on a 64-bit Windows: 64-byte basic limits, 48-byte IO counters, 4 sizes.
pub const EXTENDED_LIMIT_INFORMATION_BYTES: usize = 144;
/// `BasicLimitInformation.LimitFlags`: after two LARGE_INTEGER time limits.
pub const LIMIT_FLAGS_OFFSET: usize = 16;
const PROCESS_ID_LIST_CAPACITY: usize = 1024;
const PROCESS_ID_LIST_BYTES: usize = 8 + PROCESS_ID_LIST_CAPACITY * 8;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_SET_QUOTA: u32 = 0x0100;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const JOB_OBJECT_ASSIGN_PROCESS: u32 = 0x0001;
const JOB_OBJECT_QUERY: u32 = 0x0004;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_ALREADY_EXISTS: u32 = 183;
const WAIT_OBJECT_0: u32 = 0;

/// A fresh name for one generation's job, in this logon session's namespace (`randomUUID()`).
pub fn new_windows_job_name() -> String {
    format!("Local\\senpi-tool-child-{}", uuid::Uuid::new_v4())
}

/// The outcome of an assignment: proven a member, or confirmed gone. Anything else is an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobAssignment {
    Assigned,
    Exited,
}

impl JobAssignment {
    /// The upstream outcome string.
    pub fn as_str(self) -> &'static str {
        match self {
            JobAssignment::Assigned => "assigned",
            JobAssignment::Exited => "exited",
        }
    }
}

/// The kernel32 surface the job needs. Handles are `usize`; 0 is NULL. Buffers are the raw x64 struct bytes.
pub trait Kernel32Job: Send + Sync {
    /// `name` is the UTF-16 NUL-terminated job name, or `None` for an unnamed job.
    fn create_job_object_w(&self, name: Option<&[u8]>) -> usize;
    fn open_job_object_w(&self, access: u32, inherit: i32, name: &[u8]) -> usize;
    fn wait_for_single_object(&self, handle: usize, ms: u32) -> u32;
    fn set_information_job_object(
        &self,
        job: usize,
        info_class: i32,
        info: &[u8],
        length: u32,
    ) -> i32;
    fn query_information_job_object(
        &self,
        job: usize,
        info_class: i32,
        info: &mut [u8],
        length: u32,
    ) -> i32;
    fn open_process(&self, access: u32, inherit: i32, pid: u32) -> usize;
    fn assign_process_to_job_object(&self, job: usize, process: usize) -> i32;
    /// `job == None` asks about any job (`IsProcessInJob(process, NULL, ...)`).
    fn is_process_in_job(&self, process: usize, job: Option<usize>, result: &mut [u8]) -> i32;
    fn terminate_job_object(&self, job: usize, exit_code: u32) -> i32;
    fn close_handle(&self, handle: usize) -> i32;
    fn get_last_error(&self) -> u32;
    fn get_current_process(&self) -> usize;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("tool_child_job_assign_failed: {step} failed (win32 error {win32_error})")]
pub struct WindowsJobError {
    pub step: String,
    pub win32_error: u32,
}

impl WindowsJobError {
    pub const CODE: &'static str = "tool_child_job_assign_failed";

    pub fn new(step: &str, win32_error: u32) -> Self {
        Self {
            step: step.to_string(),
            win32_error,
        }
    }

    pub fn code(&self) -> &'static str {
        Self::CODE
    }
}

pub fn extended_limit_information() -> Vec<u8> {
    limit_information(
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_BREAKAWAY_OK
            | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    )
}

fn limit_information(flags: u32) -> Vec<u8> {
    let mut info = vec![0u8; EXTENDED_LIMIT_INFORMATION_BYTES];
    info[LIMIT_FLAGS_OFFSET..LIMIT_FLAGS_OFFSET + 4].copy_from_slice(&flags.to_le_bytes());
    info
}

pub struct WindowsJob {
    closed: AtomicBool,
    kernel: Arc<dyn Kernel32Job>,
    handle: usize,
}

impl WindowsJob {
    fn new(kernel: Arc<dyn Kernel32Job>, handle: usize) -> Self {
        Self {
            closed: AtomicBool::new(false),
            kernel,
            handle,
        }
    }

    /// A name another process could already hold is refused: the job must be one this server created.
    pub fn create(
        kernel: Arc<dyn Kernel32Job>,
        name: Option<&str>,
    ) -> Result<WindowsJob, WindowsJobError> {
        let encoded = name.map(utf16z);
        let handle = kernel.create_job_object_w(encoded.as_deref());
        if handle == 0 {
            return Err(WindowsJobError::new(
                "CreateJobObjectW",
                kernel.get_last_error(),
            ));
        }
        if name.is_some() {
            let error = kernel.get_last_error();
            if error == ERROR_ALREADY_EXISTS {
                kernel.close_handle(handle);
                return Err(WindowsJobError::new(
                    "CreateJobObjectW",
                    ERROR_ALREADY_EXISTS,
                ));
            }
        }
        WindowsJob::limited(kernel, handle, extended_limit_information())
    }

    /// An unnamed job for a whole process tree: a member's children join it too, unlike those under
    /// [`Self::create`]. Only a launch that asks to be detached (`CREATE_BREAKAWAY_FROM_JOB`) leaves,
    /// as `BREAKAWAY_OK` allows here as well.
    pub fn create_tree(kernel: Arc<dyn Kernel32Job>) -> Result<WindowsJob, WindowsJobError> {
        let handle = kernel.create_job_object_w(None);
        if handle == 0 {
            return Err(WindowsJobError::new(
                "CreateJobObjectW",
                kernel.get_last_error(),
            ));
        }
        let info =
            limit_information(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK);
        WindowsJob::limited(kernel, handle, info)
    }

    /// A job that holds only the processes assigned to it: whatever they start is outside without asking.
    ///
    /// `SILENT_BREAKAWAY_OK` is what lets a child leave without asking (Microsoft: "Allows any process
    /// associated with the job to create child processes that are not associated with the job");
    /// `BREAKAWAY_OK` also honours an explicit `CREATE_BREAKAWAY_FROM_JOB`, as [`Self::create`] does.
    /// Neither puts the payload's own children in the job, so a detached host outlives the launcher.
    pub fn create_without_children(
        kernel: Arc<dyn Kernel32Job>,
    ) -> Result<WindowsJob, WindowsJobError> {
        let handle = kernel.create_job_object_w(None);
        if handle == 0 {
            return Err(WindowsJobError::new(
                "CreateJobObjectW",
                kernel.get_last_error(),
            ));
        }
        let info = limit_information(
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_BREAKAWAY_OK
                | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
        );
        WindowsJob::limited(kernel, handle, info)
    }

    /// An unnamed job holding `pid` and everything it starts from now on. The members live on when the job is closed:
    /// only [`terminate`](Self::terminate) ends them. None can leave: the runtime of Git Bash starts every program with
    /// `CREATE_BREAKAWAY_FROM_JOB` when the job allows it, and only then.
    pub fn holding_until_terminated(
        kernel: Arc<dyn Kernel32Job>,
        pid: u32,
    ) -> Result<WindowsJob, WindowsJobError> {
        let handle = kernel.create_job_object_w(None);
        if handle == 0 {
            return Err(WindowsJobError::new(
                "CreateJobObjectW",
                kernel.get_last_error(),
            ));
        }
        let job = WindowsJob::limited(kernel, handle, limit_information(0))?;
        match job.assign(pid) {
            // A process that is confirmed gone has nothing left to hold.
            Ok(JobAssignment::Assigned | JobAssignment::Exited) => Ok(job),
            Err(error) => {
                job.close();
                Err(error)
            }
        }
    }

    /// Sets the limits of a just-created job, closing the handle when Windows refuses them.
    fn limited(
        kernel: Arc<dyn Kernel32Job>,
        handle: usize,
        info: Vec<u8>,
    ) -> Result<WindowsJob, WindowsJobError> {
        if kernel.set_information_job_object(
            handle,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            &info,
            info.len() as u32,
        ) == 0
        {
            let error = kernel.get_last_error();
            kernel.close_handle(handle);
            return Err(WindowsJobError::new("SetInformationJobObject", error));
        }
        Ok(WindowsJob::new(kernel, handle))
    }

    /// Opens an existing job by name with just the rights an assignment needs (the launch shim's view of the job).
    pub fn open(kernel: Arc<dyn Kernel32Job>, name: &str) -> Result<WindowsJob, WindowsJobError> {
        let handle = kernel.open_job_object_w(
            JOB_OBJECT_ASSIGN_PROCESS | JOB_OBJECT_QUERY,
            0,
            &utf16z(name),
        );
        if handle == 0 {
            return Err(WindowsJobError::new(
                "OpenJobObjectW",
                kernel.get_last_error(),
            ));
        }
        Ok(WindowsJob::new(kernel, handle))
    }

    /// Assigns `pid` and proves it with `IsProcessInJob`. `Exited` only for a confirmed exit: the pid names no process,
    /// or the process it names has ended. Any other failure throws, since the process may still be running outside
    /// the job.
    pub fn assign(&self, pid: u32) -> Result<JobAssignment, WindowsJobError> {
        let process = self.kernel.open_process(
            PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            0,
            pid,
        );
        if process == 0 {
            let error = self.kernel.get_last_error();
            if error == ERROR_INVALID_PARAMETER {
                return Ok(JobAssignment::Exited);
            }
            return Err(WindowsJobError::new("OpenProcess", error));
        }
        let result = self.assign_opened(process);
        self.kernel.close_handle(process);
        result
    }

    fn assign_opened(&self, process: usize) -> Result<JobAssignment, WindowsJobError> {
        if self
            .kernel
            .assign_process_to_job_object(self.handle, process)
            == 0
        {
            return self.exited_or(process, "AssignProcessToJobObject");
        }
        let mut in_job = [0u8; 4];
        if self
            .kernel
            .is_process_in_job(process, Some(self.handle), &mut in_job)
            == 0
            || i32::from_le_bytes(in_job) == 0
        {
            return self.exited_or(process, "IsProcessInJob");
        }
        Ok(JobAssignment::Assigned)
    }

    /// The process was refused; it is only tolerated when waiting on it proves it has ended. The step's own error is
    /// read before the wait, which would overwrite it.
    fn exited_or(&self, process: usize, step: &str) -> Result<JobAssignment, WindowsJobError> {
        let error = self.kernel.get_last_error();
        if self.kernel.wait_for_single_object(process, 0) == WAIT_OBJECT_0 {
            return Ok(JobAssignment::Exited);
        }
        Err(WindowsJobError::new(step, error))
    }

    /// Confirmation only: a running pid listed here is a member; absence never proves an assigned member left.
    pub fn member_pids(&self) -> Vec<u64> {
        let mut list = vec![0u8; PROCESS_ID_LIST_BYTES];
        let length = list.len() as u32;
        if self.kernel.query_information_job_object(
            self.handle,
            JOB_OBJECT_BASIC_PROCESS_ID_LIST_CLASS,
            &mut list,
            length,
        ) == 0
        {
            return Vec::new();
        }
        let listed = u32::from_le_bytes([list[4], list[5], list[6], list[7]]) as usize;
        let count = listed.min(PROCESS_ID_LIST_CAPACITY);
        (0..count)
            .map(|index| {
                let at = 8 + index * 8;
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&list[at..at + 8]);
                u64::from_le_bytes(raw)
            })
            .collect()
    }

    /// Ends every member. A closed job has nothing to end; a refusal is the system's error.
    pub fn terminate(&self, exit_code: u32) -> std::io::Result<()> {
        if self.closed.load(Ordering::SeqCst)
            || self.kernel.terminate_job_object(self.handle, exit_code) != 0
        {
            return Ok(());
        }
        Err(std::io::Error::from_raw_os_error(
            self.kernel.get_last_error() as i32,
        ))
    }

    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.kernel.close_handle(self.handle);
    }
}

/// The real kernel32, or `None` off Windows (upstream: `process.platform !== "win32"` or no `bun:ffi`).
pub fn load_kernel32_job() -> Option<Arc<dyn Kernel32Job>> {
    #[cfg(windows)]
    {
        Some(Arc::new(real::RealKernel32Job))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

static DEFAULT_IN_JOB: OnceLock<bool> = OnceLock::new();

/// Whether this process runs inside any Job Object (`IsProcessInJob(GetCurrentProcess(), NULL)`). Off Windows it is
/// false: there is no job to be in. The answer for this host's own kernel is computed once.
pub fn current_process_in_job(kernel: Option<&dyn Kernel32Job>) -> bool {
    if let Some(kernel) = kernel {
        return query_in_job(kernel);
    }
    *DEFAULT_IN_JOB.get_or_init(|| match load_kernel32_job() {
        Some(loaded) => query_in_job(loaded.as_ref()),
        None => false,
    })
}

fn query_in_job(kernel: &dyn Kernel32Job) -> bool {
    let mut result = [0u8; 4];
    kernel.is_process_in_job(kernel.get_current_process(), None, &mut result) != 0
        && i32::from_le_bytes(result) != 0
}

#[cfg(windows)]
pub use real::resume_process;

#[cfg(windows)]
mod real {
    use super::Kernel32Job;
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::{io, ptr};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, OpenJobObjectW,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
        WaitForSingleObject,
    };

    /// Let a process created with `CREATE_SUSPENDED` run. Put in a job before that, it cannot start anything outside.
    /// `std` closes the handle of the first thread, so the thread is looked up.
    pub fn resume_process(pid: u32) -> io::Result<()> {
        // SAFETY: plain value arguments; the result is checked before use.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle was just created and nothing else owns it.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut resumed = false;
        // SAFETY: the snapshot is open and `entry` is a writable entry that carries its size.
        let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                resume_thread(entry.th32ThreadID)?;
                resumed = true;
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) } != 0;
        }
        if resumed {
            Ok(())
        } else {
            Err(io::Error::other(format!("process {pid} has no thread")))
        }
    }

    fn resume_thread(id: u32) -> io::Result<()> {
        // SAFETY: plain value arguments; the result is checked before use.
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, id) };
        if thread.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle was just opened and nothing else owns it.
        let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
        // SAFETY: the handle is open and allows THREAD_SUSPEND_RESUME.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub struct RealKernel32Job;

    fn handle(value: usize) -> HANDLE {
        value as HANDLE
    }

    /// 8-byte-aligned scratch copy of a byte buffer: the Win32 structs hold pointer-sized fields.
    fn aligned(bytes: &[u8]) -> Vec<u64> {
        let mut words = vec![0u64; bytes.len().div_ceil(8)];
        for (index, byte) in bytes.iter().enumerate() {
            let shift = (index % 8) * 8;
            words[index / 8] |= u64::from(*byte) << shift;
        }
        words
    }

    fn copy_back(words: &[u64], bytes: &mut [u8]) {
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = (words[index / 8] >> ((index % 8) * 8)) as u8;
        }
    }

    fn wide(bytes: &[u8]) -> Vec<u16> {
        bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect()
    }

    impl Kernel32Job for RealKernel32Job {
        fn create_job_object_w(&self, name: Option<&[u8]>) -> usize {
            let name = name.map(wide).unwrap_or_default();
            let pointer = if name.is_empty() {
                ptr::null()
            } else {
                name.as_ptr()
            };
            // SAFETY: both arguments are documented as optional NULLs; `name` is a live NUL-terminated UTF-16 buffer.
            unsafe { CreateJobObjectW(ptr::null(), pointer) as usize }
        }

        fn open_job_object_w(&self, access: u32, inherit: i32, name: &[u8]) -> usize {
            let name = wide(name);
            // SAFETY: `name` is a live NUL-terminated UTF-16 buffer and `inherit` is not TRUE.
            unsafe { OpenJobObjectW(access, inherit, name.as_ptr()) as usize }
        }

        fn wait_for_single_object(&self, value: usize, ms: u32) -> u32 {
            // SAFETY: `value` is an open handle the caller owns and keeps live across the call.
            unsafe { WaitForSingleObject(handle(value), ms) }
        }

        fn set_information_job_object(
            &self,
            job: usize,
            info_class: i32,
            info: &[u8],
            length: u32,
        ) -> i32 {
            let words = aligned(info);
            // SAFETY: `words` is an aligned, live copy of `info` at least `length` bytes long (callers pass info.len()).
            unsafe {
                SetInformationJobObject(
                    handle(job),
                    info_class,
                    words.as_ptr().cast::<c_void>(),
                    length,
                )
            }
        }

        fn query_information_job_object(
            &self,
            job: usize,
            info_class: i32,
            info: &mut [u8],
            length: u32,
        ) -> i32 {
            let mut words = aligned(info);
            // SAFETY: `words` is an aligned writable buffer of at least `length` bytes; the return length is not requested.
            let ok = unsafe {
                QueryInformationJobObject(
                    handle(job),
                    info_class,
                    words.as_mut_ptr().cast::<c_void>(),
                    length,
                    ptr::null_mut(),
                )
            };
            copy_back(&words, info);
            ok
        }

        fn open_process(&self, access: u32, inherit: i32, pid: u32) -> usize {
            // SAFETY: plain value arguments; a NULL result is reported to the caller as failure.
            unsafe { OpenProcess(access, inherit, pid) as usize }
        }

        fn assign_process_to_job_object(&self, job: usize, process: usize) -> i32 {
            // SAFETY: the handles were obtained from this kernel and are still open (the caller owns them).
            unsafe { AssignProcessToJobObject(handle(job), handle(process)) }
        }

        fn is_process_in_job(&self, process: usize, job: Option<usize>, result: &mut [u8]) -> i32 {
            let mut out: i32 = 0;
            let job = job.map_or(ptr::null_mut(), handle);
            // SAFETY: `out` is a live BOOL-sized output; `job` is NULL (any job) or an open job handle.
            let ok = unsafe { IsProcessInJob(handle(process), job, &mut out) };
            if result.len() >= 4 {
                result[..4].copy_from_slice(&out.to_le_bytes());
            }
            ok
        }

        fn terminate_job_object(&self, job: usize, exit_code: u32) -> i32 {
            // SAFETY: `job` is an open job handle owned by the caller.
            unsafe { TerminateJobObject(handle(job), exit_code) }
        }

        fn close_handle(&self, value: usize) -> i32 {
            // SAFETY: `value` is a handle the caller owns and closes exactly once.
            unsafe { CloseHandle(handle(value)) }
        }

        fn get_last_error(&self) -> u32 {
            // SAFETY: reads the calling thread's last-error value.
            unsafe { GetLastError() }
        }

        fn get_current_process(&self) -> usize {
            // SAFETY: returns a pseudo-handle; no preconditions.
            unsafe { GetCurrentProcess() as usize }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const JOB: usize = 7;
    const SELF_PROCESS: usize = 99;

    fn utf16_of(bytes: &[u8]) -> String {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
            .trim_end_matches('\0')
            .to_string()
    }

    /// A recording kernel32; `QueryInformationJobObject` reports pids 101 and 202.
    struct Recorded {
        calls: Mutex<Vec<String>>,
        limits: Mutex<Option<Vec<u8>>>,
        set_info_ok: bool,
        in_job: Option<i32>,
        current_in_job: Option<bool>,
        last_error: u32,
        wait_result: u32,
        open_process_ok: bool,
        assign_ok: bool,
        open_job_ok: bool,
        terminate_ok: bool,
    }

    impl Recorded {
        fn new() -> Arc<Recorded> {
            Arc::new(Recorded {
                calls: Mutex::new(Vec::new()),
                limits: Mutex::new(None),
                set_info_ok: true,
                in_job: None,
                current_in_job: None,
                last_error: 5,
                wait_result: 258,
                open_process_ok: true,
                assign_ok: true,
                open_job_ok: true,
                terminate_ok: true,
            })
        }
        fn push(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Kernel32Job for Recorded {
        fn create_job_object_w(&self, name: Option<&[u8]>) -> usize {
            match name {
                None => self.push("CreateJobObjectW".into()),
                Some(name) => self.push(format!("CreateJobObjectW:{}", utf16_of(name))),
            }
            JOB
        }
        fn open_job_object_w(&self, access: u32, inherit: i32, name: &[u8]) -> usize {
            self.push(format!(
                "OpenJobObjectW:{access}:{inherit}:{}",
                utf16_of(name)
            ));
            if self.open_job_ok { JOB } else { 0 }
        }
        fn wait_for_single_object(&self, handle: usize, ms: u32) -> u32 {
            self.push(format!("Wait:{handle}:{ms}"));
            self.wait_result
        }
        fn set_information_job_object(
            &self,
            _job: usize,
            info_class: i32,
            info: &[u8],
            length: u32,
        ) -> i32 {
            self.push(format!("SetInformationJobObject:{info_class}:{length}"));
            *self.limits.lock().unwrap() = Some(info.to_vec());
            i32::from(self.set_info_ok)
        }
        fn query_information_job_object(
            &self,
            _job: usize,
            _cls: i32,
            info: &mut [u8],
            _length: u32,
        ) -> i32 {
            info[0..4].copy_from_slice(&2u32.to_le_bytes());
            info[4..8].copy_from_slice(&2u32.to_le_bytes());
            info[8..16].copy_from_slice(&101u64.to_le_bytes());
            info[16..24].copy_from_slice(&202u64.to_le_bytes());
            1
        }
        fn open_process(&self, _access: u32, _inherit: i32, pid: u32) -> usize {
            self.push(format!("OpenProcess:{pid}"));
            if self.open_process_ok {
                1000 + pid as usize
            } else {
                0
            }
        }
        fn assign_process_to_job_object(&self, _job: usize, _process: usize) -> i32 {
            self.push("Assign".into());
            i32::from(self.assign_ok)
        }
        fn is_process_in_job(&self, process: usize, job: Option<usize>, result: &mut [u8]) -> i32 {
            self.push("IsProcessInJob".into());
            let answer = match self.current_in_job {
                Some(inside) => i32::from(inside && process == SELF_PROCESS && job.is_none()),
                None => self.in_job.unwrap_or(1),
            };
            result[..4].copy_from_slice(&answer.to_le_bytes());
            1
        }
        fn terminate_job_object(&self, _job: usize, exit_code: u32) -> i32 {
            self.push(format!("Terminate:{exit_code}"));
            i32::from(self.terminate_ok)
        }
        fn close_handle(&self, handle: usize) -> i32 {
            self.push(format!("Close:{handle}"));
            1
        }
        fn get_last_error(&self) -> u32 {
            self.last_error
        }
        fn get_current_process(&self) -> usize {
            SELF_PROCESS
        }
    }

    fn with(configure: impl FnOnce(&mut Recorded)) -> Arc<Recorded> {
        let mut kernel = Arc::try_unwrap(Recorded::new()).ok().unwrap();
        configure(&mut kernel);
        Arc::new(kernel)
    }

    // senpi#4230: SILENT_BREAKAWAY_OK lets a daemon a CLI starts itself (plain CreateProcess) leave the job; only the
    // processes senpi assigns stay members and die with it.
    #[test]
    fn creates_the_job_with_kill_on_job_close_breakaway_ok_and_silent_breakaway_ok_in_the_extended_limits()
     {
        let kernel = Recorded::new();
        WindowsJob::create(kernel.clone(), None).unwrap();
        assert_eq!(
            kernel.calls(),
            vec![
                "CreateJobObjectW".to_string(),
                format!(
                    "SetInformationJobObject:{JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS}:{EXTENDED_LIMIT_INFORMATION_BYTES}"
                ),
            ]
        );
        let info = kernel.limits.lock().unwrap().clone().unwrap();
        assert_eq!(info.len(), 144);
        let flags = u32::from_le_bytes([
            info[LIMIT_FLAGS_OFFSET],
            info[LIMIT_FLAGS_OFFSET + 1],
            info[LIMIT_FLAGS_OFFSET + 2],
            info[LIMIT_FLAGS_OFFSET + 3],
        ]);
        assert_eq!(flags, 0x3800);
    }

    #[test]
    fn a_job_without_children_lets_them_leave_silently_and_still_ends_its_members_on_close() {
        let kernel = Recorded::new();
        WindowsJob::create_without_children(kernel.clone()).unwrap();
        let info = kernel.limits.lock().unwrap().clone().unwrap();
        let flags = u32::from_le_bytes([
            info[LIMIT_FLAGS_OFFSET],
            info[LIMIT_FLAGS_OFFSET + 1],
            info[LIMIT_FLAGS_OFFSET + 2],
            info[LIMIT_FLAGS_OFFSET + 3],
        ]);
        // KILL_ON_JOB_CLOSE | BREAKAWAY_OK | SILENT_BREAKAWAY_OK: the payload's children are not in the job.
        assert_eq!(flags, 0x3800);
    }

    #[test]
    fn keeps_every_descendant_in_a_tree_job() {
        let kernel = Recorded::new();
        WindowsJob::create_tree(kernel.clone()).unwrap();
        let info = kernel.limits.lock().unwrap().clone().unwrap();
        let flags = u32::from_le_bytes([
            info[LIMIT_FLAGS_OFFSET],
            info[LIMIT_FLAGS_OFFSET + 1],
            info[LIMIT_FLAGS_OFFSET + 2],
            info[LIMIT_FLAGS_OFFSET + 3],
        ]);
        assert_eq!(flags, 0x2800);
    }

    #[test]
    fn assigns_a_pid_proves_it_with_is_process_in_job_and_closes_the_process_handle() {
        let kernel = Recorded::new();
        let outcome = WindowsJob::create(kernel.clone(), None)
            .unwrap()
            .assign(42)
            .unwrap();
        assert_eq!(outcome, JobAssignment::Assigned);
        assert_eq!(
            kernel.calls()[2..].to_vec(),
            vec!["OpenProcess:42", "Assign", "IsProcessInJob", "Close:1042"]
        );
    }

    #[test]
    fn fails_the_assignment_when_is_process_in_job_reports_a_live_process_outside_the_job() {
        let kernel = with(|k| k.in_job = Some(0));
        let error = WindowsJob::create(kernel.clone(), None)
            .unwrap()
            .assign(42)
            .err()
            .unwrap();
        assert_eq!(error.step, "IsProcessInJob");
        assert_eq!(
            kernel.calls()[kernel.calls().len() - 2..].to_vec(),
            vec!["Wait:1042:0", "Close:1042"]
        );
    }

    // senpi#8555 review: only a confirmed exit is tolerated; a live or unknown process that cannot be assigned throws.
    #[test]
    fn reports_a_process_that_is_gone_or_has_exited_as_exited_never_as_assigned() {
        let gone = with(|k| {
            k.open_process_ok = false;
            k.last_error = 87;
        });
        assert_eq!(
            WindowsJob::create(gone.clone(), None)
                .unwrap()
                .assign(42)
                .unwrap(),
            JobAssignment::Exited
        );
        let exited = with(|k| {
            k.assign_ok = false;
            k.wait_result = 0;
        });
        assert_eq!(
            WindowsJob::create(exited.clone(), None)
                .unwrap()
                .assign(42)
                .unwrap(),
            JobAssignment::Exited
        );
        assert_eq!(exited.calls().last().unwrap(), "Close:1042");
    }

    #[test]
    fn throws_when_a_process_it_cannot_open_is_not_proven_gone() {
        let kernel = with(|k| {
            k.open_process_ok = false;
            k.last_error = 5;
        });
        let error = WindowsJob::create(kernel.clone(), None)
            .unwrap()
            .assign(42)
            .err()
            .unwrap();
        assert_eq!(error.step, "OpenProcess");
        assert_eq!(error.win32_error, 5);
        assert!(
            error
                .to_string()
                .contains("OpenProcess failed (win32 error 5)")
        );
    }

    #[test]
    fn throws_when_assign_process_to_job_object_refuses_a_process_that_is_still_running() {
        let kernel = with(|k| k.assign_ok = false);
        let error = WindowsJob::create(kernel.clone(), None)
            .unwrap()
            .assign(42)
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("AssignProcessToJobObject failed")
        );
    }

    // The launch shim reaches the generation's job by name to assign a synchronous command before it runs.
    #[test]
    fn creates_a_named_job_refuses_a_name_that_already_exists_and_opens_one_by_name_for_assignment()
    {
        let named = Recorded::new();
        WindowsJob::create(named.clone(), Some("Local\\senpi-x")).unwrap();
        assert_eq!(named.calls()[0], "CreateJobObjectW:Local\\senpi-x");
        let taken = with(|k| k.last_error = 183);
        let error = WindowsJob::create(taken.clone(), Some("Local\\senpi-x"))
            .err()
            .unwrap();
        assert_eq!(error.step, "CreateJobObjectW");
        assert_eq!(error.win32_error, 183);
        assert!(
            error
                .to_string()
                .contains("CreateJobObjectW failed (win32 error 183)")
        );
        assert_eq!(taken.calls().last().unwrap(), "Close:7");
        let opened = Recorded::new();
        let outcome = WindowsJob::open(opened.clone(), "Local\\senpi-x")
            .unwrap()
            .assign(7)
            .unwrap();
        assert_eq!(outcome, JobAssignment::Assigned);
        assert_eq!(opened.calls()[0], "OpenJobObjectW:5:0:Local\\senpi-x");
        let missing = with(|k| {
            k.open_job_ok = false;
            k.last_error = 2;
        });
        let error = WindowsJob::open(missing, "Local\\senpi-x").err().unwrap();
        assert_eq!(error.step, "OpenJobObjectW");
        assert_eq!(error.win32_error, 2);
        assert!(
            error
                .to_string()
                .contains("OpenJobObjectW failed (win32 error 2)")
        );
    }

    #[test]
    fn names_a_fresh_job_in_this_logon_sessions_namespace() {
        let first = new_windows_job_name();
        let second = new_windows_job_name();
        assert!(first.starts_with("Local\\senpi-tool-child-"));
        assert_ne!(first, second);
    }

    #[test]
    fn closes_the_job_handle_when_the_limits_cannot_be_set() {
        let kernel = with(|k| k.set_info_ok = false);
        let error = WindowsJob::create(kernel.clone(), None).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("SetInformationJobObject failed (win32 error 5)")
        );
        assert_eq!(
            kernel.calls(),
            vec![
                "CreateJobObjectW".to_string(),
                "SetInformationJobObject:9:144".to_string(),
                "Close:7".to_string()
            ]
        );
    }

    #[test]
    fn a_job_until_terminated_lets_nothing_leave_or_end_on_close_and_names_a_refused_end() {
        let kernel = with(|k| {
            k.in_job = Some(1);
            k.terminate_ok = false;
        });
        let job = WindowsJob::holding_until_terminated(kernel.clone(), 42).unwrap();
        assert_eq!(*kernel.limits.lock().unwrap(), Some(limit_information(0)));
        assert_eq!(job.terminate(1).unwrap_err().raw_os_error(), Some(5));
    }

    #[test]
    fn lists_member_pids_terminates_and_closes_once() {
        let kernel = Recorded::new();
        let job = WindowsJob::create(kernel.clone(), None).unwrap();
        assert_eq!(job.member_pids(), vec![101, 202]);
        job.terminate(9).unwrap();
        job.close();
        job.close();
        job.terminate(1).unwrap();
        assert_eq!(kernel.calls()[2..].to_vec(), vec!["Terminate:9", "Close:7"]);
    }

    #[test]
    fn reports_whether_this_process_is_in_a_job_from_is_process_in_job_on_the_current_process() {
        let answer = |inside: bool| with(|k| k.current_in_job = Some(inside));
        let inside = answer(true);
        let outside = answer(false);
        assert!(current_process_in_job(Some(&*inside)));
        assert!(!current_process_in_job(Some(&*outside)));
    }

    #[cfg(not(windows))]
    #[test]
    fn has_no_kernel_off_windows() {
        assert!(load_kernel32_job().is_none());
        assert!(!current_process_in_job(None));
    }
}
