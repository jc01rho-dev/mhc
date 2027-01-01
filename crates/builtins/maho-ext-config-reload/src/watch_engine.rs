use super::watch_event_source::{
    FsWatchEventSource, WatchError, WatchErrorListener, WatchSubscribeOptions, WatchSubscription,
};
use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WatchKind {
    Dir,
    DirRecursive,
}
pub type WatchFilter = Arc<dyn Fn(&Path) -> bool + Send + Sync>;
pub type HashFile = Arc<dyn Fn(&Path) -> Result<String, std::io::Error> + Send + Sync>;
pub trait WatchClock: Send + Sync {
    fn now(&self) -> tokio::time::Instant;
    fn sleep_until(&self, deadline: tokio::time::Instant) -> BoxFuture<'static, ()>;
}
struct TokioWatchClock;
impl WatchClock for TokioWatchClock {
    fn now(&self) -> tokio::time::Instant {
        tokio::time::Instant::now()
    }
    fn sleep_until(&self, deadline: tokio::time::Instant) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep_until(deadline))
    }
}
pub fn normalize_relative_path(filename: &Path) -> Option<PathBuf> {
    if filename.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in filename.components() {
        match component {
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(name) => normalized.push(name),
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    (!normalized.as_os_str().is_empty()).then_some(normalized)
}
#[derive(Clone)]
pub struct WatchTarget {
    pub id: String,
    pub kind: WatchKind,
    pub path: PathBuf,
    pub allow_list: Option<Vec<PathBuf>>,
    pub filter: Option<WatchFilter>,
    /// Directory descent, falling back to the file filter when not specified.
    pub directory_filter: Option<WatchFilter>,
}
/// `directories` lists the changed paths that are an allowed directory appearing or vanishing,
/// as opposed to a file whose content was created, edited or removed.
#[derive(Default)]
pub struct RealChange {
    pub changed_paths: Vec<PathBuf>,
    pub created: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    pub directories: Vec<PathBuf>,
}
#[derive(Default)]
struct ScanResult {
    hashes: BTreeMap<PathBuf, String>,
    /// Followed file links: link path -> resolved target path.
    links: BTreeMap<PathBuf, PathBuf>,
    allowed_directories: BTreeSet<PathBuf>,
    scanned_directories: BTreeSet<PathBuf>,
}
struct SubscriptionEntry {
    entries: Option<Vec<PathBuf>>,
    identity: Option<String>,
    subscription: WatchSubscription,
}
pub struct ConfigReloadWatchEngine {
    targets: Vec<WatchTarget>,
    states: Vec<ScanResult>,
    closed: bool,
    on_error: Option<WatchErrorListener>,
    hash_file: HashFile,
}
pub struct NativeWatchEngine {
    pub engine: ConfigReloadWatchEngine,
    /// Each watched directory with the entries its subscription is limited to and the identity it
    /// had when it was subscribed.
    subscriptions: BTreeMap<PathBuf, SubscriptionEntry>,
    receiver: std::sync::mpsc::Receiver<Option<PathBuf>>,
    sender: std::sync::mpsc::Sender<Option<PathBuf>>,
    on_error: WatchErrorListener,
    debounce: std::time::Duration,
    signal: Arc<tokio::sync::Notify>,
    source: FsWatchEventSource,
    close_completion: Option<Shared<BoxFuture<'static, Result<(), String>>>>,
    clock: Arc<dyn WatchClock>,
}
impl NativeWatchEngine {
    pub fn new(targets: Vec<WatchTarget>, on_error: WatchErrorListener) -> Result<Self, String> {
        Self::with_debounce(targets, on_error, std::time::Duration::from_millis(200))
    }
    pub fn with_debounce(
        targets: Vec<WatchTarget>,
        on_error: WatchErrorListener,
        debounce: std::time::Duration,
    ) -> Result<Self, String> {
        Self::with_source(targets, on_error, debounce, FsWatchEventSource::shared())
    }
    pub fn with_source(
        targets: Vec<WatchTarget>,
        on_error: WatchErrorListener,
        debounce: std::time::Duration,
        source: FsWatchEventSource,
    ) -> Result<Self, String> {
        let engine = ConfigReloadWatchEngine::with_error_listener(targets, Arc::clone(&on_error))
            .map_err(|error| error.to_string())?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut state = Self {
            engine,
            subscriptions: BTreeMap::new(),
            receiver,
            sender,
            on_error,
            debounce,
            signal: Arc::new(tokio::sync::Notify::new()),
            source,
            close_completion: None,
            clock: Arc::new(TokioWatchClock),
        };
        state.subscribe_wanted(false)?;
        Ok(state)
    }
    pub fn set_clock(&mut self, clock: Arc<dyn WatchClock>) {
        self.clock = clock;
    }
    /// Re-aligns subscriptions with the scanned directories after a change. A directory that was
    /// replaced (another identity at the same path) or first subscribed here is watched again, and
    /// its source raises one name-less event once the watch is in place, so a change made since the
    /// scan is still reported.
    fn reconcile(&mut self) -> Result<(), String> {
        self.subscribe_wanted(true)
    }
    fn subscribe_wanted(&mut self, catch_up: bool) -> Result<(), String> {
        let mut wanted = self.engine.watched_directories();
        wanted.extend(self.engine.link_directories());
        let removed: Vec<_> = self
            .subscriptions
            .keys()
            .filter(|path| !wanted.contains(*path))
            .cloned()
            .collect();
        for path in removed {
            if let Some(mut entry) = self.subscriptions.remove(&path) {
                entry.subscription.close()?;
            }
        }
        let tracks_identity = tracks_directory_identity();
        for path in wanted {
            // senpi#9524: on macOS a target that names its entries is stat-polled on those entries
            // instead of opening a directory watch that FSEvents makes recursive anyway.
            let entries = if self.source.polls_entries() {
                self.engine.named_entries_with_links(&path)
            } else {
                None
            };
            // Platforms that do not tell two directories apart still track whether the path exists,
            // so a directory missing at start is subscribed natively once it appears instead of
            // staying on the stat poller for the life of the engine.
            let identity = std::fs::metadata(&path).ok().map(|metadata| {
                if tracks_identity {
                    directory_identity(&metadata).unwrap_or_else(|| "present".to_owned())
                } else {
                    "present".to_owned()
                }
            });
            let needs_resubscribe = match self.subscriptions.get(&path) {
                Some(current) => current.entries != entries || current.identity != identity,
                None => true,
            };
            if !needs_resubscribe {
                continue;
            }
            if let Some(mut entry) = self.subscriptions.remove(&path) {
                entry.subscription.close()?;
            }
            let missing = !std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir());
            let sender = self.sender.clone();
            let signal = Arc::clone(&self.signal);
            let directory = path.clone();
            let subscription = self.source.subscribe_with_options(
                path.clone(),
                WatchSubscribeOptions {
                    recursive: false,
                    entries: entries.clone(),
                    catch_up: catch_up || missing,
                    stat_fallback: true,
                },
                Arc::new(move |event_type, filename| {
                    let mut affected = None;
                    if let Some(filename) = filename {
                        let Some(filename) = normalize_relative_path(&filename) else {
                            return;
                        };
                        // inotify names the watched directory itself when that directory is
                        // removed or moved away.
                        let directory_moved = event_type == "rename"
                            && directory
                                .file_name()
                                .is_some_and(|name| filename.as_os_str() == name);
                        if !directory_moved {
                            affected = Some(directory.join(filename));
                        }
                    }
                    if sender.send(affected).is_ok() {
                        signal.notify_one();
                    }
                }),
                Arc::clone(&self.on_error),
            )?;
            subscription.ready()?;
            self.subscriptions.insert(
                path,
                SubscriptionEntry {
                    entries,
                    identity,
                    subscription,
                },
            );
        }
        Ok(())
    }
    /// Paths a received event stands for, or `None` for a full rescan; events that match nothing
    /// in scope are dropped.
    fn admitted(&self, path: Option<PathBuf>) -> Option<Option<Vec<PathBuf>>> {
        match path {
            None => Some(None),
            Some(path) => {
                let paths: Vec<PathBuf> = self
                    .engine
                    .event_paths(&path)
                    .into_iter()
                    .filter(|path| self.engine.admits_event(Some(path.as_path())))
                    .collect();
                (!paths.is_empty()).then_some(Some(paths))
            }
        }
    }
    pub fn next_change(&mut self, timeout: std::time::Duration) -> Result<RealChange, String> {
        let started = std::time::Instant::now();
        let first = loop {
            let path = self
                .receiver
                .recv_timeout(timeout.saturating_sub(started.elapsed()))
                .map_err(|error| error.to_string())?;
            if let Some(admitted) = self.admitted(path) {
                break admitted;
            }
        };
        let mut full = first.is_none();
        let mut affected: BTreeSet<_> = first.unwrap_or_default().into_iter().collect();
        let mut last = std::time::Instant::now();
        loop {
            let received = self
                .receiver
                .recv_timeout(self.debounce.saturating_sub(last.elapsed()));
            match received {
                Ok(path) => {
                    if let Some(admitted) = self.admitted(path) {
                        match admitted {
                            None => full = true,
                            Some(paths) => affected.extend(paths),
                        }
                        last = std::time::Instant::now();
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                Err(error) => return Err(error.to_string()),
            }
        }
        let change = if full {
            self.engine.evaluate()
        } else {
            self.engine.evaluate_affected(&affected)
        }
        .map_err(|error| error.to_string())?;
        self.reconcile()?;
        Ok(change)
    }
    pub async fn next_change_async(&mut self) -> Result<RealChange, String> {
        loop {
            let first = loop {
                let notified = self.signal.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let received = self.receiver.try_recv();
                match received {
                    Ok(path) => {
                        if let Some(admitted) = self.admitted(path) {
                            break admitted;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => notified.await,
                    Err(error) => return Err(error.to_string()),
                }
            };
            let mut full = first.is_none();
            let mut affected: BTreeSet<_> = first.unwrap_or_default().into_iter().collect();
            let mut deadline = self.clock.now() + self.debounce;
            loop {
                let notified = self.signal.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let mut received = false;
                loop {
                    let next = self.receiver.try_recv();
                    match next {
                        Ok(path) => {
                            if let Some(admitted) = self.admitted(path) {
                                match admitted {
                                    None => full = true,
                                    Some(paths) => affected.extend(paths),
                                }
                                received = true;
                            }
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(error) => return Err(error.to_string()),
                    }
                }
                if received {
                    deadline = self.clock.now() + self.debounce;
                }
                tokio::select! {
                    () = self.clock.sleep_until(deadline) => break,
                    () = &mut notified => {},
                }
            }
            let change = if full {
                self.engine.evaluate()
            } else {
                self.engine.evaluate_affected(&affected)
            }
            .map_err(|error| error.to_string())?;
            self.reconcile()?;
            if !change.changed_paths.is_empty() {
                return Ok(change);
            }
        }
    }
    pub fn close(&mut self) -> Result<(), String> {
        self.engine.close();
        let mut errors = Vec::new();
        for (_, mut entry) in std::mem::take(&mut self.subscriptions) {
            if let Err(error) = entry.subscription.close() {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    pub fn close_async(
        &mut self,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static + use<> {
        if let Some(completion) = &self.close_completion {
            return completion.clone();
        }
        self.engine.close();
        let closures: Vec<_> = std::mem::take(&mut self.subscriptions)
            .into_values()
            .map(|mut entry| entry.subscription.close_async())
            .collect();
        let completion = async move {
            let mut errors = Vec::new();
            for closure in closures {
                if let Err(error) = closure.await {
                    errors.push(error);
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        }
        .boxed()
        .shared();
        self.close_completion = Some(completion.clone());
        completion
    }
}
impl Drop for NativeWatchEngine {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            (self.on_error)(WatchError::new(error, PathBuf::new()));
        }
    }
}
impl ConfigReloadWatchEngine {
    pub fn new(targets: Vec<WatchTarget>) -> Result<Self, std::io::Error> {
        Self::create(targets, None, Arc::new(hash_file))
    }
    pub fn with_error_listener(
        targets: Vec<WatchTarget>,
        on_error: WatchErrorListener,
    ) -> Result<Self, std::io::Error> {
        Self::create(targets, Some(on_error), Arc::new(hash_file))
    }
    pub fn with_hash_file(
        targets: Vec<WatchTarget>,
        on_error: Option<WatchErrorListener>,
        hash_file: HashFile,
    ) -> Result<Self, std::io::Error> {
        Self::create(targets, on_error, hash_file)
    }
    fn create(
        mut targets: Vec<WatchTarget>,
        on_error: Option<WatchErrorListener>,
        hash_file: HashFile,
    ) -> Result<Self, std::io::Error> {
        for target in &mut targets {
            let absolute = std::path::absolute(&target.path)?;
            let mut path = PathBuf::new();
            for component in absolute.components() {
                match component {
                    std::path::Component::ParentDir => {
                        path.pop();
                    }
                    std::path::Component::CurDir => {}
                    other => path.push(other.as_os_str()),
                }
            }
            target.path = path;
        }
        let states = targets
            .iter()
            .map(|target| scan(target, on_error.as_ref(), &hash_file))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            targets,
            states,
            closed: false,
            on_error,
            hash_file,
        })
    }
    pub fn close(&mut self) {
        self.closed = true;
    }
    pub fn get_baseline_snapshot(&self) -> BTreeMap<PathBuf, String> {
        self.states
            .iter()
            .flat_map(|state| state.hashes.clone())
            .collect()
    }
    pub fn watched_directories(&self) -> BTreeSet<PathBuf> {
        self.targets
            .iter()
            .zip(&self.states)
            .flat_map(|(target, state)| {
                std::iter::once(target.path.clone())
                    .chain(state.scanned_directories.iter().cloned())
            })
            .collect()
    }
    /// Directories holding the target of a followed file link (and every link it passes through),
    /// watched so a change behind the link raises an event (senpi 01eec8c064).
    pub fn link_directories(&self) -> BTreeSet<PathBuf> {
        let watched: BTreeSet<PathBuf> = self
            .watched_directories()
            .iter()
            .map(|directory| normalized_path(directory))
            .collect();
        let mut seen = BTreeSet::new();
        let mut directories = BTreeSet::new();
        for state in &self.states {
            for link in state.links.keys() {
                if let Some((final_path, hops)) = resolve_with_links(link) {
                    let mut candidates = Vec::new();
                    if let Some(parent) = final_path.parent() {
                        candidates.push(parent.to_path_buf());
                    }
                    for hop in hops {
                        if let Some(parent) = hop.parent() {
                            candidates.push(parent.to_path_buf());
                        }
                    }
                    for directory in candidates {
                        // A top-level system link such as `/tmp -> private/tmp` has the filesystem
                        // root as its parent; watching that root would watch the whole disk.
                        if directory.parent().is_none() {
                            continue;
                        }
                        let normalized = normalized_path(&directory);
                        if normalized.parent().is_none() {
                            continue;
                        }
                        // Watched directories are skipped only because `named_entries` adds the
                        // link target and hop names to their entry filter; otherwise a link into a
                        // directory whose `allow_list` names another file would go unwatched there.
                        if watched.contains(&normalized) || !seen.insert(normalized) {
                            continue;
                        }
                        directories.insert(directory);
                    }
                }
            }
        }
        directories
    }
    /// The paths a filesystem event stands for: the event path itself and, when it is the target
    /// of a followed link or a link on its chain, the link path the snapshot tracks
    /// (senpi 01eec8c064).
    pub fn event_paths(&self, path: &Path) -> Vec<PathBuf> {
        let mut paths = vec![path.to_path_buf()];
        let normalized = normalized_path(path);
        for state in &self.states {
            for (link, real) in &state.links {
                let resolved = resolve_with_links(link);
                let matches = real.as_path() == path
                    || normalized_path(real) == normalized
                    || resolved.as_ref().is_some_and(|(final_path, hops)| {
                        final_path.as_path() == path
                            || normalized_path(final_path) == normalized
                            || hops.iter().any(|hop| {
                                hop.as_path() == path || normalized_path(hop) == normalized
                            })
                    });
                if matches && !paths.contains(link) {
                    paths.push(link.clone());
                }
            }
        }
        paths
    }
    /// The direct children that matter in `directory` when every target that watches it names its
    /// own; `None` when one of them needs the whole directory. A target below `directory` relies on
    /// it to notice its first path component appear, so that component counts as a name too.
    /// Upstream subscribes per target, so there a target's own names never limit what another
    /// target sees.
    fn named_entries(&self, directory: &Path) -> Option<Vec<PathBuf>> {
        let mut entries = Vec::new();
        let mut named = false;
        for (target, state) in self.targets.iter().zip(&self.states) {
            let names = if target.path == directory {
                named = true;
                target.allow_list.clone()?
            } else if state.scanned_directories.contains(directory) {
                return None;
            } else if let Ok(below) = target.path.strip_prefix(directory) {
                let Some(std::path::Component::Normal(name)) = below.components().next() else {
                    return None;
                };
                vec![PathBuf::from(name)]
            } else {
                continue;
            };
            for entry in names {
                if !entries.contains(&entry) {
                    entries.push(entry);
                }
            }
        }
        (named && !entries.is_empty()).then_some(entries)
    }
    /// Adds the target and hop names of followed links to the entry filter of a watched directory
    /// so a link into a directory watched with an `allow_list` still sees its target change.
    fn named_entries_with_links(&self, directory: &Path) -> Option<Vec<PathBuf>> {
        let mut entries = self.named_entries(directory)?;
        let normalized = normalized_path(directory);
        for state in &self.states {
            for link in state.links.keys() {
                let Some((final_path, hops)) = resolve_with_links(link) else {
                    continue;
                };
                let mut candidates = Vec::new();
                if let Some(parent) = final_path.parent() {
                    candidates.push((parent.to_path_buf(), final_path.clone()));
                }
                for hop in hops {
                    if let Some(parent) = hop.parent() {
                        candidates.push((parent.to_path_buf(), hop.clone()));
                    }
                }
                for (parent, path) in candidates {
                    if normalized_path(&parent) != normalized {
                        continue;
                    }
                    let Some(name) = path.file_name() else {
                        continue;
                    };
                    let name = PathBuf::from(name);
                    if !entries.contains(&name) {
                        entries.push(name);
                    }
                }
            }
        }
        Some(entries)
    }
    pub fn evaluate(&mut self) -> Result<RealChange, std::io::Error> {
        self.evaluate_paths(None)
    }
    pub fn evaluate_affected(
        &mut self,
        paths: &BTreeSet<PathBuf>,
    ) -> Result<RealChange, std::io::Error> {
        self.evaluate_paths(Some(paths))
    }
    // Check the live baseline at dequeue time: a deleted file/directory may no
    // longer satisfy its filters, but its old entries still need to be removed.
    fn admits_event(&self, path: Option<&Path>) -> bool {
        path.is_none_or(|path| {
            self.targets
                .iter()
                .zip(&self.states)
                .any(|(target, state)| affected_relative(target, state, path).is_some())
        })
    }
    fn evaluate_paths(
        &mut self,
        paths: Option<&BTreeSet<PathBuf>>,
    ) -> Result<RealChange, std::io::Error> {
        let mut changes = BTreeMap::new();
        let mut directories = BTreeSet::new();
        if self.closed {
            return Ok(RealChange::default());
        }
        for (target, state) in self.targets.iter().zip(&mut self.states) {
            let next = if let Some(paths) = paths {
                let prefixes: Vec<_> = paths
                    .iter()
                    .filter_map(|path| {
                        affected_relative(target, state, path).map(|relative| (path, relative))
                    })
                    .collect();
                if prefixes.is_empty() {
                    continue;
                }
                let mut next = ScanResult {
                    hashes: state.hashes.clone(),
                    links: state.links.clone(),
                    allowed_directories: state.allowed_directories.clone(),
                    scanned_directories: state.scanned_directories.clone(),
                };
                for (path, relative) in prefixes {
                    next.hashes.retain(|key, _| !key.starts_with(path));
                    next.links.retain(|key, _| !key.starts_with(path));
                    next.allowed_directories
                        .retain(|key| !key.starts_with(path));
                    next.scanned_directories
                        .retain(|key| !key.starts_with(path));
                    scan_path(
                        target,
                        path,
                        relative,
                        &mut next,
                        self.on_error.as_ref(),
                        &self.hash_file,
                    )?;
                }
                next
            } else {
                scan(target, self.on_error.as_ref(), &self.hash_file)?
            };
            for (path, hash) in &next.hashes {
                if state.hashes.get(path) != Some(hash) {
                    changes.insert(path.clone(), (!state.hashes.contains_key(path), false));
                }
            }
            for path in state.hashes.keys() {
                if !next.hashes.contains_key(path) {
                    changes.insert(path.clone(), (false, true));
                }
            }
            for path in &next.allowed_directories {
                if !state.allowed_directories.contains(path) {
                    directories.insert(path.clone());
                    changes.insert(path.clone(), (true, false));
                }
            }
            for path in &state.allowed_directories {
                if !next.allowed_directories.contains(path) {
                    directories.insert(path.clone());
                    changes.insert(path.clone(), (false, true));
                }
            }
            *state = next;
        }
        let changed_paths = changes.keys().cloned().collect();
        let created = changes
            .iter()
            .filter(|(_, flags)| flags.0)
            .map(|(path, _)| path.clone())
            .collect();
        let deleted = changes
            .iter()
            .filter(|(_, flags)| flags.1)
            .map(|(path, _)| path.clone())
            .collect();
        Ok(RealChange {
            changed_paths,
            created,
            deleted,
            directories: directories.into_iter().collect(),
        })
    }
}
impl WatchTarget {
    fn within(&self, relative: &Path) -> bool {
        (self.kind == WatchKind::DirRecursive || relative.components().count() <= 1)
            && self.allow_list.as_ref().is_none_or(|allowed| {
                allowed
                    .iter()
                    .any(|entry| relative == entry || relative.starts_with(entry))
            })
    }

    fn file_in_scope(&self, relative: &Path) -> bool {
        self.filter.as_ref().is_none_or(|filter| filter(relative))
    }

    fn directory_in_scope(&self, relative: &Path) -> bool {
        self.directory_filter
            .as_ref()
            .or(self.filter.as_ref())
            .is_none_or(|filter| filter(relative))
    }

    pub(crate) fn matches_path(&self, relative: &Path) -> bool {
        self.within(relative)
            && (self.file_in_scope(relative)
                || self
                    .directory_filter
                    .as_ref()
                    .is_some_and(|filter| filter(relative)))
    }
}

fn affected_relative<'a>(
    target: &WatchTarget,
    state: &ScanResult,
    path: &'a Path,
) -> Option<&'a Path> {
    let relative = path.strip_prefix(&target.path).ok()?;
    (target.matches_path(relative)
        || state.hashes.contains_key(path)
        || state.scanned_directories.contains(path)
        || state.allowed_directories.contains(path))
    .then_some(relative)
}
fn explicitly_allowed(target: &WatchTarget, relative: &Path) -> bool {
    target.allow_list.as_ref().is_some_and(|allowed| {
        allowed
            .iter()
            .any(|allowed| relative == allowed || relative.starts_with(allowed))
    })
}
fn hash_file(path: &Path) -> Result<String, std::io::Error> {
    Ok(format!("{:x}", Sha256::digest(std::fs::read(path)?)))
}
fn scan(
    target: &WatchTarget,
    on_error: Option<&WatchErrorListener>,
    hash_file: &HashFile,
) -> Result<ScanResult, std::io::Error> {
    let mut result = ScanResult::default();
    scan_path(
        target,
        &target.path,
        Path::new(""),
        &mut result,
        on_error,
        hash_file,
    )?;
    Ok(result)
}
fn scan_path(
    target: &WatchTarget,
    absolute: &Path,
    relative: &Path,
    result: &mut ScanResult,
    on_error: Option<&WatchErrorListener>,
    hash_file: &HashFile,
) -> Result<(), std::io::Error> {
    if let Err(error) = scan_entry(target, absolute, relative, result, on_error, hash_file) {
        if let Some(listener) = on_error {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                listener(WatchError::new(error.to_string(), absolute.into()))
            }));
        } else {
            return Err(error);
        }
    }
    Ok(())
}
fn is_not_found(path: &Path, error: &std::io::Error) -> bool {
    if error.kind() != std::io::ErrorKind::NotFound {
        return false;
    }
    for ancestor in path.ancestors().skip(1) {
        if let Ok(meta) = std::fs::metadata(ancestor)
            && !meta.is_dir()
        {
            return false;
        }
    }
    true
}
fn scan_entry(
    target: &WatchTarget,
    absolute: &Path,
    relative: &Path,
    result: &mut ScanResult,
    on_error: Option<&WatchErrorListener>,
    hash_file: &HashFile,
) -> Result<(), std::io::Error> {
    let non_root = !relative.as_os_str().is_empty();
    if non_root && !target.within(relative) {
        return Ok(());
    }
    let file_in_scope = !non_root || target.file_in_scope(relative);
    let directory_in_scope = !non_root || target.directory_in_scope(relative);
    if !file_in_scope && !directory_in_scope {
        return Ok(());
    }
    // The target itself may be a link, such as an agent directory kept in a dotfiles repository.
    let entry = if non_root {
        std::fs::symlink_metadata(absolute)
    } else {
        match std::fs::metadata(absolute) {
            Ok(entry) => Ok(entry),
            // A root file link whose target is gone still keeps its target folder watched, so the
            // target coming back is reported instead of unsubscribing the folder.
            Err(error) if is_not_found(absolute, &error) => {
                if std::fs::symlink_metadata(absolute)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
                    && let Some((final_path, _)) = resolve_with_links(absolute)
                {
                    result.links.insert(absolute.into(), final_path);
                }
                return Ok(());
            }
            Err(error) => Err(error),
        }
    };
    let entry = match entry {
        Ok(entry) => entry,
        Err(error) if is_not_found(absolute, &error) => return Ok(()),
        Err(error) => return Err(error),
    };
    if (entry.is_dir() && !directory_in_scope) || (!entry.is_dir() && !file_in_scope) {
        return Ok(());
    }
    // senpi#7796: a symlinked `models.json`/`settings.json[c]`/`keybindings.json` in the agent dir is
    // followed to its regular-file target and watched there, so a changed target (or a replaced link)
    // reloads like the file itself would. Only a file target is followed: a link to a directory or a
    // dangling link stays unwatched, as before.
    if entry.is_symlink() {
        let target_is_file = std::fs::metadata(absolute).is_ok_and(|target| target.is_file());
        let target_is_missing = std::fs::metadata(absolute).is_err();
        if target_is_file {
            result.hashes.insert(absolute.into(), hash_file(absolute)?);
        }
        if (target_is_file || target_is_missing)
            && let Some((final_path, _)) = resolve_with_links(absolute)
        {
            result.links.insert(absolute.into(), final_path);
        }
        return Ok(());
    }
    if !non_root
        && entry.is_file()
        && std::fs::symlink_metadata(absolute).is_ok_and(|meta| meta.file_type().is_symlink())
        && let Some((final_path, _)) = resolve_with_links(absolute)
    {
        result.links.insert(absolute.into(), final_path);
    }
    if entry.is_file() {
        result.hashes.insert(absolute.into(), hash_file(absolute)?);
        return Ok(());
    }
    if !entry.is_dir() {
        return Ok(());
    }
    let allowed = non_root && explicitly_allowed(target, relative);
    if allowed {
        result.allowed_directories.insert(absolute.into());
    }
    if non_root
        && (target.kind == WatchKind::Dir
            || relative
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
                && !allowed)
    {
        return Ok(());
    }
    result.scanned_directories.insert(absolute.into());
    for child in std::fs::read_dir(absolute)? {
        let child = child?;
        if child.file_name() == "node_modules" || child.file_name() == ".git" {
            continue;
        }
        let child_relative = relative.join(child.file_name());
        // senpi#7796: a symlink is not skipped outright - scan_entry follows a file link to its regular
        // target (and leaves a directory or dangling link unwatched), so the follow applies to a link
        // found inside a watched directory too, not only to a target that is itself the root.
        if !child.file_type()?.is_symlink()
            && child.file_type()?.is_dir()
            && child.file_name().to_string_lossy().starts_with('.')
            && !explicitly_allowed(target, &child_relative)
        {
            continue;
        }
        scan_path(
            target,
            &child.path(),
            &child_relative,
            result,
            on_error,
            hash_file,
        )?;
    }
    Ok(())
}

enum LinkPart {
    Parent,
    Name(std::ffi::OsString),
}
fn link_parts(path: &Path) -> Vec<LinkPart> {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => None,
            std::path::Component::CurDir => None,
            std::path::Component::ParentDir => Some(LinkPart::Parent),
            std::path::Component::Normal(name) => Some(LinkPart::Name(name.to_os_string())),
        })
        .collect()
}
/// Where a symlink leads, following every link in the chain and applying `..` after the links it
/// reaches, without requiring the final target to exist. Returns the final path and every link path
/// the resolution passed through.
fn resolve_with_links(link: &Path) -> Option<(PathBuf, Vec<PathBuf>)> {
    let absolute = if link.is_absolute() {
        link.to_path_buf()
    } else {
        std::path::absolute(link).ok()?
    };
    let mut root = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                root.push(component.as_os_str());
            }
            _ => break,
        }
    }
    let parts = link_parts(&absolute);
    let last = parts.len().saturating_sub(1);
    // Only the link itself and the chain reached through its target are hops. A symlink above the
    // link (a symlinked workspace root, macOS `/tmp -> private/tmp`) is resolved for the final path
    // but not tracked as a hop, so its parent is never watched.
    let mut pending: std::collections::VecDeque<(LinkPart, bool)> = parts
        .into_iter()
        .enumerate()
        .map(|(index, part)| (part, index == last))
        .collect();
    let mut resolved: Vec<std::ffi::OsString> = Vec::new();
    let mut hops: Vec<PathBuf> = Vec::new();
    while let Some((part, tracked)) = pending.pop_front() {
        let name = match part {
            LinkPart::Parent => {
                resolved.pop();
                continue;
            }
            LinkPart::Name(name) => name,
        };
        let mut candidate = root.clone();
        candidate.extend(&resolved);
        candidate.push(&name);
        if hops.len() < 40
            && std::fs::symlink_metadata(&candidate)
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            if tracked {
                hops.push(candidate.clone());
            }
            let target = std::fs::read_link(&candidate).ok()?;
            let mut parts = link_parts(&target);
            if target.is_absolute() {
                resolved.clear();
                root.clear();
                for component in target.components() {
                    match component {
                        std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                            root.push(component.as_os_str());
                        }
                        _ => break,
                    }
                }
            }
            for part in parts.drain(..).rev() {
                pending.push_front((part, tracked));
            }
            continue;
        }
        resolved.push(name);
    }
    let mut final_path = root;
    final_path.extend(&resolved);
    Some((maho_core::paths::strip_verbatim_prefix(final_path), hops))
}

