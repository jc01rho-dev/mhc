//! Projects the host's registry entries into the views `derive_session_status` reads (senpi
//! `session-status-source.ts`). An in-process entry is read from its live `AgentSession`; a worker-isolate entry from
//! the last state snapshot its worker published. Identity is read from the runtime first, because a
//! `new_session`/`switch_session` moves the durable id and file before the registry's own metadata sync runs.
//!
//! ADAPTATION: senpi reads the registry synchronously; the Rust registries sit behind async locks, so the host
//! pushes each entry's registry half here whenever it changes ([`HostStatusSource::upsert`]) and the runtime half
//! is read live, only while some subscription exists.
use crate::session_status::{SessionStatusEntryView, SessionStatusRuntimeView, SessionView};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Where an entry's runtime half is read from.
#[derive(Clone)]
pub enum StatusRuntime {
    None,
    Session(Arc<maho_core::agent_session_runtime::AgentSessionRuntime>),
    Worker(Arc<crate::session_worker_client::SessionWorkerClient>),
}

#[derive(Clone)]
struct SourceEntry {
    entry: SessionStatusEntryView,
    runtime: StatusRuntime,
}

/// The host's sessions as the status stream sees them (senpi `registryStatusSource`).
#[derive(Default)]
pub struct HostStatusSource {
    entries: BTreeMap<String, SourceEntry>,
}

impl HostStatusSource {
    pub fn upsert(
        &mut self,
        session_id: &str,
        entry: SessionStatusEntryView,
        runtime: StatusRuntime,
    ) {
        self.entries
            .insert(session_id.to_owned(), SourceEntry { entry, runtime });
    }

    pub fn remove(&mut self, session_id: &str) {
        self.entries.remove(session_id);
    }
}

/// The host's status stream together with the sessions it reads (senpi `SessionEventWriter.status` + its source).
#[derive(Default)]
pub struct SessionStatusHub {
    pub stream: crate::session_status_stream::SessionStatusStream,
    pub source: HostStatusSource,
}

/// Why a held session is held, with how many peer deliveries wait behind the hold (senpi#7583).
pub fn live_row_hold(
    session: &maho_core::agent_session::AgentSession,
) -> Option<crate::session_row_hold::SessionRowHold> {
    // The hold is decided first: `session_row_hold` reads the pending count only as the row's `queueDepth`, so a
    // session with no reportable hold never counts its queue, and a held one counts it once.
    let row = crate::session_row_hold::session_row_hold(&session.holds(), 0)?;
    let mut hold: crate::session_row_hold::SessionRowHold = serde_json::from_value(row).ok()?;
    hold.queue_depth = session.external_admission().pending_count();
    Some(hold)
}

/// What a live in-process session contributes (senpi `sessionRuntimeView`).
pub fn session_runtime_view(
    session: &maho_core::agent_session::AgentSession,
) -> SessionStatusRuntimeView {
    let model = session.model();
    SessionStatusRuntimeView {
        hold: live_row_hold(session),
        is_streaming: session.is_streaming(),
        is_compacting: session.is_compacting(),
        model: Some((model.provider.clone(), model.id.clone())),
        thinking_level: Some(session.thinking_level().as_str().to_owned()),
        steering: session.get_steering_messages().len(),
        follow_up: session.get_follow_up_messages().len(),
        // The host's pending question frames are counted by the fanout (`SessionStatusDelivery`).
        pending_questions: 0,
        waiting: session.retry_wait(),
    }
}

/// What a worker's last published state contributes (senpi `runtimeView` over `worker.snapshot.state`). A
/// snapshot's own `hold` (senpi#7583) rides here, since the worker publishes no separate `snapshot.hold`.
pub fn worker_runtime_view(state: &Value) -> SessionStatusRuntimeView {
    let count = |key: &str| state[key].as_array().map_or(0, Vec::len);
    SessionStatusRuntimeView {
        is_streaming: state["isStreaming"] == true,
        is_compacting: state["isCompacting"] == true,
        model: state["model"]["provider"]
            .as_str()
            .zip(state["model"]["id"].as_str())
            .map(|(provider, id)| (provider.to_owned(), id.to_owned())),
        thinking_level: state["thinkingLevel"].as_str().map(str::to_owned),
        steering: count("steering"),
        follow_up: count("followUp"),
        pending_questions: count("pendingQuestions"),
        waiting: state
            .get("retryWait")
            .and_then(|value| serde_json::from_value(value.clone()).ok()),
        // senpi#7583: a worker's hold rides its last published state's `holds`.
        hold: crate::session_row_hold::worker_state_row_hold(state),
    }
}

