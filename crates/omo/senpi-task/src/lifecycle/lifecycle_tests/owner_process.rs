//! `lifecycle/owner-process.test.ts` and the reused-pid cases of the reclaim sweeps (#12077).

use std::collections::BTreeMap;
use std::sync::Arc;

use pretty_assertions::assert_eq;

use super::{FakeRegistry, FakeSignaller, Seed, default_settings, seed_record, temp_store};
use crate::lifecycle::owner_process::{
    OwnerProcessView, claimed_start_differs, record_owner_alive, with_host_claim,
};
use crate::lifecycle::{LifecycleDeps, create_task_lifecycle};
use crate::state::{HostClaim, ResidencyState, TaskRecord, TaskStatus};

const OWNER_PID: i64 = 424_242;
const CLAIMED_START: &str = "linux:100";

/// A process table: which start identity the process now under each pid has.
struct Starts(BTreeMap<i64, &'static str>);

impl OwnerProcessView for Starts {
    fn start_differs(&self, pid: i64, claimed_start: &str) -> bool {
        self.0
            .get(&pid)
            .is_some_and(|actual| crate::lifecycle::owner_process::conflicts(claimed_start, actual))
    }
}

fn record_claimed_by(pid: i64, claim: Option<HostClaim>) -> TaskRecord {
    let temp = temp_store();
    let mut record = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000b001",
            status: Some(TaskStatus::Running),
            host_pid: Some(pid),
            ..Default::default()
        },
    );
    record.host_claim = claim;
    record
}

fn claim(pid: i64, start: Option<&str>) -> Option<HostClaim> {
    Some(HostClaim {
        pid,
        at: "2026-12-01T00:00:00.000Z".to_string(),
        start: start.map(str::to_string),
    })
}

fn alive(pids: &'static [i64]) -> impl Fn(i64) -> bool {
    move |pid| pids.contains(&pid)
}

#[test]
fn a_dead_pid_is_never_the_owner_and_a_live_unstamped_one_always_is() {
    let view = Starts(BTreeMap::from([(OWNER_PID, "linux:999")]));
    let unstamped = record_claimed_by(OWNER_PID, None);

    assert!(!record_owner_alive(&alive(&[]), &view, &unstamped));
    assert!(record_owner_alive(&alive(&[OWNER_PID]), &view, &unstamped));
    let hostless = TaskRecord {
        host_pid: None,
        ..unstamped
    };
    assert!(!record_owner_alive(&alive(&[OWNER_PID]), &view, &hostless));
}

#[test]
fn a_stamped_owner_whose_pid_now_holds_another_start_is_not_the_owner() {
    let reused = Starts(BTreeMap::from([(OWNER_PID, "linux:999")]));
    let same = Starts(BTreeMap::from([(OWNER_PID, CLAIMED_START)]));
    let stamped = record_claimed_by(OWNER_PID, claim(OWNER_PID, Some(CLAIMED_START)));

    assert!(!record_owner_alive(&alive(&[OWNER_PID]), &reused, &stamped));
    assert!(record_owner_alive(&alive(&[OWNER_PID]), &same, &stamped));
    assert!(claimed_start_differs(&reused, &stamped));
}

#[test]
fn a_stamp_that_cannot_be_contradicted_leaves_a_live_pid_the_owner() {
    let reused = Starts(BTreeMap::from([(OWNER_PID, "linux:999")]));
    let without_start = record_claimed_by(OWNER_PID, claim(OWNER_PID, None));
    let other_pid = record_claimed_by(OWNER_PID, claim(OWNER_PID + 1, Some(CLAIMED_START)));
    let unreadable = Starts(BTreeMap::new());
    let stamped = record_claimed_by(OWNER_PID, claim(OWNER_PID, Some(CLAIMED_START)));

    assert!(record_owner_alive(
        &alive(&[OWNER_PID]),
        &reused,
        &without_start
    ));
    assert!(record_owner_alive(
        &alive(&[OWNER_PID]),
        &reused,
        &other_pid
    ));
    assert!(record_owner_alive(
        &alive(&[OWNER_PID]),
        &unreadable,
        &stamped
    ));
}

