//! Session-start evidence retention through the `ulw-loop` SessionStart hook (#10799).
//!
//! Port of the `omo-senpi` `evidence-retention` component tests, the Codex
//! `evidence-retention-hook` tests, and the `ulw-loop` sweep tests' home/config cases: the hook
//! reads `evidence.retention_days` from the project/user config, sweeps `<cwd>/.omo/evidence/`,
//! skips on an unreadable config, and never sweeps a directory that is or contains the home.

use crate::support;
use maho_ext_api::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const DAY_SECS: u64 = 86_400;

struct Workspace {
    _sandbox: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}

fn workspace() -> Workspace {
    let sandbox = tempfile::tempdir().expect("sandbox");
    let root = sandbox.path().canonicalize().expect("canonical sandbox");
    let home = root.join("home");
    let project = root.join("project");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(project.join(".omo/evidence")).expect("project evidence");
    Workspace {
        _sandbox: sandbox,
        home,
        project,
    }
}

fn evidence_folder(cwd: &Path, name: &str, age_days: u64) -> PathBuf {
    let dir = cwd.join(".omo/evidence").join(name);
    std::fs::create_dir_all(&dir).expect("evidence folder");
    let file = dir.join("capture.txt");
    std::fs::write(&file, "x\n").expect("capture");
    let at = SystemTime::now() - Duration::from_secs(age_days * DAY_SECS);
    let at = filetime::FileTime::from_system_time(at);
    filetime::set_file_mtime(&file, at).expect("file mtime");
    filetime::set_file_mtime(&dir, at).expect("dir mtime");
    dir
}

fn env(home: &Path) -> BTreeMap<String, String> {
    let home = home.to_string_lossy().into_owned();
    BTreeMap::from([
        ("HOME".to_string(), home.clone()),
        ("USERPROFILE".to_string(), home),
    ])
}

fn write_project_config(cwd: &Path, text: &str) {
    std::fs::create_dir_all(cwd.join(".omo")).expect("project .omo");
    std::fs::write(cwd.join(".omo/omo.jsonc"), text).expect("project config");
}

async fn start_session(
    cwd: &Path,
    evidence_env: BTreeMap<String, String>,
    logger: &Arc<support::RecordingLogger>,
) {
    start_session_with_sizes_only(cwd, evidence_env, logger, false).await;
}

