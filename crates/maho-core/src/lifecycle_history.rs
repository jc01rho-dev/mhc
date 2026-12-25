//! Port of senpi packages/coding-agent/src/core/lifecycle-history.ts (senpi#7596, senpi#7784, senpi#7603).
//!
//! What lifecycle restoration reads, not the journal it is read from, bounded by what is live (senpi#7788):
//! - per session, the `session-lifecycle` record with the highest `seq` (the first of equal ones);
//! - per session and record id, the last `work-custody` record while that custody is open. A record that closes leaves
//!   the fold and, when it holds a ticket, its ticket joins the session's closed tickets, all admission reads of a
//!   closed record (senpi#7603, senpi#7621). A ticket a later record opens again leaves them. Open records keep the
//!   order their custody opened in;
//! - per session and task, the child report the children registry would keep;
//! - every `interrupted-run` entry as written.
//!
//! A long-lived session writes tens of thousands of these records, so keeping them all held more than its conversation
//! did. Records restoration cannot parse are dropped: no reader takes them.

use indexmap::IndexMap;
use serde_json::Value;

use crate::entry_id_set::EntryIdSet;
use crate::host_restart_continuation::{NewInput, new_input, starts_engine_run};
use crate::lifecycle_children::{read_child_report, replace_child_report};
use crate::lifecycle_record::read_lifecycle_record;
use crate::session_history_reduce::HistoryReducer;
use crate::work_custody_record::{custody_is_open, is_record, read_work_custody};

/// What restoration reads of one session's bookkeeping, held as the fold runs.
#[derive(Clone)]
pub struct LifecycleFold {
    lifecycle: IndexMap<String, (Value, f64)>,
    custody: IndexMap<String, Value>,
    children: IndexMap<String, (Value, Value)>,
    interrupted: Vec<Value>,
    closed: IndexMap<String, EntryIdSet>,
}

impl LifecycleFold {
    fn new() -> Self {
        Self {
            lifecycle: IndexMap::new(),
            custody: IndexMap::new(),
            children: IndexMap::new(),
            interrupted: Vec::new(),
            closed: IndexMap::new(),
        }
    }

    /// The folded entries restoration reads. Grouped by kind (lifecycle, custody, children, interrupted) rather
    /// than in file order; every consumer is a keyed lookup (`LifecycleLedger::new` takes the newest lifecycle record
    /// by `seq`, custody by id, children by task), so the grouping does not change restoration behaviour.
    pub fn entries(&self) -> Vec<Value> {
        let mut entries: Vec<Value> = self
            .lifecycle
            .values()
            .map(|(entry, _)| entry.clone())
            .collect();
        entries.extend(self.custody.values().cloned());
        entries.extend(self.children.values().map(|(entry, _)| entry.clone()));
        entries.extend(self.interrupted.iter().cloned());
        entries
    }

    /// A copy of the tickets whose custody the session `sessionId` closed: a restored registry adds to its own.
    pub fn closed_tickets(&self, session_id: &str) -> EntryIdSet {
        self.closed.get(session_id).cloned().unwrap_or_default()
    }

