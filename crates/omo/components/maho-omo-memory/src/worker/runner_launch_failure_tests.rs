//! Port of `components/memory/worker/runner-launch-failure.test.ts` (omo #16886): a launch that fails
//! before its supervisor is dispatched releases the reservation it held, and only that one.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use memory_core::identity::layout::build_identity_paths;
use memory_core::identity::resolve::MemoryIdentity;
use memory_core::journal::cursor::ReflectionTranscriptState;
use memory_core::journal::store::{TranscriptJournal, TranscriptJournalOptions};
use memory_core::reflection::{
    CompleteOptions, ReflectionOutcome, ReflectionRequest, ReflectionReservationStore,
    ReflectionReservationStoreOptions, ReflectionTrigger, ReservationError, ReservedRun,
    TriggerConfig,
};
use tempfile::TempDir;

use super::model_preflight::{Launcher, ModelPreflight};
use super::resolve_model::ReflectionModelResolution;
use super::runner::{
    NativeReflectionCallbacks, NativeReflectionExecutionOptions, ReflectionRunnerInput,
    SenpiSubprocessRunner,
};
use super::spawn_supervisor::ReflectionChildOptions;

/// The launch-time error: the memory settings block cannot be read, long before any dispatch.
const LAUNCH_ERROR: &str = "memory reflection settings must be an object";

struct Harness {
    root: TempDir,
    identity: MemoryIdentity,
    store: ReflectionReservationStore,
    run: ReservedRun,
}

impl Harness {
    fn journal_state(&self) -> ReflectionTranscriptState {
        journal(self.root.path(), "conversation-a")
            .get_state()
            .expect("journal state")
    }

    fn reserve_again(&self) -> ReservedRun {
        let next = self.store.try_reserve(request(), None).expect("reserve");
        assert_eq!(next.status, "active");
        next.run
    }
}

fn journal(root: &std::path::Path, conversation: &str) -> TranscriptJournal {
    let dir = root.join("journals").join(conversation);
    std::fs::create_dir_all(&dir).expect("journal dir");
    TranscriptJournal::new(TranscriptJournalOptions::new(dir))
}

fn request() -> ReflectionRequest {
    ReflectionRequest {
        trigger: ReflectionTrigger::Manual,
        origin: None,
        conversation_ids: vec!["conversation-a".into()],
        snapshots: vec![],
        focus: None,
        recent_n: None,
        target_doc: None,
    }
}

/// `retiredExtension()`: a reserved run whose launch fails before dispatch.
fn retired_extension() -> Harness {
    let root = tempfile::tempdir().expect("temp dir");
    let paths = build_identity_paths(&root.path().join("memory"), "agent");
    std::fs::create_dir_all(&paths.reflection).expect("reflection dir");
    std::fs::create_dir_all(&paths.locks).expect("locks dir");
    let identity = MemoryIdentity {
        id: "agent".into(),
        safe_slug: "agent".into(),
        paths,
    };
    let journals = root.path().to_path_buf();
    let next_run = Arc::new(AtomicUsize::new(1));
    let store = ReflectionReservationStore::new(ReflectionReservationStoreOptions {
        identity: identity.clone(),
        config: TriggerConfig {
            step_count: Some(1),
            on_compaction: Some(true),
            snapshot_max_bytes: None,
        },
        get_journal: Arc::new(
            move |conversation: &str| -> Result<TranscriptJournal, ReservationError> {
                Ok(journal(&journals, conversation))
            },
        ),
        create_run_id: Some(Arc::new(move || {
            format!("reflection-run-{}", next_run.fetch_add(1, Ordering::SeqCst))
        })),
        now_iso: None,
        launcher_identity: None,
    });
    let reserved = store.try_reserve(request(), None).expect("reserve");
    assert_eq!(reserved.status, "active");
    Harness {
        root,
        identity,
        store,
        run: reserved.run,
    }
}

