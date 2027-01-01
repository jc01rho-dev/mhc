use portable_pty::ChildKiller;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the output of a closed console may stand still before its programs are ended.
const CLOSED_CONSOLE_GRACE: Duration = Duration::from_secs(1);
/// How long output may keep arriving after the console closed before its programs are ended anyway.
const CLOSED_CONSOLE_LONGEST: Duration = Duration::from_secs(1);

type OnChunk = Box<dyn FnMut(&[u8]) + Send + 'static>;

pub(crate) struct ReaderThread {
    thread: JoinHandle<()>,
    chunks: Arc<AtomicUsize>,
    on_chunk: Arc<Mutex<Option<OnChunk>>>,
    /// Disconnects when the thread ends.
    ended: Receiver<()>,
}

pub(crate) fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    on_chunk: impl FnMut(&[u8]) + Send + 'static,
) -> ReaderThread {
    let (running, ended) = mpsc::channel();
    let chunks = Arc::new(AtomicUsize::new(0));
    let callback: OnChunk = Box::new(on_chunk);
    let on_chunk: Arc<Mutex<Option<OnChunk>>> = Arc::new(Mutex::new(Some(callback)));
    let thread_chunks = Arc::clone(&chunks);
    let thread_on_chunk = Arc::clone(&on_chunk);
    let thread = std::thread::spawn(move || {
        let _running: mpsc::Sender<()> = running;
        let deliver = |chunk: &[u8]| {
            let mut callback = thread_on_chunk.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(on_chunk) = callback.as_mut() {
                on_chunk(chunk);
            }
        };
        let mut buffer = [0_u8; 8192];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0 {
                break;
            }
            deliver(&buffer[..count]);
            thread_chunks.fetch_add(1, Ordering::SeqCst);
        }
        // The fork's ConPtyFilter flushes its held escape tail on the closing empty chunk.
        deliver(&[]);
    });
    ReaderThread {
        thread,
        chunks,
        on_chunk,
        ended,
    }
}

impl ReaderThread {
    /// Waits until all output is delivered. The console must be closed already.
    ///
    /// A program that ignores the close keeps the console host, and with it the output, open for as long as it runs
    /// (senpi#9956). Once the output has stood still for the grace, or kept arriving for the longest wait, `programs`
    /// are ended. A thread that even then sees no end is left behind, so the session still reports its exit, and no
    /// chunk is delivered after this returns.
    pub(crate) fn finish(self, programs: &mut dyn ChildKiller) {
        self.finish_with(programs, CLOSED_CONSOLE_GRACE, CLOSED_CONSOLE_LONGEST);
    }

    fn finish_with(self, programs: &mut dyn ChildKiller, grace: Duration, longest: Duration) {
        let started = Instant::now();
        let mut seen = self.chunks.load(Ordering::SeqCst);
        let mut killed_at = None;
        let mut thread_ended = false;
        loop {
            let wait = match killed_at {
                Some(at) => match grace.checked_sub(at.elapsed()) {
                    Some(remaining) => remaining,
                    None => break,
                },
                None => {
                    let left = longest.checked_sub(started.elapsed()).unwrap_or(Duration::ZERO);
                    grace.min(left)
                }
            };
            match self.ended.recv_timeout(wait) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                    thread_ended = true;
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if killed_at.is_some() {
                break;
            }
            let now = self.chunks.load(Ordering::SeqCst);
            let flowing = now != seen && started.elapsed() < longest;
            seen = now;
            if flowing {
                continue;
            }
            let _ = programs.kill();
            killed_at = Some(Instant::now());
        }
        // Release the callback before returning so a thread left behind cannot deliver a late chunk.
        let _ = self
            .on_chunk
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if thread_ended {
            let _ = self.thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Records every `kill`, and may release a blocked reader when the first one arrives.
    #[derive(Debug)]
    struct KillRecorder {
        kills: Arc<AtomicUsize>,
        on_kill: Option<Sender<()>>,
    }

    impl ChildKiller for KillRecorder {
        fn kill(&mut self) -> io::Result<()> {
            self.kills.fetch_add(1, Ordering::SeqCst);
            if let Some(sender) = self.on_kill.take() {
                let _ = sender.send(());
            }
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(Self {
                kills: Arc::clone(&self.kills),
                on_kill: None,
            })
        }
    }

    struct FiniteReader {
        chunks: VecDeque<Vec<u8>>,
    }

    impl Read for FiniteReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.chunks.pop_front() {
                Some(chunk) => {
                    let count = chunk.len().min(buffer.len());
                    buffer[..count].copy_from_slice(&chunk[..count]);
                    if count < chunk.len() {
                        self.chunks.push_front(chunk[count..].to_vec());
                    }
                    Ok(count)
                }
                None => Ok(0),
            }
        }
    }

