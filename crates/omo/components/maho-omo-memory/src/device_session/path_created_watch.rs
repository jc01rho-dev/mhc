//! Port of `packages/omo-senpi/src/components/memory/device-session/path-created-watch.ts`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;

use notify::{RecursiveMode, Watcher};

fn nearest_existing(target: &Path) -> &Path {
    target
        .ancestors()
        .skip(1)
        .find(|p| p.is_dir())
        .unwrap_or(Path::new("."))
}

// Match a native watch handle: dropping the stop closure also releases the watch.
pub(crate) fn stop_on_drop(stop: impl FnOnce() + Send + 'static) -> Box<dyn FnOnce() + Send> {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Guard<F> {
        fn drop(&mut self) {
            if let Some(stop) = self.0.take() {
                stop();
            }
        }
    }
    let guard = Guard(Some(stop));
    Box::new(move || drop(guard))
}

/// Follow the nearest existing directory down to the target, without polling.
pub fn watch_path_created(
    target: &Path,
    on_created: impl Fn() + Send + Sync + 'static,
) -> Box<dyn FnOnce() + Send> {
    if target.exists() {
        return Box::new(|| {});
    }
    enum Signal {
        Check,
        Stop,
    }
    let (tx, rx) = mpsc::channel();
    let events = tx.clone();
    let Ok(mut watcher) =
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let _ = events.send(if event.is_ok() {
                Signal::Check
            } else {
                Signal::Stop
            });
        })
    else {
        return Box::new(|| {});
    };
    let target = target.to_owned();
    let stopped = Arc::new(AtomicBool::new(false));
    let closing = stopped.clone();
    // Keep watch/unwatch/drop off the backend's own event thread.
    let worker = thread::spawn(move || {
        let mut watching: Option<PathBuf> = None;
        while !closing.load(Ordering::Acquire) {
            if target.exists() {
                drop(watcher);
                if !closing.load(Ordering::Acquire) {
                    on_created();
                }
                return;
            }
            let dir = nearest_existing(&target);
            if watching.as_deref() != Some(dir) {
                if let Some(old) = watching.take() {
                    let _ = watcher.unwatch(&old);
                }
                if watcher.watch(dir, RecursiveMode::NonRecursive).is_err() {
                    // The chosen ancestor may have disappeared during registration.
                    if nearest_existing(&target) != dir || target.exists() {
                        continue;
                    }
                    return;
                }
                watching = Some(dir.to_owned());
                // A level (or the target) may have appeared while installing this watch.
                continue;
            }
            if !matches!(rx.recv(), Ok(Signal::Check)) {
                return;
            }
        }
    });
    stop_on_drop(move || {
        stopped.store(true, Ordering::Release);
        let _ = tx.send(Signal::Stop);
        if thread::current().id() != worker.thread().id() {
            let _ = worker.join();
        }
    })
}
