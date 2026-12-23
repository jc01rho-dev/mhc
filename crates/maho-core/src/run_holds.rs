//! Run fences and inherited holds on the shared session ledger.
use crate::engine_turn_hold::{EngineTurnHold, HoldKind, HoldReleaseCause};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRef {
    pub kind: String,
    pub id: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InheritedData {
    pub parent_session_id: String,
    pub run_ref: RunRef,
    pub high_water: u64,
}
#[derive(Debug, PartialEq, Eq)]
pub enum InheritResult {
    Inherited { child_seq: u64 },
    WrongParent,
}
#[derive(Debug, PartialEq, Eq)]
pub enum CancelInheritedResult {
    Released,
    Stale,
    WrongParent,
    NotHeld,
}
#[derive(Debug, PartialEq, Eq)]
pub enum ReleaseInheritedResult {
    Released { other_hold_live: bool },
    Stale,
    WrongParent,
    NotHeld,
}
fn fence_key(run_ref: &RunRef) -> String {
    format!("run_fence:{}:{}", run_ref.kind, run_ref.id)
}
pub struct RunHolds<'a> {
    ledger: &'a mut EngineTurnHold,
}
impl<'a> RunHolds<'a> {
    pub fn new(ledger: &'a mut EngineTurnHold) -> Self {
        Self { ledger }
    }
    pub fn fence(&mut self, run_ref: &RunRef) {
        self.ledger.add_hold(
            HoldKind::RunFence,
            Some(&fence_key(run_ref)),
            Some(json!({"runRef":run_ref})),
        );
    }
    pub fn release_fences(
        &mut self,
        cause: HoldReleaseCause,
        run_refs: Option<&[RunRef]>,
    ) -> Result<(), String> {
        let keys: Vec<String> = run_refs
            .map(|refs| refs.iter().map(fence_key).collect())
            .unwrap_or_else(|| {
                self.ledger
                    .holds()
                    .into_iter()
                    .filter(|h| h.kind == HoldKind::RunFence)
                    .map(|h| h.key)
                    .collect()
            });
        self.ledger.release(&keys, cause)
    }
    pub fn holds_wake(&self, details: &Value) -> bool {
        details
            .get("runRef")
            .and_then(|v| serde_json::from_value::<RunRef>(v.clone()).ok())
            .is_some_and(|r| self.ledger.get_hold(&fence_key(&r)).is_some())
    }
    pub fn pause_seq(&self) -> u64 {
        self.ledger.current_pause_seq()
    }

