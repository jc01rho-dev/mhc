type ArcSyncStatus = std::sync::Arc<
    dyn Fn(&std::path::Path) -> Option<crate::sync_runner::SyncRepoStatus> + Send + Sync,
>;
use crate::{context::MemoryIdentityContext, status_active_runs::ActiveReflectionRun};
use memory_core::git::{GitMemoryRepo, GitMemoryRepoOptions, errors::GitError};
use std::collections::BTreeMap;
pub const MEMORY_UPDATED_RPC_EVENT: &str = "omo.memory.updated";
pub const MEMORY_STATUS_RPC_METHOD: &str = "omo.memory.status";
pub use crate::facts_apply_rpc::MEMORY_FACTS_APPLY_RPC_METHOD;
pub trait MemoryRpcBridgeDeps {
    fn resolve_context(&self, session: &str) -> Option<&MemoryIdentityContext>;
    fn active_run(&self, identity: &str) -> Option<&ActiveReflectionRun>;
}
pub trait MemoryRpcEmitter {
    fn emit(&mut self, name: &str, data: &serde_json::Value);
}
pub type MemoryRpcDepsResolver =
    std::sync::Arc<dyn Fn() -> Box<dyn MemoryRpcBridgeDeps + Send> + Send + Sync>;
pub fn register_memory_rpc_bridge(
    api: &mut maho_ext_api::ExtensionApi,
    bridge: std::sync::Arc<std::sync::Mutex<MemoryRpcBridge>>,
    deps: MemoryRpcDepsResolver,
    now: std::sync::Arc<dyn Fn() -> i64 + Send + Sync>,
    apply_facts: Option<crate::facts_apply_rpc::MemoryFactsApplier>,
) -> Result<(), maho_ext_api::ExtensionFailure> {
    let status_bridge = bridge.clone();
    let status_deps = deps.clone();
    let status_now = now.clone();
    api.rpc_handle(
        MEMORY_STATUS_RPC_METHOD,
        std::sync::Arc::new(move |_| {
            // Resolve deps before taking the bridge lock: sync paths lock runs then bridge.
            let deps = status_deps();
            let now = status_now();
            let result = status_bridge
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .status(deps.as_ref(), now);
            Box::pin(async move {
                result.map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))
            })
        }),
    )?;
    // senpi `onRpcSubscribed`: a client that subscribes gets the full snapshot at once, and pushes start from then on.
    // The bridge is held weakly so the subscription it keeps does not pin the bridge.
    let replay_bridge = std::sync::Arc::downgrade(&bridge);
    let replay_deps = deps.clone();
    let replay_now = now.clone();
    let replay = api
        .events
        .on_native::<maho_ext_api::ExtensionRpcReplaySlot>(
            maho_ext_api::EXTENSION_RPC_SUBSCRIBED_CHANNEL,
            std::sync::Arc::new(move |slot: &maho_ext_api::ExtensionRpcReplaySlot| {
                let Some(send) = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                else {
                    return;
                };
                let Some(bridge) = replay_bridge.upgrade() else {
                    return;
                };
                // Resolve deps before taking the bridge lock: sync paths lock runs then bridge.
                let deps = replay_deps();
                let now = replay_now();
                let snapshot = bridge
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replay_full(deps.as_ref(), now);
                if let Ok(Some(snapshot)) = snapshot {
                    send(MEMORY_UPDATED_RPC_EVENT, &snapshot);
                }
            }),
        );
    bridge
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replay = Some(replay);
    // `omo.memory.facts.apply`: the facts extractor's apply for the bound session; absent registers nothing.
    let Some(apply) = apply_facts else {
        return Ok(());
    };
    let publisher = std::sync::Arc::new(maho_ext_api::ExtensionApi::new(
        api.registered.clone(),
        api.profile.clone(),
        api.events.clone(),
        api.runtime.clone(),
    ));
    api.rpc_handle(MEMORY_FACTS_APPLY_RPC_METHOD,std::sync::Arc::new(move |request|{
        let session=bridge.lock().unwrap_or_else(std::sync::PoisonError::into_inner).bound_session();
        let apply=apply.clone();let bridge=bridge.clone();let deps=deps.clone();let now=now.clone();let publisher=publisher.clone();
        Box::pin(async move{
            let Some(session)=session else{return Ok(serde_json::json!({"kind":"unavailable","reason":"No bound memory session."}));};
            let applied=apply(request,Some(session)).await.map_err(maho_ext_api::ExtensionFailure::new)?;
            if applied["outcome"]=="committed"{
                let deps=deps();let now=now();
                // A failed push never fails the apply that already committed.
                let _=bridge.lock().unwrap_or_else(std::sync::PoisonError::into_inner).sync_native(deps.as_ref(),&publisher,now);
            }
            Ok(applied)
        })
    }))
}
/// Sessions an RPC client subscribed to. A reload builds a new bridge but keeps the client's subscription and does
/// not announce it again, so the set outlives the bridge.
static SUBSCRIBED_SESSIONS: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());
fn subscribed_sessions() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<String>> {
    SUBSCRIBED_SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
#[derive(Default)]
pub struct MemoryRpcBridge {
    pub sync_status: Option<ArcSyncStatus>,
    /// Set by the first RPC client subscription; until then no push is built, so a terminal session pays nothing.
    subscribed: bool,
    /// Keeps the subscription to `EXTENSION_RPC_SUBSCRIBED_CHANNEL` alive for the bridge's life.
    replay: Option<maho_ext_api::BusSubscription>,
    session_id: Option<String>,
    last_snapshot: Option<String>,
    disposed: bool,
    /// Bumped by every attach/detach: a snapshot built for an older binding is never published.
    binding_generation: u64,
    repos: BTreeMap<std::path::PathBuf, GitMemoryRepo>,
    token_estimates: BTreeMap<String, usize>,
    tree_stats: BTreeMap<String, crate::memory_rpc_snapshot_state::MemoryTreeStats>,
}
impl MemoryRpcBridge {
    /// A client subscribed to the extension events: pushes are built from now on.
    pub fn subscribe(&mut self) {
        if self.disposed {
            return;
        }
        self.subscribed = true;
        if let Some(session) = &self.session_id {
            subscribed_sessions().insert(session.clone());
        }
    }
    /// The subscriber's full snapshot, sent at once to that client alone. The first subscriber's becomes the last
    /// published one, so pushes that repeat it are skipped; a later one's does not, because the earlier clients did
    /// not receive it. Without a bound session there is nothing to send yet, and the next push builds it.
    pub fn replay_full(
        &mut self,
        deps: &dyn MemoryRpcBridgeDeps,
        now: i64,
    ) -> Result<Option<serde_json::Value>, GitError> {
        let first = !self.subscribed;
        self.subscribe();
        let Some(snapshot) = self.build_snapshot(deps, now)? else {
            return Ok(None);
        };
        if first {
            self.last_snapshot = Some(snapshot.to_string());
        }
        Ok(Some(snapshot))
    }
    pub fn attach(&mut self, session: &str) {
        if self.disposed {
            return;
        }
        self.session_id = Some(session.into());
        if self.subscribed {
            subscribed_sessions().insert(session.into());
        } else {
            self.subscribed = subscribed_sessions().contains(session);
        }
        self.last_snapshot = None;
        self.binding_generation += 1;
    }
    pub fn bound_session(&self) -> Option<String> {
        if self.disposed {
            None
        } else {
            self.session_id.clone()
        }
    }
    pub fn detach(&mut self) {
        self.session_id = None;
        self.last_snapshot = None;
        self.binding_generation += 1;
    }
    pub fn dispose(&mut self) {
        self.disposed = true;
        self.replay = None;
        self.detach();
    }
    fn build_snapshot(
        &mut self,
        deps: &dyn MemoryRpcBridgeDeps,
        now: i64,
    ) -> Result<Option<serde_json::Value>, GitError> {
        if self.disposed {
            return Ok(None);
        }
        let Some(session) = &self.session_id else {
            return Ok(None);
        };
        let Some(context) = deps.resolve_context(session) else {
            return Ok(None);
        };
        let repo = match self.repos.entry(context.identity_paths.repo.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(GitMemoryRepo::new(
                GitMemoryRepoOptions::new(&context.identity_paths.repo, "omo-memory-rpc"),
            )?),
        };
        let repo_state = crate::memory_rpc_snapshot_state::read_memory_rpc_repo_state_with(
            repo,
            &mut self.token_estimates,
            &mut self.tree_stats,
        )?;
        let journal =
            crate::memory_rpc_snapshot_state::read_memory_rpc_journal_state(context, session);
        let health = crate::memory_rpc_snapshot_state::read_memory_rpc_health(context, now);
        let mut reflection = serde_json::json!({"backlogSteps":journal.backlog_steps,"pendingCompaction":journal.pending_compaction,"consecutiveFailures":health["streak"]});
        if let Some(run) = deps.active_run(&context.identity) {
            let mut value = serde_json::json!({"runId":run.run_id,"trigger":run.details.trigger,"category":run.details.category,"startedAt":run.details.started_at});
            if let Some(model) = &run.details.model {
                value["model"] = model.clone().into();
            }
            reflection["activeRun"] = value;
        }
        if let Some(last) = health.get("lastOutcome") {
            reflection["lastOutcome"] = last.clone();
        }
        if let Some(fingerprint) = health.get("fingerprint") {
            reflection["lastFailureFingerprint"] = fingerprint.clone();
        }
        if let Some(consolidation) =
            crate::memory_rpc_snapshot_state::read_last_consolidation_at(context)
        {
            reflection["lastConsolidationAtISO"] = consolidation.into();
        }
        let mut snapshot = serde_json::json!({"schemaVersion":1,"identity":context.identity,"repo":repo_state,"reflection":reflection,"journal":{"sessionId":session,"totalSteps":journal.total_steps,"reflectedSteps":journal.reflected_steps}});
        if let Some(status) = self
            .sync_status
            .as_ref()
            .and_then(|read| read(&context.identity_paths.repo))
        {
            snapshot["sync"] = crate::sync_status_cached::rpc_status(&status);
        }
        Ok(Some(snapshot))
    }
    pub fn sync(
        &mut self,
        deps: &dyn MemoryRpcBridgeDeps,
        emitter: Option<&mut dyn MemoryRpcEmitter>,
        now: i64,
    ) -> Result<(), GitError> {
        let Some(emitter) = emitter else {
            return Ok(());
        };
        if !self.subscribed {
            return Ok(());
        }
        let Some(snapshot) = self.build_snapshot(deps, now)? else {
            return Ok(());
        };
        let fingerprint = snapshot.to_string();
        if self.last_snapshot.as_ref() == Some(&fingerprint) {
            return Ok(());
        }
        self.last_snapshot = Some(fingerprint);
        emitter.emit(MEMORY_UPDATED_RPC_EVENT, &snapshot);
        Ok(())
    }
    /// `sync(signal)`: skips when aborted, disposed, or the binding generation changed while the
    /// snapshot was built.
    pub fn sync_with_signal(
        &mut self,
        deps: &dyn MemoryRpcBridgeDeps,
        emitter: Option<&mut dyn MemoryRpcEmitter>,
        now: i64,
        signal: Option<&maho_ext_api::AbortSignal>,
    ) -> Result<(), GitError> {
        let aborted = || signal.is_some_and(maho_ext_api::AbortSignal::is_aborted);
        let Some(emitter) = emitter else {
            return Ok(());
        };
        if self.disposed || !self.subscribed || aborted() {
            return Ok(());
        }
        let generation = self.binding_generation;
        let Some(snapshot) = self.build_snapshot(deps, now)? else {
            return Ok(());
        };
        if aborted() || self.disposed || generation != self.binding_generation {
            return Ok(());
        }
        let fingerprint = snapshot.to_string();
        if self.last_snapshot.as_ref() == Some(&fingerprint) {
            return Ok(());
        }
        self.last_snapshot = Some(fingerprint);
        emitter.emit(MEMORY_UPDATED_RPC_EVENT, &snapshot);
        Ok(())
    }
    pub fn status(
        &mut self,
        deps: &dyn MemoryRpcBridgeDeps,
        now: i64,
    ) -> Result<serde_json::Value, GitError> {
        Ok(self.build_snapshot(deps, now)?.unwrap_or_else(
            || serde_json::json!({"kind":"unavailable","reason":"No bound memory session."}),
        ))
    }
    pub fn sync_native(
        &mut self,
        deps: &dyn MemoryRpcBridgeDeps,
        api: &maho_ext_api::ExtensionApi,
        now: i64,
    ) -> Result<(), String> {
        self.sync_native_with_signal(deps, api, now, None)
    }
    /// `sync(signal)` for the native emitter: skips when aborted, disposed, or the binding generation
    /// changed while the snapshot was built.
    pub fn sync_native_with_signal(
        &mut self,
        deps: &dyn MemoryRpcBridgeDeps,
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        signal: Option<&maho_ext_api::AbortSignal>,
    ) -> Result<(), String> {
        let aborted = || signal.is_some_and(maho_ext_api::AbortSignal::is_aborted);
        if self.disposed || !self.subscribed || aborted() {
            return Ok(());
        }
        let generation = self.binding_generation;
        let Some(snapshot) = self
            .build_snapshot(deps, now)
            .map_err(|error| error.to_string())?
        else {
            return Ok(());
        };
        if aborted() || self.disposed || generation != self.binding_generation {
            return Ok(());
        }
        let fingerprint = snapshot.to_string();
        if self.last_snapshot.as_ref() == Some(&fingerprint) {
            return Ok(());
        }
        self.last_snapshot = Some(fingerprint);
        api.rpc_emit(MEMORY_UPDATED_RPC_EVENT, &snapshot)
            .map_err(|error| error.to_string())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Deps {
        context: Option<MemoryIdentityContext>,
    }
    impl MemoryRpcBridgeDeps for Deps {
        fn resolve_context(&self, _: &str) -> Option<&MemoryIdentityContext> {
            self.context.as_ref()
        }
        fn active_run(&self, _: &str) -> Option<&ActiveReflectionRun> {
            None
        }
    }
    #[derive(Default)]
    struct Emitter(Vec<serde_json::Value>);
    impl MemoryRpcEmitter for Emitter {
        fn emit(&mut self, name: &str, data: &serde_json::Value) {
            assert_eq!(name, MEMORY_UPDATED_RPC_EVENT);
            self.0.push(data.clone());
        }
    }
    fn deps(root: &std::path::Path) -> Deps {
        let paths = memory_core::identity::layout::build_identity_paths(root, "agent");
        crate::engine_session::prepare_memory_engine_session("agent", &paths, Default::default())
            .unwrap();
        Deps {
            context: Some(MemoryIdentityContext::new(
                "agent".into(),
                paths,
                crate::binding::MemorySessionBinding {
                    identity: "agent".into(),
                    repo_path_hash: "hash".into(),
                    bound_at: 0.0,
                },
            )),
        }
    }
    #[test]
    fn attach_resets_snapshot_fingerprint() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        let mut emitter = Emitter::default();
        bridge.attach("one");
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        bridge.attach("two");
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0.len(), 2);
        assert_eq!(emitter.0[1]["journal"]["sessionId"], "two");
    }
    #[test]
    fn an_aborted_sync_publishes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        let mut emitter = Emitter::default();
        bridge.attach("one");
        let signal = maho_ext_api::AbortSignal::default();
        signal.abort();
        bridge
            .sync_with_signal(&deps, Some(&mut emitter), 0, Some(&signal))
            .unwrap();
        assert!(emitter.0.is_empty());
        bridge
            .sync_with_signal(&deps, Some(&mut emitter), 0, None)
            .unwrap();
        assert_eq!(emitter.0.len(), 1);
    }
    /// A bridge whose client has subscribed, so it pushes.
    fn subscribed_bridge() -> MemoryRpcBridge {
        let mut bridge = MemoryRpcBridge::default();
        bridge.subscribe();
        bridge
    }
    #[test]
    fn an_unsubscribed_bridge_builds_no_push_and_reads_nothing() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = MemoryRpcBridge::default();
        bridge.attach("never-subscribed");
        let mut emitter = Emitter::default();
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        bridge
            .sync_native(
                &deps,
                &maho_ext_api::ExtensionApi::new(
                    maho_ext_api::LoadedExtension::new(
                        "memory",
                        root.path().into(),
                        Default::default(),
                    ),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                ),
                0,
            )
            .unwrap();
        assert!(emitter.0.is_empty());
        assert!(bridge.repos.is_empty());
        assert!(bridge.token_estimates.is_empty());
        assert!(bridge.last_snapshot.is_none());
        // A pull still answers, and it does not subscribe the bridge.
        assert_eq!(
            bridge.status(&deps, 0).unwrap()["journal"]["sessionId"],
            "never-subscribed"
        );
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert!(emitter.0.is_empty());
    }
    /// Changes what the next snapshot of `session` reports.
    fn set_total_steps(deps: &Deps, session: &str, steps: u64) {
        let path = deps
            .context
            .as_ref()
            .unwrap()
            .identity_paths
            .transcripts
            .join(session);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("state.json"),
            serde_json::json!({"total_completed_steps":steps,"reflected_completed_steps":0,"steps_since_last_successful_reflection":steps,"pending_compaction":false}).to_string(),
        )
        .unwrap();
    }
    #[test]
    fn a_later_subscriber_does_not_swallow_a_change_the_earlier_ones_have_not_seen() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = MemoryRpcBridge::default();
        let mut emitter = Emitter::default();
        bridge.attach("two-subscribers");
        bridge.replay_full(&deps, 0).unwrap().expect("first replay");
        set_total_steps(&deps, "two-subscribers", 7);
        let second = bridge
            .replay_full(&deps, 0)
            .unwrap()
            .expect("second replay");
        assert_eq!(second["journal"]["totalSteps"], 7.0);
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0, [second]);
    }
    #[test]
    fn a_subscription_before_the_session_is_bound_starts_pushes_once_it_is() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = MemoryRpcBridge::default();
        let mut emitter = Emitter::default();
        assert!(bridge.replay_full(&deps, 0).unwrap().is_none());
        bridge.attach("subscribed-early");
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0.len(), 1);
    }
    #[test]
    fn a_reloaded_bridge_keeps_pushing_to_the_sessions_subscriber() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut before = MemoryRpcBridge::default();
        before.attach("reloaded");
        before.replay_full(&deps, 0).unwrap().expect("replay");
        before.detach();
        // The reload builds a new bridge; the client's subscription is not announced again.
        let mut after = MemoryRpcBridge::default();
        let mut emitter = Emitter::default();
        after.attach("reloaded");
        after.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0.len(), 1);
        after.dispose();
        assert!(after.replay_full(&deps, 0).unwrap().is_none());
    }
    #[test]
    fn a_new_subscriber_gets_the_full_snapshot_at_once_and_repeats_are_not_pushed() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let context = deps.context.clone().unwrap();
        let bridge = std::sync::Arc::new(std::sync::Mutex::new(MemoryRpcBridge::default()));
        bridge.lock().unwrap().attach("one-subscriber");
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", root.path().into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        register_memory_rpc_bridge(
            &mut api,
            bridge.clone(),
            std::sync::Arc::new(move || {
                Box::new(Deps {
                    context: Some(context.clone()),
                })
            }),
            std::sync::Arc::new(|| 0),
            None,
        )
        .unwrap();
        let received: std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>> =
            Default::default();
        let sink = received.clone();
        let slot: maho_ext_api::ExtensionRpcReplaySlot =
            std::sync::Arc::new(std::sync::Mutex::new(Some(std::sync::Arc::new(
                move |name: &str, data: &serde_json::Value| {
                    sink.lock().unwrap().push((name.to_owned(), data.clone()));
                },
            ))));
        api.events
            .emit_native(maho_ext_api::EXTENSION_RPC_SUBSCRIBED_CHANNEL, &slot);
        let replayed = received.lock().unwrap().clone();
        assert_eq!(replayed.len(), 1, "{replayed:?}");
        assert_eq!(replayed[0].0, MEMORY_UPDATED_RPC_EVENT);
        assert_eq!(replayed[0].1["journal"]["sessionId"], "one-subscriber");
        // The replayed snapshot is the last published one, so the next push of the same state is skipped.
        let mut emitter = Emitter::default();
        bridge
            .lock()
            .unwrap()
            .sync(&deps, Some(&mut emitter), 0)
            .unwrap();
        assert!(emitter.0.is_empty());
        // The subscription is what turns pushes on: the next change is pushed.
        set_total_steps(&deps, "one-subscriber", 3);
        bridge
            .lock()
            .unwrap()
            .sync(&deps, Some(&mut emitter), 0)
            .unwrap();
        assert_eq!(emitter.0.len(), 1);
        assert_eq!(emitter.0[0]["journal"]["totalSteps"], 3.0);
        // A disposed bridge no longer listens for subscribers.
        bridge.lock().unwrap().dispose();
        api.events
            .emit_native(maho_ext_api::EXTENSION_RPC_SUBSCRIBED_CHANNEL, &slot);
        assert_eq!(received.lock().unwrap().len(), 1);
    }
    #[test]
    fn detached_pull_is_unavailable_without_reading_repository() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        assert_eq!(bridge.status(&deps, 0).unwrap()["kind"], "unavailable");
        assert!(bridge.repos.is_empty());
    }
    #[test]
    fn missing_rpc_never_builds_bound_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        bridge.attach("session");
        bridge.sync(&deps, None, 0).unwrap();
        assert!(bridge.repos.is_empty());
        assert!(bridge.token_estimates.is_empty());
        assert!(bridge.last_snapshot.is_none());
    }
    #[test]
    fn pull_does_not_consume_next_push() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        bridge.attach("session");
        let snapshot = bridge.status(&deps, 0).unwrap();
        assert!(bridge.last_snapshot.is_none());
        let mut emitter = Emitter::default();
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0, [snapshot]);
    }
    #[test]
    fn dirty_repository_changes_push_fingerprint() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        bridge.attach("session");
        let mut emitter = Emitter::default();
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        std::fs::write(
            deps.context
                .as_ref()
                .unwrap()
                .identity_paths
                .repo
                .join("new.md"),
            "uncommitted",
        )
        .unwrap();
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0.len(), 2);
        assert_eq!(emitter.0[1]["repo"]["dirty"], true);
    }
    #[tokio::test]
    async fn native_registered_status_handler_matches_rpc_wire_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let context = deps(root.path()).context.unwrap();
        let bridge = std::sync::Arc::new(std::sync::Mutex::new(MemoryRpcBridge::default()));
        bridge.lock().unwrap().attach("session");
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", root.path().into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        register_memory_rpc_bridge(
            &mut api,
            bridge.clone(),
            std::sync::Arc::new(move || {
                Box::new(Deps {
                    context: Some(context.clone()),
                })
            }),
            std::sync::Arc::new(|| 0),
            None,
        )
        .unwrap();
        let snapshot =
            (api.registered.rpc_handlers[MEMORY_STATUS_RPC_METHOD])(serde_json::Value::Null)
                .await
                .unwrap();
        assert_eq!(snapshot["identity"], "agent");
        assert_eq!(snapshot["journal"]["sessionId"], "session");
        let event = serde_json::json!({"type":"extension_event","name":MEMORY_UPDATED_RPC_EVENT,"data":snapshot});
        let wire = maho_rpc::jsonl::serialize_json_line(
            maho_rpc::json_event::to_json_event(&event)
                .unwrap()
                .as_ref(),
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&wire).unwrap(),
            event
        );
        bridge.lock().unwrap().detach();
        assert_eq!(
            (api.registered.rpc_handlers[MEMORY_STATUS_RPC_METHOD])(serde_json::Value::Null)
                .await
                .unwrap()["kind"],
            "unavailable"
        );
    }
    #[test]
    fn native_rpc_push_uses_host_bus_and_dedupes() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        bridge.attach("session");
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", root.path().into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = events.clone();
        let _subscription = api.events.on(
            "senpi:extension-rpc-event",
            std::sync::Arc::new(move |event| match capture.lock() {
                Ok(mut events) => events.push(event.clone()),
                Err(error) => panic!("capture lock poisoned: {error}"),
            }),
        );
        bridge.sync_native(&deps, &api, 0).unwrap();
        bridge.sync_native(&deps, &api, 0).unwrap();
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["name"], MEMORY_UPDATED_RPC_EVENT);
        assert_eq!(events[0]["data"]["identity"], "agent");
    }
    #[test]
    fn real_snapshot_dedupes_and_pull_does_not_emit() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        let mut emitter = Emitter::default();
        bridge.attach("session");
        for _ in 0..3 {
            bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        }
        assert_eq!(emitter.0.len(), 1);
        let snapshot = bridge.status(&deps, 0).unwrap();
        assert_eq!(snapshot, emitter.0[0]);
        assert_eq!(snapshot["identity"], "agent");
        assert_eq!(snapshot["journal"]["sessionId"], "session");
        assert_eq!(emitter.0.len(), 1);
    }
    #[test]
    fn no_rpc_does_no_git_and_unbound_is_unavailable() {
        let deps = Deps { context: None };
        let mut bridge = subscribed_bridge();
        assert_eq!(bridge.status(&deps, 0).unwrap()["kind"], "unavailable");
        bridge.attach("session");
        bridge.sync(&deps, None, 0).unwrap();
        assert!(bridge.repos.is_empty());
        let mut emitter = Emitter::default();
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert!(emitter.0.is_empty());
        assert!(bridge.repos.is_empty());
    }
    #[test]
    fn detach_reattach_and_dispose() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        let mut emitter = Emitter::default();
        bridge.attach("session");
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        bridge.detach();
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0.len(), 1);
        bridge.attach("session");
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0.len(), 2);
        bridge.dispose();
        bridge.attach("session");
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0.len(), 2);
        assert_eq!(bridge.status(&deps, 0).unwrap()["kind"], "unavailable");
    }
    #[test]
    fn journal_change_pushes_fresh_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let deps = deps(root.path());
        let mut bridge = subscribed_bridge();
        let mut emitter = Emitter::default();
        bridge.attach("session");
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        let path = deps
            .context
            .as_ref()
            .unwrap()
            .identity_paths
            .transcripts
            .join("session");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("state.json"),r#"{"total_completed_steps":42,"reflected_completed_steps":28,"steps_since_last_successful_reflection":14,"pending_compaction":true}"#).unwrap();
        bridge.sync(&deps, Some(&mut emitter), 0).unwrap();
        assert_eq!(emitter.0.len(), 2);
        assert_eq!(emitter.0[1]["reflection"]["backlogSteps"], 14.0);
        assert_eq!(emitter.0[1]["journal"]["totalSteps"], 42.0);
    }
}
