//! Successor-side reopen of handover-parked sessions (senpi `host-handover-reopen.ts`, senpi#3282).
//!
//! A successor host reopens exactly the set its predecessor held resident and parked, restoring each with
//! the same durable id. An entry leaves the record only after a successful reopen (crash-safe, at most once).
//! The loop is written against [`HandoverParkedStore`]; the file-backed store over
//! `<daemonDir>/handover-parked/*.json` is `host_handover_parked::FileHandoverParkedStore`.
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    time::Duration,
};
/// The watch budget must outlast a heavily loaded drain.
pub const HANDOVER_PARKED_REOPEN_BUDGET_MS: u64 = 120_000;
pub const HANDOVER_PARKED_REOPEN_POLL_MS: u64 = 250;
pub const HANDOVER_PARKED_REOPEN_MAX_ATTEMPTS: u32 = 8;
pub const HANDOVER_PARKED_REOPEN_QUIET_STREAK: u32 = 8;
pub const HANDOVER_PARKED_PREDECESSOR_POLL_MS: u64 = 2_000;
/// `task_status` values after which a parked session is never reopened.
pub const TERMINAL_TASK_STATUSES: [&str; 6] = [
    "completed",
    "cancelled",
    "error",
    "failed",
    "lost",
    "interrupted",
];
pub use crate::host_handover_parked::HandoverParkedEntry;
/// A refusal from the opener; `session_path_in_use` means the predecessor still holds the path's claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReopenError {
    pub code: Option<String>,
    pub message: String,
}
impl std::fmt::Display for ReopenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// senpi#7426 `servedWhenHostEnded`: only a park written while its session was loaded (`live`, senpi#7020) counts as
/// this watch's to reopen; an absent flag is a plain park (an idle sweep's, an unload's, an older host's) and stays
/// this generation and every later one until a client opens or prompts it.
pub fn served_when_host_ended(entry: &HandoverParkedEntry) -> bool {
    entry.live == Some(true)
}
/// The per-entry parked-session record.
pub trait HandoverParkedStore: Send + Sync {
    /// Every park, a claimed one that a host which died mid-reopen left behind included.
    fn read(&self) -> BoxFuture<'_, Vec<HandoverParkedEntry>>;
    /// One park, revalidated against its own file only (senpi#4791 review): a reopen rechecks just the park it is
    /// restoring, never every other park again.
    fn current(&self, session_path: &str) -> BoxFuture<'_, Option<HandoverParkedEntry>>;
    /// Removes the park, a claimed one included: an explicit close that lands during a reopen is never undone.
    fn clear(&self, session_path: &str) -> BoxFuture<'_, ()>;
    fn drop_if_file_gone(&self, session_path: &str) -> BoxFuture<'_, ()>;
    /// Sets the park aside for its reopen, but only while it is still the park `read` (senpi#4791 review): the
    /// whole record must match, under the store's own lock, so the check and the claim are one step with no window
    /// for an explicit close or a re-park to slip between them. Returns false when the park is gone or has changed.
    /// The park is set aside, not deleted: a host that dies before the reopen ends leaves it for the next one,
    /// which reads it as a park again and claims it.
    fn claim(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, bool>;
    /// The reopen of a claimed park finished or was given up: the park is gone for good.
    fn finish_claim(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, ()>;
    /// Puts a claimed park back as a park (a reopen that failed or was deferred, a draining host, senpi#3485),
    /// unless an explicit close removed it meanwhile or a newer park took its place.
    fn restore(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, ()>;
    /// Rewrites a park as the plain park of a session its host had already put away (senpi#7776), unless the park
    /// changed since `read`; a claimed park a dead host left behind is rewritten too. Returns whether it rewrote.
    fn park_without_work(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, bool>;
}
/// Opens one parked session on this host, refusing with a [`ReopenError`].
pub type ParkedSessionOpener<'a> =
    &'a (dyn Fn(HandoverParkedEntry) -> BoxFuture<'static, Result<(), ReopenError>> + Send + Sync);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InheritedHandover {
    pub pending: usize,
    pub predecessor_draining: bool,
}
/// The host the watch reopens into. `should_reopen` returns false once that host is draining for a
/// handoff: a predecessor's own watch must never consume a park it wrote for its successor.
pub struct ReopenHolder<'a> {
    pub host_instance: String,
    pub host_socket: Option<String>,
    pub should_reopen: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    pub paths: Option<crate::host_daemon_paths::HostDaemonPaths>,
    pub on_progress: Option<&'a (dyn Fn(Option<InheritedHandover>) + Send + Sync)>,
    /// The successor's agent directory, whose retirement store decides what may be restored (senpi#7577).
    pub agent_dir: Option<std::path::PathBuf>,
}
impl ReopenHolder<'_> {
    fn reopening_stopped(&self) -> bool {
        self.should_reopen.is_some_and(|should| !should())
    }
}
pub fn predecessor_alive(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    self_instance: Option<&str>,
) -> bool {
    let entries = match std::fs::read_dir(&paths.generations_dir) {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    for entry in entries.flatten() {
        let instance_id = entry.file_name().to_string_lossy().into_owned();
        if Some(instance_id.as_str()) == self_instance {
            continue;
        }
        let generation = crate::host_daemon_paths::generation_paths(paths, &instance_id);
        let raw = crate::host_daemon_state::read_file_or_undefined(&generation.pid_file)
            .ok()
            .flatten();
        if let Some(pid) = crate::host_daemon_state::parse_json(raw.as_deref())
            .and_then(|record| record.get("pid").and_then(Value::as_u64))
            .and_then(|pid| u32::try_from(pid).ok())
            && crate::host_reservations::process_is_live(pid)
        {
            return true;
        }
        if crate::host_stalled_evidence::host_child_alive(&generation, |line| {
            crate::host_supervisor_log::supervisor_log(&line)
        }) == Some(true)
        {
            return true;
        }
    }
    false
}
/// Parks a PREVIOUS generation left for this one: a park this host wrote itself is for its successor.
async fn inherited_parks(
    store: &dyn HandoverParkedStore,
    holder: Option<&ReopenHolder<'_>>,
) -> Vec<HandoverParkedEntry> {
    store
        .read()
        .await
        .into_iter()
        .filter(|entry| {
            entry.parked_by.is_none()
                || entry.parked_by.as_deref() != holder.map(|holder| holder.host_instance.as_str())
        })
        .collect()
}
/// The terminal `task_status` of an entry: its own overlay key wins, else the session context's.
pub fn terminal_task_status(entry: &HandoverParkedEntry) -> Option<&str> {
    let status = match entry
        .context_overlay
        .as_ref()
        .and_then(Value::as_object)
        .filter(|overlay| overlay.contains_key("task_status"))
    {
        Some(overlay) => overlay.get("task_status"),
        None => entry
            .session_context
            .as_ref()
            .and_then(|context| context.get("task_status")),
    }
    .and_then(Value::as_str)?;
    TERMINAL_TASK_STATUSES.contains(&status).then_some(status)
}
pub async fn reopen_handover_parked_sessions(
    store: &dyn HandoverParkedStore,
    open: ParkedSessionOpener<'_>,
    holder: Option<&ReopenHolder<'_>>,
) -> () {
    let deadline =
        tokio::time::Instant::now() + Duration::from_millis(HANDOVER_PARKED_REOPEN_BUDGET_MS);
    let mut watch = WatchState::default();
    let mut empty_streak = 0u32;
    let mut saw_any_park = false;
    let mut waited_on_predecessor = false;
    let mut final_pass = false;
    // senpi#7609 / #7776: the classifier reads the scheduled prompts from the agent directory. A watch without one
    // proves no park idle, so every park it classifies reopens.
    let mut classify = crate::host_handover_resume_fact::ParkClassifier::new(
        holder.and_then(|holder| holder.agent_dir.as_deref()),
    );
    let report = |pending: usize| {
        if let Some(holder) = holder
            && let Some(on_progress) = holder.on_progress
        {
            let predecessor_draining = holder
                .paths
                .as_ref()
                .is_some_and(|paths| predecessor_alive(paths, Some(&holder.host_instance)));
            on_progress(
                (pending > 0 || predecessor_draining).then_some(InheritedHandover {
                    pending,
                    predecessor_draining,
                }),
            );
        }
    };
    let done = || {
        if let Some(holder) = holder
            && let Some(on_progress) = holder.on_progress
        {
            on_progress(None);
        }
    };
    loop {
        // A draining predecessor must not reopen into its own registry a session it just parked for its successor.
        if holder.is_some_and(ReopenHolder::reopening_stopped) {
            done();
            return;
        }
        classify.begin_pass();
        let parked = inherited_parks(store, holder).await;
        report(
            parked
                .iter()
                .filter(|entry| served_when_host_ended(entry))
                .count(),
        );
        for entry in parked {
            saw_any_park = true;
            reopen_one(store, open, entry, &mut watch, &mut classify, holder).await;
        }
        // A park whose store read proved the store broken ends the whole restore: nothing else can be proven either.
        if watch.stopped {
            done();
            return;
        }
        // A park kept unreadable (senpi#7626) never leaves the record and never becomes reopenable by waiting:
        // it does not count toward completion, and the header is not read again for a park already classified.
        // A park classified as having no work is settled, whether or not its rewrite as a plain park landed.
        let remaining = inherited_parks(store, holder)
            .await
            .iter()
            .filter(|entry| {
                served_when_host_ended(entry)
                    && !watch.unreadable.contains(&entry.session_path)
                    && !matches!(
                        classify.known(&park_identity(entry)),
                        Some(crate::host_handover_resume_fact::ParkClassification::NoWork)
                    )
            })
            .count();
        report(remaining);
        if holder.is_some_and(ReopenHolder::reopening_stopped) {
            done();
            return;
        }
        empty_streak = if remaining == 0 { empty_streak + 1 } else { 0 };
        let settled = (saw_any_park && empty_streak >= HANDOVER_PARKED_REOPEN_QUIET_STREAK)
            || tokio::time::Instant::now() >= deadline;
        if !settled {
            tokio::time::sleep(Duration::from_millis(HANDOVER_PARKED_REOPEN_POLL_MS)).await;
            continue;
        }
        if holder
            .and_then(|holder| holder.paths.as_ref())
            .is_some_and(|paths| {
                predecessor_alive(paths, holder.map(|holder| holder.host_instance.as_str()))
            })
        {
            waited_on_predecessor = true;
            tokio::time::sleep(Duration::from_millis(HANDOVER_PARKED_PREDECESSOR_POLL_MS)).await;
            continue;
        }
        if waited_on_predecessor && !final_pass {
            final_pass = true;
            continue;
        }
        done();
        return;
    }
}
/// One watch's own state: what it already tried, what it must not reopen, and the proofs it already logged.
#[derive(Default)]
struct WatchState {
    attempts: HashMap<String, u32>,
    held_polls: HashMap<String, u32>,
    /// Parked session paths kept shut for this watch (an identity that names no marker, a refusal for the park alone).
    unreadable: HashSet<String>,
    /// The repair hints already logged for a park with a damaged marker: the read is retried every pass, the line is
    /// not repeated (`(session path, marker)`).
    logged_markers: HashSet<(String, std::path::PathBuf)>,
    /// A park whose retirement read found the store itself broken ends this watch (`retirement_store_unavailable`).
    stopped: bool,
    /// Parks with no work whose rewrite as a plain park did not land, logged once per watch (by session path).
    unrewritten: HashSet<String>,
}

async fn reopen_one(
    store: &dyn HandoverParkedStore,
    open: ParkedSessionOpener<'_>,
    entry: HandoverParkedEntry,
    watch: &mut WatchState,
    classify: &mut crate::host_handover_resume_fact::ParkClassifier,
    holder: Option<&ReopenHolder<'_>>,
) {
    if let Some(status) = terminal_task_status(&entry) {
        store.clear(&entry.session_path).await;
        eprintln!(
            "senpi rpc successor dropped a terminal parked session ({status}): {}",
            entry.session_path
        );
        return;
    }
    store.drop_if_file_gone(&entry.session_path).await;
    if !std::path::Path::new(&entry.session_path).exists() {
        eprintln!(
            "senpi rpc successor dropped a parked session whose file is gone: {}",
            entry.session_path
        );
        return;
    }
    // senpi#7626: an identity that is not a session id is refused for that park alone: it is kept, never reopened
    // unproven, logged once per watch, and the other parks are still reopened. It stays recorded, so the loop
    // excludes it from its completion count instead of waiting out the budget.
    if watch.unreadable.contains(&entry.session_path) {
        return;
    }
    if let Some(id) = unreadable_parked_identity(&entry) {
        watch.unreadable.insert(entry.session_path.clone());
        eprintln!(
            "senpi rpc successor kept parked session {} closed: its session id {id:?} is not a valid session id",
            entry.session_path
        );
        return;
    }
    // senpi#4791: an explicit close clears the park without telling this watch, and a park written again for the same
    // path is a different park: revalidate only THIS park against its own file, so neither is reopened from the stale
    // read (senpi#4791 review: a single recheck, not the whole list again).
    let current = store.current(&entry.session_path).await;
    let Some(current) = current else {
        return;
    };
    if park_identity(&current) != park_identity(&entry) {
        return;
    }
    // oh-my-openagent#16533: a live standalone process (a TUI) runs this session: it is that process's, not this host's
    // to restore, and a park kept for it would be offered to every later start again. A holder read that fails keeps
    // the park for the next pass rather than opening it blind.
    // A draining predecessor's holder is this endpoint's own generation, not a standalone terminal: the
    // family pids keep the park for the `session_path_in_use` retry (senpi#9943). A reused pid is not family.
    let family_paths = holder.and_then(|holder| holder.paths.clone());
    match crate::session_held::held_by_standalone_process(
        &entry.session_path,
        entry.durable_session_id.as_deref(),
        || async move {
            family_paths
                .map(|paths| crate::host_reservations::daemon_holder_pids(&paths, None))
                .unwrap_or_default()
        },
    )
    .await
    {
        Ok(false) => {}
        Ok(true) => {
            store.clear(&entry.session_path).await;
            eprintln!(
                "senpi rpc successor dropped parked session {}: a live standalone process holds it",
                entry.session_path
            );
            return;
        }
        Err(error) => {
            eprintln!(
                "senpi rpc successor kept parked session {}: unable to inspect session holders: {error}",
                entry.session_path
            );
            return;
        }
    }
    // senpi#7426: a session its host had put away stays parked until a client opens it.
    if !served_when_host_ended(&entry) {
        return;
    }
    // senpi#7577: a retired session is never restored - its park is cleared instead of reopened. A park whose
    // identity was never recorded is left to the open below, as it always was: a header that is not durable yet is
    // the open's to settle, not a reason to keep the park shut for the whole watch.
    if let Some(agent_dir) = holder.and_then(|holder| holder.agent_dir.as_deref())
        && let Some(id) = maho_core::session_retirement::session_id_from_file(&entry.session_path)
            .or_else(|| entry.durable_session_id.clone())
    {
        match maho_core::session_retirement::read_session_retirement_for_repair(agent_dir, &id) {
            Ok(Some(_)) => {
                store.clear(&entry.session_path).await;
                return;
            }
            Ok(None) => {}
            // A broken store is nobody's park: the whole restore stops until the operator repairs it.
            Err(
                fault @ maho_core::session_retirement::RetirementFault::StoreUnavailable { .. },
            ) => {
                let why = maho_core::session_retirement::describe_retirement_failure(&fault);
                eprintln!(
                    "senpi rpc successor stopped reopening parked sessions: {}",
                    why.host_log
                );
                watch.stopped = true;
                return;
            }
            // A damaged marker is this poll's refusal only: the operator's repair (`repair_retirement_marker`) is
            // read again on the next pass, so a transient read failure never shuts a park for the whole watch. It
            // is logged once, not once per poll.
            Err(maho_core::session_retirement::RetirementFault::MarkerUnavailable { marker }) => {
                if watch
                    .logged_markers
                    .insert((entry.session_path.clone(), marker.clone()))
                {
                    let why = maho_core::session_retirement::describe_retirement_failure(
                        &maho_core::session_retirement::RetirementFault::MarkerUnavailable {
                            marker: marker.clone(),
                        },
                    );
                    eprintln!(
                        "senpi rpc successor could not read parked session {} retirement: {} (retrying)",
                        entry.session_path, why.host_log
                    );
                }
                // This park stays for the next pass, and the others still reopen now.
                return;
            }
            // Any other refusal for this identity alone: kept, never reopened unproven.
            Err(fault) => {
                let why = maho_core::session_retirement::describe_retirement_failure(&fault);
                eprintln!(
                    "senpi rpc successor kept parked session {} closed: {}",
                    entry.session_path, why.host_log
                );
                watch.unreadable.insert(entry.session_path.clone());
                return;
            }
        }
    }
    // senpi#7609 / #7776: a live park is reopened only when its records on disk show work to resume, or cannot
    // prove there is none. Any other one is rewritten as a plain park, as if its host had idle-swept it. This runs
    // after the retirement check above: a retired session's park is cleared, not kept as a plain park.
    let identity = park_identity(&entry);
    let verdict = classify.known(&identity).cloned().unwrap_or_else(|| {
        let id = entry
            .durable_session_id
            .clone()
            .or_else(|| parked_header_id(&entry.session_path));
        classify.classify(&entry.session_path, id.as_deref(), &identity)
    });
    if verdict == crate::host_handover_resume_fact::ParkClassification::NoWork {
        // Whether or not the rewrite landed, the watch has nothing to reopen here. One that did not (the park changed
        // since this pass read it, or could not be written) is read again next pass, and logged once.
        if !store.park_without_work(&entry).await
            && watch.unrewritten.insert(entry.session_path.clone())
        {
            eprintln!(
                "senpi rpc successor left parked session {} as it was: its park changed since this pass read it, or could not be rewritten as a plain park",
                entry.session_path
            );
        }
        return;
    }
    // senpi#4791: the claim sets the park aside in the same locked step that proves it is still the park this pass
    // read (the whole record), so an explicit close or a re-park between the read and the open cannot be reopened
    // from the stale read. The park is claimed, not deleted: a host that dies during the open leaves it for the next
    // one, and an explicit close during the open removes it, so the restore below never revives a closed park.
    if !store.claim(&entry).await {
        return;
    }
    let path = entry.session_path.clone();
    match open(entry.clone()).await {
        Ok(()) => {
            // The host started draining while this reopen was in flight: keep the record so the successor still
            // reopens it (senpi#3485), by putting the claimed park back unchanged. An open that already dropped the
            // record leaves the reopened session to the drain's own park.
            if holder.is_some_and(ReopenHolder::reopening_stopped) {
                store.restore(&entry).await;
            } else {
                store.finish_claim(&entry).await;
            }
        }
        Err(cause) => {
            // `session_path_in_use` is the predecessor still holding the path's claim: the park is waiting, not
            // failing, so it is retried and NOT counted toward the attempt cap.
            if cause.code.as_deref() == Some("session_path_in_use") {
                store.restore(&entry).await;
                let polls = watch.held_polls.entry(path.clone()).or_insert(0);
                *polls += 1;
                if *polls == 1 || (*polls).is_multiple_of(40) {
                    eprintln!(
                        "senpi rpc successor reopen parked session {path} waiting on the holder: {cause}"
                    );
                }
                return;
            }
            let tried = watch.attempts.entry(path.clone()).or_insert(0);
            *tried += 1;
            if *tried >= HANDOVER_PARKED_REOPEN_MAX_ATTEMPTS {
                eprintln!(
                    "senpi rpc successor gave up reopening parked session {path} after {tried} attempts: {cause}"
                );
                store.finish_claim(&entry).await;
                return;
            }
            store.restore(&entry).await;
            eprintln!("senpi rpc successor reopen parked session {path} failed: {cause}");
        }
    }
}
/// What a watch keeps its verdict of one park under: the path, the host that wrote the park and its durable session.
/// A park written again for the same path by another writer is a new identity (senpi `parkIdentity`).
fn park_identity(entry: &HandoverParkedEntry) -> String {
    format!(
        "{}\u{0}{}\u{0}{}",
        entry.session_path,
        entry.parked_by.as_deref().unwrap_or_default(),
        entry.durable_session_id.as_deref().unwrap_or_default()
    )
}
/// The park's identity (its recorded durable id, then its transcript's header id) when it is not a valid session id.
fn unreadable_parked_identity(entry: &HandoverParkedEntry) -> Option<String> {
    [
        entry.durable_session_id.clone(),
        parked_header_id(&entry.session_path),
    ]
    .into_iter()
    .flatten()
    .find(|id| !crate::session_registry::is_valid_session_id(id))
}
/// Every transcript path whose header was read, so a test counts the reads of its own path whatever else runs.
#[cfg(test)]
static HEADER_READS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn parked_header_reads(session_path: &str) -> usize {
    HEADER_READS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|path| path.as_str() == session_path)
        .count()
}

/// The id the transcript's first line, its `session` header, names; `None` without a readable header.
fn parked_header_id(session_path: &str) -> Option<String> {
    #[cfg(test)]
    HEADER_READS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(session_path.to_owned());
    use std::io::BufRead;
    let file = std::fs::File::open(session_path).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(file).read_line(&mut line).ok()?;
    let header: Value = serde_json::from_str(line.trim_end()).ok()?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    header.get("id").and_then(Value::as_str).map(str::to_owned)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    // The file store's claim protocol in memory: `claimed` holds the parks set aside for a reopen, `cleared` the
    // paths whose park left the record for good.
    #[derive(Default)]
    struct MemoryStore {
        entries: Mutex<Vec<HandoverParkedEntry>>,
        claimed: Mutex<Vec<HandoverParkedEntry>>,
        cleared: Mutex<Vec<String>>,
        // Set to make every rewrite as a plain park fail, as a park that changed or cannot be written does.
        refuse_rewrite: AtomicBool,
    }
    fn locked<T>(cell: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        cell.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    impl HandoverParkedStore for MemoryStore {
        fn read(&self) -> BoxFuture<'_, Vec<HandoverParkedEntry>> {
            Box::pin(async {
                let mut parks = locked(&self.entries).clone();
                for park in locked(&self.claimed).iter() {
                    if parks
                        .iter()
                        .all(|other| other.session_path != park.session_path)
                    {
                        parks.push(park.clone());
                    }
                }
                parks
            })
        }
        fn current(&self, session_path: &str) -> BoxFuture<'_, Option<HandoverParkedEntry>> {
            let path = session_path.to_owned();
            Box::pin(async move {
                if let Some(entry) = locked(&self.entries)
                    .iter()
                    .find(|park| park.session_path == path)
                    .cloned()
                {
                    return Some(entry);
                }
                locked(&self.claimed)
                    .iter()
                    .find(|park| park.session_path == path)
                    .cloned()
            })
        }
        fn clear(&self, session_path: &str) -> BoxFuture<'_, ()> {
            let path = session_path.to_owned();
            Box::pin(async move {
                locked(&self.entries).retain(|entry| entry.session_path != path);
                locked(&self.claimed).retain(|entry| entry.session_path != path);
                locked(&self.cleared).push(path);
            })
        }
        fn drop_if_file_gone(&self, _: &str) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
        fn claim(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, bool> {
            let read = read.clone();
            Box::pin(async move {
                let mut entries = locked(&self.entries);
                let position = entries
                    .iter()
                    .position(|park| park.session_path == read.session_path);
                if let Some(position) = position {
                    if entries[position] != read {
                        return false;
                    }
                    locked(&self.claimed).push(entries.remove(position));
                    return true;
                }
                locked(&self.claimed).contains(&read)
            })
        }
        fn finish_claim(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, ()> {
            let path = read.session_path.clone();
            Box::pin(async move {
                locked(&self.claimed).retain(|park| park.session_path != path);
                locked(&self.cleared).push(path);
            })
        }
        fn restore(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, ()> {
            let path = read.session_path.clone();
            Box::pin(async move {
                let position = locked(&self.claimed)
                    .iter()
                    .position(|park| park.session_path == path);
                let Some(position) = position else {
                    return;
                };
                let park = locked(&self.claimed).remove(position);
                let mut entries = locked(&self.entries);
                if entries.iter().all(|other| other.session_path != path) {
                    entries.push(park);
                }
            })
        }
        // The file store's rewrite: only the park `read`, plain (no `live` flag), and a claimed one is put back in the
        // record as a park again.
        fn park_without_work(&self, read: &HandoverParkedEntry) -> BoxFuture<'_, bool> {
            let read = read.clone();
            Box::pin(async move {
                if self.refuse_rewrite.load(Ordering::SeqCst) {
                    return false;
                }
                let plain = HandoverParkedEntry {
                    live: None,
                    ..read.clone()
                };
                let mut entries = locked(&self.entries);
                if let Some(position) = entries
                    .iter()
                    .position(|park| park.session_path == read.session_path)
                {
                    if entries[position] != read {
                        return false;
                    }
                    entries[position] = plain;
                    return true;
                }
                let mut claimed = locked(&self.claimed);
                let Some(position) = claimed.iter().position(|park| *park == read) else {
                    return false;
                };
                claimed.remove(position);
                entries.push(plain);
                true
            })
        }
    }
    fn entry(path: &str) -> HandoverParkedEntry {
        HandoverParkedEntry {
            session_path: path.into(),
            live: Some(true),
            ..Default::default()
        }
    }
    // Review HIGH 1/8: a watch whose parks are all unreadable settles promptly (it does not wait out the budget),
    // and the unreadable header is classified once, not re-read on every poll.
    #[tokio::test]
    async fn a_watch_of_only_unreadable_parks_settles_promptly_and_reads_the_header_once() {
        let temp = tempfile::tempdir().unwrap();
        let malformed = temp.path().join("malformed.jsonl");
        std::fs::write(
            &malformed,
            "{\"type\":\"session\",\"version\":3,\"id\":\"../bad id\",\"cwd\":\"/\"}\n",
        )
        .unwrap();
        let malformed = malformed.to_string_lossy().into_owned();
        let store = MemoryStore::default();
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry(&malformed));
        let opener = |_: HandoverParkedEntry| {
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        reopen_handover_parked_sessions(&store, &opener, None).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(20),
            "settled after {elapsed:?}"
        );
        assert_eq!(parked_header_reads(&malformed), 1);
        assert_eq!(
            store
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
    }

    // Review MEDIUM 2: a park rewritten with different launch choices since the pass read it is not claimed, so the
    // stale entry is never reopened.
    #[tokio::test]
    async fn a_park_rewritten_with_other_choices_is_not_claimed() {
        let store = MemoryStore::default();
        let mut read = entry("/w/s.jsonl");
        read.thinking_level = Some("low".into());
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry("/w/s.jsonl"));
        assert!(!store.claim(&read).await);
        let mut current = entry("/w/s.jsonl");
        assert!(store.claim(&current).await);
        current.thinking_level = Some("high".into());
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(current.clone());
        assert!(!store.claim(&read).await);
    }

