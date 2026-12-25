//! Port of senpi `packages/tui/src/private-tty-writer.ts` + `stdout-tty.ts` and the backpressure
//! tracker core of `terminal-backpressure.ts` (senpi#9405, #9545).
//!
//! On a real TTY the process opens its own non-blocking description of stdout's terminal, so the
//! inherited fd 1 never becomes O_NONBLOCK (the parent shell shares it). Writes that fit go out
//! synchronously; a write the terminal refuses queues the rest and a background thread drains it
//! as the terminal accepts, reporting backpressure and notifying waiters when it clears. A
//! terminal that closes makes the wait fail instead of hanging.

/// senpi `ui.terminal.write` for a caller that holds no [`crate::terminal::Terminal`]: queued by the
/// non-blocking writer, so an unread terminal cannot block it. Without that writer (no private tty)
/// it goes to the stdout seam.
pub fn write_terminal_sequence(data: &str) {
    if write_process_stdout(data).is_none() {
        crate::process_stdio::stdout_write(data);
    }
}

#[cfg(unix)]
mod imp {
    use std::collections::VecDeque;
    use std::fs::File;
    use std::io::IsTerminal;
    use std::os::fd::AsFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
    use std::path::PathBuf;
    use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
    use std::thread;
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fs::OFlags;
    use rustix::io::Errno;

    #[derive(Default)]
    struct State {
        backpressured: bool,
        flushing: bool,
        failed: bool,
        abandoned: bool,
        queue: VecDeque<Vec<u8>>,
    }

    struct Shared {
        file: File,
        state: Mutex<State>,
        drained: Condvar,
    }

    impl Shared {
        fn finish_failed(&self) {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.failed = true;
            state.queue.clear();
            state.flushing = false;
            state.backpressured = false;
            self.drained.notify_all();
        }

        fn write_chunk(&self, chunk: &[u8]) {
            let mut offset = 0;
            while offset < chunk.len() {
                {
                    let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if state.abandoned || state.failed {
                        return;
                    }
                }
                match rustix::io::write(self.file.as_fd(), &chunk[offset..]) {
                    Ok(0) | Err(Errno::AGAIN) => {
                        let fd = self.file.as_fd();
                        let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                        let timeout = Timespec {
                            tv_sec: 0,
                            tv_nsec: 10_000_000,
                        };
                        match poll(&mut fds, Some(&timeout)) {
                            Ok(ready) if ready > 0 => {
                                let events = fds[0].revents();
                                if events
                                    .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                                {
                                    self.finish_failed();
                                    return;
                                }
                            }
                            Ok(_) => {}
                            Err(Errno::INTR) => {}
                            Err(_) => {
                                self.finish_failed();
                                return;
                            }
                        }
                    }
                    Ok(written) => {
                        offset += written;
                        continue;
                    }
                    Err(Errno::INTR) => continue,
                    Err(_) => {
                        self.finish_failed();
                        return;
                    }
                }
            }
        }
    }

    fn pump(shared: Arc<Shared>) {
        loop {
            let next = {
                let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state.abandoned || state.failed {
                    state.flushing = false;
                    state.backpressured = false;
                    shared.drained.notify_all();
                    return;
                }
                match state.queue.pop_front() {
                    Some(chunk) => chunk,
                    None => {
                        state.flushing = false;
                        state.backpressured = false;
                        shared.drained.notify_all();
                        return;
                    }
                }
            };
            shared.write_chunk(&next);
            let state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.failed || state.abandoned {
                drop(state);
                return;
            }
        }
    }