/// The registry fields of one entry [`entry_view`] projects (senpi `RpcSessionEntry`).
pub struct RegistryEntryFields<'a> {
    pub state: crate::session_registry::RpcSessionState,
    pub kind: maho_ext_api::SessionKind,
    pub cwd: &'a str,
    pub attachments: i64,
    /// The registry's `lastCommandAt`; `None` while the entry has never seen activity (senpi#6415).
    pub last_activity_at: Option<f64>,
    pub durable_session_id: Option<String>,
    pub session_path: Option<String>,
    pub context: &'a BTreeMap<String, String>,
    pub overlay: Option<&'a crate::session_context_patch::SessionContextOverlay>,
}

/// The registry half of an entry (senpi `entryView`): the published context is the open-time context overlaid with
/// every patch, and `open_context` is the frozen one `childrenOf` matching reads.
pub fn entry_view(fields: RegistryEntryFields<'_>) -> SessionStatusEntryView {
    let RegistryEntryFields {
        state,
        kind,
        cwd,
        attachments,
        last_activity_at,
        durable_session_id,
        session_path,
        context,
        overlay,
    } = fields;
    let open_context: Map<String, Value> = context
        .iter()
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect();
    SessionStatusEntryView {
        state,
        kind: if kind == maho_ext_api::SessionKind::Worker {
            "worker"
        } else {
            "interactive"
        },
        cwd: cwd.to_owned(),
        attachments,
        last_activity_at,
        durable_session_id,
        session_path,
        name: None,
        context: crate::session_context_patch::published_session_context(context, overlay),
        open_context: Some(open_context),
    }
}

