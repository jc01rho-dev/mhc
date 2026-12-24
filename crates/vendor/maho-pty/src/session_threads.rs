use crate::signals::{kill_signal, send_signal, StopDoubt};
use portable_pty::ChildKiller;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(crate) fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    mut on_chunk: impl FnMut(&[u8]) + Send + 'static,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0 {
                break;
            }
            on_chunk(&buffer[..count]);
        }
        on_chunk(&[]);
    })
}

pub(crate) struct TimeoutGuard {
    state: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl TimeoutGuard {
    pub(crate) fn detach(mut self) {
        self.handle.take();
    }
}

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        *self.state.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.state.1.notify_one();
        let _ = handle.join();
    }
}

/// Hook run on session timeout with the child's pid and a closure that signals the process group
/// (`kill_group`). Callers that need to snapshot descendants before the root exits can do so,
/// invoke `kill_group()`, and then signal any escaped descendants (senpi#7863).
pub type TimeoutKillHook = Box<dyn FnOnce(Option<u32>, &mut dyn FnMut()) + Send>;

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_timeout(
    timeout: Duration,
    finished: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    stop_doubt: Arc<StopDoubt>,
    pid: Option<u32>,
    process_group: Option<i32>,
    mut killer: Box<dyn ChildKiller + Send + Sync>,
    on_timeout_kill: Option<TimeoutKillHook>,
) -> TimeoutGuard {
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let thread_state = Arc::clone(&state);
    let started = Instant::now();
    let handle = std::thread::spawn(move || {
        let (lock, wake) = &*thread_state;
        let mut released = lock.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if *released {
                return;
            }
            match timeout.checked_sub(started.elapsed()) {
                Some(left) if !left.is_zero() => {
                    let (guard, _) = wake
                        .wait_timeout(released, left)
                        .unwrap_or_else(PoisonError::into_inner);
                    released = guard;
                }
                _ => break,
            }
        }
        drop(released);
        if finished.load(Ordering::SeqCst) {
            return;
        }
        timed_out.store(true, Ordering::SeqCst);
        cancelled.store(true, Ordering::SeqCst);
        let mut kill_group = || {
            let _ = send_signal(process_group, kill_signal(), &mut *killer, &stop_doubt);
        };
        if let Some(hook) = on_timeout_kill {
            hook(pid, &mut kill_group);
        } else {
            kill_group();
        }
    });
    TimeoutGuard {
        state,
        handle: Some(handle),
    }
}
