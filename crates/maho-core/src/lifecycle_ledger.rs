//! Lifecycle epoch/revision ordering and durable self-settlement fencing.
use crate::lifecycle_attention::LifecycleAttention;
use crate::lifecycle_history::{LatestRunEnd, TranscriptRunEnd};
use crate::lifecycle_record::read_lifecycle_record;
use serde_json::{Value, json};

/// Why the engine stopped the run's response: the context reduction retries, or a compaction handoff paused to go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactingKind {
    Paused,
    Retry,
}

/// One `update` evaluation: the reduced state plus the run's stop and live activity, when known.
pub struct LedgerUpdate {
    pub state: String,
    pub waits: Value,
    pub holds: Vec<Value>,
    pub failure: Option<Value>,
    pub last_stop: Option<Value>,
    pub activity: Option<Value>,
}

pub struct LifecycleLedger {
    pub current: Value,
    pub attention: LifecycleAttention,
    session_id: String,
    sealed: bool,
    request: Option<Value>,
    goal_completed: Option<String>,
    run_completed: Option<String>,
    admission_write_failed: bool,
    unwritten: bool,
    write_failed: bool,
    activity_instance_id: String,
    pub run_id: Option<String>,
    pub run_active: bool,
    pub interrupted: bool,
    /// The engine stopped the run's response to compact and starts the next one itself (senpi#9537).
    pub compacting: Option<CompactingKind>,
    /// The restored run was cut while it compacted: its records keep saying so while it waits.
    restored_compacting: bool,
    person_ended: bool,
    /// This process cut the run itself, so a person's abort that comes after still ends it.
    cut_here: bool,
    /// Whether the restored records show the restored run over: its idle record, its answer, or an abort nothing cut.
    pub restored_run_over: bool,
    pub last_turn_end: Option<Value>,
}
impl LifecycleLedger {
    pub fn new(session_id: &str, spawned_by: Option<&Value>, entries: &[Value]) -> Self {
        Self::new_with_run_end(session_id, spawned_by, entries, None)
    }
    pub fn new_with_run_end(
        session_id: &str,
        spawned_by: Option<&Value>,
        entries: &[Value],
        run_end: Option<&LatestRunEnd>,
    ) -> Self {
        let restored = entries
            .iter()
            .filter(|e| e["type"] == "custom" && e["customType"] == "session-lifecycle")
            .filter_map(|e| read_lifecycle_record(&e["data"]))
            .filter(|r| r["sessionId"] == session_id)
            .max_by(|a, b| {
                a["seq"]
                    .as_f64()
                    .partial_cmp(&b["seq"].as_f64())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        let mut current=restored.clone().unwrap_or_else(||json!({"state":"done","seq":0,"epoch":0,"epochOrigin":"automatic","humanInputRevision":0,"selfSettleEligible":true,"restoring":true,"persisted":false,"runPaused":false,"since":chrono::Utc::now().to_rfc3339(),"role":if spawned_by.is_some(){"child"}else{"root"},"rootSessionId":spawned_by.map(|s|s["rootSessionId"].clone()).unwrap_or(json!(session_id))}));
        if restored.is_none()
            && let Some(s) = spawned_by
        {
            current["parentSessionId"] = s["parentSessionId"].clone();
            current["taskId"] = s["taskId"].clone();
        }
        let r = restored.as_ref().unwrap_or(&Value::Null);
        let sealed = r["epochSealed"] == true;
        let run_id = r["runId"].as_str().map(str::to_owned);
        let run_end = run_end.filter(|run_end| {
            run_id.is_some() && run_end.run_id.is_some() && run_end.run_id == run_id
        });
        let end = run_end.and_then(|run_end| run_end.end);
        let answered = end == Some(TranscriptRunEnd::Answered)
            || (end == Some(TranscriptRunEnd::Truncated) && r["compacting"] != true);
        let unsettled = end.is_none()
            || end == Some(TranscriptRunEnd::Overflowed)
            || (end == Some(TranscriptRunEnd::Failed)
                && run_end.is_some_and(|run_end| run_end.person));
        let interrupted = !answered
            && (r["interrupted"] == true || (r["runActive"] == true && !sealed && unsettled));
        let restored_run_over = !interrupted && (end.is_some() || r["runActive"] == false);
        let restored_compacting = interrupted && r["compacting"] == true;
        let goal_completed = r["completedGoalId"].as_str().map(str::to_owned);
        let run_completed = r["completedRunId"].as_str().map(str::to_owned);
        let last_turn_end = r.get("lastTurnEnd").cloned();
        if r.get("settleRequest").is_some() && !sealed {
            current["selfSettleEligible"] = json!(false);
        }
        for k in [
            "sessionId",
            "attentionSeq",
            "synthetic",
            "epochSealed",
            "settleRequest",
            "runId",
            "runActive",
            "interrupted",
            "compacting",
            "completedGoalId",
            "completedRunId",
            "lastTurnEnd",
        ] {
            current.as_object_mut().expect("lifecycle object").remove(k);
        }
        let activity_instance_id = uuid::Uuid::new_v4().to_string();
        current["activityRevision"] = json!({"instanceId":activity_instance_id,"revision":0});
        Self {
            current,
            attention: LifecycleAttention::new(session_id, restored.as_ref()),
            session_id: session_id.into(),
            sealed,
            request: None,
            goal_completed,
            run_completed,
            admission_write_failed: false,
            unwritten: false,
            write_failed: false,
            activity_instance_id,
            run_id,
            run_active: false,
            interrupted,
            compacting: None,
            restored_compacting,
            person_ended: false,
            cut_here: false,
            restored_run_over,
            last_turn_end,
        }
    }
    pub fn ended_by_person(&self) -> bool {
        self.person_ended
    }
    pub fn cut_by_this_host(&self) -> bool {
        self.cut_here
    }
    /// Custody restoration marks the restored run interrupted.
    pub fn mark_interrupted(&mut self) {
        self.interrupted = true;
    }
    /// Written before the abort it explains, so no process end between the two loses the run.
    pub fn begin_compacting(
        &mut self,
        kind: CompactingKind,
        append: impl FnOnce(&Value) -> Result<(), String>,
    ) {
        if self.run_id.is_none()
            || self.person_ended
            || (kind == CompactingKind::Retry && !self.run_active)
        {
            return;
        }
        if self.compacting == Some(kind) {
            return;
        }
        self.compacting = Some(kind);
        self.checkpoint(append);
    }
    pub fn is_compacting(&self, kind: CompactingKind) -> bool {
        self.compacting == Some(kind)
    }
    /// Nothing continues the compacted run any more.
    ///
    /// DIVERGENCE: senpi drops the marker of a run this host cut as well, once its compaction or its idle settles. The
    /// next host continues that run, and without the marker it reads an answer the output limit cut as final.
    pub fn drop_compacting(
        &mut self,
        kind: CompactingKind,
        append: impl FnOnce(&Value) -> Result<(), String>,
    ) -> bool {
        if self.compacting != Some(kind) || self.cut_here {
            return false;
        }
        self.compacting = None;
        self.checkpoint(append);
        true
    }
    /// Written before the abort settles: a process that ends in between never leaves the run to be continued.
    /// `continues`: the restored cut run is on its way to its continuation. Returns whether this call ended a run.
    pub fn end_run_by_person(
        &mut self,
        continues: bool,
        append: impl FnOnce(&Value) -> Result<(), String>,
    ) -> bool {
        if self.person_ended {
            return false;
        }
        if !self.run_active && self.compacting.is_none() && !self.cut_here && !continues {
            return false;
        }
        self.person_ended = true;
        self.compacting = None;
        self.restored_compacting = false;
        self.interrupted = false;
        self.checkpoint(append);
        true
    }
    /// The host stops with the run unfinished; a run a person ended is not cut.
    pub fn cut_run(&mut self, append: impl FnOnce(&Value) -> Result<(), String>) {
        if self.person_ended {
            return;
        }
        self.interrupted = true;
        self.cut_here = true;
        self.checkpoint(append);
    }
    pub fn snapshot(&self) -> &Value {
        &self.current
    }
    pub fn custody_write_failed(&mut self) {
        self.current["persisted"] = json!(false);
        self.current["selfSettleEligible"] = json!(false);
    }
    pub fn release_restore_barrier(&mut self) {
        self.current["restoring"] = json!(false);
    }
    /// Whether a human input is written at once (an open epoch) rather than carried by the next epoch's
    /// opening record (senpi `writesHumanInputAtOnce`, senpi 60470a99d9).
    pub fn writes_human_input_at_once(&self) -> bool {
        self.run_active || !(self.sealed || self.current["epoch"] == 0)
    }
    pub fn human_input(
        &mut self,
        at: &str,
        append: impl FnOnce(&Value) -> Result<(), String>,
    ) -> bool {
        self.request = None;
        let mut n = self.current.clone();
        n.as_object_mut().expect("object").remove("settleDecision");
        if n["epoch"] == 0
            && ["done", "failed", "cancelled"].contains(&n["state"].as_str().unwrap_or(""))
        {
            n["state"] = json!("running");
            n["since"] = json!(at);
        }
        n["humanInputRevision"] = json!(n["humanInputRevision"].as_u64().unwrap_or(0) + 1);
        // Input that opens a new epoch is recorded by that epoch's opening record (senpi#3980). Input into an
        // open epoch is written at once: it must supersede a standing settle request durably.
        if !self.writes_human_input_at_once() {
            self.current = n;
            self.unwritten = true;
            return true;
        }
        let ok = self.write(n, append);
        if !ok {
            self.admission_write_failed = true;
        }
        ok
    }
    pub fn start_run(&mut self, origin: &str) {
        self.last_turn_end = None;
        self.interrupted = false;
        self.compacting = None;
        self.restored_compacting = false;
        self.person_ended = false;
        self.cut_here = false;
        if self.sealed || self.current["epoch"] == 0 {
            self.sealed = false;
            self.request = None;
            self.goal_completed = None;
            self.run_completed = None;
            for k in ["completionId", "completion", "failure", "settleDecision"] {
                self.current.as_object_mut().expect("object").remove(k);
            }
            self.current["epoch"] = json!(self.current["epoch"].as_u64().unwrap_or(0) + 1);
            self.current["epochOrigin"] = json!(origin);
            self.current["selfSettleEligible"] = json!(!self.admission_write_failed);
            self.unwritten = true;
        }
        // The previous run's stop never describes this one (senpi#3864).
        self.current
            .as_object_mut()
            .expect("object")
            .remove("lastStop");
        self.run_id = Some(uuid::Uuid::new_v4().to_string());
        self.run_active = true;
        self.admission_write_failed = false;
        // A new run is unsaved state even inside an open epoch: `update` treats records that differ only in
        // runActive or runId as equal, so without this a later run in the same epoch would never be recorded
        // (senpi#3980).
        self.unwritten = true;
    }
    pub fn mark_goal_completed(
        &mut self,
        id: &str,
        append: impl FnOnce(&Value) -> Result<(), String>,
    ) {
        if self.current["epoch"] == 0 || self.sealed || self.goal_completed.as_deref() == Some(id) {
            return;
        }
        self.goal_completed = Some(id.into());
        self.checkpoint(append);
    }
    pub fn mark_run_completed(
        &mut self,
        id: &str,
        append: impl FnOnce(&Value) -> Result<(), String>,
    ) {
        if self.current["epoch"] == 0 || self.sealed || self.run_completed.as_deref() == Some(id) {
            return;
        }
        self.run_completed = Some(id.into());
        self.checkpoint(append);
    }
    pub fn request_self_settle(
        &mut self,
        append: impl FnOnce(&Value) -> Result<(), String>,
    ) -> Value {
        let mut result = json!({"epoch":self.current["epoch"],"humanInputRevision":self.current["humanInputRevision"],"recorded":false});
        let reason = if self.current["holds"]
            .as_array()
            .is_some_and(|h| !h.is_empty())
        {
            Some("held")
        } else if self.current["epoch"] == 0 || self.sealed {
            Some("no_epoch")
        } else if self.current["selfSettleEligible"] != true || self.current["role"] != "root" {
            Some("not_eligible")
        } else {
            None
        };
        if let Some(reason) = reason {
            result["reason"] = json!(reason);
            return result;
        }
        self.request = Some(
            json!({"epoch":self.current["epoch"],"revision":self.current["humanInputRevision"]}),
        );
        if self.write(self.current.clone(), append) {
            result["recorded"] = json!(true);
        } else {
            self.request = None;
            self.current["selfSettleEligible"] = json!(false);
            result["reason"] = json!("not_eligible");
        }
        result
    }
    pub fn update(
        &mut self,
        state: &str,
        waits: Value,
        holds: Vec<Value>,
        failure: Option<Value>,
        append: impl FnOnce(&Value) -> Result<(), String>,
    ) -> bool {
        self.update_with(
            LedgerUpdate {
                state: state.to_owned(),
                waits,
                holds,
                failure,
                last_stop: None,
                activity: None,
            },
            append,
        )
    }
    /// Returns whether the snapshot changed and must be emitted; an activity-only change emits without a write.
    pub fn update_with(
        &mut self,
        input: LedgerUpdate,
        append: impl FnOnce(&Value) -> Result<(), String>,
    ) -> bool {
        let LedgerUpdate {
            state,
            waits,
            holds,
            failure,
            last_stop,
            activity,
        } = input;
        let state = state.as_str();
        if !holds.is_empty() || state == "failed" {
            self.request = None;
        }
        let terminal = state == "done" || state == "failed";
        let mut n = self.current.clone();
        for k in [
            "completionId",
            "completion",
            "failure",
            "settleDecision",
            "lastStop",
            "activity",
        ] {
            n.as_object_mut().expect("object").remove(k);
        }
        let now = chrono::Utc::now().to_rfc3339();
        let standing = self.request.as_ref().is_some_and(|r| {
            r["epoch"] == n["epoch"]
                && r["revision"] == n["humanInputRevision"]
                && n["selfSettleEligible"] == true
                && holds.is_empty()
        });
        n["state"] = json!(state);
        n["waitingOn"] = waits;
        n["runPaused"] = json!(holds.iter().any(|h| h["kind"] == "run_fence"));
        n["holds"] = json!(holds);
        if self.current["state"] != state {
            n["since"] = json!(now);
        }
        if terminal && n["epoch"] != 0 {
            n["completionId"] = json!(format!("{}:{}", self.session_id, n["epoch"]));
        }
        if state == "done" && n["epoch"] != 0 {
            n["completion"] = if self.current["state"] == "done"
                && self.sealed
                && self.current.get("completion").is_some()
            {
                self.current["completion"].clone()
            } else if let Some(id) = &self.goal_completed {
                json!({"kind":"goal","at":now,"goalId":id})
            } else if let Some(id) = &self.run_completed {
                json!({"kind":"run","at":now,"runId":id})
            } else {
                json!({"kind":if standing{"agent"}else{"reply"},"at":now})
            };
        }
        if state == "failed"
            && let Some(f) = failure
        {
            n["failure"] = f;
        }
        if let Some(stop) = last_stop {
            n["lastStop"] = stop;
        }
        if let Some(activity) = activity {
            n["activity"] = activity;
        }
        if state == "done"
            && (standing || (self.sealed && self.current.get("settleDecision").is_some()))
        {
            n["settleDecision"] = self
                .current
                .get("settleDecision")
                .cloned()
                .unwrap_or_else(|| json!({"decisionId":uuid::Uuid::new_v4().to_string()}));
        }
        if terminal && n["epoch"] != 0 {
            self.sealed = true;
        }
        if self.current["restoring"] == true {
            return false;
        }
        let same = [
            "state",
            "epoch",
            "humanInputRevision",
            "runPaused",
            "selfSettleEligible",
            "waitingOn",
            "holds",
            "failure",
            "lastStop",
        ]
        .iter()
        .all(|k| self.current[*k] == n[*k]);
        let same_activity = self.current["activity"] == n["activity"];
        // An unchanged lifecycle writes nothing; an unwritten revision waits for the record that carries it
        // (senpi#3980).
        if self.current["persisted"] == true && same_activity && same {
            return false;
        }
        // Activity alone only emits, also while custody writes fail. Pending run/epoch state and a failed
        // lifecycle write retain the ordinary durable path: activity cannot consume or clear that work.
        if !same_activity && !self.unwritten && !self.write_failed && same {
            let revision = self.current["activityRevision"]["revision"]
                .as_u64()
                .unwrap_or(0)
                + 1;
            n["activityRevision"] =
                json!({"instanceId":self.activity_instance_id,"revision":revision});
            self.current = n;
            return true;
        }
        if terminal && n["epoch"] == 0 {
            // senpi#8949: a pre-turn pause was already durable; retire that snapshot without announcing completion.
            if self.current["state"] == "paused" {
                return self.write(n, append);
            }
            self.current = n;
            return false;
        }
        self.write(n, append)
    }
    pub fn checkpoint(&mut self, append: impl FnOnce(&Value) -> Result<(), String>) -> bool {
        self.write(self.current.clone(), append)
    }
    /// Publishes a revision or epoch that no record carries yet, once. Returns whether a record was written.
    pub fn publish_unwritten(&mut self, append: impl FnOnce(&Value) -> Result<(), String>) -> bool {
        self.unwritten && self.write(self.current.clone(), append)
    }
    fn write(&mut self, mut n: Value, append: impl FnOnce(&Value) -> Result<(), String>) -> bool {
        n["seq"] = json!(self.current["seq"].as_u64().unwrap_or(0) + 1);
        n["persisted"] = json!(true);
        n["activityRevision"] = json!({"instanceId":self.activity_instance_id,"revision":0});
        let mut r = n.clone();
        // Activity is live and wire-only: durable records never carry it.
        for k in ["activity", "activityRevision"] {
            r.as_object_mut().expect("object").remove(k);
        }
        r["sessionId"] = json!(self.session_id);
        r["attentionSeq"] = json!(self.attention.attention_seq());
        r["synthetic"] = self.attention.synthetic();
        r["epochSealed"] = json!(self.sealed);
        r["runActive"] = json!(self.run_active && !self.person_ended);
        r["interrupted"] = json!(self.interrupted || self.compacting.is_some());
        if self.compacting.is_some() || self.restored_compacting {
            r["compacting"] = json!(true);
        }
        for (k, v) in [
            ("runId", self.run_id.as_ref()),
            ("completedGoalId", self.goal_completed.as_ref()),
            ("completedRunId", self.run_completed.as_ref()),
        ] {
            if let Some(v) = v {
                r[k] = json!(v);
            }
        }
        if let Some(t) = &self.last_turn_end {
            r["lastTurnEnd"] = t.clone();
        }
        if let Some(q) = &self.request {
            r["settleRequest"] = q.clone();
        }
        self.unwritten = false;
        let ok = append(&r).is_ok();
        self.current = n;
        self.write_failed = !ok;
        if !ok {
            self.custody_write_failed();
        }
        ok
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn human_revision_and_restore_fence_settlement() {
        let mut l = LifecycleLedger::new("s", None, &[]);
        l.release_restore_barrier();
        l.human_input("now", |_| Ok(()));
        l.start_run("human");
        assert_eq!(l.request_self_settle(|_| Ok(()))["recorded"], true);
        l.human_input("later", |_| Ok(()));
        l.update(
            "done",
            json!({"children":0,"human":[],"background":[]}),
            vec![],
            None,
            |_| Ok(()),
        );
        assert_eq!(l.snapshot()["completion"]["kind"], "reply");
        assert!(l.snapshot().get("settleDecision").is_none());
    }
}

#[cfg(test)]
mod terminal_identity_tests {
    use super::*;
    #[test]
    fn child_terminal_identity_is_not_the_roots() {
        for (id, parent) in [
            ("root-1", None),
            (
                "child-1",
                Some(
                    json!({"parentSessionId":"root-1","rootSessionId":"root-1","taskId":"task-1"}),
                ),
            ),
        ] {
            let mut ledger = LifecycleLedger::new(id, parent.as_ref(), &[]);
            ledger.release_restore_barrier();
            ledger.start_run("human");
            ledger.update(
                "done",
                json!({"children":0,"background":[],"human":[]}),
                vec![],
                None,
                |_| Ok(()),
            );
            assert_eq!(ledger.snapshot()["completionId"], format!("{id}:1"));
        }
    }
    #[test]
    fn failed_admission_write_disables_self_settlement() {
        let mut ledger = LifecycleLedger::new("s", None, &[]);
        ledger.release_restore_barrier();
        ledger.start_run("human");
        assert!(ledger.publish_unwritten(|_| Ok(())));
        // Input into an open epoch is written at once; opening input waits for the run's opening record.
        assert!(!ledger.human_input("now", |_| Err("disk full".into())));
        ledger.start_run("human");
        assert_eq!(
            ledger.request_self_settle(|_| Ok(()))["reason"],
            "not_eligible"
        );
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;
    fn waits() -> Value {
        json!({"children":0,"background":[],"human":[]})
    }
    fn running(
        ledger: &mut LifecycleLedger,
        activity: Option<Value>,
        records: &mut Vec<Value>,
    ) -> bool {
        ledger.update_with(
            LedgerUpdate {
                state: "running".into(),
                waits: waits(),
                holds: vec![],
                failure: None,
                last_stop: None,
                activity,
            },
            |r| {
                records.push(r.clone());
                Ok(())
            },
        )
    }

    #[test]
    fn activity_only_changes_emit_a_new_revision_without_a_durable_record() {
        let mut ledger = LifecycleLedger::new("s", None, &[]);
        ledger.release_restore_barrier();
        ledger.start_run("human");
        let mut records = Vec::new();
        assert!(ledger.publish_unwritten(|r| {
            records.push(r.clone());
            Ok(())
        }));
        assert!(running(&mut ledger, None, &mut records));
        let written = records.len();
        let tool =
            json!({"kind":"tool","toolName":"bash","toolCallId":"c","since":"now","outstanding":1});
        assert!(running(&mut ledger, Some(tool.clone()), &mut records));
        assert_eq!(records.len(), written);
        assert_eq!(ledger.snapshot()["activity"], tool);
        assert_eq!(ledger.snapshot()["activityRevision"]["revision"], 1);
        assert!(!running(&mut ledger, Some(tool), &mut records));
        assert!(running(&mut ledger, None, &mut records));
        assert_eq!(ledger.snapshot()["activityRevision"]["revision"], 2);
        assert!(
            records
                .iter()
                .all(|r| r.get("activity").is_none() && r.get("activityRevision").is_none())
        );
    }

    #[test]
    fn a_failed_write_keeps_activity_on_the_durable_path() {
        let mut ledger = LifecycleLedger::new("s", None, &[]);
        ledger.release_restore_barrier();
        ledger.start_run("human");
        assert!(!ledger.publish_unwritten(|_| Err("disk full".into())));
        let mut records = Vec::new();
        let tool = json!({"kind":"model","since":"now"});
        assert!(running(&mut ledger, Some(tool), &mut records));
        assert_eq!(records.len(), 1);
        assert_eq!(ledger.snapshot()["activityRevision"]["revision"], 0);
    }

    #[test]
    fn opening_input_waits_for_the_runs_opening_record() {
        let mut ledger = LifecycleLedger::new("s", None, &[]);
        ledger.release_restore_barrier();
        let mut writes = 0;
        assert!(ledger.human_input("now", |_| {
            writes += 1;
            Ok(())
        }));
        assert_eq!(writes, 0);
        ledger.start_run("human");
        assert!(ledger.publish_unwritten(|r| {
            writes += 1;
            assert_eq!(r["humanInputRevision"], 1);
            Ok(())
        }));
        assert!(!ledger.publish_unwritten(|_| panic!("published twice")));
        assert_eq!(writes, 1);
    }

    #[test]
    fn a_later_run_inside_an_open_epoch_is_recorded() {
        let mut ledger = LifecycleLedger::new("s", None, &[]);
        ledger.release_restore_barrier();
        ledger.start_run("human");
        assert!(ledger.publish_unwritten(|_| Ok(())));
        ledger.run_active = false;
        ledger.start_run("automatic");
        let mut run = None;
        assert!(ledger.publish_unwritten(|r| {
            run = r["runId"].as_str().map(str::to_owned);
            Ok(())
        }));
        assert_eq!(run, ledger.run_id);
    }
}

#[cfg(test)]
mod restore_tests {
    use super::*;
    #[test]
    fn unsealed_intent_cannot_self_settle_after_restart() {
        let mut ledger = LifecycleLedger::new("s", None, &[]);
        ledger.release_restore_barrier();
        ledger.start_run("human");
        let mut saved = Value::Null;
        assert_eq!(
            ledger.request_self_settle(|r| {
                saved = r.clone();
                Ok(())
            })["recorded"],
            true
        );
        let restored = LifecycleLedger::new(
            "s",
            None,
            &[json!({"type":"custom","customType":"session-lifecycle","data":saved})],
        );
        assert_eq!(restored.snapshot()["selfSettleEligible"], false);
        assert!(restored.interrupted);
    }
}

#[cfg(test)]
mod compacting_and_person_tests {
    use super::*;

    fn started() -> LifecycleLedger {
        let mut ledger = LifecycleLedger::new("s", None, &[]);
        ledger.release_restore_barrier();
        ledger.start_run("human");
        ledger
    }

    /// senpi#9537: the engine stops a run to compact, the record says so until the run goes on or ends.
    #[test]
    fn compacting_is_recorded_and_dropped() {
        let mut ledger = started();
        let mut records = Vec::new();
        ledger.begin_compacting(CompactingKind::Retry, |record| {
            records.push(record.clone());
            Ok(())
        });
        assert!(ledger.is_compacting(CompactingKind::Retry));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["compacting"], true);
        assert_eq!(records[0]["interrupted"], true);
        // Already compacting for the same reason writes nothing more.
        ledger.begin_compacting(CompactingKind::Retry, |_| {
            panic!("no second record for the same kind")
        });
        assert!(ledger.drop_compacting(CompactingKind::Retry, |record| {
            records.push(record.clone());
            Ok(())
        }));
        assert!(!ledger.is_compacting(CompactingKind::Retry));
        assert_eq!(records.len(), 2);
        assert!(records[1].get("compacting").is_none());
        assert_eq!(records[1]["interrupted"], false);
        assert!(!ledger.drop_compacting(CompactingKind::Retry, |_| Ok(())));
    }

    /// #645 review (DIVERGENCE from senpi): the compacting marker of a run this host cut outlives the cut, so the
    /// next host does not read an answer the output limit cut as final and resume it as if it were answered.
    #[test]
    fn a_cut_run_keeps_its_compacting_marker() {
        let mut ledger = started();
        let mut records = Vec::new();
        ledger.begin_compacting(CompactingKind::Retry, |record| {
            records.push(record.clone());
            Ok(())
        });
        ledger.cut_run(|record| {
            records.push(record.clone());
            Ok(())
        });
        assert!(ledger.cut_by_this_host());
        assert!(
            !ledger.drop_compacting(CompactingKind::Retry, |_| {
                panic!("a run this host cut is the next host's to continue")
            }),
            "settling the cut run must not drop the marker"
        );
        assert!(ledger.is_compacting(CompactingKind::Retry));
        ledger.checkpoint(|record| {
            records.push(record.clone());
            Ok(())
        });
        let latest = records.last().expect("record");
        assert_eq!(latest["compacting"], true);
        assert_eq!(latest["interrupted"], true);
        assert_eq!(latest["runActive"], true);
    }

    /// senpi#9537: a person's end writes runActive false, and a later host cut does not mark it interrupted.
    #[test]
    fn a_person_end_is_written_and_not_cut_by_the_host() {
        let mut ledger = started();
        let mut records = Vec::new();
        assert!(ledger.end_run_by_person(false, |record| {
            records.push(record.clone());
            Ok(())
        }));
        assert!(ledger.ended_by_person());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["runActive"], false);
        assert_eq!(records[0]["interrupted"], false);
        ledger.cut_run(|_| panic!("a run a person ended is not cut"));
        assert!(!ledger.cut_by_this_host());
        assert!(!ledger.end_run_by_person(false, |_| Ok(())));
    }

    /// senpi#9537: a restored run that was compacting keeps saying so until its continuation starts.
    #[test]
    fn a_restored_compacting_record_keeps_its_marker() {
        let entry = json!({
            "type": "custom",
            "customType": "session-lifecycle",
            "data": {
                "sessionId": "s", "seq": 1, "state": "running", "epoch": 1,
                "epochOrigin": "human", "humanInputRevision": 0, "selfSettleEligible": false,
                "runPaused": false, "since": "2026-12-23T00:00:00.000Z", "role": "root",
                "rootSessionId": "s", "runId": "r", "runActive": true, "interrupted": true,
                "compacting": true
            }
        });
        let mut restored = LifecycleLedger::new("s", None, &[entry]);
        assert!(restored.interrupted);
        assert!(restored.restored_compacting);
        let mut records = Vec::new();
        restored.checkpoint(|record| {
            records.push(record.clone());
            Ok(())
        });
        assert_eq!(records[0]["compacting"], true);
        // Restoring custody marks the run interrupted, and the compacting marker survives.
        restored.mark_interrupted();
        assert!(restored.restored_compacting);
        // The continuation starts a new run, which clears the waiting marker.
        restored.start_run("automatic");
        assert!(!restored.restored_compacting);
        assert!(!restored.interrupted);
    }

    /// senpi#9537: the restored transcript shows the run answered or over, so custody settles it and it is not
    /// interrupted; an overflowed response stays resumable.
    #[test]
    fn a_restored_run_end_decides_whether_it_was_interrupted() {
        let entry = json!({
            "type": "custom",
            "customType": "session-lifecycle",
            "data": {
                "sessionId": "s", "seq": 1, "state": "running", "epoch": 1,
                "epochOrigin": "human", "humanInputRevision": 0, "selfSettleEligible": false,
                "runPaused": false, "since": "2026-12-23T00:00:00.000Z", "role": "root",
                "rootSessionId": "s", "runId": "r", "runActive": true, "interrupted": false
            }
        });
        let answered = LatestRunEnd {
            run_id: Some("r".into()),
            end: Some(TranscriptRunEnd::Answered),
            person: true,
            overflowed: false,
        };
        let entries = [entry];
        let restored = LifecycleLedger::new_with_run_end("s", None, &entries, Some(&answered));
        assert!(!restored.interrupted);
        assert!(restored.restored_run_over);
        let overflowed = LatestRunEnd {
            run_id: Some("r".into()),
            end: Some(TranscriptRunEnd::Overflowed),
            person: true,
            overflowed: true,
        };
        let restored = LifecycleLedger::new_with_run_end("s", None, &entries, Some(&overflowed));
        assert!(restored.interrupted);
        assert!(!restored.restored_run_over);
    }
}
