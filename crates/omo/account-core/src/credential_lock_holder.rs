use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
use std::time::Duration;

use super::record;
use super::{HELPER_FINISHING_MS, LockError, duration, is_helper_argv0, same_process_holder};
use crate::protocol::SignInError;

fn unreadable_holder(path: &Path) -> SignInError {
    SignInError::new(
        format!(
            "OmO's sign-in lock stayed busy and its holder has exited or could not be read. Run the command again. If it keeps failing while no omo command is running, delete {} and try again.",
            path.display()
        ),
        false,
    )
}

/// `credentialLockBusy` (#14029): names the holder of a lock that stayed held for the whole
/// wait and the one action that frees it.
pub(super) fn busy_holder(path: &Path) -> Result<SignInError, LockError> {
    let observed = record::observe(path)?;
    let Some(holder) = observed
        .as_ref()
        .and_then(|observed_record| record::holder(&observed_record.content))
    else {
        return Ok(unreadable_holder(path));
    };
    let age = chrono::Utc::now()
        .timestamp_millis()
        .saturating_sub(holder.acquired_ms)
        .max(0);
    if holder.pid == std::process::id() {
        return Ok(same_process_holder(
            &path.display().to_string(),
            age,
            holder.pid,
        ));
    }
    let Some(name) = process_command_name(holder.pid) else {
        return Ok(unreadable_holder(path));
    };
    let pid = holder.pid;
    let held = format!(
        "has held OmO's sign-in lock ({}) for {}",
        path.display(),
        duration(age)
    );
    let end = if cfg!(windows) {
        format!("taskkill /PID {pid} /F")
    } else {
        format!("kill {pid}")
    };
    let message = if !is_helper_argv0(&name) {
        format!(
            "Another process (pid {pid}, {name}) {held}. Wait for it to finish, or end it with `{end}`, then run the command again."
        )
    } else if age < HELPER_FINISHING_MS {
        format!(
            "An OmO keychain helper (pid {pid}) {held} and is finishing a keychain change. Try again in a minute."
        )
    } else {
        let force = if cfg!(windows) {
            end
        } else {
            format!("kill -9 {pid}")
        };
        format!(
            "An OmO keychain helper (pid {pid}) left behind by an earlier omo command {held}. End it with `{force}`, then run the command again."
        )
    };
    Ok(SignInError::new(message, false))
}

/// `getProcessCommandName`: the basename of a live process's argv[0]. Linux reads `/proc`, macOS
/// and FreeBSD ask `ps`, and Windows reads the image name in process: Windows keeps no argv[0]
/// another process can read, and a `tasklist` child can take longer to start than the timed-out
/// sign-in command it is naming (#16863).
fn process_command_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let command = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let first = command.split(|byte| *byte == 0).next()?;
        let argument = std::str::from_utf8(first).ok()?;
        Path::new(argument).file_name()?.to_str().map(str::to_owned)
    }
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    {
        let mut command = std::process::Command::new("/bin/ps");
        command.args(["-o", "args=", "-p", &pid.to_string()]);
        let (status, output) =
            crate::bounded_command::run_bounded(&mut command, Duration::from_secs(2))?;
        if !status.success() {
            return None;
        }
        let argument = output.split_whitespace().next()?;
        Path::new(argument).file_name()?.to_str().map(str::to_owned)
    }
    #[cfg(target_os = "windows")]
    {
        windows_image_name(pid)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "windows"
    )))]
    {
        let _ = pid;
        None
    }
}

/// `QueryFullProcessImageNameW`'s buffer: a Windows image path fits in `UNICODE_STRING`'s 32767
/// UTF-16 units, so this is the room upstream's `win32-process-image.ts` allocates.
#[cfg(target_os = "windows")]
const IMAGE_PATH_UNITS: usize = 32_768;

/// What `WaitForSingleObject(handle, 0)` answered about the process whose image was just read.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageWait {
    /// `WAIT_TIMEOUT`: the process still runs.
    Running,
    /// `WAIT_OBJECT_0`: it exited, so the image read may describe a process that is gone.
    Exited,
    /// Any other answer: the wait itself failed.
    Failed,
}

/// The raw `WaitForSingleObject` answer as an `ImageWait`.
#[cfg(any(target_os = "windows", test))]
fn image_wait(code: u32) -> ImageWait {
    // `WAIT_OBJECT_0`.
    const WAIT_OBJECT_0: u32 = 0;
    // `WAIT_TIMEOUT`.
    const WAIT_TIMEOUT: u32 = 258;
    match code {
        WAIT_TIMEOUT => ImageWait::Running,
        WAIT_OBJECT_0 => ImageWait::Exited,
        _ => ImageWait::Failed,
    }
}

/// The image name of a process that is still live: only a successful read of a process that was
/// still running at the wait names a holder. Even a terminated process keeps a readable image, so
/// the wait is what proves the name describes a process that is still there.
#[cfg(any(target_os = "windows", test))]
fn live_image_name(read: bool, wait: ImageWait, path: &str) -> Option<String> {
    if read && wait == ImageWait::Running {
        return image_basename(path);
    }
    None
}

/// The process image name read in process through a `PROCESS_QUERY_LIMITED_INFORMATION` handle:
/// no `tasklist.exe` child, so naming a timed-out sign-in command's holder cannot outlive the
/// wait that asked for it (#16863).
// SAFETY (function-wide): the only `unsafe` is the four documented `kernel32` calls below.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn windows_image_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        QueryFullProcessImageNameW, WaitForSingleObject,
    };

    // The caller holds a `u32`, so only the idle process still needs screening: `OpenProcess`
    // rejects pid 0 as an invalid parameter instead of naming a live process.
    if pid == 0 {
        return None;
    }
    // SAFETY: `OpenProcess` reads only its integer arguments and returns a new handle or null.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return None;
    }
    let mut path = vec![0_u16; IMAGE_PATH_UNITS];
    let mut units = path.len() as u32;
    // SAFETY: `handle` is a live process handle and `path` is writable for the `units` UTF-16
    // units advertised.
    let read = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut units)
    } != 0
        // A name that filled the whole buffer may have been truncated, so it names no file.
        && (units as usize) < IMAGE_PATH_UNITS;
    // Check the same handle after reading the image: reopening the pid could name a different
    // process, so the liveness answer must come from this handle.
    // SAFETY: `handle` is still open here; a zero-millisecond wait only reads process state.
    let wait = image_wait(unsafe { WaitForSingleObject(handle, 0) });
    // SAFETY: `handle` was opened above and is not used after this call.
    unsafe { CloseHandle(handle) };
    let image = String::from_utf16_lossy(path.get(..units as usize)?);
    live_image_name(read, wait, &image)
}

/// `path.win32.basename`: the last component of an image path, honouring both Windows
/// separators, or `None` for an empty name.
#[cfg(any(target_os = "windows", test))]
fn image_basename(path: &str) -> Option<String> {
    let name = path
        .trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    Some(name.to_owned())
}

#[cfg(test)]
#[path = "credential_lock_holder_tests.rs"]
mod tests;
