use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use notify::{Event, RecursiveMode, Watcher};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

pub type WatchEventListener = Arc<dyn Fn(&str, Option<PathBuf>) + Send + Sync>;
/// A watch failure reported to a subscriber's error listener. `code` carries the filesystem error
/// name (`ENOSPC`, `EMFILE`, `ENOENT`, ...) when the OS gave one, so a caller can tell a used-up
/// watch limit from an ordinary failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchError {
    pub message: String,
    pub path: PathBuf,
    pub code: Option<String>,
}
impl WatchError {
    pub fn new(message: impl Into<String>, path: PathBuf) -> Self {
        Self {
            message: message.into(),
            path,
            code: None,
        }
    }
    pub fn from_notify(error: &notify::Error, path: PathBuf) -> Self {
        let code = notify_error_code(error);
        let mut message = error.to_string();
        if let Some(code) = &code {
            message = format!("{code}: {message}");
        }
        Self {
            message,
            path,
            code,
        }
    }
    pub fn is_watch_limit(&self) -> bool {
        matches!(self.code.as_deref(), Some("ENOSPC" | "EMFILE"))
    }
}
impl std::fmt::Display for WatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
pub type WatchErrorListener = Arc<dyn Fn(WatchError) + Send + Sync>;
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
    /// Raise one name-less event once the watch is in place, so a change made since the caller read
    /// the directory is found. With `stat_fallback`, a directory that is gone is waited for instead
    /// of refused.
    pub catch_up: bool,
    /// Compare the directory by stat when the system has no watch left for it (ENOSPC, EMFILE).
    pub stat_fallback: bool,
}
/// Platforms whose directory watches are offloaded to a worker thread; FSEvents has no
/// non-recursive mode, so a target naming its entries is stat-polled there instead (senpi#9524).
const ENTRY_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1000);
#[derive(Clone)]
struct Subscription {
    path: PathBuf,
    canonical_path: PathBuf,
    recursive: bool,
    entries: Option<Vec<PathBuf>>,
    catch_up: bool,
    stat_fallback: bool,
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
                catch_up: false,
                stat_fallback: false,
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
            options,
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
        // senpi deb548609: a watch closed right before the process exits makes the exit wait for the
        // OS watcher to answer, so the exit itself ends the watch: the worker is left alone.
        if maho_core::fs_watch_exit::watches_end_with_process() {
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
    options: WatchSubscribeOptions,
    listener: WatchEventListener,
    on_error: WatchErrorListener,
) -> Result<WatchSubscription, String> {
    let WatchSubscribeOptions {
        recursive,
        entries,
        catch_up,
        stat_fallback,
    } = options;
    let mut registry = owner.lock().map_err(|error| error.to_string())?;
    // A recursive subscription needs what lies below the entries, and no entries name nothing to stat.
    if registry.darwin
        && !recursive
        && let Some(entries) = entries.as_ref().filter(|entries| !entries.is_empty())
    {
        let entries = entries.clone();
        let interval = registry.poll_interval;
        drop(registry);
        return poll_entries_subscription(
            owner, path, entries, catch_up, listener, on_error, interval,
        );
    }
    if !registry.offloaded {
        let factory = Arc::clone(&registry.factory);
        let interval = registry.poll_interval;
        drop(registry);
        let active = Arc::new(AtomicBool::new(true));
        let direct_state = Arc::new(Mutex::new(DirectWatchState {
            watcher: None,
            poller: None,
            closed: false,
            fallback: false,
        }));
        let subscription = Subscription {
            canonical_path: std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone()),
            path: path.clone(),
            recursive,
            entries: entries.clone(),
            catch_up,
            stat_fallback,
            active: Arc::clone(&active),
            listener,
            on_error,
        };
        let callback_subscription = subscription.clone();
        let callback_state = Arc::clone(&direct_state);
        let watcher = factory(
            &path,
            recursive,
            Box::new(move |event| {
                {
                    let state = callback_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if state.closed
                        || state.fallback
                        || !callback_subscription.active.load(Ordering::SeqCst)
                    {
                        return;
                    }
                }
                match event {
                    Err(error) => {
                        let failure =
                            WatchError::from_notify(&error, callback_subscription.path.clone());
                        (callback_subscription.on_error)(failure.clone());
                        let missing = callback_subscription.catch_up
                            && (failure.code.as_deref() == Some("ENOENT")
                                || failure.code.is_none() && !callback_subscription.path.exists());
                        if !(callback_subscription.stat_fallback
                            && (failure.is_watch_limit() || missing))
                        {
                            return;
                        }
                        let watcher = {
                            let mut state = callback_state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if state.closed
                                || state.fallback
                                || !callback_subscription.active.load(Ordering::SeqCst)
                            {
                                return;
                            }
                            state.fallback = true;
                            state.watcher.take()
                        };
                        if let Some(watcher) = watcher {
                            let _ = thread::Builder::new()
                                .name("config-watch-close".into())
                                .spawn(move || drop(watcher));
                        }
                        match spawn_directory_poller(
                            callback_subscription.path.clone(),
                            callback_subscription.entries.clone(),
                            callback_subscription.recursive,
                            Arc::clone(&callback_subscription.listener),
                            Arc::clone(&callback_subscription.active),
                            interval,
                        ) {
                            Ok((stop, join)) => {
                                let mut poller = Some(EntryPoller {
                                    stop: Some(stop),
                                    join: Some(join),
                                });
                                let notify = {
                                    let mut state = callback_state
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if state.closed
                                        || !callback_subscription.active.load(Ordering::SeqCst)
                                    {
                                        false
                                    } else {
                                        state.poller = poller.take();
                                        true
                                    }
                                };
                                drop(poller);
                                if notify && callback_subscription.active.load(Ordering::SeqCst) {
                                    (callback_subscription.listener)("change", None);
                                }
                            }
                            Err(error) => (callback_subscription.on_error)(WatchError::new(
                                error,
                                callback_subscription.path.clone(),
                            )),
                        }
                    }
                    Ok(event) => {
                        if event.need_rescan() {
                            (callback_subscription.listener)("change", None);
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
                            (callback_subscription.listener)(event_type, None);
                        }
                        for path in event.paths {
                            if let Some(relative) = path
                                .strip_prefix(&callback_subscription.path)
                                .or_else(|_| {
                                    path.strip_prefix(&callback_subscription.canonical_path)
                                })
                                .ok()
                                && (callback_subscription.recursive
                                    || relative.components().count() <= 1)
                            {
                                if relative.as_os_str().is_empty() {
                                    (callback_subscription.listener)(event_type, None);
                                } else {
                                    (callback_subscription.listener)(
                                        event_type,
                                        Some(relative.into()),
                                    );
                                }
                            }
                        }
                    }
                }
            }),
        );
        let watcher = match watcher {
            Ok(watcher) => watcher,
            Err(error) => {
                let failure = WatchError::from_notify(&error, path.clone());
                (subscription.on_error)(failure.clone());
                let missing = catch_up
                    && (failure.code.as_deref() == Some("ENOENT")
                        || failure.code.is_none() && !path.exists());
                if stat_fallback && (failure.is_watch_limit() || missing) {
                    let start_poller = {
                        let mut state = direct_state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if state.closed || !active.load(Ordering::SeqCst) {
                            drop(state);
                            return Err(failure.message);
                        }
                        let start_poller = !state.fallback;
                        if start_poller {
                            state.fallback = true;
                        }
                        start_poller
                    };
                    if start_poller {
                        match spawn_directory_poller(
                            path.clone(),
                            entries,
                            recursive,
                            Arc::clone(&subscription.listener),
                            Arc::clone(&active),
                            interval,
                        ) {
                            Ok((stop, join)) => {
                                let mut poller = Some(EntryPoller {
                                    stop: Some(stop),
                                    join: Some(join),
                                });
                                let notify = {
                                    let mut state = direct_state
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if state.closed || !active.load(Ordering::SeqCst) {
                                        false
                                    } else {
                                        state.poller = poller.take();
                                        true
                                    }
                                };
                                drop(poller);
                                if notify && active.load(Ordering::SeqCst) {
                                    (subscription.listener)("change", None);
                                }
                            }
                            Err(error) => {
                                active.store(false, Ordering::SeqCst);
                                let poller = {
                                    let mut state = direct_state
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    state.closed = true;
                                    state.poller.take()
                                };
                                drop(poller);
                                let failure = WatchError::new(error, path);
                                (subscription.on_error)(failure.clone());
                                return Err(failure.message);
                            }
                        }
                    }
                    return Ok(WatchSubscription {
                        id: 0,
                        active,
                        closed: false,
                        registry: owner,
                        close_completion: None,
                        direct: Some(Box::new(DirectWatch {
                            state: Arc::clone(&direct_state),
                        })),
                    });
                }
                active.store(false, Ordering::SeqCst);
                let poller = {
                    let mut state = direct_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.closed = true;
                    state.poller.take()
                };
                drop(poller);
                return Err(failure.message);
            }
        };
        let mut watcher = Some(maho_core::fs_watch_exit::LeavableWatcher::new(watcher));
        let notify = {
            let mut state = direct_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.closed || state.fallback {
                false
            } else {
                state.watcher = watcher.take();
                catch_up && active.load(Ordering::SeqCst)
            }
        };
        drop(watcher);
        if notify {
            (subscription.listener)("change", None);
        }
        return Ok(WatchSubscription {
            id: 0,
            active,
            closed: false,
            registry: owner,
            close_completion: None,
            direct: Some(Box::new(DirectWatch {
                state: Arc::clone(&direct_state),
            })),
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
        entries,
        catch_up,
        stat_fallback,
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
fn notify_error_code(error: &notify::Error) -> Option<String> {
    match &error.kind {
        notify::ErrorKind::MaxFilesWatch => return Some("ENOSPC".to_owned()),
        notify::ErrorKind::PathNotFound => return Some("ENOENT".to_owned()),
        notify::ErrorKind::Io(io) => {
            if let Some(raw) = io.raw_os_error() {
                let named = match raw {
                    #[cfg(unix)]
                    2 => Some("ENOENT"),
                    #[cfg(unix)]
                    13 => Some("EACCES"),
                    #[cfg(unix)]
                    24 => Some("EMFILE"),
                    #[cfg(unix)]
                    28 => Some("ENOSPC"),
                    #[cfg(windows)]
                    2 | 3 => Some("ENOENT"),
                    #[cfg(windows)]
                    4 => Some("EMFILE"),
                    #[cfg(windows)]
                    5 => Some("EACCES"),
                    _ => None,
                };
                if let Some(name) = named {
                    return Some(name.to_owned());
                }
            }
            match io.kind() {
                std::io::ErrorKind::NotFound => return Some("ENOENT".to_owned()),
                std::io::ErrorKind::PermissionDenied => return Some("EACCES".to_owned()),
                _ => {}
            }
        }
        #[allow(unreachable_patterns)]
        _ => {}
    }
    let text = error.to_string();
    #[cfg(unix)]
    let os_error_needles = [("os error 28", "ENOSPC"), ("os error 24", "EMFILE")];
    #[cfg(not(unix))]
    let os_error_needles: [(&str, &str); 0] = [];
    let needles = [
        ("ENOSPC", "ENOSPC"),
        ("No space left", "ENOSPC"),
        ("watch limit", "ENOSPC"),
        ("EMFILE", "EMFILE"),
        ("Too many open files", "EMFILE"),
        ("ENOENT", "ENOENT"),
        ("No such file", "ENOENT"),
    ]
    .into_iter()
    .chain(os_error_needles);
    for (needle, code) in needles {
        if text.contains(needle) {
            return Some(code.to_owned());
        }
    }
    None
}
/// A directory the OS will not watch is compared by stat instead, at the pace of the macOS entry
/// checks. As there, a named entry is followed when it is a link.
#[derive(PartialEq, Eq)]
struct DirectoryPoll {
    self_signature: Option<String>,
    entries: BTreeMap<PathBuf, Option<String>>,
}
fn metadata_signature(metadata: &std::fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let created = metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_millis());
        if metadata.is_dir() {
            return format!("{}:{}:{}", metadata.dev(), metadata.ino(), created);
        }
        format!(
            "{}:{}:{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec()
        )
    }
    #[cfg(not(unix))]
    {
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_nanos());
        format!("{}:{}", metadata.len(), modified)
    }
}
fn poll_entry_signature(path: &Path, follow_link: bool) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if follow_link
        && metadata.file_type().is_symlink()
        && let Ok(target) = std::fs::metadata(path)
    {
        return Some(format!(
            "{}>{}",
            metadata_signature(&metadata),
            metadata_signature(&target)
        ));
    }
    Some(metadata_signature(&metadata))
}
fn directory_poll_state(
    path: &Path,
    entries: Option<&[PathBuf]>,
    recursive: bool,
) -> DirectoryPoll {
    let self_signature = poll_entry_signature(path, false);
    let follow = entries.is_some();
    let entries = if recursive {
        let mut collected = BTreeMap::new();
        collect_directory_poll_entries(path, Path::new(""), follow, &mut collected);
        collected
    } else {
        let names: Vec<PathBuf> = match entries {
            Some(entries) => entries.to_vec(),
            None => std::fs::read_dir(path)
                .map(|read| {
                    read.filter_map(|entry| {
                        entry.ok().map(|entry| PathBuf::from(entry.file_name()))
                    })
                    .collect()
                })
                .unwrap_or_default(),
        };
        names
            .into_iter()
            .map(|name| {
                let signature = poll_entry_signature(&path.join(&name), follow);
                (name, signature)
            })
            .collect()
    };
    DirectoryPoll {
        self_signature,
        entries,
    }
}
fn collect_directory_poll_entries(
    root: &Path,
    relative: &Path,
    follow: bool,
    out: &mut BTreeMap<PathBuf, Option<String>>,
) {
    let directory = if relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let Ok(read) = std::fs::read_dir(&directory) else {
        return;
    };
    for entry in read.flatten() {
        let name = PathBuf::from(entry.file_name());
        let child_relative = relative.join(&name);
        let absolute = root.join(&child_relative);
        let is_directory =
            std::fs::symlink_metadata(&absolute).is_ok_and(|metadata| metadata.is_dir());
        out.insert(
            child_relative.clone(),
            poll_entry_signature(&absolute, follow),
        );
        if is_directory {
            collect_directory_poll_entries(root, &child_relative, follow, out);
        }
    }
}
fn spawn_directory_poller(
    path: PathBuf,
    entries: Option<Vec<PathBuf>>,
    recursive: bool,
    listener: WatchEventListener,
    active: Arc<AtomicBool>,
    interval: std::time::Duration,
) -> Result<(mpsc::Sender<()>, thread::JoinHandle<()>), String> {
    let (stop, stopped) = mpsc::channel::<()>();
    let mut seen = directory_poll_state(&path, entries.as_deref(), recursive);
    let join = thread::Builder::new()
        .name("config-watch-poll".into())
        .spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(interval) {
                if !active.load(Ordering::SeqCst) {
                    break;
                }
                let next = directory_poll_state(&path, entries.as_deref(), recursive);
                if next.self_signature != seen.self_signature {
                    listener("rename", None);
                }
                let names: BTreeSet<PathBuf> = seen
                    .entries
                    .keys()
                    .chain(next.entries.keys())
                    .cloned()
                    .collect();
                for name in names {
                    if seen.entries.get(&name) != next.entries.get(&name) {
                        listener("rename", Some(name));
                    }
                }
                seen = next;
            }
        })
        .map_err(|error| error.to_string())?;
    Ok((stop, join))
}
struct DirectWatchState {
    watcher: Option<maho_core::fs_watch_exit::LeavableWatcher<Box<dyn Send>>>,
    poller: Option<EntryPoller>,
    closed: bool,
    fallback: bool,
}
struct DirectWatch {
    state: Arc<Mutex<DirectWatchState>>,
}
impl Drop for DirectWatch {
    fn drop(&mut self) {
        // The callback holds the state too; taking the watcher breaks that cycle so the native watch
        // is closed with the subscription. Drop both handles outside the lock: closing the watch
        // joins the event thread, which may be running a callback that wants the same lock.
        let (watcher, poller) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closed = true;
            (state.watcher.take(), state.poller.take())
        };
        drop(watcher);
        drop(poller);
    }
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
    catch_up: bool,
    listener: WatchEventListener,
    on_error: WatchErrorListener,
    interval: std::time::Duration,
) -> Result<WatchSubscription, String> {
    let active = Arc::new(AtomicBool::new(true));
    let targets: Vec<(PathBuf, PathBuf)> = entries
        .iter()
        .map(|entry| (entry.clone(), directory.join(entry)))
        .collect();
    let mut baseline: Vec<Option<EntryFingerprint>> =
        targets.iter().map(|(_, path)| fingerprint(path)).collect();
    let (stop, stopped) = mpsc::channel::<()>();
    let thread_active = Arc::clone(&active);
    let catch_up_listener = Arc::clone(&listener);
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
        Ok(join) => join,
        Err(error) => {
            let message = error.to_string();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                on_error(WatchError::new(message.clone(), directory))
            }));
            return Err(message);
        }
    };
    if catch_up {
        catch_up_listener("change", None);
    }
    Ok(WatchSubscription {
        id: 0,
        active,
        closed: false,
        registry: owner,
        close_completion: None,
        direct: Some(Box::new(EntryPoller {
            stop: Some(stop),
            join: Some(join),
        })),
    })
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
    let mut subscriptions: BTreeMap<
        u64,
        (
            Subscription,
            maho_core::fs_watch_exit::LeavableWatcher<Box<dyn Send>>,
        ),
    > = BTreeMap::new();
    let mut polled: BTreeMap<u64, (mpsc::Sender<()>, thread::JoinHandle<()>)> = BTreeMap::new();
    while let Ok(command) = receiver.recv() {
        let shutdown = matches!(command, Command::Shutdown);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match command {
            Command::Shutdown => {}
            Command::Barrier(sender) => {
                let _ = sender.send(());
            }
            Command::Unwatch(id) => {
                subscriptions.remove(&id);
                if let Some((stop, join)) = polled.remove(&id) {
                    drop(stop);
                    let _ = join.join();
                }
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
                            let catch_up = subscription.catch_up;
                            let listener = Arc::clone(&subscription.listener);
                            subscriptions.insert(
                                id,
                                (
                                    subscription,
                                    maho_core::fs_watch_exit::LeavableWatcher::new(watcher),
                                ),
                            );
                            if catch_up {
                                listener("change", None);
                            }
                        }
                    }
                    Err(error) => {
                        let failure = WatchError::from_notify(&error, subscription.path.clone());
                        (subscription.on_error)(failure.clone());
                        let missing = subscription.catch_up
                            && (failure.code.as_deref() == Some("ENOENT")
                                || failure.code.is_none() && !subscription.path.exists());
                        if subscription.stat_fallback && (failure.is_watch_limit() || missing) {
                            match spawn_directory_poller(
                                subscription.path.clone(),
                                subscription.entries.clone(),
                                subscription.recursive,
                                Arc::clone(&subscription.listener),
                                Arc::clone(&subscription.active),
                                ENTRY_POLL_INTERVAL,
                            ) {
                                Ok((stop, join)) => {
                                    polled.insert(id, (stop, join));
                                    (subscription.listener)("change", None);
                                }
                                Err(error) => (subscription.on_error)(WatchError::new(
                                    error,
                                    subscription.path.clone(),
                                )),
                            }
                        }
                    }
                }
            }
            Command::Event(id, event) => {
                let mut fallback = None;
                {
                    let Some((subscription, _)) = subscriptions.get(&id) else {
                        return;
                    };
                    if !subscription.active.load(Ordering::SeqCst) {
                        return;
                    }
                    match &event {
                        Err(error) => {
                            let failure = WatchError::from_notify(error, subscription.path.clone());
                            (subscription.on_error)(failure.clone());
                            let missing = subscription.catch_up
                                && (failure.code.as_deref() == Some("ENOENT")
                                    || failure.code.is_none() && !subscription.path.exists());
                            if subscription.stat_fallback && (failure.is_watch_limit() || missing) {
                                fallback = Some((
                                    subscription.path.clone(),
                                    subscription.entries.clone(),
                                    subscription.recursive,
                                    Arc::clone(&subscription.listener),
                                    Arc::clone(&subscription.active),
                                    Arc::clone(&subscription.on_error),
                                ));
                            }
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
                                    if relative.as_os_str().is_empty() {
                                        (subscription.listener)(event_type, None);
                                    } else {
                                        (subscription.listener)(event_type, Some(relative.into()));
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some((path, entries, recursive, listener, active, on_error)) = fallback {
                    subscriptions.remove(&id);
                    if let Some((stop, join)) = polled.remove(&id) {
                        drop(stop);
                        let _ = join.join();
                    }
                    match spawn_directory_poller(
                        path.clone(),
                        entries,
                        recursive,
                        Arc::clone(&listener),
                        active,
                        ENTRY_POLL_INTERVAL,
                    ) {
                        Ok((stop, join)) => {
                            polled.insert(id, (stop, join));
                            listener("change", None);
                        }
                        Err(error) => on_error(WatchError::new(error, path)),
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
                .filter(|(id, _)| !polled.contains_key(*id))
                .map(|(id, (subscription, _))| (*id, subscription.clone()))
                .collect();
            subscriptions.clear();
            for (id, subscription) in surviving {
                if !subscription.active.load(Ordering::SeqCst) {
                    continue;
                }
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (subscription.on_error)(WatchError::new(
                        "Config watcher worker crashed",
                        subscription.path.clone(),
                    ))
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
                        subscriptions.insert(
                            id,
                            (
                                subscription,
                                maho_core::fs_watch_exit::LeavableWatcher::new(watcher),
                            ),
                        );
                    }
                    Err(error) => {
                        (subscription.on_error)(WatchError::from_notify(&error, subscription.path))
                    }
                }
            }
        }
    }
    for (_, (stop, join)) in polled {
        drop(stop);
        let _ = join.join();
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
                    entries: None,
                    catch_up: false,
                    stat_fallback: false,
                    active: Arc::new(AtomicBool::new(true)),
                    listener: Arc::new(move |kind, path| {
                        events.send((kind.to_owned(), path)).unwrap();
                    }),
                    on_error: Arc::new(|error| panic!("{error}")),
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
                    ..Default::default()
                },
                Arc::new(move |kind, path| {
                    events.send((kind.to_owned(), path)).unwrap();
                }),
                Arc::new(|error| panic!("{error}")),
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
                    ..Default::default()
                },
                Arc::new(|_, _| {}),
                Arc::new(|error| panic!("{error}")),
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
    #[cfg(unix)]
    #[test]
    fn metadata_signature_keeps_subsecond_changes() {
        use std::time::{Duration, UNIX_EPOCH};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("same.txt");
        std::fs::write(&path, "one").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        file.set_times(std::fs::FileTimes::new().set_modified(base + Duration::from_nanos(1)))
            .unwrap();
        let first = metadata_signature(&std::fs::symlink_metadata(&path).unwrap());
        file.set_times(std::fs::FileTimes::new().set_modified(base + Duration::from_nanos(2)))
            .unwrap();
        let second = metadata_signature(&std::fs::symlink_metadata(&path).unwrap());
        assert_ne!(first, second);
        assert_eq!(first.split(':').nth(4), Some("1"));
        assert_eq!(second.split(':').nth(4), Some("2"));
    }
    /// A watch that fails before the factory returns must not store the returned native watcher
    /// or raise catch_up a second time.
    #[test]
    fn direct_fallback_before_watcher_storage_does_not_duplicate_catch_up() {
        struct Handle {
            dropped: tokio::sync::mpsc::UnboundedSender<()>,
        }
        impl Drop for Handle {
            fn drop(&mut self) {
                let _ = self.dropped.send(());
            }
        }
        let root = tempfile::tempdir().unwrap();
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
        let (errors_tx, mut errors_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let source = FsWatchEventSource::with_platform_factory(
            "win32",
            Arc::new(move |_, _, mut listener| {
                listener(Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch)));
                Ok(Box::new(Handle {
                    dropped: dropped_tx.clone(),
                }))
            }),
        );
        let mut subscription = source
            .subscribe_with_options(
                root.path().into(),
                WatchSubscribeOptions {
                    recursive: false,
                    entries: None,
                    catch_up: true,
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
        assert_eq!(
            errors_rx.try_recv().unwrap().code.as_deref(),
            Some("ENOSPC")
        );
        assert_eq!(events_rx.try_recv().unwrap(), ("change".to_owned(), None));
        assert!(
            events_rx.try_recv().is_err(),
            "catch_up must not be raised a second time"
        );
        assert!(
            dropped_rx.try_recv().is_ok(),
            "the returned native watcher must be dropped once the fallback took over"
        );
        subscription.close().unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn posix_errno_values_map_to_watch_error_codes() {
        let code = |raw| {
            notify_error_code(&notify::Error::new(notify::ErrorKind::Io(
                std::io::Error::from_raw_os_error(raw),
            )))
        };
        assert_eq!(code(2).as_deref(), Some("ENOENT"));
        assert_eq!(code(13).as_deref(), Some("EACCES"));
        assert_eq!(code(24).as_deref(), Some("EMFILE"));
        assert_eq!(code(28).as_deref(), Some("ENOSPC"));
    }
    #[cfg(windows)]
    #[test]
    fn windows_error_values_map_to_watch_error_codes() {
        let code = |raw| {
            notify_error_code(&notify::Error::new(notify::ErrorKind::Io(
                std::io::Error::from_raw_os_error(raw),
            )))
        };
        assert_eq!(code(2).as_deref(), Some("ENOENT"));
        assert_eq!(code(3).as_deref(), Some("ENOENT"));
        assert_eq!(code(4).as_deref(), Some("EMFILE"));
        assert_eq!(code(5).as_deref(), Some("EACCES"));
        assert_ne!(code(13).as_deref(), Some("EACCES"));
        assert_ne!(code(24).as_deref(), Some("EMFILE"));
        assert_ne!(code(28).as_deref(), Some("ENOSPC"));
    }
    #[cfg(not(windows))]
    #[test]
    fn darwin_named_entry_polling_raises_catch_up_after_its_baseline() {
        let root = tempfile::tempdir().unwrap();
        let source = polling_source(std::time::Duration::from_millis(5));
        let (events, received) = mpsc::channel();
        let mut subscription = source
            .subscribe_with_options(
                root.path().into(),
                WatchSubscribeOptions {
                    recursive: false,
                    entries: Some(vec![".omo".into()]),
                    catch_up: true,
                    stat_fallback: false,
                },
                Arc::new(move |kind, path| {
                    events.send((kind.to_owned(), path)).unwrap();
                }),
                Arc::new(|_| {}),
            )
            .unwrap();
        subscription.ready().unwrap();
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            ("change".to_owned(), None)
        );
        std::fs::create_dir(root.path().join(".omo")).unwrap();
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            ("change".to_owned(), Some(PathBuf::from(".omo")))
        );
        subscription.close().unwrap();
    }
}