async fn start_session_with_sizes_only(
    cwd: &Path,
    evidence_env: BTreeMap<String, String>,
    logger: &Arc<support::RecordingLogger>,
    sizes_only: bool,
) {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("loop", cwd.to_path_buf(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let component_logger: Arc<dyn ComponentLogger> = logger.clone();
    maho_omo_ulw_loop::index::UlwLoopComponent {
        evidence_env: Some(evidence_env),
        read_status: Some(Arc::new(|_| {
            Box::pin(async {
                maho_omo_ulw_loop::omo_command::CommandResult {
                    code: 0,
                    stdout: r#"{"ok":true,"plan":{"goals":[]}}"#.into(),
                }
            })
        })),
        logger: Some(component_logger.clone()),
    }
    .register(&mut api);
    let mut ctx = support::context();
    ctx.cwd = cwd.to_path_buf();
    ctx.logger = Some(component_logger);
    let mut event = ExtensionEvent::SessionStart(SessionStartEvent {
        sizes_only,
        reason: SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    api.registered.handlers[&EventKind::SessionStart][0](&mut event, &ctx)
        .await
        .expect("session start");
}

#[tokio::test]
async fn deferred_macrotask_waits_for_callback_and_offloads_sweep() {
    struct SignalingLogger {
        tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }
    impl ComponentLogger for SignalingLogger {
        fn info(&self, _message: &str, _details: Option<&serde_json::Value>) {
            if let Some(tx) = self.tx.lock().expect("tx").take() {
                let _ = tx.send(());
            }
        }
        fn warn(&self, _message: &str, _details: Option<&serde_json::Value>) {}
        fn error(&self, _message: &str, _details: Option<&serde_json::Value>) {}
    }

    let workspace = workspace();
    let expired = evidence_folder(&workspace.project, "20250101-expired", 400);
    let recent = evidence_folder(&workspace.project, "recent", 1);
    let (tx, rx) = std::sync::mpsc::channel();
    let component_logger: Arc<dyn ComponentLogger> = Arc::new(SignalingLogger {
        tx: std::sync::Mutex::new(Some(tx)),
    });
    let mut api = ExtensionApi::new(
        LoadedExtension::new("loop", workspace.project.clone(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    maho_omo_ulw_loop::index::UlwLoopComponent {
        evidence_env: Some(env(&workspace.home)),
        read_status: Some(Arc::new(|_| {
            Box::pin(async {
                maho_omo_ulw_loop::omo_command::CommandResult {
                    code: 0,
                    stdout: r#"{"ok":true,"plan":{"goals":[]}}"#.into(),
                }
            })
        })),
        logger: Some(component_logger.clone()),
    }
    .register(&mut api);
    type DeferredTask = Box<dyn FnOnce() + Send + 'static>;
    let deferred: Arc<std::sync::Mutex<Vec<DeferredTask>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = Arc::clone(&deferred);
    let mut ctx = support::context();
    ctx.cwd = workspace.project.clone();
    ctx.logger = Some(component_logger);
    ctx.defer_macrotask = Some(Arc::new(move |task| {
        capture.lock().expect("deferred").push(task);
    }));
    let mut event = ExtensionEvent::SessionStart(SessionStartEvent {
        sizes_only: false,
        reason: SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    api.registered.handlers[&EventKind::SessionStart][0](&mut event, &ctx)
        .await
        .expect("session start");

    assert!(
        expired.exists(),
        "sweep must stay deferred until the macrotask fires"
    );
    let tasks: Vec<_> = deferred.lock().expect("deferred").drain(..).collect();
    assert_eq!(tasks.len(), 1);
    for task in tasks {
        task();
    }
    tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(5)))
        .await
        .expect("wait join")
        .expect("deferred sweep finishes within bound");
    assert!(!expired.exists());
    assert!(recent.exists());
}

#[tokio::test]
async fn sizes_only_session_start_keeps_expired_evidence() {
    let workspace = workspace();
    let expired = evidence_folder(&workspace.project, "expired", 400);
    let logger = Arc::new(support::RecordingLogger::default());

    start_session_with_sizes_only(&workspace.project, env(&workspace.home), &logger, true).await;

    assert!(expired.exists());
}

#[tokio::test]
async fn default_retention_removes_expired_evidence_and_keeps_recent() {
    let workspace = workspace();
    let expired = evidence_folder(&workspace.project, "20250101-expired", 400);
    let recent = evidence_folder(&workspace.project, "recent", 1);
    let logger = Arc::new(support::RecordingLogger::default());

    start_session(&workspace.project, env(&workspace.home), &logger).await;

    assert!(!expired.exists());
    assert!(recent.exists());
    assert_eq!(
        support::logger_entries(&logger),
        vec![(
            "info".to_string(),
            "evidence retention removed expired folders".to_string(),
            Some(serde_json::json!({
                "retentionDays": 30,
                "removed": [".omo/evidence/20250101-expired"],
            })),
        )]
    );
}

#[tokio::test]
async fn project_config_retention_days_governs_the_sweep() {
    let workspace = workspace();
    write_project_config(&workspace.project, r#"{"evidence":{"retention_days":7}}"#);
    let expired = evidence_folder(&workspace.project, "20250101-expired", 10);
    let recent = evidence_folder(&workspace.project, "recent", 1);
    let logger = Arc::new(support::RecordingLogger::default());

    start_session(&workspace.project, env(&workspace.home), &logger).await;

    assert!(!expired.exists());
    assert!(recent.exists());
    assert_eq!(
        support::logger_entries(&logger),
        vec![(
            "info".to_string(),
            "evidence retention removed expired folders".to_string(),
            Some(serde_json::json!({
                "retentionDays": 7,
                "removed": [".omo/evidence/20250101-expired"],
            })),
        )]
    );
}

#[tokio::test]
async fn retention_days_zero_keeps_evidence_and_logs_nothing() {
    let workspace = workspace();
    write_project_config(&workspace.project, r#"{"evidence":{"retention_days":0}}"#);
    let expired = evidence_folder(&workspace.project, "20250101-expired", 400);
    let logger = Arc::new(support::RecordingLogger::default());

    start_session(&workspace.project, env(&workspace.home), &logger).await;

    assert!(expired.exists());
    assert!(support::logger_entries(&logger).is_empty());
}

async fn assert_unreadable_config_skips_the_sweep(workspace: &Workspace, config_path_needle: &str) {
    let expired = evidence_folder(&workspace.project, "20250101-expired", 400);
    let logger = Arc::new(support::RecordingLogger::default());

    start_session(&workspace.project, env(&workspace.home), &logger).await;

    assert!(expired.exists());
    let entries = support::logger_entries(&logger);
    assert_eq!(entries.len(), 1, "{entries:?}");
    let (level, message, details) = &entries[0];
    assert_eq!(level, "warn");
    assert!(
        message.starts_with("evidence retention skipped: configuration unreadable"),
        "{message}"
    );
    assert!(message.contains(config_path_needle), "{message}");
    assert_eq!(*details, None);
}

#[tokio::test]
async fn unparseable_project_config_skips_the_sweep() {
    let workspace = workspace();
    write_project_config(
        &workspace.project,
        r#"{"evidence":{"retention_days":0},"task":"#,
    );
    assert_unreadable_config_skips_the_sweep(&workspace, ".omo/omo.jsonc").await;
}

#[tokio::test]
async fn invalid_project_retention_value_skips_the_sweep() {
    let workspace = workspace();
    write_project_config(&workspace.project, r#"{"evidence":{"retention_days":-1}}"#);
    assert_unreadable_config_skips_the_sweep(&workspace, ".omo/omo.jsonc").await;
}

#[tokio::test]
async fn unreadable_user_config_skips_the_sweep() {
    let workspace = workspace();
    let unreadable = workspace.home.join(".omo/omo.jsonc");
    std::fs::create_dir_all(&unreadable).expect("unreadable user config dir");
    assert_unreadable_config_skips_the_sweep(&workspace, "omo.jsonc").await;
}

#[tokio::test]
async fn session_start_in_the_home_directory_leaves_home_evidence_untouched() {
    let workspace = workspace();
    let expired = evidence_folder(&workspace.home, "20250101-expired", 400);
    let logger = Arc::new(support::RecordingLogger::default());

    start_session(&workspace.home, env(&workspace.home), &logger).await;

    assert!(expired.exists());
    assert!(support::logger_entries(&logger).is_empty());
}
