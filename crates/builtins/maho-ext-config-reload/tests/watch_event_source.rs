use maho_ext_config_reload::watch_event_source::subscribe;
use std::{
    path::PathBuf,
    sync::{Arc, mpsc},
    time::Duration,
};
#[test]
fn direct_platform_creates_and_disposes_on_calling_thread() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, NativeEventCallback};
    use std::sync::Mutex;
    struct Handle(mpsc::Sender<std::thread::ThreadId>);
    impl Drop for Handle {
        fn drop(&mut self) {
            assert!(self.0.send(std::thread::current().id()).is_ok());
        }
    }
    let caller = std::thread::current().id();
    let callback: Arc<Mutex<Option<NativeEventCallback>>> = Arc::default();
    let registered = Arc::clone(&callback);
    let (disposed, teardown) = mpsc::channel();
    let source = FsWatchEventSource::with_platform_factory(
        "win32",
        Arc::new(move |_, recursive, listener| {
            assert_eq!(std::thread::current().id(), caller);
            assert!(!recursive);
            *registered.lock().unwrap() = Some(listener);
            Ok(Box::new(Handle(disposed.clone())))
        }),
    );
    let (delivered, events) = mpsc::channel();
    let mut subscription = source
        .subscribe(
            "/fixture".into(),
            false,
            Arc::new(move |_, filename| {
                delivered.send(filename).unwrap();
            }),
            Arc::new(|error| panic!("{error}")),
        )
        .unwrap();
    subscription.ready().unwrap();
    {
        let mut callback = callback.lock().expect("callback mutex");
        callback.as_mut().expect("registered callback")(Ok(notify::Event::new(
            notify::EventKind::Any,
        )));
    }
    assert_eq!(events.try_recv().unwrap(), None);
    subscription.close().unwrap();
    assert_eq!(teardown.try_recv().unwrap(), caller);
    {
        let mut callback = callback.lock().expect("callback mutex");
        callback.as_mut().expect("registered callback")(Ok(notify::Event::new(
            notify::EventKind::Any,
        )));
    }
    assert!(events.try_recv().is_err());
    subscription.close().unwrap();
}

#[test]
fn worker_dispatch_crash_rebuilds_surviving_watchers() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, NativeEventCallback};
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    // Given
    let root = tempfile::tempdir().unwrap();
    let callbacks: Arc<Mutex<Vec<NativeEventCallback>>> = Arc::default();
    let listeners = Arc::clone(&callbacks);
    let (rebuilt, replacements) = mpsc::channel();
    let source = FsWatchEventSource::with_platform_factory(
        "linux",
        Arc::new(move |_, _, callback| {
            listeners.lock().unwrap().push(callback);
            rebuilt.send(()).unwrap();
            Ok(Box::new(()))
        }),
    );
    let fail = Arc::new(AtomicBool::new(true));
    let (delivered, received) = mpsc::channel();
    let mut subscription = source
        .subscribe(
            root.path().into(),
            false,
            Arc::new(move |_, _| {
                assert!(
                    !fail.swap(false, Ordering::SeqCst),
                    "fixture dispatch crash"
                );
                delivered.send(()).unwrap();
            }),
            Arc::new(|_| {}),
        )
        .unwrap();
    subscription.ready().unwrap();
    replacements.recv_timeout(Duration::from_secs(5)).unwrap();
    // When
    callbacks.lock().unwrap()[0](Ok(notify::Event::new(notify::EventKind::Any)));
    replacements.recv_timeout(Duration::from_secs(5)).unwrap();
    callbacks.lock().unwrap()[1](Ok(notify::Event::new(notify::EventKind::Any)));
    // Then
    received.recv_timeout(Duration::from_secs(5)).unwrap();
    subscription.close().unwrap();
}

#[tokio::test]
async fn repeated_subscription_close_waits_for_original_join() {
    // Given
    let root = tempfile::tempdir().unwrap();
    let source = maho_ext_config_reload::watch_event_source::FsWatchEventSource::default();
    let mut subscription = source
        .subscribe(
            root.path().into(),
            false,
            Arc::new(|_, _| {}),
            Arc::new(|error| panic!("{error}")),
        )
        .unwrap();
    subscription.ready().unwrap();
    let first = subscription.close_async();
    // When
    tokio::time::timeout(Duration::from_secs(5), subscription.close_async())
        .await
        .unwrap()
        .unwrap();
    // Then
    use futures::FutureExt;
    assert_eq!(first.now_or_never(), Some(Ok(())));
}

