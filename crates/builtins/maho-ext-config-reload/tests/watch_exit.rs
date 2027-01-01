use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, NativeEventCallback};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

/// A watcher that counts its own close.
struct Tracked(Arc<AtomicUsize>);

impl Drop for Tracked {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn source(closes: Arc<AtomicUsize>) -> FsWatchEventSource {
    FsWatchEventSource::with_platform_factory(
        "linux",
        Arc::new(move |_, _, _callback: NativeEventCallback| {
            Ok(Box::new(Tracked(Arc::clone(&closes))))
        }),
    )
}

/// senpi deb548609 (senpi#9646): a watch unsubscribed before the process exits is closed, while one
/// unsubscribed once the process is certain to exit is left to the exit itself, so the exit does not
/// wait for the OS watcher to answer.
#[test]
fn a_watch_unsubscribed_at_process_exit_is_left_open() {
    let closes = Arc::new(AtomicUsize::new(0));
    let source = source(Arc::clone(&closes));
    let root = tempfile::tempdir().unwrap();

    let subscription = source
        .subscribe(
            root.path().into(),
            false,
            Arc::new(|_, _| {}),
            Arc::new(|error| panic!("{error}")),
        )
        .unwrap();
    subscription.ready().unwrap();
    drop(subscription);
    assert_eq!(closes.load(Ordering::SeqCst), 1, "closed before the exit");

    maho_core::fs_watch_exit::leave_watches_to_process_exit();
    let watched = source
        .subscribe(
            root.path().into(),
            false,
            Arc::new(|_, _| {}),
            Arc::new(|error| panic!("{error}")),
        )
        .unwrap();
    watched.ready().unwrap();
    drop(watched);
    assert_eq!(
        closes.load(Ordering::SeqCst),
        1,
        "a watch unsubscribed at process exit was closed"
    );
}
