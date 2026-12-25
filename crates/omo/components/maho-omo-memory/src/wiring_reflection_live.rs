use crate::{
    context::MemoryIdentityContext,
    memory_rpc_bridge::{MemoryRpcBridge, MemoryRpcBridgeDeps},
    status_active_runs::{ActiveReflectionRun, ActiveReflectionRunDetails, ActiveReflectionRuns},
    status_live::MemoryFooterUi,
    status_live_wiring::MemoryFooterStatusLive,
    sync_status_cached::{SyncStatusNotifier, SyncStatusReader},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
#[derive(Default)]
pub struct MemoryReflectionLiveWiring {
    pub active_runs: Arc<Mutex<ActiveReflectionRuns>>,
    pub rpc: Arc<Mutex<MemoryRpcBridge>>,
    pub footer: MemoryFooterStatusLive,
    session: Option<String>,
    /// The bind-delivered live session (upstream `liveSession.current`): set only by `bind`,
    /// cleared only by `retire` on the last outstanding bind. `shutdown()` early-returns while
    /// this is set; `session` (the attach target) must not gate footer disposal, or a plain
    /// attach+bind+shutdown would never dispose (#7114 port regression).
    live_session: bool,
    /// Print mode can rebind the same id before the previous bind's shutdown arrives; the
    /// outstanding-bind count keeps a successor's live session from being retired early
    /// (upstream `outstandingBinds`, #7114).
    outstanding_binds: BTreeMap<String, usize>,
    contexts: BTreeMap<String, MemoryIdentityContext>,
    health_once: std::collections::BTreeSet<String>,
    /// The repository sync-status reader every footer snapshot and notice consults.
    pub sync_status: Option<SyncStatusReader>,
    /// The transition-only notifier built from that reader; a repo that keeps failing the same way stays silent.
    pub sync_notifier: Option<std::sync::Arc<SyncStatusNotifier>>,
}
/// Host live session for bind-time delivery (pin `wiring-reflection-live.ts` bind: liveSession +
/// refreshInitialStatus). One host object serves both the completion and the health seams.
pub trait ReflectionBindLive {
    fn refresh_initial_status(&mut self, identity: &MemoryIdentityContext);
    fn completions(&mut self)
    -> &mut dyn crate::worker::completion_delivery::ReflectionLiveSession;
    fn health(&mut self) -> &mut dyn crate::worker::health_alert::ReflectionHealthLiveSession;
}
struct Deps<'a> {
    contexts: &'a BTreeMap<String, MemoryIdentityContext>,
    runs: &'a ActiveReflectionRuns,
}
impl MemoryRpcBridgeDeps for Deps<'_> {
    fn resolve_context(&self, session: &str) -> Option<&MemoryIdentityContext> {
        self.contexts.get(session)
    }
    fn active_run(&self, identity: &str) -> Option<&ActiveReflectionRun> {
        self.runs.current(identity)
    }
}
/// Pull-side deps for `omo.memory.status`: contexts come from the component session map
/// (pin `wiring.ts:111` registerRpc(pi, resolveContext)) and the active run from the shared runs.
struct OwnedDeps {
    contexts: BTreeMap<String, MemoryIdentityContext>,
    runs: BTreeMap<String, ActiveReflectionRun>,
}
impl MemoryRpcBridgeDeps for OwnedDeps {
    fn resolve_context(&self, session: &str) -> Option<&MemoryIdentityContext> {
        self.contexts.get(session)
    }
    fn active_run(&self, identity: &str) -> Option<&ActiveReflectionRun> {
        self.runs.get(identity)
    }
}
struct GuardedFooterUi<'a> {
    inner: &'a mut dyn MemoryFooterUi,
    signal: Option<maho_ext_api::AbortSignal>,
}

impl GuardedFooterUi<'_> {
    fn allowed(&self) -> bool {
        self.signal
            .as_ref()
            .is_none_or(|signal| !signal.is_aborted())
    }
}

