use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use notify::{Event, RecursiveMode, Watcher};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

pub type WatchEventListener = Arc<dyn Fn(&str, Option<PathBuf>) + Send + Sync>;
pub type WatchErrorListener = Arc<dyn Fn(String, PathBuf) + Send + Sync>;
pub type NativeEventCallback = Box<dyn FnMut(notify::Result<Event>) + Send>;
pub type WatcherFactory = Arc<
    dyn Fn(&std::path::Path, bool, NativeEventCallback) -> notify::Result<Box<dyn Send>>
        + Send
        + Sync,
>;
#[derive(Clone, Debug, Default)]
pub struct WatchSubscribeOptions {
    pub recursive: bool,
    /// The only direct children to report, links followed; the source may skip every other event.
    pub entries: Option<Vec<PathBuf>>,
}
/// Platforms whose directory watches are offloaded to a worker thread; FSEvents has no
/// non-recursive mode, so a target naming its entries is stat-polled there instead (senpi#9524).
const ENTRY_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1000);
#[derive(Clone)]
struct Subscription {
    path: PathBuf,
    canonical_path: PathBuf,
    recursive: bool,
    active: Arc<AtomicBool>,
    listener: WatchEventListener,
    on_error: WatchErrorListener,
}
enum Command {
    Watch(u64, Subscription),
    Unwatch(u64),
    Event(u64, notify::Result<Event>),
    Barrier(mpsc::Sender<()>),
    Shutdown,
}
struct Worker {
    sender: mpsc::Sender<Command>,
    join: thread::JoinHandle<()>,
}
struct Registry {
    worker: Option<Worker>,
    count: usize,
    next_id: u64,
    factory: WatcherFactory,
    offloaded: bool,
    darwin: bool,
    poll_interval: std::time::Duration,
}
#[cfg(not(target_os = "linux"))]
fn legacy_watcher_factory() -> WatcherFactory {
    Arc::new(|path, recursive, callback| {
        let mut watcher = notify::recommended_watcher(callback)?;
        watcher.watch(
            path,
            if recursive {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            },
        )?;
        Ok(Box::new(watcher))
    })
}

#[cfg(target_os = "linux")]
fn default_watcher_factory() -> WatcherFactory {
    // PERF-DIVERGENCE: Exclude IN_OPEN on Linux via notify 9's EventKindMask so directory
    // reads in watched ancestor directories do not wake the config watcher thread.
    Arc::new(|path, recursive, callback| {
        let config = notify::Config::default()
            .with_event_kinds(notify::EventKindMask::CORE | notify::EventKindMask::ACCESS_CLOSE);
        let mut watcher = notify::RecommendedWatcher::new(callback, config)?;
        watcher.watch(
            path,
            if recursive {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            },
        )?;
        Ok(Box::new(watcher))
    })
}