#[tokio::test]
async fn async_close_cancels_synchronously_then_joins_worker() {
    let root = tempfile::tempdir().unwrap();
    let source = maho_ext_config_reload::watch_event_source::FsWatchEventSource::default();
    let mut subscription = source
        .subscribe(
            root.path().into(),
            false,
            Arc::new(|_, _| {}),
            Arc::new(|error| panic!("{error}")),
        )
        .unwrap();
    subscription.ready().unwrap();
    let closing = subscription.close_async();
    subscription.close().unwrap();
    closing.await.unwrap();
    subscription.close_async().await.unwrap();
}
#[test]
fn isolated_sources_keep_other_registry_alive_after_close() {
    use maho_ext_config_reload::watch_event_source::FsWatchEventSource;
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let source = FsWatchEventSource::default();
    let independent = FsWatchEventSource::default();
    let (sender, receiver) = mpsc::channel();
    let mut one = source
        .subscribe(
            first.path().into(),
            false,
            Arc::new(|_, _| {}),
            Arc::new(|error| panic!("{error}")),
        )
        .unwrap();
    let mut two = independent
        .subscribe(
            second.path().into(),
            false,
            Arc::new(move |_, filename| {
                if filename == Some("settings.json".into()) {
                    sender.send(()).unwrap();
                }
            }),
            Arc::new(|error| panic!("{error}")),
        )
        .unwrap();
    one.ready().unwrap();
    two.ready().unwrap();
    one.close().unwrap();
    std::fs::write(second.path().join("settings.json"), "{}").unwrap();
    receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    two.close().unwrap();
}
#[test]
fn native_watch_delivers_creation_and_joins_teardown() {
    let root = tempfile::tempdir().unwrap();
    let (sender, receiver) = mpsc::channel();
    let error_sender = sender.clone();
    let mut subscription = subscribe(
        root.path().into(),
        false,
        Arc::new(move |_, filename| {
            if filename == Some(PathBuf::from("settings.json")) {
                sender.send(Ok(())).unwrap();
            }
        }),
        Arc::new(move |error| {
            error_sender.send(Err(error)).unwrap();
        }),
    )
    .unwrap();
    subscription.ready().unwrap();
    std::fs::write(root.path().join("settings.json"), "{}").unwrap();
    receiver
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    subscription.close().unwrap();
    subscription.close().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn native_watch_delivers_creation_through_symlinked_directory() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    let linked = root.path().join("linked");
    std::fs::create_dir(&real).unwrap();
    symlink(&real, &linked).unwrap();
    let (sender, receiver) = mpsc::channel();
    let error_sender = sender.clone();
    let mut subscription = subscribe(
        linked,
        false,
        Arc::new(move |_, filename| {
            if filename == Some(PathBuf::from("settings.json")) {
                sender.send(Ok(())).unwrap();
            }
        }),
        Arc::new(move |error| {
            error_sender.send(Err(error)).unwrap();
        }),
    )
    .unwrap();
    subscription.ready().unwrap();
    std::fs::write(real.join("settings.json"), "{}").unwrap();
    receiver
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    subscription.close().unwrap();
}

// senpi#9524: a named-entry subscription on macOS stats those entries and never opens a directory watch.
#[test]
fn darwin_named_entries_are_stat_polled_without_a_directory_watch() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, WatchSubscribeOptions};
    let root = tempfile::tempdir().unwrap();
    let (factory_calls, calls) = mpsc::channel();
    let source = FsWatchEventSource::with_platform_factory(
        "darwin",
        Arc::new(move |_, _, _| {
            factory_calls.send(()).unwrap();
            Ok(Box::new(()))
        }),
    );
    let (events, received) = mpsc::channel();
    let mut subscription = source
        .subscribe_with_options(
            root.path().into(),
            WatchSubscribeOptions {
                recursive: false,
                entries: Some(vec![".omo".into(), "settings.json".into()]),
                ..Default::default()
            },
            Arc::new(move |_, filename| {
                events.send(filename).unwrap();
            }),
            Arc::new(|error| panic!("{error}")),
        )
        .unwrap();
    subscription.ready().unwrap();
    assert!(
        calls.try_recv().is_err(),
        "named entries must not open a directory watch"
    );
    std::fs::write(root.path().join("unrelated.txt"), "1").unwrap();
    std::fs::create_dir(root.path().join(".omo")).unwrap();
    assert_eq!(
        received.recv_timeout(Duration::from_secs(5)).unwrap(),
        Some(PathBuf::from(".omo"))
    );
    assert!(
        calls.try_recv().is_err(),
        "named entries must not open a directory watch"
    );
    subscription.close().unwrap();
}