#[test]
fn a_record_this_process_writes_is_stamped_once_and_a_released_one_drops_its_claim() {
    let own = i64::from(std::process::id());
    let owned = record_claimed_by(own, None);

    let stamped = with_host_claim(&owned, || "2099-01-01T00:00:00.000Z".to_string())
        .expect("a record naming this process is stamped");
    let claim = stamped.host_claim.clone().expect("the stamp");
    assert_eq!(claim.pid, own);
    assert_eq!(claim.at, "2099-01-01T00:00:00.000Z");
    // The stamp is this process's own, so writing the record again changes nothing... once its time
    // is not earlier than this process's own first stamp.
    assert_eq!(
        with_host_claim(&stamped, || "2099-01-02T00:00:00.000Z".to_string()),
        None
    );

    let stale = TaskRecord {
        host_claim: Some(HostClaim {
            at: "2000-01-01T00:00:00.000Z".to_string(),
            ..claim
        }),
        ..stamped.clone()
    };
    let restamped = with_host_claim(&stale, || "2099-01-03T00:00:00.000Z".to_string())
        .expect("a stamp from before this process began is an earlier holder's");
    assert_eq!(
        restamped.host_claim.map(|claim| claim.at),
        Some("2099-01-03T00:00:00.000Z".to_string())
    );

    let released = TaskRecord {
        host_pid: None,
        ..stamped
    };
    let unowned = with_host_claim(&released, || {
        unreachable!("no stamp for a record naming no host")
    })
    .expect("the claim is dropped with the host");
    assert_eq!(unowned.host_claim, None);
}

#[test]
fn a_foreign_owners_stamp_is_kept_as_it_is() {
    let foreign = record_claimed_by(OWNER_PID, claim(OWNER_PID, Some(CLAIMED_START)));

    assert_eq!(
        with_host_claim(&foreign, || "2099-01-01T00:00:00.000Z".to_string()),
        None
    );
}

#[test]
fn a_stored_record_keeps_its_stamp_and_a_malformed_stamp_loses_only_the_evidence() {
    let temp = temp_store();
    let own = i64::from(std::process::id());
    let mut record = seed_record(
        &temp.store,
        Seed {
            task_id: "st_0000b002",
            status: Some(TaskStatus::Running),
            host_pid: Some(own),
            ..Default::default()
        },
    );
    record.host_claim = None;
    // `save` creates the file (seed_record already wrote it); a rewrite goes through `mutate`, the
    // same path every record write takes.
    temp.store
        .mutate(&record.task_id, |fresh: &TaskRecord| TaskRecord {
            host_claim: None,
            ..fresh.clone()
        })
        .expect("rewrite without the stamp");

    let loaded = temp
        .store
        .load("st_0000b002")
        .expect("load")
        .expect("record");
    assert_eq!(loaded.host_claim.as_ref().map(|claim| claim.pid), Some(own));

    let path = temp
        .store
        .state_dir()
        .join("tasks")
        .join("st_0000b002.json");
    let mut stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
    stored["host_claim"] = serde_json::json!({"pid": "not-a-number", "at": "yesterday"});
    std::fs::write(&path, stored.to_string()).expect("write");
    let reread = temp
        .store
        .load("st_0000b002")
        .expect("load")
        .expect("a malformed stamp never loses the record");
    assert_eq!(reread.host_claim, None);
    assert_eq!(reread.task_id, "st_0000b002");
}

/// #12077: a record whose claimant's pid was reused by an unrelated program is an orphan the sweeps
/// reclaim; the same record under its real claimant is not.
#[test]
fn a_record_whose_claimant_pid_was_reused_reads_as_an_orphan() {
    for (starts, orphan) in [
        (Starts(BTreeMap::from([(OWNER_PID, "linux:999")])), true),
        (Starts(BTreeMap::from([(OWNER_PID, CLAIMED_START)])), false),
    ] {
        let temp = temp_store();
        let registry = Arc::new(FakeRegistry::default());
        let mut deps = LifecycleDeps::new(temp.store.clone(), registry, default_settings());
        deps.signaller = Some(FakeSignaller::alive([OWNER_PID]));
        deps.owner_processes = Some(Arc::new(starts));
        let lifecycle = create_task_lifecycle(deps);
        let mut record = seed_record(
            &temp.store,
            Seed {
                task_id: "st_0000b003",
                status: Some(TaskStatus::Running),
                residency_state: Some(ResidencyState::Resident),
                host_pid: Some(OWNER_PID),
                ..Default::default()
            },
        );
        record.host_claim = claim(OWNER_PID, Some(CLAIMED_START));

        assert_eq!(
            crate::lifecycle::reconcile_reclamation::is_orphan(lifecycle.context(), &record),
            orphan
        );
    }
}