impl crate::session_status_stream::SessionStatusSource for HostStatusSource {
    fn session_ids(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    fn view(&self, session_id: &str) -> Option<SessionView> {
        let source = self.entries.get(session_id)?;
        let mut entry = source.entry.clone();
        let runtime = match &source.runtime {
            StatusRuntime::None => None,
            StatusRuntime::Session(runtime) => {
                let session = runtime.session();
                entry.durable_session_id = Some(session.session_id());
                if let Some(path) = session.session_file() {
                    entry.session_path = Some(path);
                }
                entry.name = session.session_name();
                Some(session_runtime_view(session))
            }
            StatusRuntime::Worker(worker) => worker.snapshot().map(|snapshot| {
                let state = &snapshot.state;
                if let Some(id) = state["sessionId"].as_str() {
                    entry.durable_session_id = Some(id.to_owned());
                }
                if let Some(path) = state["sessionFile"].as_str() {
                    entry.session_path = Some(path.to_owned());
                }
                entry.name = state["sessionName"].as_str().map(str::to_owned);
                worker_runtime_view(state)
            }),
        };
        Some(SessionView { entry, runtime })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_status_stream::SessionStatusSource;
    use serde_json::json;

    #[test]
    fn worker_state_projects_queues_and_model() {
        let view = worker_runtime_view(&json!({
            "isStreaming": true, "isCompacting": false,
            "model": {"provider": "p", "id": "m"}, "thinkingLevel": "high",
            "steering": ["a"], "followUp": ["b", "c"], "pendingQuestions": [{}],
        }));
        assert_eq!(view.model, Some(("p".into(), "m".into())));
        assert_eq!(
            (view.steering, view.follow_up, view.pending_questions),
            (1, 2, 1)
        );
        assert!(view.is_streaming && !view.is_compacting);
    }

    /// senpi#7583: a live session reports no hold until it is held; once held its queue depth is the admission
    /// ledger's pending count, the same number `list()` reports.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_session_counts_its_queue_only_once_it_is_held() {
        let session = crate::connection_handler::test_support::session();
        assert_eq!(live_row_hold(&session), None);
        session.hold_automatic_turns();
        let hold = live_row_hold(&session).expect("a held session reports its hold");
        assert_eq!(
            (hold.kind.as_str(), hold.key.as_str()),
            ("unattended", "host-drain")
        );
        let admission = session.external_admission();
        assert_eq!(hold.queue_depth, admission.pending_count());
        assert_eq!(
            admission.pending_count(),
            admission.list()["pending"].as_array().map_or(0, Vec::len)
        );
    }

    /// senpi#7583: `live_row_hold` builds the row from `session_row_hold(&holds, 0)` and then writes the admission
    /// ledger's pending count into it. That is only sound while `session_row_hold` reads its `queue_depth` argument
    /// as the row's `queueDepth` and nothing else, so this pins the three cases the argument must hold for.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_hold_reports_the_pending_count_it_has_not_how_it_counts() {
        fn owned() -> maho_core::external_admission::RestoredOwnership {
            std::sync::Arc::new(|| true)
        }

        let session = crate::connection_handler::test_support::session();
        session.hold_automatic_turns();
        assert_eq!(
            live_row_hold(&session)
                .expect("a held session reports its hold")
                .queue_depth,
            0
        );

        let admission = session.external_admission();
        admission.restore_queued("delivery-1", owned());
        let hold = live_row_hold(&session).expect("a held session reports its hold");
        assert_eq!(hold.queue_depth, 1);
        let bare: crate::session_row_hold::SessionRowHold = serde_json::from_value(
            crate::session_row_hold::session_row_hold(&session.holds(), admission.pending_count())
                .expect("the same hold"),
        )
        .expect("a readable row");
        assert_eq!(
            hold, bare,
            "reading the pending count eagerly must give the very row the lazy path builds"
        );

        for id in ["delivery-2", "delivery-3"] {
            admission.restore_queued(id, owned());
        }
        assert_eq!(
            live_row_hold(&session)
                .expect("a held session reports its hold")
                .queue_depth,
            admission.pending_count()
        );

        let unheld = crate::connection_handler::test_support::session();
        unheld
            .external_admission()
            .restore_queued("delivery-9", owned());
        assert_eq!(unheld.external_admission().pending_count(), 1);
        assert_eq!(live_row_hold(&unheld), None);
        assert_eq!(
            crate::session_row_hold::session_row_hold(
                &unheld.holds(),
                unheld.external_admission().pending_count(),
            ),
            None,
            "an unheld session reported no hold before the pending count was read lazily too"
        );
    }
    /// senpi#7583: a worker reads the holds the session-state builder publishes - the same hold the live session
    /// reports, with the published held-input count as its queue depth.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_state_from_the_state_builder_projects_its_hold() {
        let session = crate::connection_handler::test_support::session();
        session.hold_automatic_turns();
        let state = crate::connection_handler::build_rpc_session_state(&session, None);
        let hold = worker_runtime_view(&state)
            .hold
            .expect("the published hold");
        let live = live_row_hold(&session).expect("the live hold");
        assert_eq!(
            (&hold.kind, &hold.key, &hold.since),
            (&live.kind, &live.key, &live.since)
        );
        assert_eq!(
            hold.queue_depth as u64,
            state["pausedHeldInputCount"]
                .as_u64()
                .expect("the held-input count")
        );
    }

    /// A worker that publishes `holds: null`, or holds this host cannot read, reports no hold and does not panic.
    #[test]
    fn null_or_unreadable_worker_holds_report_no_hold() {
        for holds in [json!(null), json!([{"kind": "bogus"}]), json!("x")] {
            let state = json!({"sessionId": "unreadable-holds", "holds": holds});
            assert_eq!(worker_runtime_view(&state).hold, None, "{state}");
        }
    }

    #[test]
    fn entries_publish_the_patched_context_and_keep_the_frozen_one() {
        let context = BTreeMap::from([("parent_session_id".to_owned(), "p".to_owned())]);
        let overlay = json!({"parent_session_id": "moved", "label": "x"});
        let mut source = HostStatusSource::default();
        source.upsert(
            "s1",
            entry_view(RegistryEntryFields {
                state: crate::session_registry::RpcSessionState::Opening,
                kind: maho_ext_api::SessionKind::Worker,
                cwd: "/w",
                attachments: 0,
                last_activity_at: Some(1_700_000_000_000.),
                durable_session_id: None,
                session_path: None,
                context: &context,
                overlay: overlay.as_object(),
            }),
            StatusRuntime::None,
        );
        let view = source.view("s1").unwrap();
        assert_eq!((view.entry.kind, view.runtime), ("worker", None));
        assert_eq!(view.entry.context["parent_session_id"], "moved");
        assert_eq!(view.entry.open_context.unwrap()["parent_session_id"], "p");
        source.remove("s1");
        assert!(source.session_ids().is_empty());
    }
}