#[tokio::test]
async fn direct_subscription_falls_back_to_stat_when_the_watch_limit_is_reached() {
    use maho_ext_config_reload::watch_event_source::{
        FsWatchEventSource, NativeEventCallback, WatchSubscribeOptions,
    };
    use std::sync::Mutex;
    struct Handle {
        dropped: tokio::sync::mpsc::UnboundedSender<()>,
    }
    impl Drop for Handle {
        fn drop(&mut self) {
            let _ = self.dropped.send(());
        }
    }
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("sub");
    std::fs::create_dir(&nested).unwrap();
    let file = nested.join("settings.json");
    std::fs::write(&file, "one").unwrap();
    let callbacks: Arc<Mutex<Option<NativeEventCallback>>> = Arc::default();
    let registered = Arc::clone(&callbacks);
    let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
    let source = FsWatchEventSource::with_platform_factory(
        "win32",
        Arc::new(move |_, _, listener| {
            *registered.lock().unwrap() = Some(listener);
            Ok(Box::new(Handle {
                dropped: dropped_tx.clone(),
            }))
        }),
    );
    let (errors_tx, mut errors_rx) = tokio::sync::mpsc::unbounded_channel();
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = source
        .subscribe_with_options(
            root.path().into(),
            WatchSubscribeOptions {
                recursive: true,
                entries: None,
                catch_up: false,
                stat_fallback: true,
            },
            Arc::new(move |kind, path| {
                let _ = events_tx.send((kind.to_owned(), path));
            }),
            Arc::new(move |error| {
                let _ = errors_tx.send(error);
            }),
        )
        .unwrap();
    subscription.ready().unwrap();
    {
        let mut callbacks = callbacks.lock().unwrap();
        let listener = callbacks.as_mut().expect("direct callback registered");
        listener(Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch)));
    }
    let error = errors_rx
        .try_recv()
        .expect("the watch limit error is reported");
    assert_eq!(error.code.as_deref(), Some("ENOSPC"));
    assert_eq!(
        events_rx
            .try_recv()
            .expect("the fallback starts with a full rescan"),
        ("change".to_owned(), None)
    );
    tokio::time::timeout(Duration::from_secs(5), dropped_rx.recv())
        .await
        .expect("the native watch is closed when the poller takes over")
        .expect("the native watch reports its drop");
    std::fs::write(&file, "two").unwrap();
    let event = tokio::time::timeout(Duration::from_secs(10), events_rx.recv())
        .await
        .expect("the stat fallback reports the edit")
        .expect("the poller keeps its listener");
    assert_eq!(event.1, Some(PathBuf::from("sub/settings.json")));
    subscription.close().unwrap();
}

#[test]
fn direct_subscription_returns_an_error_when_the_watch_cannot_be_created() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, WatchSubscribeOptions};
    let root = tempfile::tempdir().unwrap();
    let source = FsWatchEventSource::with_platform_factory(
        "win32",
        Arc::new(|_, _, _| Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch))),
    );
    let errors = Arc::new(std::sync::Mutex::new(Vec::new()));
    let collected = Arc::clone(&errors);
    let result = source.subscribe_with_options(
        root.path().into(),
        WatchSubscribeOptions {
            recursive: false,
            entries: None,
            catch_up: false,
            stat_fallback: false,
        },
        Arc::new(|_, _| {}),
        Arc::new(move |error| collected.lock().unwrap().push(error)),
    );
    assert!(
        result.is_err(),
        "a failed watch with no fallback is an error"
    );
    assert_eq!(errors.lock().unwrap()[0].code.as_deref(), Some("ENOSPC"));
}