/// Runs the launch; returns its error and how many times it reached the launch entry (the step
/// right before spawning the supervisor).
async fn launch(harness: &Harness, run: &ReservedRun) -> (String, usize) {
    let resolution = ReflectionModelResolution::Resolved {
        category: "quick".into(),
        model: "p/m".into(),
        thinking: None,
        source: None,
        fallbacks: vec![],
    };
    let config = serde_json::json!({"memory": {}});
    let env = Default::default();
    let launcher = Launcher {
        command: "missing-must-not-run".into(),
        prefix_args: vec![],
    };
    let spawn_calls = Cell::new(0);
    let append_launched = || -> Result<(), String> {
        spawn_calls.set(spawn_calls.get() + 1);
        Ok(())
    };
    let result = SenpiSubprocessRunner::default()
        .launch_native(
            ReflectionRunnerInput {
                run,
                identity: &harness.identity,
                config: &config,
                resolution: &resolution,
                reservation: &harness.store,
                started_at: "1970-01-01T00:00:00.000Z",
                now_ms: &|| 0,
            },
            &mut ModelPreflight::default(),
            NativeReflectionExecutionOptions {
                env: &env,
                sources: &[],
                launcher: &launcher,
                catalog: None,
                parent_session_file: None,
                parent_cwd: None,
                route: None,
                sandbox: None,
                deadline_ms: None,
                memory_root: None,
                child: ReflectionChildOptions {
                    termination_grace_ms: 5000.0,
                    max_output_bytes: 1024,
                    supervisor_command: std::path::Path::new("missing-supervisor"),
                    supervisor_args: &[],
                    launched_at: 0,
                },
                callbacks: NativeReflectionCallbacks {
                    ensure_renderer: &|| {},
                    health_alert: &|_| {},
                    append_launched: &append_launched,
                    warn: &|message| panic!("unexpected warning: {message}"),
                },
            },
            None,
            |_| panic!("no terminal gate before dispatch"),
        )
        .await;
    let error = result.err().expect("the launch fails before dispatch");
    (error, spawn_calls.get())
}

#[tokio::test]
async fn a_launch_time_extension_error_releases_the_slot_immediately_without_consuming_journal_progress()
 {
    let harness = retired_extension();
    let before = harness.journal_state();

    let (error, spawn_calls) = launch(&harness, &harness.run).await;

    assert_eq!(error, LAUNCH_ERROR);
    assert_eq!(spawn_calls, 0);
    assert_eq!(harness.journal_state(), before);
    assert_ne!(harness.reserve_again().run_id, harness.run.run_id);
}

#[tokio::test]
async fn failed_launch_leaves_pending_work_for_a_healthy_launcher() {
    let harness = retired_extension();
    let queued = harness.store.try_reserve(request(), None).expect("queue");
    assert_eq!(queued.status, "pending");
    let path = harness.identity.paths.reflection.join("pending.json");
    let before = std::fs::read(&path).expect("pending.json");

    let (error, _) = launch(&harness, &harness.run).await;

    assert_eq!(error, LAUNCH_ERROR);
    assert!(harness.store.read_state().expect("state").active.is_none());
    assert_eq!(std::fs::read(&path).expect("pending.json"), before);
}

#[tokio::test]
async fn a_late_launch_failure_cannot_release_the_next_reservation() {
    let harness = retired_extension();
    harness
        .store
        .complete_with_options(
            &harness.run.run_id,
            ReflectionOutcome::Failed,
            CompleteOptions {
                promote_pending: false,
            },
        )
        .expect("defer");
    let next = harness.reserve_again();

    let (error, _) = launch(&harness, &harness.run).await;

    assert_eq!(error, LAUNCH_ERROR);
    assert_eq!(
        harness.store.read_state().expect("state").active,
        Some(next)
    );
}

#[tokio::test]
async fn a_reused_run_id_does_not_authorize_cleanup_of_another_launch_generation() {
    let harness = retired_extension();
    let earlier = ReservedRun {
        reserved_at: Some("2000-01-01T00:00:00.000Z".into()),
        ..harness.run.clone()
    };

    let (error, _) = launch(&harness, &earlier).await;

    assert_eq!(error, LAUNCH_ERROR);
    assert_eq!(
        harness.store.read_state().expect("state").active,
        Some(harness.run.clone())
    );
}
