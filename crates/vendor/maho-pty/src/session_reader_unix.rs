use portable_pty::ChildKiller;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

/// Once the shell has ended, how long a terminal that another program holds may stand still, and how long that program
/// may go on writing, before the session stops waiting for it. The pipe session of `packages/pty` waits 250 ms too.
const STILL: Duration = Duration::from_millis(250);
const LONGEST: Duration = Duration::from_secs(1);
/// More than a terminal keeps unread (64 KiB on Linux, less on macOS). The shell wrote its text before it ended, so
/// after this much output all of it has been read.
const UNREAD_LIMIT: usize = 128 * 1024;

pub(crate) struct ReaderThread {
    /// A byte says that the shell has ended.
    shell_ended: UnixStream,
    /// Disconnects once the last chunk is delivered.
    delivered: Receiver<()>,
}

/// The reader resources prepared before the command is spawned, so a failed spawn leaves no thread behind.
pub(crate) struct PreparedReader {
    reader: Box<dyn Read + Send>,
    terminal: OwnedFd,
    shell: UnixStream,
    delivering: Sender<()>,
    shell_ended: UnixStream,
    delivered: Receiver<()>,
}

/// Prepares the reader thread's channels and streams. Nothing is spawned until `start`, so a command that fails to
/// start delivers no chunk. `terminal` is the descriptor `reader` reads from; one thread asks it for unread output,
/// reads and delivers, so there is never a chunk that is read but neither delivered nor seen.
pub(crate) fn prepare_reader(
    reader: Box<dyn Read + Send>,
    terminal: OwnedFd,
) -> std::io::Result<PreparedReader> {
    let (shell_ended, shell) = UnixStream::pair()?;
    let (delivering, delivered) = mpsc::channel();
    Ok(PreparedReader {
        reader,
        terminal,
        shell,
        delivering,
        shell_ended,
        delivered,
    })
}

impl PreparedReader {
    pub(crate) fn start(self, on_chunk: impl FnMut(&[u8]) + Send + 'static) -> ReaderThread {
        let Self {
            reader,
            terminal,
            shell,
            delivering,
            shell_ended,
            delivered,
        } = self;
        std::thread::spawn(move || read_terminal(delivering, reader, terminal, shell, on_chunk));
        ReaderThread {
            shell_ended,
            delivered,
        }
    }
}

impl ReaderThread {
    /// Waits until the output of the shell is delivered. No chunk is delivered after that.
    ///
    /// Another program can hold the terminal for as long as it runs: one that left the shell's session or ignores the
    /// hangup. It keeps running, as it does in every terminal, and only the wait for it ends.
    pub(crate) fn finish(mut self, _programs: &mut dyn ChildKiller) {
        // Fails only when the thread has ended, and then `delivered` is disconnected too.
        let _ = self.shell_ended.write_all(&[1]);
        let _ = self.delivered.recv();
    }
}

/// `delivering` comes first, so that every return drops `on_chunk` before it.
fn read_terminal(
    delivering: Sender<()>,
    mut reader: Box<dyn Read + Send>,
    terminal: OwnedFd,
    shell: UnixStream,
    mut on_chunk: impl FnMut(&[u8]),
) {
    let terminal_fd = terminal.as_raw_fd();
    let mut buffer = [0_u8; 8192];
    let mut shell = Some(shell);
    let mut ended_at = None;
    while ended_at.is_none() {
        let (readable, woken) = wait_for_either(terminal_fd, shell.as_ref());
        if let Some(stream) = shell.as_mut().filter(|_| woken) {
            // Without a byte the session was dropped while its shell runs on, and nobody waits for the output.
            if stream.read_exact(&mut [0]).is_ok() {
                ended_at = Some(Instant::now());
            }
            shell = None;
        }
        if readable {
            match read_some(&mut *reader, &mut buffer) {
                Ok(count) if count > 0 => on_chunk(&buffer[..count]),
                _ => return,
            }
        }
    }

    let ended_at = ended_at.unwrap_or_else(Instant::now);
    let mut unread = UNREAD_LIMIT;
    while unread > 0 || ended_at.elapsed() < LONGEST {
        if !is_readable(terminal_fd, Duration::ZERO) {
            // Everything the shell wrote is delivered.
            unread = 0;
            if !is_readable(terminal_fd, STILL) {
                break;
            }
        }
        match read_some(&mut *reader, &mut buffer) {
            Ok(count) if count > 0 => {
                on_chunk(&buffer[..count]);
                unread = unread.saturating_sub(count);
            }
            _ => return,
        }
    }
    drop(on_chunk);
    drop(delivering);
    drop(terminal);
    // The program that holds the terminal still writes. It keeps a reader, so that it does not fail.
    while matches!(read_some(&mut *reader, &mut buffer), Ok(count) if count > 0) {}
}

/// Reads once, retrying a signal that interrupted the call instead of treating it as end of output.
fn read_some<R: Read + ?Sized>(reader: &mut R, buffer: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match reader.read(buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

/// Whether a read would return at once: with output, or because nobody holds the terminal any more.
fn is_readable(terminal: RawFd, wait: Duration) -> bool {
    poll(&mut [interest(terminal)], wait.as_millis() as i32).is_none_or(|[readable]| readable)
}

fn wait_for_either(terminal: RawFd, shell: Option<&UnixStream>) -> (bool, bool) {
    // `poll` skips a negative descriptor.
    let shell = shell.map_or(-1, AsRawFd::as_raw_fd);
    poll(&mut [interest(terminal), interest(shell)], -1)
        .map_or((true, false), |[readable, woken]| (readable, woken))
}

fn interest(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

/// `None` when the system cannot tell. The callers read then, which blocks until there is output or the terminal ends.
fn poll<const N: usize>(fds: &mut [libc::pollfd; N], timeout_ms: i32) -> Option<[bool; N]> {
    loop {
        // SAFETY: `fds` is a live array of N initialized entries for the duration of the call.
        let count = unsafe { libc::poll(fds.as_mut_ptr(), N as libc::nfds_t, timeout_ms) };
        if count >= 0 {
            return Some(fds.map(|fd| fd.revents != 0));
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
}
