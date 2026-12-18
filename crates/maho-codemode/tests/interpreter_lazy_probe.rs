//! senpi#8110 L10 (`test/interpreter-lazy-probe.test.ts`): session start spawns no interpreter
//! `--version` probe, and a probe runs at most once per `(path, mtime)` in the host process.

use maho_codemode::{
    extension::runtime_factory::{RuntimePreparationOptions, prepare_runtime},
    interpreters::{
        detect::{InterpreterDetection, InterpreterDetector, InterpreterProbe},
        probe_cache::InterpreterProbeCache,
    },
    tool::types::{EvalLanguage, EvalRuntimeInfo},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn fake_executable(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("bun");
    std::fs::write(&path, "#!/bin/sh\necho 1.4.0\n").expect("fake bun");
    path
}

/// A probe that counts its spawns and answers `1.4.<count>`.
fn counting_probe(calls: &Arc<AtomicUsize>) -> InterpreterProbe {
    let calls = calls.clone();
    Arc::new(move |_, _, _| {
        let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move { Ok((format!("1.4.{call}\n"), String::new())) })
    })
}

fn detector(
    calls: &Arc<AtomicUsize>,
    executable: &std::path::Path,
    cache: &Arc<InterpreterProbeCache>,
) -> InterpreterDetector {
    let executable = executable.to_path_buf();
    InterpreterDetector::with_options(
        counting_probe(calls),
        Arc::new(move |command: &str| (command == "bun").then(|| executable.clone())),
        cache.clone(),
    )
}

#[tokio::test]
async fn spawns_zero_interpreter_probe_processes_during_session_start() {
    let root = tempfile::tempdir().expect("root");
    let cwd = root.path().join("project");
    let home = root.path().join("home");
    std::fs::create_dir_all(cwd.join(".omo")).expect("project");
    std::fs::create_dir(&home).expect("home");
    std::fs::write(
        cwd.join(".omo/codemode.json"),
        r#"{"languages":{"js":true}}"#,
    )
    .expect("settings");
    let executable = fake_executable(root.path());
    let calls = Arc::new(AtomicUsize::new(0));
    let mut detector = detector(&calls, &executable, &Arc::new(InterpreterProbeCache::new()));
    let event = serde_json::json!({"sessionId":"l10-start"});
    let prepared = prepare_runtime(
        RuntimePreparationOptions {
            cwd: &cwd,
            home_dir: &home,
            environment: &Default::default(),
            event: &event,
            session_file: Some(&root.path().join("session.jsonl")),
            // The project's codemode.json enables js, which an untrusted project would not read.
            project_trusted: true,
            js_runtime: EvalRuntimeInfo {
                name: "bun".into(),
                version: "1.4.0".into(),
                path: None,
                isolation: None,
            },
        },
        &mut detector,
    )
    .await
    .expect("prepared runtime");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(prepared.enabled_languages.js);
    assert_eq!(
        detector.peek(EvalLanguage::Js),
        InterpreterDetection::Detected {
            path: "bun".into(),
            version: String::new(),
            resolved_path: Some(executable),
        }
    );
}