    /// Yields its first chunk, then blocks in the next read until released and reports EOF.
    struct BlockingReader {
        first: Option<Vec<u8>>,
        release: Receiver<()>,
        finished: Option<Sender<()>>,
    }

    impl Read for BlockingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if let Some(chunk) = self.first.take() {
                buffer[..chunk.len()].copy_from_slice(&chunk);
                return Ok(chunk.len());
            }
            match self.release.recv_timeout(Duration::from_secs(10)) {
                Ok(()) => Ok(0),
                Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "release timed out")),
            }
        }
    }

    impl Drop for BlockingReader {
        fn drop(&mut self) {
            if let Some(sender) = self.finished.take() {
                let _ = sender.send(());
            }
        }
    }

    /// Produces a byte on every read until stopped.
    struct EndlessReader {
        running: Arc<AtomicBool>,
    }

    impl Read for EndlessReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if !self.running.load(Ordering::SeqCst) {
                return Ok(0);
            }
            buffer[0] = b'x';
            std::thread::yield_now();
            Ok(1)
        }
    }

    struct DropSignal(Option<Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    #[test]
    fn finish_joins_a_reader_that_reaches_eof() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&output);
        let reader = spawn_reader(
            Box::new(FiniteReader {
                chunks: VecDeque::from([b"hello".to_vec()]),
            }),
            move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
        );
        let kills = Arc::new(AtomicUsize::new(0));
        let mut killer = KillRecorder {
            kills: Arc::clone(&kills),
            on_kill: None,
        };
        let started = Instant::now();
        reader.finish_with(&mut killer, Duration::from_secs(5), Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(output.lock().unwrap().as_slice(), b"hello".as_slice());
        assert_eq!(kills.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn finish_ends_programs_when_the_output_stands_still() {
        let (release_tx, release_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&output);
        let reader = spawn_reader(
            Box::new(BlockingReader {
                first: Some(b"late".to_vec()),
                release: release_rx,
                finished: None,
            }),
            move |chunk| seen.lock().unwrap().extend_from_slice(chunk),
        );
        let kills = Arc::new(AtomicUsize::new(0));
        let mut killer = KillRecorder {
            kills: Arc::clone(&kills),
            on_kill: Some(release_tx),
        };
        let started = Instant::now();
        reader.finish_with(&mut killer, Duration::from_millis(100), Duration::from_secs(5));
        let elapsed = started.elapsed();
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        assert!(elapsed >= Duration::from_millis(100), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        assert_eq!(output.lock().unwrap().as_slice(), b"late".as_slice());
    }

    #[test]
    fn finish_ends_programs_when_the_output_never_stops() {
        let running = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let reader = spawn_reader(
            Box::new(EndlessReader {
                running: Arc::clone(&running),
            }),
            move |_chunk| {
                seen.fetch_add(1, Ordering::SeqCst);
            },
        );
        let kills = Arc::new(AtomicUsize::new(0));
        let mut killer = KillRecorder {
            kills: Arc::clone(&kills),
            on_kill: None,
        };
        let started = Instant::now();
        reader.finish_with(&mut killer, Duration::from_millis(50), Duration::from_millis(100));
        let elapsed = started.elapsed();
        running.store(false, Ordering::SeqCst);
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        assert!(elapsed >= Duration::from_millis(100), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        assert!(calls.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn finish_drops_the_callback_before_returning_to_a_thread_left_behind() {
        let (release_tx, release_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let (dropped_tx, dropped_rx) = mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let guard = DropSignal(Some(dropped_tx));
        let reader = spawn_reader(
            Box::new(BlockingReader {
                first: None,
                release: release_rx,
                finished: Some(finished_tx),
            }),
            move |_chunk| {
                let _ = &guard;
                seen.fetch_add(1, Ordering::SeqCst);
            },
        );
        let kills = Arc::new(AtomicUsize::new(0));
        let mut killer = KillRecorder {
            kills: Arc::clone(&kills),
            on_kill: None,
        };
        reader.finish_with(&mut killer, Duration::from_millis(50), Duration::from_millis(50));
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        dropped_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the callback was still held when finish returned");

        release_tx.send(()).unwrap();
        finished_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the reader thread did not end");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
