use std::sync::Arc;

use isolation_core::test_support::{TestBackend, backend, fixture};
use isolation_core::{
    BackendRef, OwnerProbe, OwnerStatus, RETAINED_FILE, SweepOptions, hostname,
    mark_isolation_saved, reclaim_isolation, sweep_stale_isolations,
};

struct DeadUnless {
    alive_pid: u32,
    unknown_pid: u32,
}

impl OwnerProbe for DeadUnless {
    fn pid_alive(&self, pid: u32, _start_identity: Option<&str>) -> OwnerStatus {
        if pid == self.alive_pid {
            OwnerStatus::Alive
        } else if pid == self.unknown_pid {
            OwnerStatus::Unknown
        } else {
            OwnerStatus::Dead
        }
    }
}

fn write_marker(base: &std::path::Path, kind: &str, pid: u32, host: &str) {
    std::fs::create_dir_all(base.join("m")).expect("merged dir");
    std::fs::write(
        base.join(".omo-isolation-owner.json"),
        format!(
            "{{\"id\":\"{kind}\",\"hostname\":\"{host}\",\"created_at\":0,\"host\":{{\"pid\":{pid},\"start_identity\":null}}}}"
        ),
    )
    .expect("owner marker");
    std::fs::write(
        base.join(".omo-isolation-backend.json"),
        "{\"backend\":\"rcopy\"}",
    )
    .expect("backend marker");
}

#[test]
#[cfg(unix)]
fn sweep_stops_dead_backends_and_retains_live_foreign_unknown_retained_and_skips_symlinks() {
    let f = fixture();
    let sweep_root = f.root.join("wt");
    std::fs::create_dir_all(&sweep_root).expect("sweep root");
    for (index, kind) in ["dead", "live", "foreign", "unknown", "retained", "unsaved"]
        .iter()
        .enumerate()
    {
        let suffix = if *kind == "retained" {
            ".retained-1-x"
        } else {
            ""
        };
        let name = format!("t{index:010}{suffix}");
        let base = sweep_root.join(name);
        let host = if *kind == "foreign" {
            "foreign.example".to_string()
        } else {
            hostname()
        };
        write_marker(&base, kind, (index + 1) as u32, &host);
        if *kind != "unsaved" {
            mark_isolation_saved(&base).expect("saved mark");
        }
    }
    std::os::unix::fs::symlink(&f.repo_root, sweep_root.join("t9999999999")).expect("symlink");
    let stopped: Arc<std::sync::Mutex<Vec<std::path::PathBuf>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let stop_sink = Arc::clone(&stopped);
    let sweeper: BackendRef = Arc::new(TestBackend {
        stop_fn: Arc::new(move |merged| {
            std::fs::metadata(merged)?;
            stop_sink
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(merged.to_path_buf());
            Ok(())
        }),
        ..TestBackend::new()
    });
    let result = sweep_stale_isolations(
        std::slice::from_ref(&sweep_root),
        &SweepOptions {
            backends: vec![sweeper],
            probe: Some(Arc::new(DeadUnless {
                alive_pid: 2,
                unknown_pid: 4,
            })),
            ..SweepOptions::default()
        },
    )
    .expect("sweep");
    assert_eq!(result.reclaimed, vec![sweep_root.join("t0000000000")]);
    assert_eq!(
        *stopped.lock().unwrap_or_else(|poison| poison.into_inner()),
        vec![sweep_root.join("t0000000000").join("m")]
    );
    assert_eq!(result.kept.len(), 5);
    assert!(result.kept.contains(&sweep_root.join("t0000000005")));
    assert_eq!(result.skipped.len(), 1);
    assert_eq!(result.skipped[0].path, sweep_root.join("t9999999999"));
    assert_eq!(result.skipped[0].reason, "not a directory");
    std::fs::metadata(&f.repo_root).expect("source repo preserved");
}

#[test]
fn sweep_keeps_dead_trees_when_backend_teardown_fails() {
    let f = fixture();
    let base = f.root.join("t0123456789");
    write_marker(&base, "dead", 1, &hostname());
    mark_isolation_saved(&base).expect("saved mark");
    let sweeper: BackendRef = Arc::new(TestBackend {
        stop_fn: Arc::new(|_merged| Err(isolation_core::IsolationError::other("unmount denied"))),
        ..TestBackend::new()
    });
    let result = sweep_stale_isolations(
        std::slice::from_ref(&f.root),
        &SweepOptions {
            backends: vec![sweeper],
            probe: Some(Arc::new(DeadUnless {
                alive_pid: 0,
                unknown_pid: 0,
            })),
            ..SweepOptions::default()
        },
    )
    .expect("sweep");
    assert!(result.reclaimed.is_empty());
    assert!(
        result
            .skipped
            .iter()
            .any(|entry| entry.path == base && entry.reason.contains("unmount denied"))
    );
    std::fs::metadata(&base).expect("tree preserved");
}

#[test]
fn sweep_reports_nothing_for_a_root_that_does_not_exist() {
    let f = fixture();
    let result = sweep_stale_isolations(
        &[f.root.join("absent")],
        &SweepOptions {
            backends: Vec::new(),
            probe: Some(Arc::new(DeadUnless {
                alive_pid: 0,
                unknown_pid: 0,
            })),
            ..SweepOptions::default()
        },
    )
    .expect("sweep");
    assert!(result.reclaimed.is_empty());
    assert!(result.kept.is_empty());
    assert!(result.skipped.is_empty());
    let _ = backend();
}

/// omo#17820: the clone root is shared, so a dead owner alone never condemns a clone another project may still need.
#[test]
fn sweep_takes_a_callers_record_as_proof_and_keeps_a_clone_marked_retained() {
    let f = fixture();
    let recorded = f.root.join("t0000000001");
    let retained = f.root.join("t0000000002");
    for base in [&recorded, &retained] {
        write_marker(base, "dead", 1, &hostname());
    }
    std::fs::write(retained.join(RETAINED_FILE), "{}").expect("retained mark");
    let reused = f.root.join("t0000000003");
    write_marker(&reused, "another-task", 1, &hostname());
    let result = sweep_stale_isolations(
        std::slice::from_ref(&f.root),
        &SweepOptions {
            backends: vec![Arc::new(TestBackend::new())],
            probe: Some(Arc::new(DeadUnless {
                alive_pid: 0,
                unknown_pid: 0,
            })),
            saved: [&recorded, &retained, &reused]
                .map(|base| (base.clone(), "dead".to_owned()))
                .into(),
            ..SweepOptions::default()
        },
    )
    .expect("sweep");
    assert_eq!(result.reclaimed, [recorded]);
    assert_eq!(result.kept.len(), 2);
    assert!(result.kept.contains(&retained) && result.kept.contains(&reused));
}

#[test]
fn reclaim_removes_only_the_clone_stamped_for_the_task() {
    let f = fixture();
    let backends: Vec<BackendRef> = vec![Arc::new(TestBackend::new())];
    let base = f.root.join("t0123456789");
    write_marker(&base, "st_1", 1, &hostname());
    reclaim_isolation(&base, "st_2", &backends).expect("another task's clone");
    assert!(base.exists());
    std::fs::write(base.join(RETAINED_FILE), "{}").expect("retained mark");
    reclaim_isolation(&base, "st_1", &backends).expect("a retained clone");
    assert!(base.exists());
    std::fs::remove_file(base.join(RETAINED_FILE)).expect("unmark");
    reclaim_isolation(&base, "st_1", &backends).expect("reclaim");
    assert!(!base.exists());
    reclaim_isolation(&base, "st_1", &backends).expect("a clone that is gone");
}