    pub fn inherited_owner(&self) -> Option<InheritedData> {
        serde_json::from_value(self.ledger.get_hold("inherited_hold")?.data?).ok()
    }
    pub fn stamp(&mut self) {
        let seq = self.ledger.current_pause_seq() + 1;
        self.ledger.add_hold(
            HoldKind::SessionHold,
            Some(&format!("session_hold:{seq}")),
            Some(json!({"localSeq":seq})),
        );
    }
    pub fn release_direct_stops(&mut self) -> Result<(), String> {
        let keys = self
            .ledger
            .holds()
            .iter()
            .filter(|h| h.kind == HoldKind::SessionHold)
            .map(|h| h.key.clone())
            .collect::<Vec<_>>();
        self.ledger.release(&keys, HoldReleaseCause::Input)
    }
    pub fn inherit(
        &mut self,
        parent_session_id: &str,
        parent_pause_seq: u64,
        run_ref: RunRef,
    ) -> Result<InheritResult, String> {
        let current = self.inherited_owner();
        if current
            .as_ref()
            .is_some_and(|owner| owner.parent_session_id != parent_session_id)
        {
            return Ok(InheritResult::WrongParent);
        }
        if let Some(owner) = current.as_ref()
            && parent_pause_seq <= owner.high_water
        {
            return Ok(InheritResult::Inherited {
                child_seq: self.ledger.current_pause_seq(),
            });
        }
        let high_water = parent_pause_seq;
        let raised = current.is_some();
        // A raised pause replaces the held record in place: the session never stops being held (senpi#3944).
        let data = Some(json!(InheritedData {
            parent_session_id: parent_session_id.into(),
            run_ref,
            high_water
        }));
        if raised {
            self.ledger
                .raise_hold(HoldKind::InheritedHold, Some("inherited_hold"), data);
        } else {
            self.ledger
                .add_hold(HoldKind::InheritedHold, Some("inherited_hold"), data);
        }
        Ok(InheritResult::Inherited {
            child_seq: self.ledger.current_pause_seq(),
        })
    }
    /// senpi#8949 (b832270fae): cancellation retires only the run's inherited hold; even direct
    /// Stops observed before it survive.
    pub fn cancel_inherited(
        &mut self,
        parent_session_id: &str,
        parent_pause_seq: u64,
        run_ref: &RunRef,
    ) -> Result<CancelInheritedResult, String> {
        let Some(owner) = self.inherited_owner() else {
            return Ok(CancelInheritedResult::NotHeld);
        };
        if owner.parent_session_id != parent_session_id {
            return Ok(CancelInheritedResult::WrongParent);
        }
        if owner.high_water != parent_pause_seq || owner.run_ref != *run_ref {
            return Ok(CancelInheritedResult::Stale);
        }
        self.ledger
            .release(&["inherited_hold".into()], HoldReleaseCause::RunCancelled)?;
        Ok(CancelInheritedResult::Released)
    }
    pub fn release_inherited(
        &mut self,
        parent_session_id: &str,
        parent_pause_seq: u64,
        child_seq_cutoff: u64,
    ) -> Result<ReleaseInheritedResult, String> {
        let Some(owner) = self.inherited_owner() else {
            return Ok(ReleaseInheritedResult::NotHeld);
        };
        if owner.parent_session_id != parent_session_id {
            return Ok(ReleaseInheritedResult::WrongParent);
        }
        if owner.high_water != parent_pause_seq {
            return Ok(ReleaseInheritedResult::Stale);
        }
        let direct: Vec<_> = self
            .ledger
            .holds()
            .into_iter()
            .filter(|h| h.kind == HoldKind::SessionHold)
            .collect();
        let mut keys = vec!["inherited_hold".into()];
        keys.extend(
            direct
                .iter()
                .filter(|h| {
                    h.data
                        .as_ref()
                        .and_then(|v| v.get("localSeq"))
                        .and_then(Value::as_u64)
                        .is_some_and(|seq| seq <= child_seq_cutoff)
                })
                .map(|h| h.key.clone()),
        );
        let other_hold_live = direct.len() > keys.len() - 1;
        self.ledger.release(&keys, HoldReleaseCause::RunResume)?;
        Ok(ReleaseInheritedResult::Released { other_hold_live })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    fn ledger() -> EngineTurnHold {
        EngineTurnHold::new(
            &[],
            false,
            Arc::new(|_, _| Ok(())),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
    }
    #[test]
    fn inherits_high_water_and_rejects_stale_or_wrong_parent() {
        let mut ledger = ledger();
        let mut holds = RunHolds::new(&mut ledger);
        let run = RunRef {
            kind: "task".into(),
            id: "run".into(),
        };
        assert!(matches!(
            holds.inherit("parent", 4, run.clone()),
            Ok(InheritResult::Inherited { .. })
        ));
        holds.inherit("parent", 2, run.clone()).expect("inherit");
        assert_eq!(holds.inherited_owner().expect("owner").high_water, 4);
        assert_eq!(
            holds.inherit("other", 8, run),
            Ok(InheritResult::WrongParent)
        );
        assert_eq!(
            holds.release_inherited("parent", 2, u64::MAX),
            Ok(ReleaseInheritedResult::Stale)
        );
        holds.stamp();
        let cutoff = holds.ledger.current_pause_seq();
        holds.stamp();
        assert_eq!(
            holds.release_inherited("parent", 4, cutoff),
            Ok(ReleaseInheritedResult::Released {
                other_hold_live: true
            })
        );
        assert_eq!(holds.ledger.holds().len(), 1);
    }
    #[test]
    fn fences_only_matching_run_wakes() {
        let mut ledger = ledger();
        let mut holds = RunHolds::new(&mut ledger);
        let run = RunRef {
            kind: "dag".into(),
            id: "r".into(),
        };
        holds.fence(&run);
        assert!(holds.holds_wake(&json!({"runRef":run})));
        assert!(!holds.holds_wake(&json!({"runRef":{"kind":"dag","id":"other"}})));
        holds
            .release_fences(HoldReleaseCause::RunResume, None)
            .expect("release");
        assert!(!holds.holds_wake(&json!({"runRef":run})));
    }

    /// senpi test/suite/regressions/3944-run-hold-followups.test.ts item 3: a parent's newer pause raises the inherited
    /// hold in place, with no `session_resumed`/`session_paused` pair, and a reopen replays the raised high-water mark.
    #[test]
    fn a_newer_parent_pause_raises_the_inherited_hold_in_place() {
        let events: Arc<std::sync::Mutex<Vec<crate::engine_turn_hold::SessionHoldEvent>>> =
            Arc::default();
        let sink = Arc::clone(&events);
        let log: Arc<std::sync::Mutex<Vec<(String, Value)>>> = Arc::default();
        let appends = Arc::clone(&log);
        let mut ledger = EngineTurnHold::new(
            &[],
            false,
            Arc::new(move |kind, data| {
                if let Ok(mut log) = appends.lock() {
                    log.push((kind.to_owned(), data));
                }
                Ok(())
            }),
            Arc::new(|_| {}),
            Arc::new(move |event| {
                if let Ok(mut events) = sink.lock() {
                    events.push(event);
                }
            }),
        );
        let run = RunRef {
            kind: "dag".into(),
            id: "r1".into(),
        };
        RunHolds::new(&mut ledger)
            .inherit("parent", 1, run.clone())
            .expect("inherit");
        let before = events.lock().map(|e| e.len()).unwrap_or_default();

        let raised = RunHolds::new(&mut ledger)
            .inherit("parent", 2, run.clone())
            .expect("raise");

        assert_eq!(events.lock().map(|e| e.len()).unwrap_or_default(), before);
        assert!(ledger.is_held());
        let seq = ledger.current_pause_seq();
        assert_eq!(raised, InheritResult::Inherited { child_seq: seq });
        assert_eq!(
            RunHolds::new(&mut ledger).inherited_owner(),
            Some(InheritedData {
                parent_session_id: "parent".into(),
                run_ref: run.clone(),
                high_water: 2,
            })
        );
        let entries: Vec<Value> = log
            .lock()
            .map(|log| {
                log.iter()
                    .map(|(kind, data)| json!({"type": "custom", "customType": kind, "data": data}))
                    .collect()
            })
            .unwrap_or_default();
        let mut reopened = EngineTurnHold::new(
            &entries,
            false,
            Arc::new(|_, _| Ok(())),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        );
        assert_eq!(
            RunHolds::new(&mut reopened).inherited_owner(),
            Some(InheritedData {
                parent_session_id: "parent".into(),
                run_ref: run,
                high_water: 2,
            })
        );
        assert_eq!(
            RunHolds::new(&mut reopened).release_inherited("parent", 1, 9),
            Ok(ReleaseInheritedResult::Stale)
        );
    }

    #[test]
    fn cancel_inherited_retires_only_matching_run_and_keeps_direct_stops() {
        let mut ledger = ledger();
        let mut holds = RunHolds::new(&mut ledger);
        let run = RunRef {
            kind: "task".into(),
            id: "child".into(),
        };
        assert!(matches!(
            holds.inherit("parent", 2, run.clone()),
            Ok(InheritResult::Inherited { .. })
        ));
        holds.stamp();
        // A stale pause_for_run cannot retarget the latest inherited hold's run_ref.
        assert!(matches!(
            holds.inherit(
                "parent",
                1,
                RunRef {
                    kind: "task".into(),
                    id: "old".into(),
                }
            ),
            Ok(InheritResult::Inherited { .. })
        ));
        assert_eq!(
            holds.cancel_inherited("foreign", 2, &run),
            Ok(CancelInheritedResult::WrongParent)
        );
        assert_eq!(
            holds.cancel_inherited("parent", 1, &run),
            Ok(CancelInheritedResult::Stale)
        );
        assert_eq!(
            holds.cancel_inherited(
                "parent",
                2,
                &RunRef {
                    kind: "dag".into(),
                    id: "child".into(),
                }
            ),
            Ok(CancelInheritedResult::Stale)
        );
        assert_eq!(
            holds.cancel_inherited(
                "parent",
                2,
                &RunRef {
                    kind: "task".into(),
                    id: "other".into(),
                }
            ),
            Ok(CancelInheritedResult::Stale)
        );
        assert_eq!(
            holds.cancel_inherited("parent", 2, &run),
            Ok(CancelInheritedResult::Released)
        );
        assert_eq!(
            holds.cancel_inherited("parent", 2, &run),
            Ok(CancelInheritedResult::NotHeld)
        );
        let remaining: Vec<HoldKind> = ledger.holds().into_iter().map(|h| h.kind).collect();
        assert_eq!(remaining, vec![HoldKind::SessionHold]);
    }
}