#[cfg(not(target_os = "linux"))]
fn default_watcher_factory() -> WatcherFactory {
    legacy_watcher_factory()
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            worker: None,
            count: 0,
            next_id: 0,
            offloaded: cfg!(any(target_os = "linux", target_os = "macos")),
            darwin: cfg!(target_os = "macos"),
            poll_interval: ENTRY_POLL_INTERVAL,
            factory: default_watcher_factory(),
        }
    }
}
static REGISTRY: OnceLock<Arc<Mutex<Registry>>> = OnceLock::new();
#[derive(Clone, Default)]
pub struct FsWatchEventSource {
    registry: Arc<Mutex<Registry>>,
}
impl FsWatchEventSource {
    pub fn with_platform_factory(platform: &str, factory: WatcherFactory) -> Self {
        Self {
            registry: Arc::new(Mutex::new(Registry {
                factory,
                offloaded: matches!(platform, "linux" | "darwin"),
                darwin: platform == "darwin",
                ..Default::default()
            })),
        }
    }
    pub fn with_factory(factory: WatcherFactory) -> Self {
        Self {
            registry: Arc::new(Mutex::new(Registry {
                factory,
                // An injected factory stands in for the directory watch itself, even for a
                // target naming its entries; platform-specific polling is tested through
                // `with_platform_factory`.
                darwin: false,
                ..Default::default()
            })),
        }
    }
    pub fn shared() -> Self {
        Self {
            registry: Arc::clone(REGISTRY.get_or_init(|| Arc::new(Mutex::default()))),
        }
    }
    pub fn subscribe(
        &self,
        path: PathBuf,
        recursive: bool,
        listener: WatchEventListener,
        on_error: WatchErrorListener,
    ) -> Result<WatchSubscription, String> {
        self.subscribe_with_options(
            path,
            WatchSubscribeOptions {
                recursive,
                entries: None,
            },
            listener,
            on_error,
        )
    }
    /// Whether a subscription that names its entries stats them instead of watching the directory.
    pub(crate) fn polls_entries(&self) -> bool {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .darwin
    }
    pub fn subscribe_with_options(
        &self,
        path: PathBuf,
        options: WatchSubscribeOptions,
        listener: WatchEventListener,
        on_error: WatchErrorListener,
    ) -> Result<WatchSubscription, String> {
        subscribe_in(
            Arc::clone(&self.registry),
            path,
            options.recursive,
            options.entries,
            listener,
            on_error,
        )
    }
}
pub struct WatchSubscription {
    id: u64,
    active: Arc<AtomicBool>,
    closed: bool,
    registry: Arc<Mutex<Registry>>,
    close_completion: Option<Shared<BoxFuture<'static, Result<(), String>>>>,
    direct: Option<Box<dyn Send>>,
}
impl WatchSubscription {
    pub fn ready(&self) -> Result<(), String> {
        if self.direct.is_some() {
            return Ok(());
        }
        let (sender, receiver) = mpsc::channel();
        let registry = self.registry.lock().map_err(|error| error.to_string())?;
        if let Some(worker) = &registry.worker {
            worker
                .sender
                .send(Command::Barrier(sender))
                .map_err(|error| error.to_string())?;
        }
        drop(registry);
        receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|error| error.to_string())
    }
    pub fn close(&mut self) -> Result<(), String> {
        if let Some(worker) = self.cancel()? {
            worker
                .join
                .join()
                .map_err(|_| "Config watcher teardown failed".to_owned())?;
        }
        Ok(())
    }
    pub fn close_async(
        &mut self,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static + use<> {
        if let Some(completion) = &self.close_completion {
            return completion.clone();
        }
        let worker = self.cancel();
        let completion = async move {
            if let Some(worker) = worker? {
                // A plain detached thread does the join so a blocked worker can never hold up runtime
                // shutdown (spawn_blocking tasks are awaited on drop); senpi#3711 unref()s the worker.
                let (done, finished) = tokio::sync::oneshot::channel();
                thread::Builder::new()
                    .name("config-watch-join".into())
                    .spawn(move || {
                        let _ = done.send(
                            worker
                                .join
                                .join()
                                .map_err(|_| "Config watcher teardown failed".to_owned()),
                        );
                    })
                    .map_err(|error| error.to_string())?;
                finished.await.map_err(|error| error.to_string())??;
            }
            Ok(())
        }
        .boxed()
        .shared();
        self.close_completion = Some(completion.clone());
        completion
    }
    fn cancel(&mut self) -> Result<Option<Worker>, String> {
        if self.closed {
            return Ok(None);
        }
        self.closed = true;
        self.active.store(false, Ordering::SeqCst);
        if self.direct.take().is_some() {
            return Ok(None);
        }
        let worker = {
            let mut registry = self.registry.lock().map_err(|error| error.to_string())?;
            if let Some(worker) = &registry.worker {
                worker
                    .sender
                    .send(Command::Unwatch(self.id))
                    .map_err(|error| error.to_string())?;
            }
            registry.count -= 1;
            if registry.count == 0 {
                registry.worker.take()
            } else {
                None
            }
        };
        if let Some(worker) = &worker {
            worker
                .sender
                .send(Command::Shutdown)
                .map_err(|error| error.to_string())?;
        }
        Ok(worker)
    }
}
impl Drop for WatchSubscription {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            maho_ext_api::diagnostic(&error.to_string());
        }
    }
}
pub fn subscribe(
    path: PathBuf,
    recursive: bool,
    listener: WatchEventListener,
    on_error: WatchErrorListener,
) -> Result<WatchSubscription, String> {
    FsWatchEventSource::shared().subscribe(path, recursive, listener, on_error)
}
fn subscribe_in(
    owner: Arc<Mutex<Registry>>,
    path: PathBuf,
    recursive: bool,
    entries: Option<Vec<PathBuf>>,
    listener: WatchEventListener,
    on_error: WatchErrorListener,
) -> Result<WatchSubscription, String> {
    let mut registry = owner.lock().map_err(|error| error.to_string())?;
    // A recursive subscription needs what lies below the entries, and no entries name nothing to stat.
    if registry.darwin
        && !recursive
        && let Some(entries) = entries.filter(|entries| !entries.is_empty())
    {
        let interval = registry.poll_interval;
        drop(registry);
        return Ok(poll_entries_subscription(
            owner, path, entries, listener, on_error, interval,
        ));
    }
    if !registry.offloaded {
        let factory = Arc::clone(&registry.factory);
        drop(registry);
        let active = Arc::new(AtomicBool::new(true));
        let subscription = Subscription {
            canonical_path: std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone()),
            path: path.clone(),
            recursive,
            active: Arc::clone(&active),
            listener,
            on_error,
        };
        let watcher = factory(
            &path,
            recursive,
            Box::new(move |event| {
                if !subscription.active.load(Ordering::SeqCst) {
                    return;
                }
                match event {
                    Err(error) => {
                        (subscription.on_error)(error.to_string(), subscription.path.clone())
                    }
                    Ok(event) => {
                        if event.need_rescan() {
                            (subscription.listener)("change", None);
                            return;
                        }
                        let event_type = if matches!(
                            event.kind,
                            notify::EventKind::Create(_)
                                | notify::EventKind::Remove(_)
                                | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                        ) {
                            "rename"
                        } else {
                            "change"
                        };
                        if event.paths.is_empty() {
                            (subscription.listener)(event_type, None);
                        }
                        for path in event.paths {
                            if let Some(relative) = path
                                .strip_prefix(&subscription.path)
                                .or_else(|_| path.strip_prefix(&subscription.canonical_path))
                                .ok()
                                && (subscription.recursive || relative.components().count() <= 1)
                            {
                                (subscription.listener)(event_type, Some(relative.into()));
                            }
                        }
                    }
                }
            }),
        )
        .map_err(|error| error.to_string())?;
        return Ok(WatchSubscription {
            id: 0,
            active,
            closed: false,
            registry: owner,
            close_completion: None,
            direct: Some(watcher),
        });
    }
    if registry.worker.is_none() {
        let (sender, receiver) = mpsc::channel();
        let event_sender = sender.clone();
        let factory = Arc::clone(&registry.factory);
        let join = thread::Builder::new()
            .name("config-watch".into())
            .spawn(move || run_worker_with_factory(receiver, event_sender, factory))
            .map_err(|error| error.to_string())?;
        registry.worker = Some(Worker { sender, join });
    }
    registry.next_id += 1;
    let id = registry.next_id;
    let active = Arc::new(AtomicBool::new(true));
    let canonical_path = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let subscription = Subscription {
        path,
        canonical_path,
        recursive,
        active: Arc::clone(&active),
        listener,
        on_error,
    };
    if let Some(worker) = &registry.worker {
        worker
            .sender
            .send(Command::Watch(id, subscription))
            .map_err(|error| error.to_string())?;
    }
    registry.count += 1;
    drop(registry);
    Ok(WatchSubscription {
        id,
        active,
        closed: false,
        registry: owner,
        close_completion: None,
        direct: None,
    })
}
/// Stats the named children instead of watching their directory. FSEvents has no
/// non-recursive mode: with `recursive: false` fseventsd still serves every write in the
/// tree below the watched directory, so a watch on a project root costs CPU for every write
/// once per session (senpi#9524).
struct EntryPoller {
    stop: Option<mpsc::Sender<()>>,
    join: Option<thread::JoinHandle<()>>,
}
impl Drop for EntryPoller {
    fn drop(&mut self) {
        // Dropping the sender disconnects the channel, so the waiting poller wakes at once.
        self.stop.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
#[derive(PartialEq, Eq)]
struct EntryFingerprint {
    inode: Option<u64>,
    length: u64,
    modified: Option<std::time::SystemTime>,
    changed: Option<(i64, i64)>,
}
fn fingerprint(path: &std::path::Path) -> Option<EntryFingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let (inode, changed) = {
        use std::os::unix::fs::MetadataExt;
        (
            Some(metadata.ino()),
            Some((metadata.ctime(), metadata.ctime_nsec())),
        )
    };
    #[cfg(not(unix))]
    let (inode, changed) = (None::<u64>, None::<(i64, i64)>);
    Some(EntryFingerprint {
        inode,
        length: metadata.len(),
        modified: metadata.modified().ok(),
        changed,
    })
}
fn poll_entries(
    targets: &[(PathBuf, PathBuf)],
    baseline: &mut [Option<EntryFingerprint>],
    listener: &WatchEventListener,
) {
    for ((entry, path), previous) in targets.iter().zip(baseline.iter_mut()) {
        let current = fingerprint(path);
        if current != *previous {
            *previous = current;
            listener("change", Some(entry.clone()));
        }
    }
}
fn poll_entries_subscription(
    owner: Arc<Mutex<Registry>>,
    directory: PathBuf,
    entries: Vec<PathBuf>,
    listener: WatchEventListener,
    on_error: WatchErrorListener,
    interval: std::time::Duration,
) -> WatchSubscription {
    let active = Arc::new(AtomicBool::new(true));
    let targets: Vec<(PathBuf, PathBuf)> = entries
        .iter()
        .map(|entry| (entry.clone(), directory.join(entry)))
        .collect();
    let mut baseline: Vec<Option<EntryFingerprint>> =
        targets.iter().map(|(_, path)| fingerprint(path)).collect();
    let (stop, stopped) = mpsc::channel::<()>();
    let thread_active = Arc::clone(&active);
    let join = match thread::Builder::new()
        .name("config-entry-poll".into())
        .spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(interval) {
                if !thread_active.load(Ordering::SeqCst) {
                    break;
                }
                poll_entries(&targets, &mut baseline, &listener);
            }
        }) {
        Ok(join) => Some(join),
        Err(error) => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                on_error(error.to_string(), directory)
            }));
            None
        }
    };
    WatchSubscription {
        id: 0,
        active,
        closed: false,
        registry: owner,
        close_completion: None,
        direct: Some(Box::new(EntryPoller {
            stop: Some(stop),
            join,
        })),
    }
}
#[cfg(test)]
fn run_worker(receiver: mpsc::Receiver<Command>, sender: mpsc::Sender<Command>) {
    run_worker_with_factory(receiver, sender, Registry::default().factory);
}
fn run_worker_with_factory(
    receiver: mpsc::Receiver<Command>,
    sender: mpsc::Sender<Command>,
    factory: WatcherFactory,
) {
    let mut subscriptions: BTreeMap<u64, (Subscription, Box<dyn Send>)> = BTreeMap::new();
    while let Ok(command) = receiver.recv() {
        let shutdown = matches!(command, Command::Shutdown);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match command {
            Command::Shutdown => {}
            Command::Barrier(sender) => {
                let _ = sender.send(());
            }
            Command::Unwatch(id) => {
                subscriptions.remove(&id);
            }
            Command::Watch(id, subscription) => {
                if !subscription.active.load(Ordering::SeqCst) {
                    return;
                }
                let sender = sender.clone();
                let watcher = factory(
                    &subscription.path,
                    subscription.recursive,
                    Box::new(move |event| {
                        let _ = sender.send(Command::Event(id, event));
                    }),
                );
                match watcher {
                    Ok(watcher) => {
                        if subscription.active.load(Ordering::SeqCst) {
                            subscriptions.insert(id, (subscription, watcher));
                        }
                    }
                    Err(error) => (subscription.on_error)(error.to_string(), subscription.path),
                }
            }
            Command::Event(id, event) => {
                if let Some((subscription, _)) = subscriptions.get(&id) {
                    if !subscription.active.load(Ordering::SeqCst) {
                        return;
                    }
                    match &event {
                        Err(error) => {
                            (subscription.on_error)(error.to_string(), subscription.path.clone())
                        }
                        Ok(event) => {
                            if event.need_rescan() {
                                (subscription.listener)("change", None);
                                return;
                            }
                            let event_type = if matches!(
                                event.kind,
                                notify::EventKind::Create(_)
                                    | notify::EventKind::Remove(_)
                                    | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                            ) {
                                "rename"
                            } else {
                                "change"
                            };
                            if event.paths.is_empty() {
                                (subscription.listener)(event_type, None);
                            }
                            for path in &event.paths {
                                if let Some(relative) = path
                                    .strip_prefix(&subscription.path)
                                    .or_else(|_| path.strip_prefix(&subscription.canonical_path))
                                    .ok()
                                    && (subscription.recursive
                                        || relative.components().count() <= 1)
                                {
                                    (subscription.listener)(event_type, Some(relative.into()));
                                }
                            }
                        }
                    }
                }
            }
        }));
        if shutdown {
            break;
        }
        if result.is_err() {
            let surviving: Vec<_> = subscriptions
                .iter()
                .map(|(id, (subscription, _))| (*id, subscription.clone()))
                .collect();
            subscriptions.clear();
            for (id, subscription) in surviving {
                if !subscription.active.load(Ordering::SeqCst) {
                    continue;
                }
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (subscription.on_error)(
                        "Config watcher worker crashed".into(),
                        subscription.path.clone(),
                    )
                }));
                let sender = sender.clone();
                match factory(
                    &subscription.path,
                    subscription.recursive,
                    Box::new(move |event| {
                        let _ = sender.send(Command::Event(id, event));
                    }),
                ) {
                    Ok(watcher) => {
                        subscriptions.insert(id, (subscription, watcher));
                    }
                    Err(error) => (subscription.on_error)(error.to_string(), subscription.path),
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pathless_events_request_a_full_rescan() {
        let root = tempfile::tempdir().unwrap();
        let (sender, receiver) = mpsc::channel();
        let event_sender = sender.clone();
        let worker = thread::spawn(move || run_worker(receiver, event_sender));
        let (events, received) = mpsc::channel();
        sender
            .send(Command::Watch(
                1,
                Subscription {
                    path: root.path().into(),
                    canonical_path: root.path().into(),
                    recursive: false,
                    active: Arc::new(AtomicBool::new(true)),
                    listener: Arc::new(move |kind, path| {
                        events.send((kind.to_owned(), path)).unwrap();
                    }),
                    on_error: Arc::new(|error, _| panic!("{error}")),
                },
            ))
            .unwrap();
        let (ready, barrier) = mpsc::channel();
        sender.send(Command::Barrier(ready)).unwrap();
        barrier
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        sender
            .send(Command::Event(1, Ok(Event::new(notify::EventKind::Any))))
            .unwrap();
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            ("change".into(), None)
        );
        sender.send(Command::Shutdown).unwrap();
        worker.join().unwrap();
    }
    #[cfg(not(windows))]
    fn polling_source(interval: std::time::Duration) -> FsWatchEventSource {
        FsWatchEventSource {
            registry: Arc::new(Mutex::new(Registry {
                darwin: true,
                poll_interval: interval,
                factory: Arc::new(|_, _, _| {
                    panic!("named entries must not open a directory watch")
                }),
                ..Default::default()
            })),
        }
    }
    // senpi#9524: on macOS a target naming its entries stats only those entries instead of
    // watching the whole directory, so a write to an unrelated child raises no event.
    // Windows holds the watched file open, so the inode-style replacement rename this checks is
    // not observable there.
    #[cfg(not(windows))]
    #[test]
    fn darwin_named_entries_are_polled_without_a_directory_watch() {
        let root = tempfile::tempdir().unwrap();
        let source = polling_source(std::time::Duration::from_millis(5));
        let (events, received) = mpsc::channel();
        let mut subscription = source
            .subscribe_with_options(
                root.path().into(),
                WatchSubscribeOptions {
                    recursive: false,
                    entries: Some(vec![".omo".into(), "settings.json".into()]),
                },
                Arc::new(move |kind, path| {
                    events.send((kind.to_owned(), path)).unwrap();
                }),
                Arc::new(|error, _| panic!("{error}")),
            )
            .unwrap();
        subscription.ready().unwrap();
        std::fs::write(root.path().join("unrelated.txt"), "1").unwrap();
        std::fs::create_dir(root.path().join(".omo")).unwrap();
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            ("change".to_owned(), Some(PathBuf::from(".omo")))
        );
        std::fs::write(root.path().join("settings.json"), "{}").unwrap();
        std::fs::write(root.path().join("unrelated.txt"), "2").unwrap();
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            ("change".to_owned(), Some(PathBuf::from("settings.json")))
        );
        // Replacing the entry changes its inode even when the bytes are the same.
        let staged = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(staged.path(), "{}").unwrap();
        std::fs::rename(staged.path(), root.path().join("settings.json")).unwrap();
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            ("change".to_owned(), Some(PathBuf::from("settings.json")))
        );
        std::fs::remove_file(root.path().join("settings.json")).unwrap();
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            ("change".to_owned(), Some(PathBuf::from("settings.json")))
        );
        subscription.close().unwrap();
        // The poller thread ended with the subscription's listener, so no sender remains.
        assert!(matches!(
            received.recv_timeout(std::time::Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }
    // Other platforms keep the directory watch even when the target names its entries.
    #[test]
    fn named_entries_still_watch_the_directory_off_macos() {
        let root = tempfile::tempdir().unwrap();
        let (opened, calls) = mpsc::channel();
        let source = FsWatchEventSource::with_platform_factory(
            "linux",
            Arc::new(move |_, _, _| {
                opened.send(()).unwrap();
                Ok(Box::new(()))
            }),
        );
        let mut subscription = source
            .subscribe_with_options(
                root.path().into(),
                WatchSubscribeOptions {
                    recursive: false,
                    entries: Some(vec![".omo".into()]),
                },
                Arc::new(|_, _| {}),
                Arc::new(|error, _| panic!("{error}")),
            )
            .unwrap();
        subscription.ready().unwrap();
        calls
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        subscription.close().unwrap();
    }
    // The Linux watcher asks the kernel for changes and for files closed after writing, so reading a file in a
    // watched directory does not wake it. The default mask of notify also asks for opens.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_watcher_does_not_wake_on_read_only_opens() {
        use std::sync::atomic::AtomicUsize;
        let root = tempfile::tempdir().unwrap();
        let probe = root.path().join("probe.txt");
        let sentinel = root.path().join("sentinel.json");
        std::fs::write(&probe, "x").unwrap();
        let probe_events = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&probe_events);
        let (done_tx, done_rx) = mpsc::channel();
        let watcher = default_watcher_factory()(
            root.path(),
            false,
            Box::new(move |result| {
                if let Ok(event) = result {
                    for path in &event.paths {
                        if path.file_name().is_some_and(|name| name == "sentinel.json") {
                            let _ = done_tx.send(());
                        } else if path.file_name().is_some_and(|name| name == "probe.txt") {
                            counted.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }),
        )
        .unwrap();
        for _ in 0..200 {
            let _file = std::fs::File::open(&probe).unwrap();
        }
        std::fs::write(&sentinel, "{}").unwrap();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the write of a watched file must still be reported");
        drop(watcher);
        assert_eq!(
            probe_events.load(Ordering::Relaxed),
            0,
            "read-only opens must not wake the watcher"
        );
    }
}
