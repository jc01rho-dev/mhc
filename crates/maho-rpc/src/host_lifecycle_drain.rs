//! HOW a supervisor leaves without ending work (senpi `host-lifecycle-drain.ts`): the handoff drain (the relay to its
//! child, a soft grace that never kills busy sessions), the watch that turns a lost public entry into a drain, and the
//! win32 identity watchdog that notices a child gone without an exit event. Split out of `host_lifecycle`, which keeps
//! the supervisor's orchestration. Nothing here sends a terminating signal: a drain past its retirement deadline hands
//! the generation to the supervisor's ordinary shutdown (senpi#8511).
use crate::host_supervisor_log::supervisor_log;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// How a drain reaches the host child: `file` is its relay in the generation directory, `supervisor_dir` the
/// supervisor's own private directory, where the relay goes when the generation directory cannot take it.
#[derive(Debug, Clone)]
pub struct DrainRelay {
    pub file: std::path::PathBuf,
    pub sender: crate::host_stop_intent::HostStopSender,
    pub supervisor_dir: Option<std::path::PathBuf>,
}
/// Writes the relay where the child reads it. The signal that follows only wakes the child to read a relay, so a
/// generation directory that cannot take it (removed, read-only, full) must not strand the drain: the same request
/// then goes into the supervisor's own directory, which the child reads on that wake.
#[cfg(any(unix, windows))]
fn relay_drain(relay: &DrainRelay, windows: bool) {
    if let Err(error) =
        crate::host_stop_intent::write_drain_request(&relay.file, &relay.sender, "supervisor_drain")
    {
        supervisor_log(&format!("could not relay the drain to the host: {error}"));
        if let Some(dir) = &relay.supervisor_dir
            && !windows
            && let Err(error) = crate::host_stop_intent::write_drain_request(
                &crate::host_stop_intent::supervisor_drain_relay_file(dir),
                &relay.sender,
                "supervisor_drain",
            )
        {
            supervisor_log(&format!(
                "could not relay the drain through the supervisor's own directory either: {error}"
            ));
        }
    }
}
/// Asks the child to drain: the relay file everywhere, plus SIGUSR1 as the immediate wake on POSIX (senpi
/// `requestChildDrain`). A child that already exited is never asked.
#[cfg(any(unix, windows))]
pub fn request_child_drain(
    child_pid: u32,
    running: &std::sync::atomic::AtomicBool,
    relay: Option<&DrainRelay>,
    windows: bool,
) {
    if !running.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if let Some(relay) = relay {
        relay_drain(relay, windows);
    }
    if windows {
        return;
    }
    #[cfg(unix)]
    if let Err(error) =
        crate::host_stop::signal_generation(child_pid, rustix::process::Signal::USR1)
    {
        supervisor_log(&format!("could not ask the host to drain: {error}"));
    }
    #[cfg(not(unix))]
    let _ = child_pid;
}
/// The signal-free drain request: the watcher is armed BEFORE the marker is advertised. A marker that cannot be
/// written only leaves this generation reachable by the POSIX signal, as before.
#[cfg(any(unix, windows))]
pub fn accept_drain_requests(
    generation: &crate::host_daemon_paths::HostGenerationPaths,
    drain_tx: tokio::sync::watch::Sender<bool>,
) -> crate::host_stop_intent::DrainRequestWatch {
    let watch = crate::host_stop_intent::watch_drain_request(
        generation.drain_request_file.clone(),
        move |request| {
            supervisor_log(&format!("drain requested ({})", request.reason));
            let _ = drain_tx.send(true);
        },
        None,
    );
    if let Err(error) =
        crate::host_stop_intent::write_drain_watch(&generation.drain_watch_file, std::process::id())
    {
        supervisor_log(&format!("cannot advertise the drain request: {error}"));
    }
    watch
}

type OverdueCallback = Box<dyn Fn(f64) + Send + Sync>;

