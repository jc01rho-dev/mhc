//! `lifecycle/isolation-reconcile.test.ts`: what a start does with the clone of a child nobody settled (omo#17820).

use std::path::{Path, PathBuf};

use isolation_core::{
    BackendKind, HostOwner, IsolationOwner, OwnerChild, OwnerProbe, OwnerStatus,
    write_owner_marker_default,
};

use super::*;
use crate::isolation::{IsolationRuntimeOptions, create_isolation_runtime};
use crate::lifecycle::context::{LifecycleContext, resolve_context};
use crate::lifecycle::host_session::{HostSessionLiveness, HostSessionProbe};
use crate::lifecycle::reconcile::reclaim_isolations;
use crate::state::{
    HostSessionIdentity, IsolationMergeMode, IsolationMergeResult, IsolationRecord, RunnerKind,
    TaskIsolationSpec,
};

const TASK: &str = "st_00000031";
const NOW: i64 = 100_000_000;
const TTL: i64 = 10_000;

/// Every process that made a clone is gone; only a daemon may still run its child.
struct DeadProcesses;

impl OwnerProbe for DeadProcesses {
    fn pid_alive(&self, _pid: u32, _start_identity: Option<&str>) -> OwnerStatus {
        OwnerStatus::Dead
    }
}

struct Daemon(Mutex<HostSessionLiveness>);

impl Daemon {
    fn answers(&self, liveness: HostSessionLiveness) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = liveness;
    }
}

impl HostSessionProbe for Daemon {
    fn daemon_alive(&self, _host_session: &HostSessionIdentity) -> bool {
        true
    }
    fn session_live(&self, host_session: &HostSessionIdentity) -> bool {
        self.session_liveness(host_session) == HostSessionLiveness::Live
    }
    fn session_liveness(&self, _host_session: &HostSessionIdentity) -> HostSessionLiveness {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn refresh(&self, _socket: Option<&str>) {}
}

fn clone_for(root: &Path, segment: &str, id: &str, session_path: &str) -> PathBuf {
    let base = root.join(".omo").join("wt").join(segment);
    std::fs::create_dir_all(base.join("m")).expect("clone");
    let owner = IsolationOwner {
        host: HostOwner { pid: 1 },
        child: Some(OwnerChild::HostSession {
            socket: "daemon.sock".to_owned(),
            session_path: session_path.to_owned(),
        }),
    };
    write_owner_marker_default(&base, id, &owner).expect("owner marker");
    std::fs::write(
        base.join(".omo-isolation-backend.json"),
        "{\"backend\":\"rcopy\"}",
    )
    .expect("backend marker");
    base
}

fn merge_result(context: &LifecycleContext) -> Option<IsolationMergeResult> {
    let record = context.store.load(TASK).expect("load").expect("record");
    record.isolation.expect("isolated").merge_result
}

#[test]
fn a_clone_is_captured_once_its_child_ended_and_its_record_stays_while_it_is_the_only_copy() {
    let temp = temp_store();
    let home = tempfile::tempdir().expect("home");
    let base = clone_for(home.path(), "t0000000031", TASK, "child.jsonl");
    let other_project = clone_for(home.path(), "t0000000032", "st_00000032", "other.jsonl");
    seed_record(
        &temp.store,
        Seed {
            task_id: TASK,
            status: Some(TaskStatus::Completed),
            updated_at: Some(crate::shared::iso_from_ms(NOW - TTL - 1)),
            runner_kind: Some(RunnerKind::HostSession),
            host_session: Some(HostSessionIdentity {
                socket: "daemon.sock".to_owned(),
                routing_id: "routing".to_owned(),
                session_path: "child.jsonl".to_owned(),
                instance_id: "instance".to_owned(),
                daemon_pid: None,
                effect_seq: None,
                adopted_entry_id: None,
            }),
            ..Seed::default()
        },
    );
    let spec = TaskIsolationSpec {
        backend: BackendKind::Rcopy,
        fell_back: None,
        merged_dir: base.join("m").to_string_lossy().into_owned(),
        base_dir: base.to_string_lossy().into_owned(),
        mode: IsolationMergeMode::Patch,
        apply: true,
    };
    temp.store
        .mutate(TASK, |record| TaskRecord {
            isolation: Some(IsolationRecord::new(spec.clone())),
            ..record.clone()
        })
        .expect("isolated record");
    let daemon = Arc::new(Daemon(Mutex::new(HostSessionLiveness::Live)));
    let deps = || {
        let mut deps = LifecycleDeps::new(
            temp.store.clone(),
            Arc::new(FakeRegistry::default()),
            settings(json!({ "ttl_ms": TTL })),
        );
        deps.now = Some(Arc::new(|| NOW));
        deps.isolation_probe = Some(Arc::new(DeadProcesses));
        deps.host_session_probe = Some(daemon.clone());
        deps.isolation = Some(create_isolation_runtime(&IsolationRuntimeOptions {
            home_dir: Some(home.path().to_path_buf()),
        }));
        deps
    };
    let context = resolve_context(deps());

    // The child may still write: what is captured now would not be all of its work.
    for liveness in [HostSessionLiveness::Live, HostSessionLiveness::Unknown] {
        daemon.answers(liveness);
        reclaim_isolations(&context);
        assert_eq!(merge_result(&context), None, "{liveness:?}");
        assert!(base.exists());
    }

    // It ended, but its baseline is gone: nothing can be captured, so the clone is put aside.
    daemon.answers(HostSessionLiveness::Gone);
    reclaim_isolations(&context);
    let settled = merge_result(&context).expect("settled");
    let kept = PathBuf::from(settled.retained_dir.expect("where the checkout is kept"));
    assert!(!base.exists());
    assert!(kept.is_dir());
    assert!(other_project.exists(), "no record here speaks for it");

    let expire = || {
        create_task_lifecycle(deps())
            .cleanup_expired_records()
            .expect("cleanup")
    };
    assert_eq!(expire().retained, [TASK]);
    std::fs::remove_dir_all(kept.parent().expect("clone root")).expect("removed by hand");
    assert_eq!(expire().deleted, [TASK]);
}
