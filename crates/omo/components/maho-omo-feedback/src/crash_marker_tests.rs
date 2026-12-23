use super::*;

use std::sync::Barrier;
use std::time::{Duration, SystemTime};

const MARKER: &str = r#"{"pid":4242,"startedAt":"2026-10-20T01:00:00.000Z"}"#;

fn running_dir(state: &Path) -> PathBuf {
    state.join("feedback").join("running")
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("utf8")
        })
        .collect();
    names.sort();
    names
}

fn marker(state: &Path, pid: u32, is_alive: PidProbe) -> CrashMarker {
    let state = state.to_path_buf();
    create_crash_marker(
        Arc::new(move || state.clone()),
        CrashMarkerIo {
            pid,
            is_alive,
            now: Arc::new(Utc::now),
        },
    )
}

// Upstream runs two child processes held at a stdin barrier after listing; here two threads hold at a
// shared barrier inside the liveness probe, which runs after the listing, so both hold the same listing.
#[test]
fn two_launches_that_listed_the_same_stale_marker_report_the_exit_exactly_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let running = running_dir(dir.path());
    std::fs::create_dir_all(&running).expect("running");
    std::fs::write(running.join("4242.json"), MARKER).expect("marker");

    let barrier = Arc::new(Barrier::new(2));
    let launches: Vec<_> = [5001, 5002]
        .into_iter()
        .map(|pid| {
            let barrier = Arc::clone(&barrier);
            let marker = marker(
                dir.path(),
                pid,
                Arc::new(move |_: u32| {
                    barrier.wait();
                    false
                }),
            );
            std::thread::spawn(move || marker.take_abnormal_exits().expect("take"))
        })
        .collect();
    let exits: Vec<AbnormalExit> = launches
        .into_iter()
        .flat_map(|launch| launch.join().expect("launch"))
        .collect();

    assert_eq!(
        exits,
        [AbnormalExit {
            started_at: "2026-10-20T01:00:00.000Z".into()
        }]
    );
    assert_eq!(names(&running), Vec::<String>::new());
}

#[test]
fn a_claim_whose_claimant_died_blocks_later_reports_and_a_day_later_the_marker_is_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let running = running_dir(dir.path());
    std::fs::create_dir_all(&running).expect("running");
    std::fs::write(running.join("4242.json"), MARKER).expect("marker");
    let launch = |pid: u32| {
        marker(dir.path(), pid, Arc::new(|_: u32| false))
            .take_abnormal_exits()
            .expect("take")
    };
    assert_eq!(
        launch(5001),
        [AbnormalExit {
            started_at: "2026-10-20T01:00:00.000Z".into()
        }]
    );
    // The claimant died between its claim and the marker's removal: the same marker is back.
    std::fs::write(running.join("4242.json"), MARKER).expect("marker");

    assert_eq!(launch(5002), Vec::<AbnormalExit>::new());
    assert_eq!(names(&running), ["4242.json"]);

    let claims = dir.path().join("feedback").join("claims");
    let two_days_ago = SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60);
    for claim in names(&claims) {
        std::fs::File::options()
            .write(true)
            .open(claims.join(claim))
            .expect("claim")
            .set_modified(two_days_ago)
            .expect("mtime");
    }
    assert_eq!(launch(5003), Vec::<AbnormalExit>::new());
    assert_eq!(names(&running), Vec::<String>::new());
}

#[test]
fn a_clean_stop_removes_only_this_process_marker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let own = marker(dir.path(), 7000, Arc::new(|_: u32| true));
    own.mark_running().expect("running");
    let running = running_dir(dir.path());
    assert_eq!(names(&running), ["7000.json"]);
    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(running.join("7000.json")).expect("read"))
            .expect("json");
    assert_eq!(recorded["pid"], 7000);
    own.mark_stopped().expect("stopped");
    assert_eq!(names(&running), Vec::<String>::new());
}