/// senpi `SupervisorDrain`: asks the child to announce and park attached sessions as turns settle. The supervisor
/// owns the soft grace from the drain on; at its expiry the child abandons a prompt still in preflight instead of
/// waiting forever (senpi#8061), but no running turn is ever cut short. Child exit ends the supervisor regardless of
/// clients that keep their connections open.
pub struct SupervisorDrain {
    draining: AtomicBool,
    child_pid: u32,
    child_running: Arc<AtomicBool>,
    shutting_down: Box<dyn Fn() -> bool + Send + Sync>,
    begin_stopping: Box<dyn Fn() + Send + Sync>,
    relay: Option<DrainRelay>,
    windows: bool,
    grace: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Hears every grace period the child is still draining (senpi#7098).
    overdue: std::sync::Mutex<Option<OverdueCallback>>,
    retire_timer: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Hears the retirement deadline pass while the child still drains, once (senpi#8511).
    retire: std::sync::Mutex<Option<OverdueCallback>>,
}

impl SupervisorDrain {
    /// `relay` is the child's drain-request file: the one way to reach a child on every platform. Without it the
    /// request is the POSIX signal alone.
    pub fn new(
        child_pid: u32,
        child_running: Arc<AtomicBool>,
        shutting_down: impl Fn() -> bool + Send + Sync + 'static,
        begin_stopping: impl Fn() + Send + Sync + 'static,
        relay: Option<DrainRelay>,
        windows: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            draining: AtomicBool::new(false),
            child_pid,
            child_running,
            shutting_down: Box::new(shutting_down),
            begin_stopping: Box::new(begin_stopping),
            relay,
            windows,
            grace: std::sync::Mutex::new(None),
            overdue: std::sync::Mutex::new(None),
            retire_timer: std::sync::Mutex::new(None),
            retire: std::sync::Mutex::new(None),
        })
    }

    /// Hears the retirement deadline pass while the child still drains (senpi#8511): the supervisor then retires this
    /// generation through its ordinary shutdown. Without it a drain only ever re-asks.
    pub fn set_retire(&self, retire: impl Fn(f64) + Send + Sync + 'static) {
        *self
            .retire
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(retire));
    }

    /// Reports every grace period that expired while the child still drains (senpi#7098, senpi#8061): the same
    /// budget the draining host counts its preflight deadline from, so an alarm and an abandonment cannot drift apart.
    pub fn set_overdue(&self, overdue: impl Fn(f64) + Send + Sync + 'static) {
        *self
            .overdue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(overdue));
    }

    pub fn active(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// senpi `drain`: once, never while shutting down. The listening handle is deliberately left open: after a
    /// handoff its name is the successor's entry, and keeping it keeps the public path continuously answerable.
    pub fn drain(self: &Arc<Self>) {
        if (self.shutting_down)() || self.draining.swap(true, Ordering::SeqCst) {
            return;
        }
        (self.begin_stopping)();
        supervisor_log("draining into the next generation");
        let env: std::collections::HashMap<String, String> = maho_support::env_vars().collect();
        let grace_ms = crate::host_lifecycle::resolve_handoff_grace_ms(&env);
        self.arm_grace(grace_ms, grace_ms);
        self.arm_retirement(crate::host_lifecycle::resolve_handoff_retire_ms(&env));
        self.request_child_drain();
    }

    /// An overdue drain is not a resting state: a predecessor whose child cannot settle (stalled, wedged, or never
    /// told) would otherwise hold every session beside its successor indefinitely (21 h measured, senpi#8511).
    fn arm_retirement(self: &Arc<Self>, retire_ms: f64) {
        if self
            .retire
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            return;
        }
        let this = Arc::clone(self);
        *self
            .retire_timer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs_f64(retire_ms / 1000.)).await;
            if (this.shutting_down)() || !this.child_running.load(Ordering::SeqCst) {
                return;
            }
            supervisor_log(
                &serde_json::json!({
                    "event": "handoff_retire_deadline",
                    "drainingForMs": retire_ms,
                })
                .to_string(),
            );
            if let Some(retire) = this
                .retire
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                retire(retire_ms);
            }
        }));
    }

    /// Every expiry while the child still runs is reported and re-asks for a drain (senpi#7098). The expiry itself
    /// cuts nothing short here: it re-asks, and the child counts the same grace for a prompt still in preflight,
    /// which it abandons at that point (senpi#8061). A turn that already started is never cut short.
    fn arm_grace(self: &Arc<Self>, grace_ms: f64, draining_for_ms: f64) {
        let this = Arc::clone(self);
        *self
            .grace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs_f64(grace_ms / 1000.)).await;
            if (this.shutting_down)() || !this.child_running.load(Ordering::SeqCst) {
                return;
            }
            supervisor_log(
                &serde_json::json!({
                    "event": "handoff_grace_expired",
                    "graceMs": grace_ms,
                    "drainingForMs": draining_for_ms,
                })
                .to_string(),
            );
            if let Some(overdue) = this
                .overdue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                overdue(draining_for_ms);
            }
            this.request_child_drain();
            this.arm_grace(grace_ms, draining_for_ms + grace_ms);
        }));
    }

    /// senpi `stop`: cancels the grace and the retirement deadline.
    pub fn stop(&self) {
        if let Some(grace) = self
            .grace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            grace.abort();
        }
        if let Some(retire) = self
            .retire_timer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            retire.abort();
        }
    }

    /// senpi `acceptRequests`: the signal-free drain request, armed BEFORE it is advertised.
    pub fn accept_requests(
        self: &Arc<Self>,
        generation: &crate::host_daemon_paths::HostGenerationPaths,
    ) -> crate::host_stop_intent::DrainRequestWatch {
        let this = Arc::clone(self);
        let watch = crate::host_stop_intent::watch_drain_request(
            generation.drain_request_file.clone(),
            move |request| {
                supervisor_log(&format!("drain requested ({})", request.reason));
                this.drain();
            },
            None,
        );
        if let Err(error) = crate::host_stop_intent::write_drain_watch(
            &generation.drain_watch_file,
            std::process::id(),
        ) {
            supervisor_log(&format!("cannot advertise the drain request: {error}"));
        }
        watch
    }

    fn request_child_drain(&self) {
        request_child_drain(
            self.child_pid,
            &self.child_running,
            self.relay.as_ref(),
            self.windows,
        );
    }
}