#[tokio::test]
async fn unresolvable_kernel_command_disables_js_without_probing() {
    let calls = Arc::new(AtomicUsize::new(0));
    let detector = InterpreterDetector::with_options(
        counting_probe(&calls),
        Arc::new(|_: &str| None),
        Arc::new(InterpreterProbeCache::new()),
    );
    assert_eq!(
        detector.peek(EvalLanguage::Js),
        InterpreterDetection::Unavailable
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn probes_at_most_once_per_path_and_mtime_and_reprobes_on_mtime_change() {
    let root = tempfile::tempdir().expect("root");
    let executable = fake_executable(root.path());
    let calls = Arc::new(AtomicUsize::new(0));
    let cache = Arc::new(InterpreterProbeCache::new());

    let first = detector(&calls, &executable, &cache)
        .detect(EvalLanguage::Js)
        .await;
    assert!(matches!(&first, InterpreterDetection::Detected { version, .. } if version == "1.4.1"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // A child session's detector shares the host-process cache: no second spawn.
    let second = detector(&calls, &executable, &cache)
        .detect(EvalLanguage::Js)
        .await;
    assert_eq!(second, first);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        detector(&calls, &executable, &cache).peek(EvalLanguage::Js),
        InterpreterDetection::Detected { version, .. } if version == "1.4.1"
    ));

    let bumped = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(&executable)
        .expect("open executable")
        .set_modified(bumped)
        .expect("bump mtime");
    let third = detector(&calls, &executable, &cache)
        .detect(EvalLanguage::Js)
        .await;
    assert!(matches!(&third, InterpreterDetection::Detected { version, .. } if version == "1.4.2"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn does_not_cache_transient_probe_failures() {
    let root = tempfile::tempdir().expect("root");
    let executable = fake_executable(root.path());
    let cache = InterpreterProbeCache::new();
    let attempts = AtomicUsize::new(0);

    let failed = cache
        .get_or_probe(&executable, &[], || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<String, _>("timed out".to_owned())
        })
        .await;
    assert_eq!(failed, Err("timed out".into()));
    assert_eq!(cache.peek(&executable, &[]), None);
    let recovered = cache
        .get_or_probe(&executable, &[], || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Ok("1.4.5".to_owned())
        })
        .await;
    assert_eq!(recovered, Ok("1.4.5".into()));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(cache.peek(&executable, &[]).as_deref(), Some("1.4.5"));

    // A detector whose probe fails reports the kernel unavailable and retries on the next call.
    let failures = Arc::new(AtomicUsize::new(0));
    let flaky: InterpreterProbe = {
        let failures = failures.clone();
        Arc::new(move |_, _, _| {
            let attempt = failures.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if attempt == 0 {
                    Err("ETIMEDOUT".to_owned())
                } else {
                    Ok(("1.4.6\n".to_owned(), String::new()))
                }
            })
        })
    };
    let resolved = executable.clone();
    let mut detector = InterpreterDetector::with_options(
        flaky,
        Arc::new(move |_: &str| Some(resolved.clone())),
        Arc::new(InterpreterProbeCache::new()),
    );
    assert_eq!(
        detector.detect(EvalLanguage::Js).await,
        InterpreterDetection::Unavailable
    );
    assert!(matches!(
        detector.detect(EvalLanguage::Js).await,
        InterpreterDetection::Detected { version, .. } if version == "1.4.6"
    ));
    assert_eq!(failures.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn reprobes_a_small_executable_rewritten_in_place_within_one_timestamp_tick() {
    // Both writes land on one whole-second timestamp with the same size, as a rewrite inside one
    // coarse filesystem timestamp tick does (omo#16743): only the contents tell the two binaries
    // apart, so the identity has to include a digest of them.
    let root = tempfile::tempdir().expect("root");
    let executable = root.path().join("bun");
    let tick = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let stamp = |path: &std::path::Path| {
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open executable")
            .set_modified(tick)
            .expect("set mtime")
    };
    let first = "#!/bin/sh\nexit 0\n";
    let second = "#!/bin/sh\nexit 1\n";
    assert_eq!(first.len(), second.len());
    std::fs::write(&executable, first).expect("write first");
    stamp(&executable);
    let before = std::fs::metadata(&executable).expect("metadata");

    let calls = Arc::new(AtomicUsize::new(0));
    let cache = Arc::new(InterpreterProbeCache::new());
    let detector = |calls: &Arc<AtomicUsize>, cache: &Arc<InterpreterProbeCache>| {
        let resolved = executable.clone();
        InterpreterDetector::with_options(
            counting_probe(calls),
            Arc::new(move |_: &str| Some(resolved.clone())),
            cache.clone(),
        )
    };
    let first_answer = detector(&calls, &cache).detect(EvalLanguage::Js).await;
    assert!(
        matches!(&first_answer, InterpreterDetection::Detected { version, .. } if version == "1.4.1")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    std::fs::write(&executable, second).expect("write second");
    stamp(&executable);
    let after = std::fs::metadata(&executable).expect("metadata");
    assert_eq!(after.len(), before.len());
    assert_eq!(
        after.modified().expect("mtime"),
        before.modified().expect("mtime")
    );

    let second_answer = detector(&calls, &cache).detect(EvalLanguage::Js).await;
    assert!(
        matches!(&second_answer, InterpreterDetection::Detected { version, .. } if version == "1.4.2")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}