    const WORK_ID: &str = "76090000-0000-4000-8000-0000000000a1";
    const LATE_ID: &str = "76090000-0000-4000-8000-0000000000a2";

    // A transcript as a killed host leaves it: the header, then one `session-lifecycle` record in `state` (`done` has
    // nothing to resume, `running` is a run still to finish).
    fn transcript(dir: &std::path::Path, name: &str, id: &str, state: &str) -> String {
        let record = serde_json::json!({
            "type": "custom",
            "customType": "session-lifecycle",
            "data": {
                "sessionId": id, "state": state, "seq": 2, "epoch": 1, "epochOrigin": "human",
                "humanInputRevision": 1, "selfSettleEligible": true, "runPaused": false,
                "since": "2026-11-29T00:00:00.000Z", "role": "root", "rootSessionId": id,
                "persisted": true, "runActive": false, "epochSealed": true,
                "waitingOn": {"children": 0, "background": [], "human": []}
            },
            "id": "e0000000", "parentId": null, "timestamp": "2026-11-29T00:00:00.000Z"
        });
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\"}}\n{record}\n"),
        )
        .unwrap();
        path.to_string_lossy().into_owned()
    }

    fn successor(agent_dir: Option<std::path::PathBuf>) -> ReopenHolder<'static> {
        ReopenHolder {
            host_instance: "successor".into(),
            host_socket: None,
            should_reopen: None,
            paths: None,
            on_progress: None,
            agent_dir,
        }
    }

    // senpi#7426: only a park written while its session was loaded is this watch's to reopen. An absent flag is an
    // idle sweep's or an unload's park: it is neither classified nor reopened, whatever its records say.
    #[tokio::test]
    async fn a_plain_park_is_left_alone_even_when_its_records_show_work() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let absent = transcript(temp.path(), "absent.jsonl", WORK_ID, "running");
        let unset = transcript(temp.path(), "unset.jsonl", LATE_ID, "running");
        let mut plain = entry(&absent);
        plain.live = None;
        let mut put_away = entry(&unset);
        put_away.live = Some(false);
        let store = MemoryStore::default();
        locked(&store.entries).extend([plain.clone(), put_away.clone()]);
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let holder = successor(Some(agent_dir));
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert!(locked(&opened).is_empty());
        assert_eq!(locked(&store.entries).as_slice(), [plain, put_away]);
        assert!(locked(&store.cleared).is_empty());
    }

    // senpi#7609: a live park whose records show nothing to resume is rewritten as a plain park, not reopened.
    #[tokio::test]
    async fn a_live_park_with_nothing_to_resume_is_left_as_a_plain_park() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let path = transcript(temp.path(), "idle.jsonl", WORK_ID, "done");
        let store = MemoryStore::default();
        locked(&store.entries).push(entry(&path));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let holder = successor(Some(agent_dir));
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert!(locked(&opened).is_empty());
        assert_eq!(
            locked(&store.entries).as_slice(),
            [HandoverParkedEntry {
                live: None,
                ..entry(&path)
            }]
        );
        assert!(locked(&store.cleared).is_empty());
    }

    // senpi#7609: a live park with a run still to finish is reopened.
    #[tokio::test]
    async fn a_live_park_with_a_run_to_finish_is_reopened() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let path = transcript(temp.path(), "busy.jsonl", WORK_ID, "running");
        let store = MemoryStore::default();
        locked(&store.entries).push(entry(&path));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let holder = successor(Some(agent_dir));
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert_eq!(locked(&opened).as_slice(), std::slice::from_ref(&path));
        assert!(locked(&store.entries).is_empty());
        assert_eq!(locked(&store.cleared).as_slice(), [path]);
    }

    // senpi#9943: a park held by this endpoint's own generation (its host child) is family, not a standalone
    // terminal, so the successor reopens it instead of dropping the park.
    #[tokio::test]
    async fn a_park_held_by_this_endpoints_own_generation_is_reopened() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let path = transcript(temp.path(), "family.jsonl", WORK_ID, "running");
        let foreign = crate::session_held::test_support::plant_foreign_holder(&path, WORK_ID).await;
        let socket = agent_dir.join("host.sock").to_string_lossy().into_owned();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, &agent_dir);
        let generation = crate::host_daemon_paths::generation_paths(&paths, "successor");
        std::fs::create_dir_all(&generation.dir).unwrap();
        let os_start = match crate::host_child_observation::observe_process(foreign.pid()) {
            crate::host_child_observation::ProcessObservation::Present { os_start, .. } => {
                Some(os_start)
            }
            _ => None,
        };
        std::fs::write(
            &generation.child_pid_file,
            serde_json::json!({
                "pid": foreign.pid(),
                "processStartTime": crate::host_reservations::read_process_start_time(foreign.pid()),
                "osStart": os_start,
            })
            .to_string(),
        )
        .unwrap();
        let store = MemoryStore::default();
        locked(&store.entries).push(entry(&path));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let holder = ReopenHolder {
            host_instance: "successor".into(),
            host_socket: None,
            should_reopen: None,
            paths: Some(paths),
            on_progress: None,
            agent_dir: Some(agent_dir),
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert_eq!(locked(&opened).as_slice(), std::slice::from_ref(&path));
        assert!(locked(&store.entries).is_empty());
        assert_eq!(locked(&store.cleared).as_slice(), [path]);
    }

    // senpi#7577: a retired session's park is cleared even when its records show nothing to resume; it is not kept as
    // a plain park for ever.
    #[tokio::test]
    async fn a_retired_live_park_is_cleared_instead_of_left_as_a_plain_park() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        let retired = agent_dir.join("retired-sessions");
        std::fs::create_dir_all(&retired).unwrap();
        std::fs::write(
            retired.join(format!("{WORK_ID}.json")),
            r#"{"version":1,"retiredAt":"2026-12-14T00:00:00.000Z","reason":"requested"}"#,
        )
        .unwrap();
        let path = transcript(temp.path(), "retired.jsonl", WORK_ID, "done");
        let store = MemoryStore::default();
        locked(&store.entries).push(entry(&path));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let holder = successor(Some(agent_dir));
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert!(locked(&opened).is_empty());
        assert!(locked(&store.entries).is_empty());
        assert_eq!(locked(&store.cleared).as_slice(), [path]);
    }

    // A park with nothing to resume whose rewrite does not land (it changed since the read, or cannot be written) is
    // still settled: it does not hold the watch open until its budget ends.
    #[tokio::test]
    async fn a_park_whose_rewrite_does_not_land_does_not_hold_the_watch_open() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let path = transcript(temp.path(), "idle.jsonl", WORK_ID, "done");
        let store = MemoryStore::default();
        store.refuse_rewrite.store(true, Ordering::SeqCst);
        locked(&store.entries).push(entry(&path));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let holder = successor(Some(agent_dir));
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "settled after {:?}",
            started.elapsed()
        );
        assert!(locked(&opened).is_empty());
        assert_eq!(locked(&store.entries).as_slice(), [entry(&path)]);
    }

    // A claimed park a dead host left behind, whose records show nothing to resume, is left as a plain park too: it is
    // not left claimed for ever.
    #[tokio::test]
    async fn a_claimed_park_with_nothing_to_resume_is_left_as_a_plain_park() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let path = transcript(temp.path(), "idle.jsonl", WORK_ID, "done");
        let store = MemoryStore::default();
        locked(&store.claimed).push(entry(&path));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let holder = successor(Some(agent_dir));
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert!(locked(&opened).is_empty());
        assert!(locked(&store.claimed).is_empty());
        assert_eq!(
            locked(&store.entries).as_slice(),
            [HandoverParkedEntry {
                live: None,
                ..entry(&path)
            }]
        );
    }

    // senpi#7609: what the records cannot prove idle counts as work. A scheduled-prompt store with a record that
    // cannot be read reopens a session whose file shows nothing to resume.
    #[tokio::test]
    async fn a_park_is_reopened_when_the_scheduled_prompts_cannot_be_read() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        let pending = agent_dir.join("schedule").join("pending");
        std::fs::create_dir_all(&pending).unwrap();
        std::fs::write(pending.join("sch_000000000000.json"), "{not json").unwrap();
        let path = transcript(temp.path(), "idle.jsonl", WORK_ID, "done");
        let store = MemoryStore::default();
        locked(&store.entries).push(entry(&path));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let holder = successor(Some(agent_dir));
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert_eq!(locked(&opened).as_slice(), [path]);
        assert!(locked(&store.entries).is_empty());
    }

    // A watch with no agent directory cannot read the scheduled prompts, so it proves no park idle: it reopens what
    // its file shows nothing to resume for, and reads no directory it was not given.
    #[tokio::test]
    async fn a_watch_without_an_agent_dir_reopens_a_park_it_cannot_prove_idle() {
        let temp = tempfile::tempdir().unwrap();
        let path = transcript(temp.path(), "idle.jsonl", WORK_ID, "done");
        let store = MemoryStore::default();
        locked(&store.entries).push(entry(&path));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, None).await;
        assert_eq!(locked(&opened).as_slice(), [path]);
        assert!(locked(&store.entries).is_empty());
    }

    // senpi#7609: the scheduled prompts are listed once per pass, not once per watch: a prompt scheduled after an
    // earlier pass listed them still counts for a park that arrives in a later one (a draining predecessor parks its
    // sessions over time).
    #[tokio::test]
    async fn a_prompt_scheduled_after_an_earlier_pass_still_counts_for_a_park_that_arrives_later() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let first = transcript(temp.path(), "first.jsonl", WORK_ID, "done");
        let late = transcript(temp.path(), "late.jsonl", LATE_ID, "done");
        let store = MemoryStore::default();
        locked(&store.entries).push(entry(&first));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            locked(&seen).push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        // `should_reopen` runs at the top of a pass and again once its parks are counted: its second call is the end of
        // the first pass, where the late park and its prompt appear.
        let calls = AtomicUsize::new(0);
        let schedule = agent_dir.clone();
        let late_park = entry(&late);
        let should = || {
            if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                maho_core::schedule::store::create_scheduled_job(
                    &maho_core::schedule::store::schedule_dir(&schedule),
                    maho_core::schedule::store::NewScheduledJob {
                        session_id: LATE_ID.to_owned(),
                        session_file: None,
                        cwd: "/".to_owned(),
                        prompt: "check the deploy".to_owned(),
                        due_at: 1_900_000_000_000,
                        every_ms: None,
                        permissions: Default::default(),
                    },
                    1_800_000_000_000,
                )
                .unwrap();
                locked(&store.entries).push(late_park.clone());
            }
            true
        };
        let holder = ReopenHolder {
            host_instance: "successor".into(),
            host_socket: None,
            should_reopen: Some(&should as &(dyn Fn() -> bool + Send + Sync)),
            paths: None,
            on_progress: None,
            agent_dir: Some(agent_dir.clone()),
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert_eq!(locked(&opened).as_slice(), [late]);
        assert_eq!(
            locked(&store.entries).as_slice(),
            [HandoverParkedEntry {
                live: None,
                ..entry(&first)
            }]
        );
    }

    #[test]
    fn overlay_task_status_wins_over_the_session_context() {
        let mut parked = entry("p");
        parked.session_context = Some(serde_json::json!({"task_status":"completed"}));
        assert_eq!(terminal_task_status(&parked), Some("completed"));
        parked.context_overlay = Some(serde_json::json!({"task_status":"running"}));
        assert_eq!(terminal_task_status(&parked), None);
        parked.context_overlay = Some(serde_json::json!({"task_status":"lost"}));
        assert_eq!(terminal_task_status(&parked), Some("lost"));
        parked.context_overlay = Some(serde_json::json!({"other":1}));
        assert_eq!(terminal_task_status(&parked), Some("completed"));
        parked.session_context = Some(serde_json::json!({"task_status":7}));
        assert_eq!(terminal_task_status(&parked), None);
    }
    #[tokio::test]
    async fn a_terminal_parked_session_is_cleared_without_opening() {
        let store = MemoryStore::default();
        let mut parked = entry("/nonexistent/terminal.jsonl");
        parked.session_context = Some(serde_json::json!({"task_status":"failed"}));
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(parked);
        let opened = Arc::new(AtomicUsize::new(0));
        let counter = opened.clone();
        let opener = move |_: HandoverParkedEntry| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, None).await;
        assert_eq!(opened.load(Ordering::SeqCst), 0);
        assert_eq!(
            store
                .cleared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            ["/nonexistent/terminal.jsonl"]
        );
    }
    // senpi#7626: a parked transcript whose header id is not a valid session id is kept parked and never opened, and
    // the other parks are still reopened.
    #[tokio::test]
    async fn a_park_with_an_invalid_header_id_is_kept_and_the_others_still_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let malformed = temp.path().join("malformed.jsonl");
        let active = temp.path().join("active.jsonl");
        std::fs::write(
            &malformed,
            "{\"type\":\"session\",\"version\":3,\"id\":\"../bad id\",\"cwd\":\"/\"}\n",
        )
        .unwrap();
        std::fs::write(
            &active,
            "{\"type\":\"session\",\"version\":3,\"id\":\"good-id\",\"cwd\":\"/\"}\n",
        )
        .unwrap();
        let malformed = malformed.to_string_lossy().into_owned();
        let active = active.to_string_lossy().into_owned();
        let store = MemoryStore::default();
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([entry(&malformed), entry(&active)]);
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, None).await;
        assert_eq!(
            opened
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            [active]
        );
        let kept: Vec<String> = store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|parked| parked.session_path.clone())
            .collect();
        assert_eq!(kept, [malformed]);
    }
    /// senpi#7626: a damaged marker is this poll's refusal, not the watch's. The park is kept, the others still
    /// reopen, and once the operator repairs the marker the next pass opens it.
    #[tokio::test]
    async fn a_damaged_marker_is_reread_every_pass_and_reopens_after_the_repair() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(agent_dir.join("retired-sessions")).unwrap();
        let damaged = temp.path().join("damaged.jsonl");
        let healthy = temp.path().join("healthy.jsonl");
        for (path, id) in [(&damaged, "damaged-id"), (&healthy, "healthy-id")] {
            std::fs::write(
                path,
                format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\"}}\n"),
            )
            .unwrap();
        }
        // The first park's marker cannot be read; repairing it mid-watch is what the retry must pick up.
        let marker = agent_dir.join("retired-sessions").join("damaged-id.json");
        std::fs::write(&marker, "{").unwrap();
        let damaged = damaged.to_string_lossy().into_owned();
        let healthy = healthy.to_string_lossy().into_owned();
        let store = MemoryStore::default();
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([entry(&damaged), entry(&healthy)]);
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        // The passes are driven by the watch's own progress report, not by wall-clock time. `report` runs at the
        // START of each pass, so the second report marks the boundary where pass 1 has finished: by then the
        // damaged park must NOT have opened (only the healthy one has), and the repair lands right after that
        // boundary, so pass 2 reads the repaired store.
        let passes = Arc::new(AtomicUsize::new(0));
        let opened_at_boundary: Arc<Mutex<Vec<String>>> = Arc::default();
        let repair = marker.clone();
        let should = || true;
        let pass_count = Arc::clone(&passes);
        let boundary_open = Arc::clone(&opened_at_boundary);
        let opened_so_far = Arc::clone(&opened);
        let on_progress = move |state: Option<InheritedHandover>| {
            if state.is_none_or(|state| state.pending == 0) {
                return;
            }
            if pass_count.fetch_add(1, Ordering::SeqCst) == 1 {
                // Pass 1 is over. What it opened is the proof that the damaged park did not open unproven.
                *boundary_open
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = opened_so_far
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let _ = std::fs::remove_file(&repair);
            }
        };
        let holder = ReopenHolder {
            host_instance: "successor".into(),
            host_socket: None,
            should_reopen: Some(&should as &(dyn Fn() -> bool + Send + Sync)),
            paths: None,
            on_progress: Some(&on_progress),
            agent_dir: Some(agent_dir.clone()),
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        let mut opened = opened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        opened.sort();
        let mut expected = vec![damaged.clone(), healthy.clone()];
        expected.sort();
        assert_eq!(
            opened, expected,
            "the repaired park reopens on a later pass"
        );
        // The pass that met the damaged marker opened only the healthy park: a park whose retirement cannot be read
        // is never reopened unproven.
        assert_eq!(
            *opened_at_boundary
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            std::slice::from_ref(&healthy),
            "the failed pass opened only the park whose store read is sound"
        );
        assert!(
            store
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "both parks left after their reopen"
        );
    }

    /// senpi#7626: a park whose identity was never recorded is still the open's to settle. It is not kept shut for the
    /// whole watch (a transcript whose header is written a moment later must still come back).
    #[tokio::test]
    async fn a_park_with_no_recorded_identity_is_still_reopened() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("late-header.jsonl");
        // No `session` header line yet: no durable id anywhere.
        std::fs::write(&file, "{\"type\":\"message\"}\n").unwrap();
        let file = file.to_string_lossy().into_owned();
        let store = MemoryStore::default();
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry(&file));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let holder = ReopenHolder {
            host_instance: "successor".into(),
            host_socket: None,
            should_reopen: None,
            paths: None,
            on_progress: None,
            agent_dir: Some(agent_dir.clone()),
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert_eq!(
            opened
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            [file]
        );
    }

    /// senpi#7626: a store that is not a store ends the whole restore (`retirement_store_unavailable`), so the
    /// successor stops waiting instead of reopening parks it cannot prove unretired.
    #[tokio::test]
    async fn a_broken_store_stops_the_whole_watch() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        // `retired-sessions` is a file: the store cannot be read at all.
        std::fs::write(agent_dir.join("retired-sessions"), "not a directory").unwrap();
        let file = temp.path().join("parked.jsonl");
        std::fs::write(
            &file,
            "{\"type\":\"session\",\"version\":3,\"id\":\"parked-id\"}\n",
        )
        .unwrap();
        let file = file.to_string_lossy().into_owned();
        let store = MemoryStore::default();
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry(&file));
        let hints: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = hints.clone();
        let opener = move |parked: HandoverParkedEntry| {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let holder = ReopenHolder {
            host_instance: "successor".into(),
            host_socket: None,
            should_reopen: None,
            paths: None,
            on_progress: None,
            agent_dir: Some(agent_dir.clone()),
        };
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "a broken store ends the watch instead of waiting out the budget"
        );
        assert!(
            hints
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "no park was opened against an unreadable store"
        );
        assert_eq!(
            store
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1,
            "the park is kept, never cleared"
        );
    }

    /// senpi#4791 rig: one inherited park for a real file; `between` runs after the watch read the record and before it    /// opens what it read (the `on_progress` report); the host stops reopening after its first pass.
    async fn reopen_with_change_between_read_and_open(
        between: impl Fn(&MemoryStore) + Send + Sync,
    ) -> (Vec<String>, Vec<HandoverParkedEntry>) {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("retained.jsonl");
        std::fs::write(
            &file,
            "{\"type\":\"session\",\"version\":3,\"id\":\"47910000-0000-4000-8000-000000000001\"}\n",
        )
        .unwrap();
        let mut parked = entry(&file.to_string_lossy());
        parked.durable_session_id = Some("47910000-0000-4000-8000-000000000001".into());
        let store = MemoryStore::default();
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(parked);
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let passes = AtomicUsize::new(0);
        let should = move || passes.fetch_add(1, Ordering::SeqCst) < 2;
        let on_progress = |state: Option<InheritedHandover>| {
            if state.is_some_and(|state| state.pending > 0) {
                between(&store);
            }
        };
        let holder = ReopenHolder {
            host_instance: "successor".into(),
            host_socket: None,
            should_reopen: Some(&should as &(dyn Fn() -> bool + Send + Sync)),
            paths: None,
            on_progress: Some(&on_progress),
            agent_dir: None,
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        let opened = opened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let left = store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        (opened, left)
    }
    #[tokio::test]
    async fn a_park_an_explicit_close_cleared_after_the_read_is_not_reopened() {
        let (opened, left) = reopen_with_change_between_read_and_open(|store| {
            store
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        })
        .await;
        assert!(opened.is_empty());
        assert!(left.is_empty());
    }
    #[tokio::test]
    async fn a_path_closed_and_parked_again_by_this_host_is_not_reopened_from_the_stale_read() {
        let (opened, _) = reopen_with_change_between_read_and_open(|store| {
            for park in store
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter_mut()
            {
                park.parked_by = Some("successor".into());
            }
        })
        .await;
        assert!(opened.is_empty());
    }
    #[tokio::test]
    async fn a_park_nobody_closed_is_still_reopened() {
        let (opened, left) = reopen_with_change_between_read_and_open(|_| {}).await;
        assert_eq!(opened.len(), 1);
        assert!(left.is_empty());
    }
    #[test]
    fn a_recorded_durable_id_that_is_not_a_session_id_makes_the_park_unreadable() {
        let mut parked = entry("/nonexistent/p.jsonl");
        assert_eq!(unreadable_parked_identity(&parked), None);
        parked.durable_session_id = Some("good-id".into());
        assert_eq!(unreadable_parked_identity(&parked), None);
        parked.durable_session_id = Some("-bad".into());
        assert_eq!(unreadable_parked_identity(&parked).as_deref(), Some("-bad"));
    }
    #[tokio::test]
    async fn a_host_that_stopped_reopening_returns_before_the_quiet_streak_and_keeps_the_record() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("s.jsonl");
        std::fs::write(&file, "").unwrap();
        let path = file.to_string_lossy().into_owned();
        let store = MemoryStore::default();
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry(&path));
        let draining = Arc::new(AtomicBool::new(false));
        let flag = draining.clone();
        let opener = move |_: HandoverParkedEntry| {
            flag.store(true, Ordering::SeqCst);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let should = Arc::new(move || !draining.load(Ordering::SeqCst));
        let should_ref = should.clone();
        let check = move || should_ref();
        let holder = ReopenHolder {
            host_instance: "me".into(),
            host_socket: None,
            should_reopen: Some(&check as &(dyn Fn() -> bool + Send + Sync)),
            paths: None,
            on_progress: None,
            agent_dir: None,
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        assert_eq!(
            store
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        assert!(
            store
                .cleared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }
    #[tokio::test]
    async fn a_successful_reopen_clears_the_entry_and_the_quiet_streak_ends_the_watch() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("s.jsonl");
        std::fs::write(&file, "").unwrap();
        let path = file.to_string_lossy().into_owned();
        let store = MemoryStore::default();
        store
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry(&path));
        let opener = |_: HandoverParkedEntry| {
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, None).await;
        assert!(
            store
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }
    // Re-review MEDIUM 2: an explicit close that lands while a park's open is in flight removes the claimed park, and the
    // failed open does not put it back, so a closed park is not reopened by the next pass.
    #[tokio::test]
    async fn a_park_an_explicit_close_removed_during_its_open_is_not_restored_when_the_open_fails()
    {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("s.jsonl");
        std::fs::write(&file, "").unwrap();
        let path = file.to_string_lossy().into_owned();
        let store = Arc::new(MemoryStore::default());
        locked(&store.entries).push(entry(&path));
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let closing_store = store.clone();
        let opener = move |parked: HandoverParkedEntry| {
            counter.fetch_add(1, Ordering::SeqCst);
            let store = closing_store.clone();
            Box::pin(async move {
                store.clear(&parked.session_path).await;
                Err(ReopenError {
                    code: None,
                    message: "the worker did not start".into(),
                })
            }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&*store, &opener, None).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(locked(&store.entries).is_empty());
        assert!(locked(&store.claimed).is_empty());
    }
    // Re-review MEDIUM 2: a failed open puts the claimed park back, so the next pass reopens it.
    #[tokio::test]
    async fn a_failed_open_puts_the_claimed_park_back_and_the_next_pass_reopens_it() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("s.jsonl");
        std::fs::write(&file, "").unwrap();
        let path = file.to_string_lossy().into_owned();
        let store = MemoryStore::default();
        locked(&store.entries).push(entry(&path));
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let opener = move |_: HandoverParkedEntry| {
            let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                if first {
                    Err(ReopenError {
                        code: None,
                        message: "the worker did not start".into(),
                    })
                } else {
                    Ok(())
                }
            }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, None).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(locked(&store.entries).is_empty());
        assert!(locked(&store.claimed).is_empty());
    }
    // Re-review MEDIUM 2: a claimed park a host left behind when it died mid-reopen is a park again for the next watch.
    #[tokio::test]
    async fn a_claimed_park_a_dead_host_left_behind_is_reopened_by_the_next_watch() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("s.jsonl");
        std::fs::write(&file, "").unwrap();
        let path = file.to_string_lossy().into_owned();
        let store = MemoryStore::default();
        locked(&store.claimed).push(entry(&path));
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = opened.clone();
        let opener = move |parked: HandoverParkedEntry| {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(parked.session_path);
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, None).await;
        assert_eq!(
            opened
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            [path]
        );
        assert!(locked(&store.claimed).is_empty());
        assert!(locked(&store.entries).is_empty());
    }
    #[tokio::test]
    async fn reports_pending_parks_and_draining_predecessor_while_taking_over_and_none_when_done() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path();
        let socket = agent_dir.join("host.sock").to_string_lossy().into_owned();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, agent_dir);
        let write_gen = |instance_id: &str, pid: u32| {
            let gen_paths = crate::host_daemon_paths::generation_paths(&paths, instance_id);
            std::fs::create_dir_all(&gen_paths.dir).unwrap();
            std::fs::write(
                &gen_paths.pid_file,
                serde_json::json!({"pid": pid, "instance_id": instance_id}).to_string(),
            )
            .unwrap();
        };
        write_gen("predecessor", std::process::id());
        write_gen("successor", std::process::id());

        let first = agent_dir.join("first.jsonl");
        let second = agent_dir.join("second.jsonl");
        std::fs::write(&first, "").unwrap();
        std::fs::write(&second, "").unwrap();
        let first_path = first.to_string_lossy().into_owned();
        let second_path = second.to_string_lossy().into_owned();

        let store = MemoryStore::default();
        {
            let mut entries = store
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut p1 = entry(&first_path);
            p1.parked_by = Some("predecessor".into());
            let mut p2 = entry(&second_path);
            p2.parked_by = Some("predecessor".into());
            entries.push(p1);
            entries.push(p2);
        }

        let current_progress: Arc<Mutex<Option<InheritedHandover>>> = Arc::default();
        let seen: Arc<Mutex<Vec<Option<InheritedHandover>>>> = Arc::default();
        let progress_for_opener = current_progress.clone();
        let seen_for_opener = seen.clone();
        let paths_for_opener = paths.clone();
        let second_for_opener = second_path.clone();
        let opener = move |entry: HandoverParkedEntry| {
            let snap = *progress_for_opener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            seen_for_opener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(snap);
            if entry.session_path == second_for_opener {
                let gen_paths =
                    crate::host_daemon_paths::generation_paths(&paths_for_opener, "predecessor");
                std::fs::write(
                    &gen_paths.pid_file,
                    serde_json::json!({"pid": 2_147_483_646_u32, "instance_id": "predecessor"})
                        .to_string(),
                )
                .unwrap();
            }
            Box::pin(async { Ok(()) }) as BoxFuture<'static, Result<(), ReopenError>>
        };
        let progress_for_cb = current_progress.clone();
        let on_progress = move |state: Option<InheritedHandover>| {
            *progress_for_cb
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = state;
        };
        let holder = ReopenHolder {
            host_instance: "successor".into(),
            host_socket: Some(socket),
            should_reopen: None,
            paths: Some(paths),
            on_progress: Some(&on_progress),
            agent_dir: None,
        };
        tokio::time::pause();
        reopen_handover_parked_sessions(&store, &opener, Some(&holder)).await;
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(
                *current_progress
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        let snapshots = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            snapshots.first().copied().flatten(),
            Some(InheritedHandover {
                pending: 2,
                predecessor_draining: true,
            })
        );
        assert_eq!(snapshots.last().copied().flatten(), None);
    }
}