/// The alarm a drain past its grace leaves beside the generation's crash records, which host alarms read
/// (senpi#7098).
pub fn record_drain_overdue(daemon_dir: &std::path::Path, generation: &str, draining_for_ms: f64) {
    crate::host_crash_record::record_host_crash(
        daemon_dir,
        &serde_json::json!({
            "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "kind": "rpc-host-drain-overdue",
            "generation": generation,
            "drainingForMs": draining_for_ms as u64,
        }),
    );
}

/// senpi `drainOnPublicSocketLoss`: losing the public entry IS a drain request - nothing can reach this supervisor by
/// path any more, and the handoff that replaced it may never have signalled (#1893). A name that was deleted rather
/// than taken over is the same loss with nobody serving the path (#1961). A REPLACED entry names a live replacer:
/// `on_replaced` runs first, because the registration this generation would release now belongs to it (#2536).
pub fn drain_on_public_socket_loss(
    path: String,
    identity: Option<crate::socket_ownership::SocketFileIdentity>,
    settled: impl Fn() -> bool + Send + Sync + 'static,
    drain: impl FnOnce() + Send + 'static,
    on_replaced: impl FnOnce() + Send + 'static,
    pointer: Option<crate::host_supersession::SupersessionPointer>,
) -> crate::host_supersession::SupersessionWatch {
    let probe_path = path.clone();
    crate::host_supersession::watch_for_supersession_with_pointer(
        path,
        identity,
        pointer,
        settled,
        move |loss| on_public_socket_loss(probe_path, loss, drain, on_replaced),
    )
}

fn on_public_socket_loss(
    path: String,
    loss: crate::host_supersession::EndpointLoss,
    drain: impl FnOnce() + Send + 'static,
    on_replaced: impl FnOnce() + Send + 'static,
) {
    use crate::host_supersession::EndpointLoss;
    if loss == EndpointLoss::Absent {
        supervisor_log(
            "the public socket entry is gone; nothing can reach this generation; draining",
        );
        drain();
        return;
    }
    on_replaced();
    tokio::spawn(async move {
        match replacer_downgrade(&path).await {
            Some(detail) => supervisor_log(&format!(
                "another generation owns the public socket but {detail}; still serving this generation's connections (it drains for an admitted handoff or host stop --drain)"
            )),
            None => {
                supervisor_log("another generation owns the public socket; draining this one");
                drain();
            }
        }
    });
}