    fn session_id(entry: &Value) -> String {
        entry
            .get("data")
            .filter(|data| is_record(data))
            .and_then(|data| data.get("sessionId"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    fn add(&mut self, entry: &Value) {
        if entry.get("type").and_then(Value::as_str) != Some("custom") {
            return;
        }
        let data = entry.get("data").cloned().unwrap_or(Value::Null);
        match entry.get("customType").and_then(Value::as_str) {
            Some("session-lifecycle") => {
                let Some(record) = read_lifecycle_record(&data) else {
                    return;
                };
                let session_id = record
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let seq = record.get("seq").and_then(Value::as_f64).unwrap_or(0.0);
                match self.lifecycle.get(&session_id) {
                    Some((_, held)) if *held >= seq => {}
                    _ => {
                        self.lifecycle.insert(session_id, (entry.clone(), seq));
                    }
                }
            }
            Some("work-custody") => {
                let Some(record) = read_work_custody(&data) else {
                    return;
                };
                let session_id = Self::session_id(entry);
                let key = format!("{session_id}:{}", record.id);
                if custody_is_open(&record) {
                    self.custody.insert(key, entry.clone());
                    if let Some(ticket) = &record.ticket_id {
                        self.closed.entry(session_id).or_default().delete(ticket);
                    }
                    return;
                }
                self.custody.shift_remove(&key);
                if let Some(ticket) = &record.ticket_id {
                    self.closed.entry(session_id).or_default().add(ticket);
                }
            }
            Some("child-lifecycle") => Self::accept_child(&mut self.children, entry),
            Some("interrupted-run") => self.interrupted.push(entry.clone()),
            _ => {}
        }
    }
}

/// The `lifecycleHistory` reducer (senpi#7596): restoration reads what this keeps, so a long session's bookkeeping
/// stays bounded by what is live rather than by every record it ever wrote.
pub static LIFECYCLE_HISTORY: HistoryReducer<LifecycleFold> = HistoryReducer {
    initial: LifecycleFold::new,
    add: |fold, entry| fold.add(entry),
};

/// Fold the child-lifecycle records of `entries` alone: `refresh_lifecycle` reads only these on every turn, so its
/// memoized state is the child reports alone and never clones the lifecycle, custody or interrupted state of the
/// whole fold (senpi#7596). The same `accept_child` keeps both folds in sync.
pub static CHILDREN_HISTORY: HistoryReducer<IndexMap<String, (Value, Value)>> = HistoryReducer {
    initial: IndexMap::new,
    add: |children, entry| LifecycleFold::accept_child(children, entry),
};

impl LifecycleFold {
    /// The child-lifecycle branch of the fold, shared with `CHILDREN_HISTORY` so the two folds never disagree.
    pub(crate) fn accept_child(children: &mut IndexMap<String, (Value, Value)>, entry: &Value) {
        let data = entry.get("data").cloned().unwrap_or(Value::Null);
        let Some(report) = read_child_report(&data) else {
            return;
        };
        let task = report
            .get("taskId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let session_id = entry
            .get("data")
            .filter(|data| is_record(data))
            .and_then(|data| data.get("sessionId"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let key = format!("{session_id}:{task}");
        if replace_child_report(children.get(&key).map(|(_, held)| held), &report) {
            children.insert(key, (entry.clone(), report));
        }
    }
}

/// How the latest run a lifecycle record opened ended, as the transcript holds it (senpi#7016, senpi#9537).
///
/// `person`: the run answers a person, as `restart_verdict` reads it. A retry, a compaction's resume and a restart's
/// continuation go on with the same run. `overflowed`: the newest response of any run failed because its context did
/// not fit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LatestRunEnd {
    pub run_id: Option<String>,
    pub end: Option<TranscriptRunEnd>,
    pub person: bool,
    pub overflowed: bool,
}

/// - `answered`: final, whatever a lifecycle record says.
/// - `truncated`: the output limit cut the answer; final unless the engine was compacting to ask again.
/// - `overflowed`: the context did not fit; the engine compacts and asks again.
/// - `failed`: any other provider failure.
/// - `aborted`: ends the run unless a record says the engine cut it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptRunEnd {
    Answered,
    Truncated,
    Overflowed,
    Failed,
    Aborted,
}

/// The `lastRunEnd` reducer: the newest run a lifecycle record opened and how the transcript ends it.
pub static LAST_RUN_END: HistoryReducer<LatestRunEnd> = HistoryReducer {
    initial: LatestRunEnd::default,
    add: |state, entry| {
        let entry_type = entry.get("type").and_then(Value::as_str);
        if entry_type == Some("custom")
            && entry.get("customType").and_then(Value::as_str) == Some("session-lifecycle")
        {
            let data = &entry["data"];
            if is_record(data)
                && data.get("runActive") == Some(&Value::Bool(true))
                && let Some(run_id) = data.get("runId").and_then(Value::as_str)
                && state.run_id.as_deref() != Some(run_id)
            {
                state.run_id = Some(run_id.to_owned());
                if state.end == Some(TranscriptRunEnd::Answered) {
                    state.person = false;
                }
                state.end = None;
            }
        } else if entry_type == Some("message") {
            let message = &entry["message"];
            if message.get("role").and_then(Value::as_str) == Some("assistant") {
                state.end = end_of(message);
                state.overflowed = state.end == Some(TranscriptRunEnd::Overflowed);
            } else {
                state.end = None;
            }
        } else if entry_type == Some("custom_message") {
            state.end = None;
        }
        if starts_engine_run(entry) {
            state.person = false;
        } else if new_input(entry) == Some(NewInput::Person) {
            state.person = true;
        }
    },
};

fn end_of(message: &Value) -> Option<TranscriptRunEnd> {
    match message.get("stopReason").and_then(Value::as_str) {
        Some("aborted") => Some(TranscriptRunEnd::Aborted),
        Some("toolUse") => None,
        Some("length") => Some(TranscriptRunEnd::Truncated),
        Some("error") => {
            let Ok(parsed) =
                serde_json::from_value::<maho_ai::types::AssistantMessage>(message.clone())
            else {
                return Some(TranscriptRunEnd::Failed);
            };
            let probe = maho_ai::utils::overflow::CursorExhaustionProbe::from_message(&parsed);
            if maho_ai::utils::overflow::is_context_overflow(&parsed, None)
                || maho_ai::utils::overflow::is_cursor_payload_resource_exhausted(&probe, 0)
            {
                Some(TranscriptRunEnd::Overflowed)
            } else {
                Some(TranscriptRunEnd::Failed)
            }
        }
        _ => Some(TranscriptRunEnd::Answered),
    }
}

/// The tickets the restoration fold closes out of `entries` for `session_id` (senpi#7784): a controller restored from
/// its own entries closes what they closed, whatever set its caller had.
pub fn closed_tickets_of(entries: &[Value], session_id: &str) -> EntryIdSet {
    let mut fold = LifecycleFold::new();
    for entry in entries {
        fold.add(entry);
    }
    fold.closed_tickets(session_id)
}

/// The bookkeeping entries a restored session reads, folded (senpi#7596).
pub fn lifecycle_history(entries: &[Value]) -> Vec<Value> {
    let mut fold = LifecycleFold::new();
    for entry in entries {
        fold.add(entry);
    }
    fold.entries()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lifecycle(session: &str, seq: u64) -> Value {
        json!({"type":"custom","customType":"session-lifecycle","data":{"sessionId":session,"seq":seq,"state":"done","epoch":seq,"epochOrigin":"automatic","humanInputRevision":0,"selfSettleEligible":true,"runPaused":false,"since":"2026-11-19T00:00:00.000Z","role":"root","rootSessionId":session}})
    }

    fn custody(session: &str, id: &str, ticket: &str, state: &str) -> Value {
        json!({"type":"custom","customType":"work-custody","data":{"sessionId":session,"id":id,"key":id,"kind":"background","state":state,"ticketId":ticket}})
    }

    /// senpi#7596: per session only the `session-lifecycle` record with the highest seq survives, whatever order it was
    /// written in.
    #[test]
    fn keeps_only_the_newest_lifecycle_record_per_session() {
        let entries = [
            lifecycle("s", 1),
            lifecycle("s", 3),
            lifecycle("s", 2),
            lifecycle("other", 1),
        ];
        let folded = lifecycle_history(&entries);
        assert_eq!(folded.len(), 2, "one per session");
        let session: Vec<&Value> = folded
            .iter()
            .filter(|e| e["data"]["sessionId"] == "s")
            .collect();
        assert_eq!(session.len(), 1);
        assert_eq!(session[0]["data"]["seq"], 3);
    }

    /// senpi#7603/#7621: a closed custody leaves the fold, and its ticket joins the session's closed tickets; a later
    /// record that opens the same ticket takes it out again.
    #[test]
    fn a_closed_custody_leaves_the_fold_and_closes_its_ticket() {
        let entries = [
            custody("s", "c1", "t1", "open"),
            custody("s", "c1", "t1", "settled"),
        ];
        let mut fold = LifecycleFold::new();
        for entry in &entries {
            fold.add(entry);
        }
        assert!(fold.entries().is_empty(), "a closed record is not held");
        assert!(fold.closed_tickets("s").has("t1"));

        let reopened = [
            custody("s", "c1", "t1", "settled"),
            custody("s", "c2", "t1", "open"),
        ];
        let mut fold = LifecycleFold::new();
        for entry in &reopened {
            fold.add(entry);
        }
        assert_eq!(fold.entries().len(), 1, "the open record is kept");
        assert!(!fold.closed_tickets("s").has("t1"), "opening reopens it");
    }

    /// An open custody record keeps the order its custody opened in, and an unparseable record is dropped because no
    /// reader takes one.
    #[test]
    fn open_records_keep_their_order_and_unreadable_ones_are_dropped() {
        let entries = [
            custody("s", "b", "t2", "open"),
            custody("s", "a", "t1", "queued"),
            json!({"type":"custom","customType":"work-custody","data":{"sessionId":"s"}}),
        ];
        let folded = lifecycle_history(&entries);
        let ids: Vec<&str> = folded
            .iter()
            .map(|e| e["data"]["id"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(ids, vec!["b", "a"]);
    }

    /// An `interrupted-run` entry is kept as written; a record that is not bookkeeping is ignored entirely.
    #[test]
    fn interrupted_entries_are_kept_as_written() {
        let entries = [
            json!({"type":"custom","customType":"interrupted-run","data":{"reason":"crash"}}),
            json!({"type":"custom","customType":"something-else"}),
            json!({"type":"message","message":{"role":"user"}}),
        ];
        let folded = lifecycle_history(&entries);
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0]["data"]["reason"], "crash");
    }

    fn child(session: &str, task: &str, epoch: u64, generation: u64, terminal: bool) -> Value {
        let mut report = json!({"type":"custom","customType":"child-lifecycle","data":{"sessionId":session,"taskId":task,"childSessionId":format!("{session}-child"),"runEpoch":epoch,"generation":generation,"state":"running"}});
        if terminal {
            report["data"]["terminal"] = json!("completed");
            report["data"]["state"] = json!("done");
        }
        report
    }

    /// senpi#7596: the fold keeps the child report the children registry would keep (`replacesChildReport`), so a later
    /// generation of the same epoch wins, an earlier generation is ignored, and a later epoch replaces either.
    #[test]
    fn the_fold_keeps_the_child_report_the_registry_would() {
        let entries = [
            child("s", "t", 1, 1, false),
            child("s", "t", 1, 2, false),
            // An older generation of the same epoch is not the one the registry keeps.
            child("s", "t", 1, 0, false),
        ];
        let mut fold = LifecycleFold::new();
        for entry in &entries {
            fold.add(entry);
        }
        let kept = fold.entries();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["data"]["generation"], 2);

        // A later epoch replaces whatever the earlier one left, even a higher generation.
        let mut fold = LifecycleFold::new();
        for entry in [child("s", "t", 1, 9, false), child("s", "t", 2, 1, false)] {
            fold.add(&entry);
        }
        let kept = fold.entries();
        assert_eq!(kept[0]["data"]["runEpoch"], 2);
    }

    /// senpi#7596: a terminal report is final for its epoch, so a later generation of the same epoch and any older
    /// epoch after it are both ignored.
    #[test]
    fn a_terminal_child_report_is_final_for_its_epoch() {
        let mut fold = LifecycleFold::new();
        for entry in [
            child("s", "t", 2, 1, true),
            // After the terminal report: a later generation of the same epoch.
            child("s", "t", 2, 5, false),
            // And an older epoch at any generation.
            child("s", "t", 1, 9, false),
        ] {
            fold.add(&entry);
        }
        let kept = fold.entries();
        assert_eq!(kept.len(), 1, "one report per task");
        assert_eq!(kept[0]["data"]["runEpoch"], 2);
        assert_eq!(kept[0]["data"]["generation"], 1);
        assert_eq!(kept[0]["data"]["terminal"], "completed");
    }
}

#[cfg(test)]
mod last_run_end_tests {
    use super::*;

    fn assistant(stop_reason: &str, error_message: Option<&str>) -> Value {
        let mut message = serde_json::json!({
            "role": "assistant", "content": [], "api": "faux", "provider": "faux", "model": "faux-1",
            "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } },
            "stopReason": stop_reason, "timestamp": 1
        });
        if let Some(error_message) = error_message {
            message["errorMessage"] = serde_json::json!(error_message);
        }
        serde_json::json!({"type": "message", "message": message})
    }

    fn fold(entries: &[Value]) -> LatestRunEnd {
        let mut state = (LAST_RUN_END.initial)();
        for entry in entries {
            (LAST_RUN_END.add)(&mut state, entry);
        }
        state
    }

    fn opened(run_id: &str) -> Value {
        serde_json::json!({
            "type": "custom", "customType": "session-lifecycle",
            "data": {"runActive": true, "runId": run_id}
        })
    }

    fn user() -> Value {
        serde_json::json!({"type": "message", "message": {"role": "user", "content": "go", "timestamp": 0}})
    }

    /// senpi#9537: the newest run and its transcript end are folded together, and an overflowed response is
    /// distinguished from any other provider failure.
    #[test]
    fn folds_the_newest_run_end_and_its_overflow() {
        let state = fold(&[opened("r1"), user(), assistant("toolUse", None)]);
        assert_eq!(state.run_id.as_deref(), Some("r1"));
        assert_eq!(state.end, None);
        assert!(state.person);
        assert!(!state.overflowed);

        let overflow = fold(&[
            opened("r2"),
            user(),
            assistant(
                "error",
                Some("400 prompt too long; exceeded max context length"),
            ),
        ]);
        assert_eq!(overflow.run_id.as_deref(), Some("r2"));
        assert_eq!(overflow.end, Some(TranscriptRunEnd::Overflowed));
        assert!(overflow.overflowed);

        let failed = fold(&[
            opened("r2"),
            assistant("error", Some("provider unavailable")),
        ]);
        assert_eq!(failed.end, Some(TranscriptRunEnd::Failed));
        assert!(!failed.overflowed);

        let answered = fold(&[opened("r3"), user(), assistant("stop", None)]);
        assert_eq!(answered.end, Some(TranscriptRunEnd::Answered));
        assert!(answered.person);

        // senpi#7016: a new run gives up the answered person's origin, and only that one: an answer that was cut,
        // overflowed, failed or aborted keeps the run the person's.
        let next = fold(&[opened("r1"), user(), assistant("stop", None), opened("r2")]);
        assert_eq!(next.run_id.as_deref(), Some("r2"));
        assert_eq!(next.end, None);
        assert!(
            !next.person,
            "a new run resets the answered person's origin"
        );
        for ended in [
            assistant("length", None),
            assistant("aborted", None),
            assistant("error", Some("provider unavailable")),
            assistant(
                "error",
                Some("400 prompt too long; exceeded max context length"),
            ),
        ] {
            let state = fold(&[opened("r1"), user(), ended, opened("r2")]);
            assert_eq!(state.run_id.as_deref(), Some("r2"));
            assert_eq!(state.end, None);
            assert!(
                state.person,
                "an unanswered run keeps the next run the person's"
            );
        }
    }

    #[test]
    fn an_engine_turn_marks_the_run_engine_owned() {
        let state = fold(&[
            opened("r1"),
            user(),
            serde_json::json!({
                "type": "custom",
                "customType": crate::engine_turn_limit::ENGINE_TURN_START_ENTRY_TYPE,
                "data": {"customType": "normal"}
            }),
        ]);
        assert!(!state.person);
    }
}
