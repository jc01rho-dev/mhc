//! `mhc sync ownership`'s rendering and repository placement, over a recording context: what a
//! person is told, and that a named repository must be one of this device's memory repositories.
//!
//! Source: packages/omo-native/sync-ownership-cli.ts and packages/omo-native/test/sdk-sync-ownership.test.ts
//! (omo v5.1.90).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use memory_core::identity::layout::build_identity_paths;
use memory_core::sync::engine::atomic::write_json;
use memory_core::sync::engine::ownership::{DECISION_FILE, UNDECIDED_FILE, UndecidedNotice};

use super::{MemoryRepos, run_ownership};
use crate::account_store::{AccountCredentialStore, AccountStoreError, BoxFuture, Credentials};
use crate::context::RemoteContext;

fn root_with(ids: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("temp dir");
    // MemoryRepos answers with canonicalized paths, so the fixture root must be spelled the same
    // way: on macOS the temp dir sits under /var, a symlink to /private/var, and the product
    // returns the resolved spelling.
    let memory_root = std::fs::canonicalize(temp.path())
        .unwrap_or_else(|_| temp.path().to_path_buf())
        .join("memory");
    for id in ids {
        std::fs::create_dir_all(build_identity_paths(&memory_root, id).repo.join(".git"))
            .expect("repo");
    }
    (temp, memory_root)
}

fn wait(repo: &std::path::Path, account: &str, files: u64) {
    write_json(
        &repo.join(".git").join(UNDECIDED_FILE),
        &UndecidedNotice {
            account: account.to_owned(),
            files,
            at: 1,
        },
    )
    .expect("notice");
}

type Lines = (Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<String>>>);

/// A device with no stored sign-in.
struct NoSignIn;
impl AccountCredentialStore for NoSignIn {
    fn read(&self) -> BoxFuture<'_, Result<Option<Credentials>, AccountStoreError>> {
        Box::pin(async { Ok(None) })
    }
    fn write(&self, _value: &Credentials) -> BoxFuture<'_, Result<(), AccountStoreError>> {
        Box::pin(async { Ok(()) })
    }
    fn clear(&self) -> BoxFuture<'_, Result<(), AccountStoreError>> {
        Box::pin(async { Ok(()) })
    }
}

fn context() -> (RemoteContext, Lines) {
    let out = Arc::new(Mutex::new(Vec::new()));
    let err = Arc::new(Mutex::new(Vec::new()));
    let (out_sink, err_sink) = (Arc::clone(&out), Arc::clone(&err));
    let ctx = RemoteContext {
        state_dir: PathBuf::new(),
        agent_dir: PathBuf::new(),
        version: "0.0.0-test".into(),
        mhc_bin: None,
        output: Arc::new(move |line: &str| {
            out_sink
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line.to_owned());
        }),
        error: Arc::new(move |line: &str| {
            err_sink
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line.to_owned());
        }),
        now: Arc::new(|| 0),
        cold_wake: None,
        request_timeout: std::time::Duration::from_secs(20),
    };
    (ctx, (out, err))
}

fn lines(sink: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    std::mem::take(&mut *sink.lock().unwrap_or_else(PoisonError::into_inner))
}

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn test_memory_repos_repo_at_when_the_path_is_an_agents_id_repo_then_it_is_a_memory_repository() {
    let (_temp, memory_root) = root_with(&["proj"]);
    let repos = MemoryRepos::new(memory_root.clone());
    let repo = build_identity_paths(&memory_root, "proj").repo;
    assert_eq!(repos.repo_at(&repo), Some(repo.clone()));
    // A path at the identity root, not the repo, is not one.
    assert_eq!(
        repos.repo_at(&memory_root.join("agents").join("proj")),
        None
    );
    // Deeper than <id>/repo is not one either.
    assert_eq!(repos.repo_at(&repo.join("nested")), None);
}