    /// The terminal's own path: `/proc/self/fd/1` on Linux, `/dev/ttysNNN` on macOS.
    fn private_stdout_tty() -> Option<File> {
        // senpi `enableNonBlocking` asks `isTTY` first: `/dev/null` is a character device too.
        if !std::io::stdout().is_terminal() {
            return None;
        }
        let metadata = std::fs::metadata("/dev/stdout").ok()?;
        if !metadata.file_type().is_char_device() {
            return None;
        }
        let rdev = metadata.rdev();
        let path = if cfg!(target_os = "linux") {
            std::fs::read_link("/proc/self/fd/1").ok()?
        } else if cfg!(target_os = "macos") {
            PathBuf::from(format!("/dev/ttys{:03}", rdev & 0xff_ffff))
        } else {
            return None;
        };
        if !path.starts_with("/dev/") {
            return None;
        }
        // senpi `openVerifiedTtyFd`: a path that names another terminal is never opened.
        if std::fs::metadata(&path).ok()?.rdev() != rdev {
            return None;
        }
        let flags = (OFlags::NONBLOCK | OFlags::NOCTTY).bits() as i32;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(flags)
            .open(&path)
            .ok()?;
        let opened = file.metadata().ok()?;
        if opened.file_type().is_char_device() && opened.rdev() == rdev {
            Some(file)
        } else {
            None
        }
    }

    fn shared() -> Option<&'static Arc<Shared>> {
        static SHARED: OnceLock<Option<Arc<Shared>>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                let file = private_stdout_tty()?;
                Some(Arc::new(Shared {
                    file,
                    state: Mutex::new(State::default()),
                    drained: Condvar::new(),
                }))
            })
            .as_ref()
    }

    pub fn write_process_stdout(data: &str) -> Option<bool> {
        let shared = shared()?;
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Once an exit gave up on the terminal its pump can still be inside a last write, and a
        // terminal nobody reads gets nothing further (senpi#9545): the data is dropped.
        if state.failed || state.abandoned {
            return Some(false);
        }
        if state.flushing {
            state.queue.push_back(data.as_bytes().to_vec());
            return Some(false);
        }
        let bytes = data.as_bytes();
        let mut offset = 0;
        while offset < bytes.len() {
            match rustix::io::write(shared.file.as_fd(), &bytes[offset..]) {
                Ok(0) => break,
                Ok(written) => offset += written,
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN) => break,
                Err(_) => {
                    state.failed = true;
                    return Some(false);
                }
            }
        }
        if offset == bytes.len() {
            return Some(true);
        }
        state.queue.push_back(bytes[offset..].to_vec());
        state.backpressured = true;
        state.flushing = true;
        let shared = Arc::clone(shared);
        drop(state);
        thread::spawn(move || pump(shared));
        Some(false)
    }

    pub fn is_write_backpressured() -> bool {
        shared().is_some_and(|shared| {
            shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .backpressured
        })
    }

    pub fn wait_for_write_drain(timeout_ms: u64) -> bool {
        let Some(shared) = shared() else {
            return true;
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            // Abandoned output was dropped, not drained.
            if state.failed || state.abandoned {
                return false;
            }
            if !state.backpressured {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = shared
                .drained
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }

    /// After `stop()`: wait until every queued byte reached the terminal, or report that the
    /// terminal refused it / nobody read it within `timeout_ms`.
    pub fn wait_for_last_write(timeout_ms: u64) -> bool {
        let Some(shared) = shared() else {
            return true;
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if state.failed || state.abandoned {
                return false;
            }
            if !state.flushing && state.queue.is_empty() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                state.abandoned = true;
                state.queue.clear();
                state.flushing = false;
                state.backpressured = false;
                shared.drained.notify_all();
                return false;
            }
            let (next, _) = shared
                .drained
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }
}

#[cfg(unix)]
pub use imp::{
    is_write_backpressured, wait_for_last_write, wait_for_write_drain, write_process_stdout,
};

#[cfg(not(unix))]
mod imp {
    pub fn write_process_stdout(_data: &str) -> Option<bool> {
        None
    }

    pub fn is_write_backpressured() -> bool {
        false
    }

    pub fn wait_for_write_drain(_timeout_ms: u64) -> bool {
        true
    }

    pub fn wait_for_last_write(_timeout_ms: u64) -> bool {
        true
    }
}

#[cfg(not(unix))]
pub use imp::{
    is_write_backpressured, wait_for_last_write, wait_for_write_drain, write_process_stdout,
};