impl MemoryFooterUi for GuardedFooterUi<'_> {
    fn set_status(&mut self, key: &str, text: &str) {
        if self.allowed() {
            self.inner.set_status(key, text);
        }
    }

    fn begin_refresh(&mut self) -> Option<crate::wiring_context::StatusHandle> {
        let base = self.inner.begin_refresh()?;
        let guarded = match self.signal.clone() {
            Some(signal) => {
                crate::wiring_context::guarded_status(&base, move || !signal.is_aborted())
            }
            None => base,
        };
        Some(crate::wiring_context::sequenced_status(&guarded))
    }
}

pub type MemoryRpcContexts = Arc<dyn Fn() -> BTreeMap<String, MemoryIdentityContext> + Send + Sync>;
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
impl MemoryReflectionLiveWiring {
    pub fn register_rpc(
        &self,
        api: &mut maho_ext_api::ExtensionApi,
        contexts: MemoryRpcContexts,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
        apply_facts: Option<crate::facts_apply_rpc::MemoryFactsApplier>,
    ) -> Result<(), maho_ext_api::ExtensionFailure> {
        let runs = self.active_runs.clone();
        crate::memory_rpc_bridge::register_memory_rpc_bridge(
            api,
            self.rpc.clone(),
            Arc::new(move || -> Box<dyn MemoryRpcBridgeDeps + Send> {
                let contexts = contexts();
                let active = lock(&runs);
                let runs: BTreeMap<String, ActiveReflectionRun> = contexts
                    .values()
                    .filter_map(|context| {
                        active
                            .current(&context.identity)
                            .map(|run| (context.identity.clone(), run.clone()))
                    })
                    .collect();
                Box::new(OwnedDeps { contexts, runs })
            }),
            now,
            apply_facts,
        )
    }
    /// Upstream builds a fresh reflection-live wiring (and footer) on every `register`, so a
    /// session attached after a non-final `session_shutdown` gets a live footer again.
    pub fn attach(&mut self, session: &str) {
        if self.footer.is_disposed() {
            self.footer = MemoryFooterStatusLive::default();
            self.footer.set_sync_status(self.sync_status.clone());
        }
        self.session = Some(session.into());
        lock(&self.rpc).attach(session);
    }
    /// Installs the sync-status reader the footer snapshots and the notices read (`MemoryWiringOptions.syncStatus`).
    pub fn set_sync_status(&mut self, sync_status: Option<SyncStatusReader>) {
        self.footer.set_sync_status(sync_status.clone());
        self.sync_notifier = sync_status
            .clone()
            .map(|read| std::sync::Arc::new(SyncStatusNotifier::new(read)));
        self.sync_status = sync_status;
    }
    /// The session whose footer and notices the live wiring currently serves.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }
    pub fn bind(
        &mut self,
        session: &str,
        context: MemoryIdentityContext,
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        ui: Option<&mut dyn MemoryFooterUi>,
        live: Option<&mut dyn ReflectionBindLive>,
    ) -> Result<(), String> {
        let mut ui = ui;
        let mut drained = false;
        let mut live = live;
        // Upstream `bind` sets `liveSession.current` only when a completion API exists, and to
        // `undefined` otherwise: a bind without a live host leaves shutdown free to dispose.
        self.live_session = live.is_some();
        // Outstanding binds are counted per bind (1:1 with retire), not per attach: an
        // attach without a bind must not strand the count so retire can never return true.
        *self
            .outstanding_binds
            .entry(session.to_string())
            .or_insert(0) += 1;
        let denied = context.memory_write_denied;
        if let Some(live) = live.as_mut() {
            live.refresh_initial_status(&context);
        }
        // A memory-write-denied session never drains the identity's pending reflection completions:
        // they stay pending for an owner session (`crate::write_policy`), and its transcript stays
        // free of reflection notices.
        if let Some(live) = live.filter(|_| !denied) {
            let dir = context.identity_paths.reflection.join("completions");
            match crate::worker::completion_delivery::consume_pending_reflection_completions(
                &dir,
                &context.identity,
                live.completions(),
                now,
            ) {
                Ok(consumed) => {
                    {
                        let mut runs = lock(&self.active_runs);
                        for record in &consumed {
                            runs.settle(&context.identity, &record.run_id);
                        }
                    }
                    let observed_run_ids: Vec<String> = consumed
                        .iter()
                        .map(|record| record.run_id.clone())
                        .collect();
                    let once = &mut self.health_once;
                    crate::worker::health_alert::emit_reflection_health_alert_observed(
                        &dir,
                        &context.identity,
                        Some(live.health()),
                        &mut |key: &str| once.insert(key.to_owned()),
                        now,
                        Some(&observed_run_ids),
                    );
                    drained = true;
                }
                Err(error) => live.completions().warn(
                    "memory reflection completion drain failed",
                    &error.to_string(),
                ),
            }
        }
        self.contexts.insert(session.into(), context);
        let context = self.contexts.get(session);
        let active = context.is_some_and(|context| {
            lock(&self.active_runs).is_active_for_session(&context.identity, session)
        });
        self.footer.sync_active(
            context,
            Some(session),
            active,
            now,
            match ui.as_mut() {
                Some(ui) => Some(&mut **ui),
                None => None,
            },
        );
        if drained {
            self.footer.refresh(context, Some(session), active, now, ui);
        }
        self.sync_rpc(api, now)
    }
    pub fn on_reflection_launched(
        &mut self,
        identity: &str,
        run: &str,
        details: ActiveReflectionRunDetails,
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        ui: Option<&mut dyn MemoryFooterUi>,
    ) -> Result<(), String> {
        let conversations = self.record_launch(identity, run, details);
        // An unscoped run (no recorded conversations) keeps painting for the session bound to it.
        let sessions: Vec<String> = if conversations.is_empty() {
            self.session.iter().cloned().collect()
        } else {
            conversations
        };
        let mut ui = ui;
        for session in sessions.iter().filter(|id| self.contexts.contains_key(*id)) {
            let context = self.contexts.get(session);
            self.footer.activate(
                context,
                Some(session),
                run,
                now,
                match ui.as_mut() {
                    Some(ui) => Some(&mut **ui),
                    None => None,
                },
            );
        }
        self.sync_rpc(api, now)
    }
    /// Records the launch and returns the sessions the run reads (empty when it named none).
    pub fn record_launch(
        &mut self,
        identity: &str,
        run: &str,
        details: ActiveReflectionRunDetails,
    ) -> Vec<String> {
        let conversations = details.conversation_ids.clone();
        lock(&self.active_runs).start(identity, run, details);
        conversations
    }
    pub fn on_live_reflection_completed(
        &mut self,
        identity: &str,
        run: &str,
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        ui: Option<&mut dyn MemoryFooterUi>,
    ) -> Result<(), String> {
        let sessions = self.settle_run(identity, run);
        let mut ui = ui;
        for session in sessions {
            let context = self.contexts.get(&session);
            self.footer.settle(
                context,
                Some(&session),
                run,
                now,
                match ui.as_mut() {
                    Some(ui) => Some(&mut **ui),
                    None => None,
                },
            );
        }
        self.sync_rpc(api, now)
    }
    /// Settles the run and returns the sessions whose spinner must be cleared.
    pub fn settle_run(&mut self, identity: &str, run: &str) -> Vec<String> {
        let mut runs = lock(&self.active_runs);
        let conversations = runs
            .current(identity)
            .filter(|active| active.run_id == run)
            .map(|active| active.details.conversation_ids.clone())
            .unwrap_or_default();
        runs.settle(identity, run);
        if conversations.is_empty() {
            return self.session.iter().cloned().collect();
        }
        conversations
    }
    pub fn on_settled(
        &mut self,
        session: &str,
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        ui: Option<&mut dyn MemoryFooterUi>,
    ) -> Result<(), String> {
        self.on_settled_observed(session, api, now, ui, None)
    }
    /// `onSettled(sessionId, eventCtx, signal)`: an aborted observer never refreshes the footer or syncs
    /// the RPC snapshot, and a footer write is dropped when the session's identity context changed
    /// while the refresh ran (checked here before and after the refresh).
    pub fn on_settled_observed(
        &mut self,
        session: &str,
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        ui: Option<&mut dyn MemoryFooterUi>,
        signal: Option<&maho_ext_api::AbortSignal>,
    ) -> Result<(), String> {
        crate::worker::run_liveness::throw_if_aborted(signal)?;
        let context = self.contexts.get(session);
        let identity = context.map(|context| context.binding.clone());
        let active = context.is_some_and(|context| {
            lock(&self.active_runs).is_active_for_session(&context.identity, session)
        });
        if let Some(ui) = ui {
            let mut guarded = GuardedFooterUi {
                inner: ui,
                signal: signal.cloned(),
            };
            self.footer
                .refresh(context, Some(session), active, now, Some(&mut guarded));
        }
        let unchanged = self
            .contexts
            .get(session)
            .map(|context| context.binding.clone())
            == identity;
        if !unchanged {
            return Ok(());
        }
        self.sync_rpc_observed(api, now, signal)
    }
    pub fn sync_rpc_observed(
        &mut self,
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        signal: Option<&maho_ext_api::AbortSignal>,
    ) -> Result<(), String> {
        crate::worker::run_liveness::throw_if_aborted(signal)?;
        let runs = lock(&self.active_runs);
        let mut rpc = lock(&self.rpc);
        rpc.sync_native_with_signal(
            &Deps {
                contexts: &self.contexts,
                runs: &runs,
            },
            api,
            now,
            signal,
        )
    }
    pub fn sync_rpc(&mut self, api: &maho_ext_api::ExtensionApi, now: i64) -> Result<(), String> {
        let runs = lock(&self.active_runs);
        let mut rpc = lock(&self.rpc);
        rpc.sync_native(
            &Deps {
                contexts: &self.contexts,
                runs: &runs,
            },
            api,
            now,
        )
    }
    /// Retires one outstanding bind for `session` (upstream `retire(sessionId)`): returns true
    /// only when the last bind of the currently-live session goes away, which is when the
    /// shutdown drain may adopt the shutdown event's context as the live one (#7114).
    pub fn retire(&mut self, session: &str) -> bool {
        let count = self.outstanding_binds.get(session).copied().unwrap_or(0);
        if count > 1 {
            self.outstanding_binds
                .insert(session.to_string(), count - 1);
            return false;
        }
        self.outstanding_binds.remove(session);
        if self.session.as_deref() != Some(session) {
            return false;
        }
        self.session = None;
        self.live_session = false;
        true
    }
    pub fn shutdown(&mut self, identity: Option<&str>) {
        // Upstream `shutdown` early-returns only while a bind-delivered live session exists
        // (`liveSession.current !== undefined`): a successor that already bound owns the footer
        // and rpc bridge. A merely attached session does not block disposal, so the contract
        // "shutdown disposes the footer; re-attach re-animates" holds for attach+bind runs.
        if self.live_session {
            return;
        }
        if let Some(identity) = identity {
            lock(&self.active_runs).clear(identity);
        }
        self.footer.dispose();
        lock(&self.rpc).detach();
    }
    pub fn unbind(&mut self, session: &str) {
        self.contexts.remove(session);
    }
    pub fn clear_status(&mut self) {
        self.footer.stop();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    /// #7114: print mode can rebind the same id before the previous bind's shutdown arrives.
    /// `retire` only clears the live session on the LAST outstanding bind, and a stale shutdown
    /// must not tear down a successor's footer/rpc while that successor is live.
    #[test]
    fn retire_counts_outstanding_binds_before_clearing_the_live_session() {
        let mut wiring = MemoryReflectionLiveWiring::default();
        wiring.attach("retiring");
        wiring.outstanding_binds.insert("retiring".to_string(), 2); // successor rebinds the same id
        assert!(!wiring.retire("retiring"), "one bind still outstanding");
        assert_eq!(wiring.session(), Some("retiring"));
        assert!(wiring.retire("retiring"), "last bind retired");
        assert_eq!(wiring.session(), None);
        assert!(!wiring.retire("retiring"), "nothing left to retire");
    }
    #[test]
    fn retire_only_clears_the_live_session_never_a_successor() {
        let mut wiring = MemoryReflectionLiveWiring::default();
        wiring.attach("retiring");
        wiring.outstanding_binds.insert("retiring".to_string(), 1);
        wiring.live_session = true; // retiring session bound a live session
        wiring.attach("next");
        wiring.outstanding_binds.insert("next".to_string(), 1);
        wiring.live_session = true; // successor bound its own live session
        assert!(!wiring.retire("retiring"));
        assert_eq!(wiring.session(), Some("next"));
        assert!(wiring.live_session, "successor live session untouched");
        // The stale shutdown leaves the successor's footer and rpc bridge alone.
        wiring.shutdown(None);
        assert!(!wiring.footer.is_disposed());
    }
    /// Contract: shutdown disposes the footer whenever no bind-delivered live session holds it
    /// (a bind without a live host, or after the last retire), and a re-attach re-animates it
    /// (upstream `shutdown` returns only while `liveSession.current` is set).
    #[test]
    fn shutdown_disposes_footer_without_retire() {
        // A bind without a live host: shutdown disposes with no retire in between.
        let mut wiring = MemoryReflectionLiveWiring::default();
        wiring.attach("one");
        wiring.shutdown(Some("agent"));
        assert!(wiring.footer.is_disposed());
        wiring.attach("two");
        assert!(!wiring.footer.is_disposed());
        // A bind with a live host holds the footer until its last bind retires.
        let mut wiring = MemoryReflectionLiveWiring::default();
        wiring.attach("one");
        wiring.live_session = true; // bind delivered a live session
        wiring.shutdown(Some("agent"));
        assert!(!wiring.footer.is_disposed(), "live session still bound");
        assert!(wiring.retire("one"));
        wiring.shutdown(Some("agent"));
        assert!(wiring.footer.is_disposed());
        wiring.attach("two");
        assert!(!wiring.footer.is_disposed());
    }
    #[derive(Default)]
    struct Live {
        initial: usize,
        entries: Vec<String>,
        warnings: Vec<String>,
    }
    impl crate::worker::completion_delivery::ReflectionLiveSession for Live {
        fn session_id(&self) -> &str {
            "session"
        }
        fn append_entry(&mut self, kind: &str, _: serde_json::Value) {
            self.entries.push(kind.into());
        }
        fn notify(&mut self, _: &str, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn warn(&mut self, message: &str, error: &str) {
            panic!("{message}: {error}")
        }
        fn on_completion(&mut self, _: &str) {}
    }
    impl crate::worker::health_alert::ReflectionHealthLiveSession for Live {
        fn session_id(&self) -> &str {
            "session"
        }
        fn has_ui(&self) -> bool {
            true
        }
        fn append_entry(
            &mut self,
            name: &str,
            _: &crate::worker::health_alert::ReflectionHealthEntry,
        ) {
            self.entries.push(name.into());
        }
        fn notify(&mut self, message: &str, level: &str) {
            if level == "warning" {
                self.warnings.push(message.to_owned());
            }
        }
    }
    impl ReflectionBindLive for Live {
        fn refresh_initial_status(&mut self, _: &MemoryIdentityContext) {
            self.initial += 1;
        }
        fn completions(
            &mut self,
        ) -> &mut dyn crate::worker::completion_delivery::ReflectionLiveSession {
            self
        }
        fn health(&mut self) -> &mut dyn crate::worker::health_alert::ReflectionHealthLiveSession {
            self
        }
    }
    fn pending_completion(
        paths: &memory_core::identity::layout::MemoryIdentityPaths,
        finished: &str,
    ) {
        use crate::worker::completion_contracts::{
            CompletionDelivery, DeliveryStatus, ReflectionCompletionRecord,
        };
        crate::worker::completion_records::write_completion_record(
            &paths.reflection.join("completions"),
            &ReflectionCompletionRecord {
                schema_version: 1,
                run_id: "run-1".into(),
                identity: "agent".into(),
                category: "quick".into(),
                model: None,
                thinking: None,
                conversation_ids: vec![],
                trigger: memory_core::reflection::machine::ReflectionTrigger::Manual,
                origin: None,
                outcome: "merged".into(),
                reason: None,
                detail: None,
                started_at: finished.into(),
                finished_at: finished.into(),
                duration_ms: None,
                merged_commit_sha: None,
                files_changed: None,
                dropped_count: None,
                drop_reason: None,
                consecutive_failures: None,
                delivery: CompletionDelivery {
                    status: DeliveryStatus::Pending,
                    session_id: None,
                    consumed_at: None,
                },
            },
        )
        .unwrap();
    }
    #[test]
    fn a_denied_bind_leaves_pending_completions_for_the_owner() {
        use crate::worker::completion_contracts::REFLECTION_COMPLETION_ENTRY_TYPE;
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        crate::engine_session::prepare_memory_engine_session("agent", &paths, Default::default())
            .unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let finished = "2026-08-16T12:00:00.000Z";
        let now = chrono::DateTime::parse_from_rfc3339(finished)
            .unwrap()
            .timestamp_millis();
        pending_completion(&paths, finished);
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let mut wiring = MemoryReflectionLiveWiring::default();
        let mut denied = Live::default();
        wiring.attach("denied");
        wiring
            .bind(
                "denied",
                context.clone().with_memory_write_denied(true),
                &api,
                now,
                None,
                Some(&mut denied),
            )
            .unwrap();
        assert_eq!(denied.initial, 1);
        assert!(
            denied.entries.is_empty(),
            "a denied session consumes no completion: {:?}",
            denied.entries
        );
        // Positive control: the same pending record is still delivered to the next owner bind.
        let mut owner = Live::default();
        wiring.attach("session");
        wiring
            .bind("session", context, &api, now, None, Some(&mut owner))
            .unwrap();
        assert_eq!(owner.entries, [REFLECTION_COMPLETION_ENTRY_TYPE]);
    }
    #[test]
    fn bind_refreshes_initial_status_and_drains_pending_completions() {
        use crate::worker::completion_contracts::{
            CompletionDelivery, DeliveryStatus, REFLECTION_COMPLETION_ENTRY_TYPE,
            ReflectionCompletionRecord,
        };
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        crate::engine_session::prepare_memory_engine_session("agent", &paths, Default::default())
            .unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let finished = "2026-08-16T12:00:00.000Z";
        let now = chrono::DateTime::parse_from_rfc3339(finished)
            .unwrap()
            .timestamp_millis();
        crate::worker::completion_records::write_completion_record(
            &paths.reflection.join("completions"),
            &ReflectionCompletionRecord {
                schema_version: 1,
                run_id: "run-1".into(),
                identity: "agent".into(),
                category: "quick".into(),
                model: None,
                thinking: None,
                conversation_ids: vec![],
                trigger: memory_core::reflection::machine::ReflectionTrigger::Manual,
                origin: None,
                outcome: "merged".into(),
                reason: None,
                detail: None,
                started_at: finished.into(),
                finished_at: finished.into(),
                duration_ms: None,
                merged_commit_sha: None,
                files_changed: None,
                dropped_count: None,
                drop_reason: None,
                consecutive_failures: None,
                delivery: CompletionDelivery {
                    status: DeliveryStatus::Pending,
                    session_id: None,
                    consumed_at: None,
                },
            },
        )
        .unwrap();
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let mut wiring = MemoryReflectionLiveWiring::default();
        wiring.active_runs.lock().unwrap().start(
            "agent",
            "run-1",
            ActiveReflectionRunDetails {
                trigger: "manual".into(),
                category: "quick".into(),
                model: None,
                started_at: finished.into(),
                conversation_ids: Vec::new(),
            },
        );
        let mut live = Live::default();
        wiring.attach("session");
        wiring
            .bind("session", context, &api, now, None, Some(&mut live))
            .unwrap();
        assert_eq!(live.initial, 1);
        assert_eq!(live.entries, [REFLECTION_COMPLETION_ENTRY_TYPE]);
        assert!(!wiring.active_runs.lock().unwrap().is_active("agent"));
    }
    #[tokio::test]
    async fn registered_status_pull_reports_bound_session_and_active_run() {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        crate::engine_session::prepare_memory_engine_session("agent", &paths, Default::default())
            .unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths,
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let mut wiring = MemoryReflectionLiveWiring::default();
        wiring
            .register_rpc(
                &mut api,
                Arc::new(move || BTreeMap::from([("session".to_owned(), context.clone())])),
                Arc::new(|| 0),
                None,
            )
            .unwrap();
        let handler =
            api.registered.rpc_handlers[crate::memory_rpc_bridge::MEMORY_STATUS_RPC_METHOD].clone();
        assert_eq!(
            handler(serde_json::Value::Null).await.unwrap()["kind"],
            "unavailable"
        );
        wiring.attach("session");
        wiring.active_runs.lock().unwrap().start(
            "agent",
            "run",
            ActiveReflectionRunDetails {
                trigger: "manual".into(),
                category: "quick".into(),
                model: None,
                started_at: "now".into(),
                conversation_ids: Vec::new(),
            },
        );
        let snapshot = handler(serde_json::Value::Null).await.unwrap();
        assert_eq!(snapshot["journal"]["sessionId"], "session");
        assert_eq!(snapshot["reflection"]["activeRun"]["runId"], "run");
    }
    #[derive(Default)]
    struct Ui(Vec<String>);
    impl MemoryFooterUi for Ui {
        fn set_status(&mut self, _: &str, text: &str) {
            self.0.push(text.into());
        }
    }
    #[test]
    fn native_launch_completion_and_shutdown_publish_rpc_and_restore_footer() {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let engine = crate::engine_session::prepare_memory_engine_session(
            "agent",
            &paths,
            Default::default(),
        )
        .unwrap();
        let now = engine.repo.head_commit_timestamp().unwrap().unwrap() * 1000;
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths,
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let events = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let captured = events.clone();
        let _subscription = api.events.on(
            "senpi:extension-rpc-event",
            std::sync::Arc::new(move |value| match captured.lock() {
                Ok(mut events) => events.push(value.clone()),
                Err(error) => panic!("capture lock poisoned: {error}"),
            }),
        );
        let mut wiring = MemoryReflectionLiveWiring::default();
        let mut ui = Ui::default();
        wiring.attach("session");
        wiring.rpc.lock().unwrap().subscribe();
        wiring
            .bind("session", context, &api, now, Some(&mut ui), None)
            .unwrap();
        wiring
            .on_reflection_launched(
                "agent",
                "run",
                ActiveReflectionRunDetails {
                    trigger: "manual".into(),
                    category: "quick".into(),
                    model: Some("p/m".into()),
                    started_at: "now".into(),
                    conversation_ids: Vec::new(),
                },
                &api,
                now,
                Some(&mut ui),
            )
            .unwrap();
        assert!(ui.0.last().unwrap().ends_with("reflecting"));
        wiring
            .on_live_reflection_completed("agent", "run", &api, now, Some(&mut ui))
            .unwrap();
        assert_eq!(ui.0.last().unwrap(), "mem:agent just now");
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[1]["data"]["reflection"]["activeRun"]["runId"], "run");
        assert!(events[2]["data"]["reflection"].get("activeRun").is_none());
        drop(events);
        wiring.shutdown(Some("agent"));
        assert!(!wiring.active_runs.lock().unwrap().is_active("agent"));
        let before = ui.0.len();
        wiring.footer.tick_session_at("session", &mut ui, 90);
        assert_eq!(before, ui.0.len());
    }
    #[test]
    fn session_attached_after_shutdown_animates_footer_again() {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let engine = crate::engine_session::prepare_memory_engine_session(
            "agent",
            &paths,
            Default::default(),
        )
        .unwrap();
        let now = engine.repo.head_commit_timestamp().unwrap().unwrap() * 1000;
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths,
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let mut wiring = MemoryReflectionLiveWiring::default();
        let mut ui = Ui::default();
        wiring.attach("one");
        wiring
            .bind("one", context.clone(), &api, now, Some(&mut ui), None)
            .unwrap();
        wiring.shutdown(Some("agent"));
        assert!(wiring.footer.is_disposed());
        wiring.attach("two");
        wiring
            .bind("two", context, &api, now, Some(&mut ui), None)
            .unwrap();
        wiring
            .on_reflection_launched(
                "agent",
                "run",
                ActiveReflectionRunDetails {
                    trigger: "manual".into(),
                    category: "quick".into(),
                    model: None,
                    started_at: "now".into(),
                    conversation_ids: Vec::new(),
                },
                &api,
                now,
                Some(&mut ui),
            )
            .unwrap();
        assert!(wiring.footer.is_animating());
        assert!(
            ui.0.last().unwrap().ends_with(" reflecting"),
            "{:?}",
            ui.0.last()
        );
        wiring.footer.tick_session_at("two", &mut ui, 90);
        assert_eq!(ui.0.last().unwrap(), "mem:agent ⠙ reflecting");
    }
    #[test]
    fn a_run_reading_one_conversation_never_paints_an_idle_session() {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let engine = crate::engine_session::prepare_memory_engine_session(
            "agent",
            &paths,
            Default::default(),
        )
        .unwrap();
        let now = engine.repo.head_commit_timestamp().unwrap().unwrap() * 1000;
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths,
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let mut wiring = MemoryReflectionLiveWiring::default();
        let mut busy = Ui::default();
        let mut idle = Ui::default();
        wiring.attach("busy");
        wiring
            .bind("busy", context.clone(), &api, now, Some(&mut busy), None)
            .unwrap();
        wiring.attach("idle");
        wiring
            .bind("idle", context, &api, now, Some(&mut idle), None)
            .unwrap();
        wiring
            .on_reflection_launched(
                "agent",
                "run",
                ActiveReflectionRunDetails {
                    trigger: "manual".into(),
                    category: "quick".into(),
                    model: None,
                    started_at: "now".into(),
                    conversation_ids: vec!["busy".into()],
                },
                &api,
                now,
                Some(&mut busy),
            )
            .unwrap();
        assert_eq!(wiring.footer.animating_sessions(), ["busy"]);
        assert!(
            busy.0.last().unwrap().ends_with(" reflecting"),
            "{:?}",
            busy.0.last()
        );
        assert!(!idle.0.iter().any(|line| line.ends_with("reflecting")));
        wiring
            .on_live_reflection_completed("agent", "run", &api, now, Some(&mut busy))
            .unwrap();
        assert!(wiring.footer.animating_sessions().is_empty());
        assert!(!idle.0.iter().any(|line| line.ends_with("reflecting")));
    }
    #[test]
    fn session_bind_warns_once_for_three_all_dropped_completions_that_happened_offline() {
        use crate::worker::completion_contracts::{
            CompletionDelivery, DeliveryStatus, ReflectionCompletionRecord,
        };
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        crate::engine_session::prepare_memory_engine_session("agent", &paths, Default::default())
            .unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-09T12:00:00.000Z")
            .unwrap()
            .timestamp_millis();
        let completions = paths.reflection.join("completions");
        for index in [1i64, 2, 3] {
            let at = chrono::DateTime::from_timestamp_millis(now - index * 1000)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            crate::worker::completion_records::write_completion_record(
                &completions,
                &ReflectionCompletionRecord {
                    schema_version: 1,
                    run_id: format!("offline-{index}"),
                    identity: "agent".into(),
                    category: "quick".into(),
                    model: None,
                    thinking: None,
                    conversation_ids: vec![],
                    trigger: memory_core::reflection::machine::ReflectionTrigger::Manual,
                    origin: None,
                    outcome: "no_changes".into(),
                    reason: None,
                    detail: None,
                    started_at: at.clone(),
                    finished_at: at,
                    duration_ms: None,
                    merged_commit_sha: None,
                    files_changed: None,
                    dropped_count: Some(1),
                    drop_reason: Some("frontmatter".into()),
                    consecutive_failures: None,
                    delivery: CompletionDelivery {
                        status: DeliveryStatus::Pending,
                        session_id: None,
                        consumed_at: None,
                    },
                },
            )
            .unwrap();
        }
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let mut wiring = MemoryReflectionLiveWiring::default();
        let mut live = Live::default();
        wiring.attach("reflection-recipient");
        wiring
            .bind(
                "reflection-recipient",
                context.clone(),
                &api,
                now,
                None,
                Some(&mut live),
            )
            .unwrap();
        wiring
            .bind(
                "reflection-recipient",
                context,
                &api,
                now,
                None,
                Some(&mut live),
            )
            .unwrap();
        assert_eq!(
            live.warnings,
            vec!["Memory reflection dropped every entry in 3 runs in a row."]
        );
    }
}