/// Canonicalizes the longest existing ancestor of `path` and keeps any missing tail, so two
/// spellings of the same directory (through a symlinked ancestor) compare equal.
fn normalized_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut missing = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            missing.push(name.to_os_string());
        }
        if let Ok(mut canonical) = std::fs::canonicalize(parent) {
            for name in missing.into_iter().rev() {
                canonical.push(name);
            }
            return canonical;
        }
        current = parent;
    }
    path.to_path_buf()
}

/// Whether a directory's identity is tracked to notice one replaced at the same path. macOS watches
/// follow the path, so nothing is told apart there.
pub(crate) fn tracks_directory_identity() -> bool {
    cfg!(all(unix, not(target_os = "macos")))
}

/// Tells a directory from another one now at the same path: device, inode and birth time
/// (senpi 08cd813590).
pub(crate) fn directory_identity(metadata: &std::fs::Metadata) -> Option<String> {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::fs::MetadataExt;
        let created = metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_millis());
        Some(format!("{}:{}:{}", metadata.dev(), metadata.ino(), created))
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        let _ = metadata;
        None
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn named_entries_cover_cross_target_links_into_an_allow_listed_directory() {
        let root = tempfile::tempdir().unwrap();
        let watched = root.path().join("watched");
        let links = root.path().join("links");
        std::fs::create_dir_all(&watched).unwrap();
        std::fs::create_dir_all(&links).unwrap();
        std::fs::write(watched.join("allowed.json"), "one").unwrap();
        std::fs::write(watched.join("other.json"), "one").unwrap();
        std::os::unix::fs::symlink(watched.join("other.json"), links.join("link.json")).unwrap();
        let engine = ConfigReloadWatchEngine::new(vec![
            WatchTarget {
                id: "watched".into(),
                kind: WatchKind::Dir,
                path: watched.clone(),
                allow_list: Some(vec!["allowed.json".into()]),
                filter: None,
                directory_filter: None,
            },
            WatchTarget {
                id: "links".into(),
                kind: WatchKind::Dir,
                path: links,
                allow_list: None,
                filter: None,
                directory_filter: None,
            },
        ])
        .unwrap();
        let entries = engine
            .named_entries_with_links(&watched)
            .expect("allow-listed directory keeps an entry filter");
        assert!(entries.contains(&PathBuf::from("allowed.json")));
        assert!(entries.contains(&PathBuf::from("other.json")));
    }

    #[test]
    fn named_entries_cover_same_directory_link_targets() {
        let root = tempfile::tempdir().unwrap();
        let watched = root.path().join("watched");
        std::fs::create_dir(&watched).unwrap();
        std::fs::write(watched.join("settings.local.json"), "one").unwrap();
        std::os::unix::fs::symlink(
            watched.join("settings.local.json"),
            watched.join("settings.json"),
        )
        .unwrap();
        let engine = ConfigReloadWatchEngine::new(vec![WatchTarget {
            id: "watched".into(),
            kind: WatchKind::Dir,
            path: watched.clone(),
            allow_list: Some(vec!["settings.json".into()]),
            filter: None,
            directory_filter: None,
        }])
        .unwrap();
        let entries = engine
            .named_entries_with_links(&watched)
            .expect("allow-listed directory keeps an entry filter");
        assert!(entries.contains(&PathBuf::from("settings.json")));
        assert!(entries.contains(&PathBuf::from("settings.local.json")));
    }
}