/// Why this generation must not drain into whoever now answers at `path`, or `None`. A check that fails to run is no
/// evidence and drains as before.
async fn replacer_downgrade(path: &str) -> Option<String> {
    let owner = crate::host_public_owner::read_public_socket_owner(path).await;
    crate::host_public_owner::replacer_downgrade_detail_for_self(owner.as_ref())
}

/// The decision core of senpi `watchWin32ChildIdentity`: a child whose identity changes or disappears has exited
/// even when no exit event came. A failed baseline read is UNKNOWN, so the watch then relies on its own
/// comparisons; an absent identity is only believed once the pid probe agrees the child is gone, and only after
/// two consecutive confirmations (a probe the system did not answer means UNKNOWN, never death).
#[derive(Debug, Default)]
pub struct ChildIdentityWatch {
    baseline: Option<String>,
    missing_identity_checks: u32,
}
impl ChildIdentityWatch {
    pub fn new(baseline: Option<String>) -> Self {
        Self {
            baseline,
            missing_identity_checks: 0,
        }
    }
    /// One observation; `true` when the child is gone.
    pub fn observe(&mut self, current: Option<&str>, pid_live: bool) -> bool {
        match current {
            None if !pid_live => self.missing_identity_checks += 1,
            Some(_) => self.missing_identity_checks = 0,
            None => {}
        }
        let identity_changed = matches!((&self.baseline, current), (Some(baseline), Some(current)) if baseline != current);
        identity_changed || self.missing_identity_checks >= 2
    }
}
/// win32 only: polls the child's start identity every 500 ms until it is gone or `shutting_down` turns true, then
/// calls `on_gone` once (senpi `watchWin32ChildIdentity`). senpi bounds its probe because that is a child process; this
/// one is an in-process read, so it runs right here and no two reads can overlap.
pub fn watch_win32_child_identity(
    pid: u32,
    shutting_down: impl Fn() -> bool + Send + 'static,
    on_gone: impl FnOnce() + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let mut watch = ChildIdentityWatch::new(crate::host_reservations::read_process_start_time(pid));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(500));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if shutting_down() {
                return;
            }
            let current = crate::host_reservations::read_process_start_time(pid);
            let live = crate::host_reservations::process_is_live(pid);
            if watch.observe(current.as_deref(), live) {
                on_gone();
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity_watch_needs_two_confirmed_absences_and_never_believes_a_live_pid() {
        let mut watch = ChildIdentityWatch::new(Some("100".into()));
        assert!(!watch.observe(Some("100"), true));
        assert!(!watch.observe(None, true));
        assert!(!watch.observe(None, false));
        // A readable identity resets the count.
        assert!(!watch.observe(Some("100"), true));
        assert!(!watch.observe(None, false));
        assert!(watch.observe(None, false));
    }
    #[test]
    fn identity_watch_reports_a_changed_identity_and_works_without_a_baseline() {
        let mut watch = ChildIdentityWatch::new(Some("100".into()));
        assert!(watch.observe(Some("200"), true));
        let mut unknown = ChildIdentityWatch::new(None);
        assert!(!unknown.observe(Some("200"), true));
        assert!(!unknown.observe(None, false));
        assert!(unknown.observe(None, false));
    }
    #[test]
    fn identity_watch_matches_this_process_and_reports_another_start_for_its_pid() {
        let own = std::process::id();
        let read = || crate::host_reservations::read_process_start_time(own);
        let live = crate::host_reservations::process_is_live(own);
        assert!(read().is_some() && live);
        let mut same = ChildIdentityWatch::new(read());
        assert!(!same.observe(read().as_deref(), live));
        let mut reused = ChildIdentityWatch::new(Some("1".into()));
        assert!(reused.observe(read().as_deref(), live));
    }
    #[tokio::test(start_paused = true)]
    async fn the_child_watch_reports_an_exited_child_and_never_a_running_one() {
        let running = watch_win32_child_identity(
            std::process::id(),
            || false,
            || panic!("this process still runs"),
        );
        // Wait()ed inside exited_child; the value only holds the handle so its pid is not reused.
        #[allow(clippy::zombie_processes)]
        let child = crate::host_reservations::exited_child();
        let (gone_tx, gone) = tokio::sync::oneshot::channel();
        watch_win32_child_identity(
            child.id(),
            || false,
            move || {
                let _ = gone_tx.send(());
            },
        )
        .await
        .unwrap();
        gone.await.unwrap();
        assert!(!running.is_finished());
        running.abort();
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn drain_requests_reach_the_supervisor_without_a_signal_and_are_advertised_after_arming()
    {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::host_daemon_directory_paths(temp.path());
        let generation = crate::host_daemon_paths::generation_paths(&paths, "g");
        crate::host_daemon_paths::create_generation_directory(&generation).unwrap();
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let watch = accept_drain_requests(&generation, tx);
        assert_eq!(
            crate::host_stop_intent::read_drain_watch(&generation.drain_watch_file),
            Some(std::process::id())
        );
        let sender = crate::host_stop_intent::HostStopSender {
            pid: 1,
            kind: "stop".into(),
            generation: None,
        };
        crate::host_stop_intent::write_drain_request(
            &generation.drain_request_file,
            &sender,
            "operator_drain",
        )
        .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            rx.wait_for(|drain| *drain),
        )
        .await
        .unwrap()
        .unwrap();
        watch.stop();
    }
    #[cfg(unix)]
    #[test]
    fn child_drain_is_relayed_by_file_and_skipped_once_the_child_exited() {
        let temp = tempfile::tempdir().unwrap();
        let relay = DrainRelay {
            file: temp.path().join("host-drain-request.json"),
            sender: crate::host_stop_intent::HostStopSender {
                pid: 1,
                kind: "supervisor".into(),
                generation: None,
            },
            supervisor_dir: None,
        };
        let gone = std::sync::atomic::AtomicBool::new(false);
        request_child_drain(0, &gone, Some(&relay), true);
        assert!(!relay.file.exists());
        let running = std::sync::atomic::AtomicBool::new(true);
        request_child_drain(0, &running, Some(&relay), true);
        assert_eq!(
            crate::host_stop_intent::read_drain_request(&relay.file)
                .unwrap()
                .reason,
            "supervisor_drain"
        );
    }
    #[cfg(unix)]
    fn supervisor_relay(temp: &tempfile::TempDir) -> DrainRelay {
        DrainRelay {
            file: temp.path().join("host-drain-request.json"),
            sender: crate::host_stop_intent::HostStopSender {
                pid: 1,
                kind: "supervisor".into(),
                generation: None,
            },
            supervisor_dir: None,
        }
    }
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_drain_runs_once_stops_admission_and_its_grace_only_re_asks() {
        let temp = tempfile::tempdir().unwrap();
        let relay = supervisor_relay(&temp);
        let file = relay.file.clone();
        let stopped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = stopped.clone();
        let drain = SupervisorDrain::new(
            0,
            Arc::new(AtomicBool::new(true)),
            || false,
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
            },
            Some(relay),
            true,
        );
        assert!(!drain.active());
        drain.drain();
        drain.drain();
        assert!(drain.active());
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        let first = crate::host_stop_intent::read_drain_request(&file).unwrap();
        assert_eq!(first.reason, "supervisor_drain");
        // The grace expiry re-asks the child with a fresh request; it never kills it.
        let grace = drain.grace.lock().unwrap().take().unwrap();
        grace.await.unwrap();
        let second = crate::host_stop_intent::read_drain_request(&file).unwrap();
        assert_ne!(first.nonce, second.nonce);
        drain.stop();
    }
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn every_overdue_grace_period_records_an_alarm_and_re_arms_until_the_child_exits() {
        let temp = tempfile::tempdir().unwrap();
        let daemon_dir = temp.path().join("daemon");
        // The launch creates the endpoint dir before any record is written (senpi#5090).
        std::fs::create_dir_all(&daemon_dir).unwrap();
        let dir = daemon_dir.clone();
        let running = Arc::new(AtomicBool::new(true));
        let drain = SupervisorDrain::new(
            0,
            Arc::clone(&running),
            || false,
            || {},
            Some(supervisor_relay(&temp)),
            true,
        );
        drain.set_overdue(move |draining_for_ms| {
            record_drain_overdue(&dir, "gen-1", draining_for_ms);
        });
        drain.drain();
        let first = drain.grace.lock().unwrap().take().unwrap();
        first.await.unwrap();
        let second = drain.grace.lock().unwrap().take().unwrap();
        second.await.unwrap();
        let records = crate::host_crash_record::read_host_crash_records(&daemon_dir);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["kind"], "rpc-host-drain-overdue");
        assert_eq!(records[0]["generation"], "gen-1");
        assert!(
            records[1]["drainingForMs"].as_u64().unwrap()
                > records[0]["drainingForMs"].as_u64().unwrap()
        );
        assert!(!crate::host_crash_record::is_host_crash(&records[0]));
        running.store(false, Ordering::SeqCst);
        let third = drain.grace.lock().unwrap().take().unwrap();
        third.await.unwrap();
        assert_eq!(
            crate::host_crash_record::read_host_crash_records(&daemon_dir).len(),
            2
        );
    }
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_shutting_down_supervisor_never_drains_and_stop_cancels_the_grace() {
        let temp = tempfile::tempdir().unwrap();
        let shutting = SupervisorDrain::new(
            0,
            Arc::new(AtomicBool::new(true)),
            || true,
            || {},
            Some(supervisor_relay(&temp)),
            true,
        );
        shutting.drain();
        assert!(!shutting.active());
        assert!(!temp.path().join("host-drain-request.json").exists());
        let drain = SupervisorDrain::new(
            0,
            Arc::new(AtomicBool::new(true)),
            || false,
            || {},
            None,
            true,
        );
        drain.drain();
        drain.stop();
        assert!(drain.grace.lock().unwrap().is_none());
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_drain_request_drains_the_supervisor() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::host_daemon_directory_paths(temp.path());
        let generation = crate::host_daemon_paths::generation_paths(&paths, "g");
        crate::host_daemon_paths::create_generation_directory(&generation).unwrap();
        let (began_tx, mut began) = tokio::sync::watch::channel(false);
        let drain = SupervisorDrain::new(
            0,
            Arc::new(AtomicBool::new(false)),
            || false,
            move || {
                began_tx.send_replace(true);
            },
            None,
            true,
        );
        let watch = drain.accept_requests(&generation);
        assert_eq!(
            crate::host_stop_intent::read_drain_watch(&generation.drain_watch_file),
            Some(std::process::id())
        );
        crate::host_stop_intent::write_drain_request(
            &generation.drain_request_file,
            &crate::host_stop_intent::HostStopSender {
                pid: 1,
                kind: "stop".into(),
                generation: None,
            },
            "operator_drain",
        )
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), began.wait_for(|on| *on))
            .await
            .unwrap()
            .unwrap();
        assert!(drain.active());
        watch.stop();
    }
    #[tokio::test]
    async fn a_replaced_entry_hands_the_registration_to_the_replacer_before_draining() {
        use crate::host_supersession::EndpointLoss;
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let (drained_tx, drained_rx) = tokio::sync::oneshot::channel::<()>();
        let replaced_order = order.clone();
        let drain_order = order.clone();
        let mut drained_tx = Some(drained_tx);
        on_public_socket_loss(
            String::new(),
            EndpointLoss::Replaced,
            move || {
                drain_order.lock().unwrap().push("drain");
                if let Some(tx) = drained_tx.take() {
                    let _ = tx.send(());
                }
            },
            move || {
                replaced_order.lock().unwrap().push("replaced");
            },
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), drained_rx)
            .await
            .expect("drain was called")
            .expect("drain signal");
        assert_eq!(*order.lock().unwrap(), ["replaced", "drain"]);
        let (drained_tx, drained_rx) = tokio::sync::oneshot::channel::<()>();
        let absent_order = order.clone();
        let mut drained_tx = Some(drained_tx);
        on_public_socket_loss(
            String::new(),
            EndpointLoss::Absent,
            move || {
                absent_order.lock().unwrap().push("drain");
                if let Some(tx) = drained_tx.take() {
                    let _ = tx.send(());
                }
            },
            || {},
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), drained_rx)
            .await
            .expect("drain was called")
            .expect("drain signal");
        assert_eq!(*order.lock().unwrap(), ["replaced", "drain", "drain"]);
    }

    // senpi#8511: the retirement deadline is its own setting, else three of whatever grace period applies.
    #[test]
    fn the_retirement_deadline_defaults_to_three_grace_periods() {
        use crate::host_lifecycle::{
            DEFAULT_HANDOFF_GRACE_MS, HANDOFF_GRACE_MS_ENV, HANDOFF_RETIRE_MS_ENV,
            resolve_handoff_retire_ms,
        };
        let resolve = |env: &[(&str, &str)]| {
            resolve_handoff_retire_ms(
                &env.iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
            )
        };
        assert_eq!(resolve(&[]), 3. * DEFAULT_HANDOFF_GRACE_MS);
        assert_eq!(resolve(&[(HANDOFF_GRACE_MS_ENV, "100")]), 300.);
        assert_eq!(
            resolve(&[(HANDOFF_GRACE_MS_ENV, "100"), (HANDOFF_RETIRE_MS_ENV, "50")]),
            50.
        );
        for unusable in ["0", "-1", "soon", ""] {
            assert_eq!(
                resolve(&[
                    (HANDOFF_GRACE_MS_ENV, "100"),
                    (HANDOFF_RETIRE_MS_ENV, unusable)
                ]),
                300.,
                "{unusable:?}"
            );
        }
    }

    /// A drain that records each retirement it asks for; its child runs and its supervisor stays up unless told.
    fn retiring(
        child_running: bool,
        shutting_down: bool,
    ) -> (Arc<SupervisorDrain>, Arc<std::sync::Mutex<Vec<f64>>>) {
        let drain = SupervisorDrain::new(
            0,
            Arc::new(AtomicBool::new(child_running)),
            move || shutting_down,
            || {},
            None,
            true,
        );
        let retired = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&retired);
        drain.set_retire(move |draining_for_ms| seen.lock().unwrap().push(draining_for_ms));
        (drain, retired)
    }

    // senpi#8511: a predecessor whose child cannot settle retires once at the deadline; one whose child left, or that
    // is already shutting down, does not.
    #[tokio::test(start_paused = true)]
    async fn the_retirement_deadline_retires_only_a_supervisor_whose_child_still_drains() {
        for (child_running, shutting_down, expected) in [
            (true, false, vec![250.]),
            (false, false, vec![]),
            (true, true, vec![]),
        ] {
            let (drain, retired) = retiring(child_running, shutting_down);
            drain.arm_retirement(250.);
            let timer = drain.retire_timer.lock().unwrap().take().unwrap();
            timer.await.unwrap();
            assert_eq!(*retired.lock().unwrap(), expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stop_cancels_the_retirement_a_drain_armed() {
        let (drain, retired) = retiring(true, false);
        drain.drain();
        assert!(drain.retire_timer.lock().unwrap().is_some());
        drain.stop();
        assert!(drain.retire_timer.lock().unwrap().is_none());
        // Time is the behavior here: the paused clock runs past the cancelled deadline.
        tokio::time::sleep(std::time::Duration::from_secs(24 * 60 * 60)).await;
        assert!(retired.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_drain_nobody_retires_arms_no_deadline() {
        let drain = SupervisorDrain::new(
            0,
            Arc::new(AtomicBool::new(true)),
            || false,
            || {},
            None,
            true,
        );
        drain.arm_retirement(1.);
        assert!(drain.retire_timer.lock().unwrap().is_none());
    }
}
