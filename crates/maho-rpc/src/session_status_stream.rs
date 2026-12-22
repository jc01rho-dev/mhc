//! Host-level `session_status` subscriptions (senpi `session-status-stream.ts`).
//!
//! A subscription is connection-scoped and activity-neutral: it never attaches to a session, never counts toward
//! `attachments` and never refreshes a session's idle window. Its records ride the subscribing connection's own FIFO,
//! and every publish is called by the writer AFTER it enqueued the record that caused the change. `seq` is per
//! subscription: the snapshot carries `seq: 0` and every delta is strictly +1.
//!
//! A new subscription answers BEFORE it goes live: the router calls [`SessionStatusStream::subscribe`], enqueues the
//! response carrying the snapshot, then [`SessionStatusStream::activate`]. Deltas published in between are held and
//! flushed onto the connection the moment `activate` runs, so no `seq > 0` record overtakes the `seq 0` snapshot.
//!
//! `effects: true` subscriptions also receive `effect_status` records ([`SessionStatusStream::publish_effect`]) on
//! the same per-subscription `seq`, and every `session_status` record carries `lastEffect` when the host installed a
//! provider ([`SessionStatusStream::set_last_effect_provider`]).
use crate::session_status::{
    SessionStatusActor, SessionStatusCause, SessionStatusTerminal, SessionView,
    derive_session_status,
};
use crate::session_status_subscriptions::{
    SubscriptionOptions, mirrors_record, subscription_matches,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Where the stream reads sessions from (senpi `SessionStatusSource`).
pub trait SessionStatusSource: Send + Sync {
    fn session_ids(&self) -> Vec<String>;
    fn view(&self, session_id: &str) -> Option<SessionView>;
}

/// How the stream reaches a connection (senpi `SessionStatusDelivery`).
pub trait SessionStatusDelivery {
    /// Queues one JSONL line on the connection's FIFO; `false` drops the subscription (the connection is gone).
    fn enqueue(&self, connection_id: &str, line: &str) -> bool;
    /// The fanout's pending `question` frames for the session.
    fn pending_questions(&self, session_id: &str) -> usize;
}

fn iso_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Fills `session_status.lastEffect` (senpi `SessionLastEffectProvider`): `{ effectId, kind, state }`.
pub type SessionLastEffectProvider = Box<dyn Fn(&str) -> Option<Value> + Send + Sync>;

/// One connection may hold at most this many subscriptions.
pub const MAX_SUBSCRIPTIONS_PER_CONNECTION: usize = 64;

struct Subscription {
    connection_id: String,
    options: SubscriptionOptions,
    seq: u64,
    /// `Some` while pending: deltas held until `activate`.
    held: Option<Vec<String>>,
}

/// The answer [`SessionStatusStream::subscribe`] returns.
pub struct Subscribed {
    pub subscription_id: String,
    pub snapshot: Vec<Value>,
    pub seq: u64,
}

#[derive(Clone, Default)]
struct WorktreeSlot {
    cwd: String,
    fields: crate::session_worktree::SessionWorktree,
    revision: u64,
}

/// Monotonic worktree observation plan split so async callers can resolve `cwds` off-thread without holding locks.
#[derive(Clone, Debug)]
pub struct WorktreeObservationPlan {
    revision: u64,
    slot_keys: Vec<Option<String>>,
    pub cwds: Vec<String>,
}

pub struct SessionStatusStream {
    subscriptions: BTreeMap<String, Subscription>,
    terminals: BTreeMap<String, SessionStatusTerminal>,
    last_views: BTreeMap<String, SessionView>,
    last_changes: BTreeMap<String, Value>,
    next_subscription: u64,
    now: Box<dyn Fn() -> String + Send + Sync>,
    last_effect: Option<SessionLastEffectProvider>,
    worktrees: BTreeMap<String, WorktreeSlot>,
    worktree_revision: u64,
}

impl Default for SessionStatusStream {
    fn default() -> Self {
        Self::new(Box::new(iso_now))
    }
}

impl SessionStatusStream {
    pub fn new(now: Box<dyn Fn() -> String + Send + Sync>) -> Self {
        Self {
            subscriptions: BTreeMap::new(),
            terminals: BTreeMap::new(),
            last_views: BTreeMap::new(),
            last_changes: BTreeMap::new(),
            next_subscription: 0,
            now,
            last_effect: None,
            worktrees: BTreeMap::new(),
            worktree_revision: 0,
        }
    }

    pub fn set_last_effect_provider(&mut self, provider: Option<SessionLastEffectProvider>) {
        self.last_effect = provider;
    }

    /// Live subscriptions (pending ones excluded).
    pub fn size(&self) -> usize {
        self.subscriptions
            .values()
            .filter(|subscription| subscription.held.is_none())
            .count()
    }

    pub fn connection_size(&self, connection_id: &str) -> usize {
        self.subscriptions
            .values()
            .filter(|subscription| subscription.connection_id == connection_id)
            .count()
    }

    /// Resolve before taking a snapshot. The actual snapshot, sequence and FIFO are still one synchronous cut.
    /// (senpi `prepareSnapshot`)
    pub fn prepare_snapshot(
        &mut self,
        source: &dyn SessionStatusSource,
        options: &crate::session_status_subscriptions::SubscriptionOptions,
    ) {
        if let Some((rows, plan)) = self.plan_prepare_snapshot(source, options) {
            let locations = crate::session_worktree::session_worktrees_sync(&plan.cwds);
            let _ = self.finish_observe_worktrees(&rows, plan, &locations);
        }
    }

    /// Lock-free half of [`Self::prepare_snapshot`]: collects matching rows and reserves a monotonic revision
    /// without touching the filesystem, so async callers resolve `plan.cwds` via `session_worktrees().await`
    /// after releasing mutex locks.
    pub fn plan_prepare_snapshot(
        &mut self,
        source: &dyn SessionStatusSource,
        options: &crate::session_status_subscriptions::SubscriptionOptions,
    ) -> Option<(Vec<serde_json::Value>, WorktreeObservationPlan)> {
        let mut rows = Vec::new();
        for session_id in source.session_ids() {
            let Some(view) = source.view(&session_id) else {
                continue;
            };
            if crate::session_status_subscriptions::subscription_matches(
                options,
                &session_id,
                &view.entry,
            ) {
                rows.push(serde_json::json!({"sessionId": session_id, "cwd": view.entry.cwd}));
            }
        }
        if rows.is_empty() {
            return None;
        }
        let plan = self.begin_observe_worktrees(&rows, true);
        Some((rows, plan))
    }

    /// Resolve before publishing an open (senpi `prepareOpen`).
    pub fn prepare_open(&mut self, source: &dyn SessionStatusSource, session_id: &str) {
        if let Some((rows, plan)) = self.plan_prepare_open(source, session_id) {
            let locations = crate::session_worktree::session_worktrees_sync(&plan.cwds);
            let _ = self.finish_observe_worktrees(&rows, plan, &locations);
        }
    }

    /// Lock-free half of [`Self::prepare_open`]: collects the opened session's cwd under lock so async callers
    /// can run `session_worktrees(&plan.cwds).await` without holding status/fanout mutexes.
    pub fn plan_prepare_open(
        &mut self,
        source: &dyn SessionStatusSource,
        session_id: &str,
    ) -> Option<(Vec<serde_json::Value>, WorktreeObservationPlan)> {
        if self.subscriptions.is_empty() {
            return None;
        }
        let view = source.view(session_id)?;
        let entry = &view.entry;
        let matches = self.subscriptions.values().any(|subscription| {
            crate::session_status_subscriptions::subscription_matches(
                &subscription.options,
                session_id,
                entry,
            )
        });
        if !matches {
            return None;
        }
        let rows = vec![serde_json::json!({"sessionId": session_id, "cwd": entry.cwd.clone()})];
        let plan = self.begin_observe_worktrees(&rows, true);
        Some((rows, plan))
    }

    /// Phase 1 of worktree observation (memory-only, safe under lock): allocates a monotonic revision,
    /// initializes slots, and returns the `cwds` to resolve off-thread.
    pub fn begin_observe_worktrees(
        &mut self,
        rows: &[serde_json::Value],
        remember: bool,
    ) -> WorktreeObservationPlan {
        if rows.is_empty() {
            return WorktreeObservationPlan {
                revision: self.worktree_revision,
                slot_keys: Vec::new(),
                cwds: Vec::new(),
            };
        }
        let revision = self.worktree_revision.wrapping_add(1);
        self.worktree_revision = revision;
        let mut slot_keys: Vec<Option<String>> = Vec::with_capacity(rows.len());
        for row in rows {
            let session_id = row
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let cwd = row
                .get("cwd")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let previous = self.worktrees.get(&session_id).cloned();
            let same = previous.as_ref().map(|p| p.cwd == cwd).unwrap_or(false);
            let has_previous = previous.is_some();
            if !same && (has_previous || remember) {
                self.worktrees.insert(
                    session_id.clone(),
                    WorktreeSlot {
                        cwd: cwd.clone(),
                        fields: crate::session_worktree::SessionWorktree::default(),
                        revision: revision.saturating_sub(1),
                    },
                );
            }
            let key = if has_previous || remember {
                Some(session_id)
            } else {
                None
            };
            slot_keys.push(key);
        }
        let cwds: Vec<String> = rows
            .iter()
            .filter_map(|r| r.get("cwd").and_then(|v| v.as_str()).map(str::to_owned))
            .collect();
        WorktreeObservationPlan {
            revision,
            slot_keys,
            cwds,
        }
    }

    /// Phase 2 of worktree observation (memory-only, safe under lock): commits resolved worktree metadata
    /// respecting the monotonic revision guard and strips/applies `worktree`/`branch` on `rows`.
    pub fn finish_observe_worktrees(
        &mut self,
        rows: &[serde_json::Value],
        plan: WorktreeObservationPlan,
        locations: &std::collections::BTreeMap<String, crate::session_worktree::SessionWorktree>,
    ) -> Vec<serde_json::Value> {
        if rows.is_empty() {
            return Vec::new();
        }
        let mut result = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            let cwd = row
                .get("cwd")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let mut obj = row.as_object().cloned().unwrap_or_default();
            obj.remove("worktree");
            obj.remove("branch");
            let fields = locations.get(&cwd).cloned().unwrap_or_default();
            if let Some(Some(key)) = plan.slot_keys.get(index)
                && let Some(slot) = self.worktrees.get_mut(key)
                && slot.cwd == cwd
                && slot.revision < plan.revision
            {
                slot.revision = plan.revision;
                slot.fields = fields.clone();
            }
            if let Some(w) = &fields.worktree {
                obj.insert("worktree".into(), serde_json::Value::String(w.clone()));
            }
            if let Some(b) = &fields.branch {
                obj.insert("branch".into(), serde_json::Value::String(b.clone()));
            }
            result.push(serde_json::Value::Object(obj));
        }
        result
    }

    /// Only observed sessions retain their last sample. No filesystem work on event delivery.
    /// `remember`: whether to retain the sample for deltas. (senpi `observeWorktrees`)
    pub fn observe_worktrees(
        &mut self,
        rows: &[serde_json::Value],
        remember: bool,
    ) -> Vec<serde_json::Value> {
        if rows.is_empty() {
            return Vec::new();
        }
        let plan = self.begin_observe_worktrees(rows, remember);
        let locations = crate::session_worktree::session_worktrees_sync(&plan.cwds);
        self.finish_observe_worktrees(rows, plan, &locations)
    }

    pub fn subscribe(
        &mut self,
        source: &dyn SessionStatusSource,
        delivery: &dyn SessionStatusDelivery,
        connection_id: &str,
        options: SubscriptionOptions,
    ) -> Subscribed {
        self.next_subscription += 1;
        let id = format!("sub-{}", self.next_subscription);
        let mut snapshot = Vec::new();
        for session_id in source.session_ids() {
            let Some(view) = self.current_view(source, &session_id) else {
                continue;
            };
            if !subscription_matches(&options, &session_id, &view.entry) {
                continue;
            }
            let change = self.last_change_of(&session_id, view.entry.last_activity_at);
            let questions = delivery.pending_questions(&session_id);
            snapshot.push(self.record(
                &id,
                0,
                &options,
                &session_id,
                &view,
                questions,
                None,
                change,
            ));
        }
        self.subscriptions.insert(
            id.clone(),
            Subscription {
                connection_id: connection_id.to_owned(),
                options,
                seq: 0,
                held: Some(Vec::new()),
            },
        );
        Subscribed {
            subscription_id: id,
            snapshot,
            seq: 0,
        }
    }

    /// Flips the subscription live once its answer is on the connection's FIFO, flushing held deltas.
    pub fn activate(&mut self, delivery: &dyn SessionStatusDelivery, subscription_id: &str) {
        let Some(subscription) = self.subscriptions.get_mut(subscription_id) else {
            return;
        };
        let Some(held) = subscription.held.take() else {
            return;
        };
        for line in held {
            delivery.enqueue(&subscription.connection_id, &line);
        }
    }

    pub fn unsubscribe(&mut self, connection_id: &str, subscription_id: &str) -> bool {
        if self
            .subscriptions
            .get(subscription_id)
            .is_some_and(|subscription| subscription.connection_id == connection_id)
        {
            self.subscriptions.remove(subscription_id);
            return true;
        }
        false
    }

    pub fn drop_connection(&mut self, connection_id: &str) {
        self.subscriptions
            .retain(|_, subscription| subscription.connection_id != connection_id);
    }

    /// Publishes one change. `context_only` changes reach only subscribers that asked for context.
    pub fn publish(
        &mut self,
        source: &dyn SessionStatusSource,
        delivery: &dyn SessionStatusDelivery,
        session_id: &str,
        cause: SessionStatusCause,
        by: SessionStatusActor,
        context_only: bool,
    ) {
        let change = json!({"at":(self.now)(),"cause":cause,"by":by});
        self.last_changes
            .insert(session_id.to_owned(), change.clone());
        if self.subscriptions.is_empty() {
            return;
        }
        let Some(view) = self.current_view(source, session_id) else {
            return;
        };
        let questions = delivery.pending_questions(session_id);
        let mut dropped = Vec::new();
        let ids = self.subscriptions.keys().cloned().collect::<Vec<_>>();
        for id in ids {
            let subscription = &self.subscriptions[&id];
            if (context_only && !subscription.options.include_context)
                || !subscription_matches(&subscription.options, session_id, &view.entry)
            {
                continue;
            }
            let seq = subscription.seq + 1;
            let record = self.record(
                &id,
                seq,
                &subscription.options,
                session_id,
                &view,
                questions,
                Some(cause),
                change.clone(),
            );
            let line = match crate::jsonl::serialize_json_line(&record) {
                Ok(line) => line,
                Err(_) => continue,
            };
            let subscription = self.subscriptions.get_mut(&id).expect("listed above");
            subscription.seq = seq;
            match &mut subscription.held {
                Some(held) => held.push(line),
                None => {
                    if !delivery.enqueue(&subscription.connection_id, &line) {
                        dropped.push(id);
                    }
                }
            }
        }
        for id in dropped {
            self.subscriptions.remove(&id);
        }
    }

    /// Publishes one effect transition to every matched `effects: true` subscriber, sharing its `seq` (senpi
    /// `publishEffect`).
    pub fn publish_effect(
        &mut self,
        source: &dyn SessionStatusSource,
        delivery: &dyn SessionStatusDelivery,
        session_id: &str,
        status: &crate::effect_record::EffectStatus,
    ) {
        if self.subscriptions.is_empty() {
            return;
        }
        let Some(view) = self.current_view(source, session_id) else {
            return;
        };
        let at = status
            .updated_at
            .clone()
            .or_else(|| status.accepted_at.clone())
            .unwrap_or_else(|| (self.now)());
        let mut dropped = Vec::new();
        for (id, subscription) in &mut self.subscriptions {
            if !subscription.options.effects
                || !subscription_matches(&subscription.options, session_id, &view.entry)
            {
                continue;
            }
            let seq = subscription.seq + 1;
            let record = crate::session_effect_status::effect_status_record(
                id, seq, session_id, status, &at,
            );
            let Ok(line) = crate::jsonl::serialize_json_line(&record) else {
                continue;
            };
            subscription.seq = seq;
            match &mut subscription.held {
                Some(held) => held.push(line),
                None => {
                    if !delivery.enqueue(&subscription.connection_id, &line) {
                        dropped.push(id.clone());
                    }
                }
            }
        }
        for id in dropped {
            self.subscriptions.remove(&id);
        }
    }

    pub fn seal(
        &mut self,
        source: &dyn SessionStatusSource,
        delivery: &dyn SessionStatusDelivery,
        session_id: &str,
        terminal: SessionStatusTerminal,
        cause: SessionStatusCause,
        by: SessionStatusActor,
    ) {
        self.terminals.insert(session_id.to_owned(), terminal);
        self.publish(source, delivery, session_id, cause, by, false);
    }

    pub fn forget(&mut self, session_id: &str) {
        self.worktrees.remove(session_id);
        self.terminals.remove(session_id);
        self.last_views.remove(session_id);
        self.last_changes.remove(session_id);
    }

    /// Connections whose dialog-opted subscription (with any mirror) matches the session (senpi `dialogTargets`).
    pub fn dialog_targets(
        &self,
        source: &dyn SessionStatusSource,
        session_id: &str,
    ) -> Vec<String> {
        self.targets(source, session_id, "ui_request_pending", true)
    }

    /// Connections that mirror `record_type` of this session; `snapshot_marker` reaches any subscription whose mirror
    /// is not `none` (senpi `mirrorTargets`).
    pub fn mirror_targets(
        &self,
        source: &dyn SessionStatusSource,
        session_id: &str,
        record_type: &str,
    ) -> Vec<String> {
        self.targets(source, session_id, record_type, false)
    }

    fn targets(
        &self,
        source: &dyn SessionStatusSource,
        session_id: &str,
        record_type: &str,
        dialogs: bool,
    ) -> Vec<String> {
        let wanted = self
            .subscriptions
            .values()
            .filter(|subscription| {
                let options = &subscription.options;
                (!dialogs || options.dialogs)
                    && if record_type == "snapshot_marker" || dialogs {
                        options.mirror != crate::session_status_subscriptions::MirrorSelection::None
                    } else {
                        mirrors_record(&options.mirror, record_type)
                    }
            })
            .collect::<Vec<_>>();
        if wanted.is_empty() {
            return Vec::new();
        }
        let entry = source.view(session_id).map(|view| view.entry).or_else(|| {
            self.last_views
                .get(session_id)
                .map(|view| view.entry.clone())
        });
        let Some(entry) = entry else {
            return Vec::new();
        };
        let mut targets = BTreeSet::new();
        let mut ordered = Vec::new();
        for subscription in wanted {
            if subscription_matches(&subscription.options, session_id, &entry)
                && targets.insert(subscription.connection_id.clone())
            {
                ordered.push(subscription.connection_id.clone());
            }
        }
        ordered
    }

    /// Live subscribers of a session and whether any of their subscriptions asked for context.
    pub fn matching_connections(
        &mut self,
        source: &dyn SessionStatusSource,
        session_id: &str,
    ) -> BTreeMap<String, bool> {
        let mut matches = BTreeMap::new();
        let Some(view) = self.current_view(source, session_id) else {
            return matches;
        };
        for subscription in self
            .subscriptions
            .values()
            .filter(|subscription| subscription.held.is_none())
        {
            if subscription_matches(&subscription.options, session_id, &view.entry) {
                *matches
                    .entry(subscription.connection_id.clone())
                    .or_insert(false) |= subscription.options.include_context;
            }
        }
        matches
    }

    /// The live view, falling back to the last one seen once the registry dropped a sealed entry.
    fn current_view(
        &mut self,
        source: &dyn SessionStatusSource,
        session_id: &str,
    ) -> Option<SessionView> {
        let live = source.view(session_id);
        if let Some(live) = &live {
            self.last_views.insert(session_id.to_owned(), live.clone());
        }
        live.or_else(|| self.last_views.get(session_id).cloned())
    }

    fn last_change_of(&self, session_id: &str, last_activity_at: Option<f64>) -> Value {
        self.last_changes
            .get(session_id)
            .cloned()
            // senpi#6415: a snapshot with no recorded change names the session's last known activity, not the
            // subscription time, so two snapshots of a quiet session agree.
            .unwrap_or_else(|| {
                let at = last_activity_at
                    .and_then(|millis| chrono::DateTime::from_timestamp_millis(millis as i64))
                    .map_or_else(
                        || (self.now)(),
                        |at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    );
                json!({"at":at,"cause":"open","by":"host"})
            })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "senpi recordFor's inputs, one per record field group"
    )]
    fn record(
        &self,
        id: &str,
        seq: u64,
        options: &SubscriptionOptions,
        session_id: &str,
        view: &SessionView,
        fanout_questions: usize,
        cause: Option<SessionStatusCause>,
        change: Value,
    ) -> Value {
        let mut derived = derive_session_status(
            &view.entry,
            view.runtime.as_ref(),
            fanout_questions,
            self.terminals.get(session_id),
            cause,
        );
        let context = derived.remove("context");
        let mut record = serde_json::Map::new();
        record.insert("type".into(), "session_status".into());
        record.insert("subscriptionId".into(), id.into());
        record.insert("seq".into(), seq.into());
        record.insert("sessionId".into(), session_id.into());
        record.extend(derived);
        if options.include_context
            && let Some(context) = context
        {
            record.insert("context".into(), context);
        }
        if let Some(last_effect) = self
            .last_effect
            .as_ref()
            .and_then(|provider| provider(session_id))
        {
            record.insert("lastEffect".into(), last_effect);
        }
        // senpi#8879: status deltas carry the last observation for that session and cwd.
        if let Some(observed) = self.worktrees.get(session_id)
            && observed.cwd == view.entry.cwd
        {
            if let Some(w) = &observed.fields.worktree {
                record.insert("worktree".into(), w.clone().into());
            }
            if let Some(b) = &observed.fields.branch {
                record.insert("branch".into(), b.clone().into());
            }
        }
        record.insert("lastChange".into(), change);
        Value::Object(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_registry::RpcSessionState;
    use crate::session_status::SessionStatusEntryView;
    use crate::session_status_subscriptions::parse_subscription;
    use std::sync::{Arc, Mutex};

    struct OneSession;
    impl SessionStatusSource for OneSession {
        fn session_ids(&self) -> Vec<String> {
            vec!["s1".into()]
        }
        fn view(&self, session_id: &str) -> Option<SessionView> {
            (session_id == "s1").then(|| SessionView {
                entry: SessionStatusEntryView {
                    state: RpcSessionState::Open,
                    kind: "interactive",
                    cwd: "/w".into(),
                    attachments: 1,
                    last_activity_at: None,
                    durable_session_id: None,
                    session_path: None,
                    name: None,
                    context: serde_json::Map::new(),
                    open_context: None,
                },
                runtime: Some(Default::default()),
            })
        }
    }

    #[derive(Default)]
    struct Sent(Mutex<Vec<(String, String)>>);
    impl SessionStatusDelivery for Sent {
        fn enqueue(&self, connection_id: &str, line: &str) -> bool {
            self.0
                .lock()
                .unwrap()
                .push((connection_id.to_owned(), line.to_owned()));
            true
        }
        fn pending_questions(&self, _session_id: &str) -> usize {
            0
        }
    }

    fn stream() -> (SessionStatusStream, Arc<Sent>) {
        let stream = SessionStatusStream::new(Box::new(|| "2026-10-27T00:00:00.000Z".into()));
        (stream, Arc::default())
    }

    #[test]
    fn deltas_published_before_activation_are_held_behind_the_snapshot() {
        let (mut stream, sent) = stream();
        let subscribed = stream.subscribe(
            &OneSession,
            &*sent,
            "c1",
            parse_subscription(&json!({})).unwrap(),
        );
        assert_eq!(subscribed.snapshot[0]["seq"], 0);
        stream.publish(&OneSession, &*sent, "s1", "prompt", "client", false);
        assert!(sent.0.lock().unwrap().is_empty());
        stream.activate(&*sent, &subscribed.subscription_id);
        stream.publish(&OneSession, &*sent, "s1", "agent_end", "agent", false);
        let seqs = sent
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, line)| {
                serde_json::from_str::<Value>(line).unwrap()["seq"]
                    .as_u64()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(seqs, [1, 2]);
        assert!(stream.unsubscribe("c1", &subscribed.subscription_id));
        assert!(!stream.unsubscribe("c1", &subscribed.subscription_id));
    }

    // senpi#6415: with no recorded change, a snapshot's `lastChange.at` comes from the entry's last known activity
    // rather than the subscription clock, so two snapshots of a quiet session agree.
    #[test]
    fn snapshot_without_recorded_change_uses_last_activity_at_when_known() {
        struct ActiveSession(Option<f64>);
        impl SessionStatusSource for ActiveSession {
            fn session_ids(&self) -> Vec<String> {
                vec!["s1".into()]
            }
            fn view(&self, _session_id: &str) -> Option<SessionView> {
                Some(SessionView {
                    entry: SessionStatusEntryView {
                        state: RpcSessionState::Open,
                        kind: "interactive",
                        cwd: "/w".into(),
                        attachments: 1,
                        last_activity_at: self.0,
                        durable_session_id: None,
                        session_path: None,
                        name: None,
                        context: serde_json::Map::new(),
                        open_context: None,
                    },
                    runtime: Some(Default::default()),
                })
            }
        }
        let clock = Arc::new(Mutex::new("2026-10-27T01:00:00.000Z".to_owned()));
        let tick = Arc::clone(&clock);
        let mut stream = SessionStatusStream::new(Box::new(move || tick.lock().unwrap().clone()));
        let sent = Sent::default();
        // 1761523200500 ms = 2025-10-27T00:00:00.500Z
        let first = stream.subscribe(
            &ActiveSession(Some(1_761_523_200_500.)),
            &sent,
            "c1",
            parse_subscription(&json!({})).unwrap(),
        );
        *clock.lock().unwrap() = "2026-10-27T02:00:00.000Z".to_owned();
        let second = stream.subscribe(
            &ActiveSession(Some(1_761_523_200_500.)),
            &sent,
            "c2",
            parse_subscription(&json!({})).unwrap(),
        );
        assert_eq!(
            first.snapshot[0]["lastChange"],
            json!({"at":"2025-10-27T00:00:00.500Z","cause":"open","by":"host"})
        );
        assert_eq!(
            second.snapshot[0]["lastChange"],
            first.snapshot[0]["lastChange"]
        );
        let fallback = stream.subscribe(
            &ActiveSession(None),
            &sent,
            "c3",
            parse_subscription(&json!({})).unwrap(),
        );
        assert_eq!(
            fallback.snapshot[0]["lastChange"]["at"],
            "2026-10-27T02:00:00.000Z"
        );
    }

    /// rpc-session-status.test.ts effect subscriptions: an `effects: true` subscription gets `effect_status` on its
    /// own seq, held behind the snapshot until activation; a plain one gets none; `lastEffect` rides every record.
    #[test]
    fn effect_transitions_reach_only_effect_subscriptions_on_their_seq() {
        let (mut stream, sent) = stream();
        stream.set_last_effect_provider(Some(Box::new(|session_id: &str| {
            (session_id == "s1").then(|| json!({"effectId":"e1","kind":"input","state":"accepted"}))
        })));
        let effects = stream.subscribe(
            &OneSession,
            &*sent,
            "effects",
            parse_subscription(&json!({"effects":true})).unwrap(),
        );
        assert_eq!(effects.snapshot[0]["lastEffect"]["effectId"], "e1");
        let plain = stream.subscribe(
            &OneSession,
            &*sent,
            "plain",
            parse_subscription(&json!({})).unwrap(),
        );
        let status: crate::effect_record::EffectStatus = serde_json::from_value(json!({
            "effectId":"e1","kind":"input","state":"done","updatedAt":"2026-10-27T00:00:01.000Z",
            "durableSessionId":"d"
        }))
        .unwrap();
        stream.publish_effect(&OneSession, &*sent, "s1", &status);
        assert!(sent.0.lock().unwrap().is_empty());
        stream.activate(&*sent, &effects.subscription_id);
        stream.activate(&*sent, &plain.subscription_id);
        stream.publish(&OneSession, &*sent, "s1", "agent_end", "agent", false);
        let lines = sent.0.lock().unwrap().clone();
        let records = lines
            .iter()
            .map(|(connection, line)| {
                let record = serde_json::from_str::<Value>(line).unwrap();
                (
                    connection.clone(),
                    record["type"].as_str().unwrap().to_owned(),
                    record["seq"].as_u64().unwrap(),
                    record["at"].clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            records,
            [
                (
                    "effects".to_owned(),
                    "effect_status".to_owned(),
                    1,
                    json!("2026-10-27T00:00:01.000Z")
                ),
                (
                    "effects".to_owned(),
                    "session_status".to_owned(),
                    2,
                    Value::Null
                ),
                (
                    "plain".to_owned(),
                    "session_status".to_owned(),
                    1,
                    Value::Null
                ),
            ]
        );
    }

    /// dialog-observer.test.ts: dialog records reach only `dialogs: true` subscriptions with a mirror; a snapshot
    /// marker reaches any subscription that mirrors anything.
    #[test]
    fn dialog_and_marker_targets_follow_the_subscription_opt_ins() {
        let (mut stream, sent) = stream();
        let source = OneSession;
        let sent = &*sent;
        stream.subscribe(
            &source,
            sent,
            "observer",
            parse_subscription(&json!({"mirror":"all","dialogs":true})).unwrap(),
        );
        stream.subscribe(
            &source,
            sent,
            "mirror",
            parse_subscription(&json!({"mirror":["message_update"]})).unwrap(),
        );
        stream.subscribe(
            &source,
            sent,
            "plain",
            parse_subscription(&json!({"dialogs":true})).unwrap(),
        );
        assert_eq!(stream.dialog_targets(&source, "s1"), ["observer"]);
        assert_eq!(
            stream.mirror_targets(&source, "s1", "snapshot_marker"),
            ["observer", "mirror"]
        );
        assert_eq!(
            stream.mirror_targets(&source, "s1", "message_update"),
            ["observer", "mirror"]
        );
        assert_eq!(
            stream.mirror_targets(&source, "s1", "agent_end"),
            ["observer"]
        );
        assert!(stream.dialog_targets(&source, "other").is_empty());
        stream.drop_connection("observer");
        assert!(stream.dialog_targets(&source, "s1").is_empty());
    }

    struct FixedSource {
        id: String,
        cwd: String,
    }
    impl SessionStatusSource for FixedSource {
        fn session_ids(&self) -> Vec<String> {
            vec![self.id.clone()]
        }
        fn view(&self, session_id: &str) -> Option<SessionView> {
            (session_id == self.id.as_str()).then(|| SessionView {
                entry: SessionStatusEntryView {
                    state: RpcSessionState::Open,
                    kind: "interactive",
                    cwd: self.cwd.clone(),
                    attachments: 1,
                    last_activity_at: None,
                    durable_session_id: None,
                    session_path: None,
                    name: None,
                    context: serde_json::Map::new(),
                    open_context: None,
                },
                runtime: Some(Default::default()),
            })
        }
    }

    // senpi#8879 scenario 4: a listing row that still carries stale worktree/branch for a checkout which has
    // since disappeared is replaced by the live read (empty); the stale fields are stripped, not echoed.
    #[test]
    fn observe_worktrees_clears_stale_fields_when_the_checkout_disappeared() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().to_string_lossy().to_string();
        drop(directory); // mkdtemp then rm: the checkout directory no longer exists.
        let mut stream = SessionStatusStream::default();
        let rows = stream.observe_worktrees(
            &[json!({"sessionId": "s", "cwd": cwd.clone(), "worktree": cwd.clone(), "branch": "gone"})],
            false,
        );
        assert_eq!(rows, vec![json!({"sessionId": "s", "cwd": cwd})]);
    }

    // senpi#8879 scenario 3 (forget half): a retained observation feeds snapshots, but forgetting the session
    // detaches its slot so a later record carries no cached worktree/branch. The upstream concurrent
    // out-of-order read race uses deferred mocked reader promises; the synchronous port has no injectable
    // async reader seam, so that interleaving is not reproduced here (revision ordering is enforced by the
    // monotonic revision guard in observe_worktrees).
    #[test]
    fn forget_drops_the_cached_worktree_observation() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git").join("HEAD"), "ref: refs/heads/feat/x\n").unwrap();
        let cwd = root.to_string_lossy().to_string();

        let mut stream = SessionStatusStream::default();
        let observed =
            stream.observe_worktrees(&[json!({"sessionId": "s", "cwd": cwd.clone()})], true);
        assert_eq!(observed[0]["branch"], "feat/x");
        assert!(observed[0]["worktree"].is_string());

        let source = FixedSource {
            id: "s".to_owned(),
            cwd,
        };
        let delivery = Sent::default();
        let subscribed = stream.subscribe(
            &source,
            &delivery,
            "c",
            parse_subscription(&json!({})).unwrap(),
        );
        assert_eq!(subscribed.snapshot[0]["branch"], "feat/x");

        stream.forget("s");

        let after = stream.subscribe(
            &source,
            &delivery,
            "c2",
            parse_subscription(&json!({})).unwrap(),
        );
        assert!(after.snapshot[0].get("worktree").is_none());
        assert!(after.snapshot[0].get("branch").is_none());
    }

    #[test]
    fn finish_observe_worktrees_ignores_stale_completion_after_cwd_change() {
        let mut stream = SessionStatusStream::default();
        let old_rows = vec![json!({"sessionId": "s", "cwd": "/old"})];
        let new_rows = vec![json!({"sessionId": "s", "cwd": "/new"})];
        let back_rows = vec![json!({"sessionId": "s", "cwd": "/old"})];

        let plan_old = stream.begin_observe_worktrees(&old_rows, true);
        let plan_new = stream.begin_observe_worktrees(&new_rows, true);

        let old_locations = std::collections::BTreeMap::from([(
            "/old".to_owned(),
            crate::session_worktree::SessionWorktree {
                worktree: Some("/old".to_owned()),
                branch: Some("old-branch".to_owned()),
            },
        )]);
        let new_locations = std::collections::BTreeMap::from([(
            "/new".to_owned(),
            crate::session_worktree::SessionWorktree {
                worktree: Some("/new".to_owned()),
                branch: Some("new-branch".to_owned()),
            },
        )]);

        // Old cwd observation finishes out of order after the session moved to /new.
        stream.finish_observe_worktrees(&old_rows, plan_old, &old_locations);
        let delivery = Sent::default();
        let new_source = FixedSource {
            id: "s".to_owned(),
            cwd: "/new".to_owned(),
        };
        let mid = stream.subscribe(
            &new_source,
            &delivery,
            "c-mid",
            parse_subscription(&json!({})).unwrap(),
        );
        assert!(mid.snapshot[0].get("worktree").is_none());
        assert!(mid.snapshot[0].get("branch").is_none());

        // Finishing /new populates the /new slot.
        stream.finish_observe_worktrees(&new_rows, plan_new, &new_locations);
        let settled = stream.subscribe(
            &new_source,
            &delivery,
            "c-new",
            parse_subscription(&json!({})).unwrap(),
        );
        assert_eq!(settled.snapshot[0]["worktree"], "/new");
        assert_eq!(settled.snapshot[0]["branch"], "new-branch");

        // A-B-A: moving back to /old while an earlier /old observation arrives late must not
        // commit the stale observation over the newer plan.
        let plan_old_early = stream.begin_observe_worktrees(&back_rows, true);
        let _plan_mid = stream.begin_observe_worktrees(&new_rows, true);
        let plan_old_latest = stream.begin_observe_worktrees(&back_rows, true);
        let stale_old_locations = std::collections::BTreeMap::from([(
            "/old".to_owned(),
            crate::session_worktree::SessionWorktree {
                worktree: Some("/old".to_owned()),
                branch: Some("stale-branch".to_owned()),
            },
        )]);
        stream.finish_observe_worktrees(&back_rows, plan_old_early, &stale_old_locations);
        let old_source = FixedSource {
            id: "s".to_owned(),
            cwd: "/old".to_owned(),
        };
        let before_latest = stream.subscribe(
            &old_source,
            &delivery,
            "c-aba-1",
            parse_subscription(&json!({})).unwrap(),
        );
        assert!(before_latest.snapshot[0].get("branch").is_none());
        stream.finish_observe_worktrees(&back_rows, plan_old_latest, &old_locations);
        let after_latest = stream.subscribe(
            &old_source,
            &delivery,
            "c-aba-2",
            parse_subscription(&json!({})).unwrap(),
        );
        assert_eq!(after_latest.snapshot[0]["branch"], "old-branch");
    }
}