#[test]
fn test_memory_repos_repo_at_when_the_path_is_outside_the_agents_directory_then_none() {
    let (temp, memory_root) = root_with(&["proj"]);
    let repos = MemoryRepos::new(memory_root);
    let outside = temp.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("outside");
    assert_eq!(repos.repo_at(&outside), None);
    assert_eq!(repos.repo_at(&outside.join("repo")), None);
}

#[test]
fn test_memory_repos_waiting_when_one_repository_waits_for_this_account_then_only_it() {
    let (_temp, memory_root) = root_with(&["a", "b"]);
    let repos = MemoryRepos::new(memory_root.clone());
    let a = build_identity_paths(&memory_root, "a").repo;
    let b = build_identity_paths(&memory_root, "b").repo;
    wait(&a, "acc_a", 2);
    wait(&b, "acc_b", 3);
    let waiting = repos.waiting("acc_a").expect("listed");
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].repo, a);
    assert_eq!(waiting[0].notice.files, 2);
}

#[test]
fn test_memory_repos_waiting_at_when_the_named_repo_waits_then_it_and_otherwise_none() {
    let (_temp, memory_root) = root_with(&["a", "b"]);
    let repos = MemoryRepos::new(memory_root.clone());
    let a = build_identity_paths(&memory_root, "a").repo;
    let b = build_identity_paths(&memory_root, "b").repo;
    wait(&a, "acc_a", 1);
    assert!(repos.waiting_at(&a, "acc_a").expect("listed").is_some());
    assert!(repos.waiting_at(&b, "acc_a").expect("listed").is_none());
    assert!(repos.waiting_at(&a, "acc_b").expect("listed").is_none());
}

#[test]
fn test_memory_repos_decide_when_the_repo_waits_then_the_decision_is_recorded_there() {
    let (_temp, memory_root) = root_with(&["a"]);
    let repos = MemoryRepos::new(memory_root.clone());
    let a = build_identity_paths(&memory_root, "a").repo;
    wait(&a, "acc_a", 1);
    let result = repos
        .decide(
            &a,
            "acc_a",
            memory_core::sync::engine::ownership::OwnershipChoice::SetAside,
            0,
        )
        .expect("recorded");
    assert_eq!(
        result,
        memory_core::sync::engine::ownership::DecideResult::Recorded
    );
    assert!(a.join(".git").join(DECISION_FILE).exists());
}

#[tokio::test]
async fn test_run_ownership_when_not_signed_in_then_refused_before_anything_is_read() {
    let (ctx, (out, err)) = context();
    assert_eq!(
        run_ownership(&ctx, &args(&["set-aside"]), &NoSignIn).await,
        1
    );
    assert!(lines(&out).is_empty());
    assert_eq!(lines(&err), vec!["Not signed in. Run `mhc login` first."]);
}

#[tokio::test]
async fn test_run_ownership_when_the_argument_is_unknown_then_usage() {
    let (ctx, (out, err)) = context();
    assert_eq!(run_ownership(&ctx, &args(&["use"]), &NoSignIn).await, 2);
    assert!(lines(&out).is_empty());
    assert_eq!(
        lines(&err)[0],
        "mhc sync ownership: unknown argument use".to_owned()
    );
}

#[tokio::test]
async fn test_run_ownership_when_help_then_the_usage_and_no_failure() {
    let (ctx, (out, err)) = context();
    assert_eq!(run_ownership(&ctx, &args(&["--help"]), &NoSignIn).await, 0);
    assert!(lines(&out)[0].starts_with("usage: mhc sync ownership"));
    assert!(lines(&err).is_empty());
}

#[tokio::test]
async fn test_run_ownership_when_repo_has_no_value_then_usage() {
    let (ctx, (_, err)) = context();
    assert_eq!(run_ownership(&ctx, &args(&["--repo"]), &NoSignIn).await, 2);
    assert_eq!(
        lines(&err)[0],
        "mhc sync ownership: --repo needs a path".to_owned()
    );
}
