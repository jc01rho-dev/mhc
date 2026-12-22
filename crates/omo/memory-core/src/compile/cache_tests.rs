use pretty_assertions::assert_eq;

use crate::compile::cache::MemoryBlockCache;
use crate::compile::compile::CompileMemoryBlockOptions;
use crate::compile::compile_test_support::{memory, repo_with};

#[test]
fn given_the_same_template_identity_and_head_when_compiled_twice_then_the_stable_projection_is_reused()
 {
    let (_temp, repo) = repo_with(vec![(
        "system/persona.md",
        &memory("DESC", "Stable Persona\n"),
    )])
    .expect("repo init");

    let cache = MemoryBlockCache::new();
    let options = CompileMemoryBlockOptions {
        agent_id: "agent-cache-1".to_string(),
        projection: None,
    };

    let first = cache
        .compile(&repo, "template-a", &options)
        .expect("compile 1");
    assert_eq!(cache.size(), 1);

    let second = cache
        .compile(&repo, "template-a", &options)
        .expect("compile 2");
    assert_eq!(first, second);
    assert_eq!(cache.size(), 1);
}

#[test]
fn given_either_template_content_or_head_changes_when_compiled_then_each_stable_key_retains_only_its_latest_revision()
 {
    let (_temp, repo) =
        repo_with(vec![("system/persona.md", &memory("DESC", "V1 Persona\n"))]).expect("repo init");

    let cache = MemoryBlockCache::new();
    let options = CompileMemoryBlockOptions {
        agent_id: "agent-cache-2".to_string(),
        projection: None,
    };

    let v1 = cache
        .compile(&repo, "template-1", &options)
        .expect("v1 compile");
    assert!(v1.contains("V1 Persona"));
    assert_eq!(cache.size(), 1);

    let t2 = cache
        .compile(&repo, "template-2", &options)
        .expect("t2 compile");
    assert!(t2.contains("V1 Persona"));
    assert_eq!(cache.size(), 2);

    let persona_path = repo.dir.join("system/persona.md");
    std::fs::write(&persona_path, memory("DESC", "V2 Persona\n")).expect("write persona");
    repo.commit_write(
        &["system/persona.md"],
        "update persona",
        &crate::git::GitCommitAuthor {
            agent_id: "test-author".to_string(),
            author_name: "test-author".to_string(),
            author_email: None,
        },
    )
    .expect("commit write");

    let v2 = cache
        .compile(&repo, "template-1", &options)
        .expect("v2 compile");
    assert!(v2.contains("V2 Persona"));
    assert_eq!(cache.size(), 2);
}

#[test]
fn given_repeated_calls_for_one_stable_projection_when_compile_runs_many_times_then_the_cache_stays_bounded_to_one_entry()
 {
    let (_temp, repo) = repo_with(vec![(
        "system/persona.md",
        &memory("DESC", "Repeated Persona\n"),
    )])
    .expect("repo init");

    let cache = MemoryBlockCache::new();
    let options = CompileMemoryBlockOptions {
        agent_id: "agent-repeated".to_string(),
        projection: None,
    };

    for _ in 0..10 {
        let compiled = cache
            .compile(&repo, "same-template", &options)
            .expect("compile");
        assert!(compiled.contains("Repeated Persona"));
        assert_eq!(cache.size(), 1);
    }
}

#[test]
fn given_two_identities_at_the_same_head_when_compiled_through_one_cache_then_identity_stable_projections_remain_isolated()
 {
    let (_temp, repo) = repo_with(vec![(
        "system/persona.md",
        &memory("DESC", "Shared Persona\n"),
    )])
    .expect("repo init");

    let cache = MemoryBlockCache::new();
    let opt_a = CompileMemoryBlockOptions {
        agent_id: "agent-aaa".to_string(),
        projection: None,
    };
    let opt_b = CompileMemoryBlockOptions {
        agent_id: "agent-bbb".to_string(),
        projection: None,
    };

    let res_a = cache.compile(&repo, "template", &opt_a).expect("compile a");
    let res_b = cache.compile(&repo, "template", &opt_b).expect("compile b");

    assert!(res_a.contains("- AGENT_ID: agent-aaa"));
    assert!(res_b.contains("- AGENT_ID: agent-bbb"));
    assert_eq!(cache.size(), 2);
}

#[test]
fn given_cache_clear_when_called_then_all_entries_are_purged() {
    let (_temp, repo) = repo_with(vec![(
        "system/persona.md",
        &memory("DESC", "Purge Persona\n"),
    )])
    .expect("repo init");

    let cache = MemoryBlockCache::new();
    let options = CompileMemoryBlockOptions {
        agent_id: "agent-purge".to_string(),
        projection: None,
    };

    cache.compile(&repo, "template", &options).expect("compile");
    assert_eq!(cache.size(), 1);

    cache.clear();
    assert_eq!(cache.size(), 0);
}

#[test]
fn persistence_reuses_values_and_isolates_build_revision_and_degraded_results() {
    use crate::compile::cache::MemoryBlockCacheOptions;
    use std::sync::Arc;
    let (_temp, repo) = repo_with(vec![]).unwrap();
    let options = MemoryBlockCacheOptions {
        store: Some(Arc::new(|| Ok(()))),
        build: "build-a".into(),
        // The loader runs on a spawned thread; the 25 ms default budget is too tight on loaded CI runners.
        store_budget: Some(std::time::Duration::from_secs(10)),
        ..Default::default()
    };
    let cache = MemoryBlockCache::with_options(options.clone());
    assert_eq!(
        cache
            .remember(&repo, "estimate", "rev-a", || Ok(("cached".into(), true)))
            .unwrap(),
        "cached"
    );
    cache.settled();
    let fresh = MemoryBlockCache::with_options(options.clone());
    assert_eq!(
        fresh
            .remember(&repo, "estimate", "rev-a", || panic!(
                "must reuse persisted value"
            ))
            .unwrap(),
        "cached"
    );
    assert_eq!(
        fresh
            .remember(&repo, "estimate", "rev-b", || Ok(("revision".into(), true)))
            .unwrap(),
        "revision"
    );
    assert_eq!(
        fresh
            .remember(&repo, "degraded", "rev-a", || Ok((
                "fallback".into(),
                false
            )))
            .unwrap(),
        "fallback"
    );
    fresh.settled();
    let fresh = MemoryBlockCache::with_options(options.clone());
    assert_eq!(
        fresh
            .remember(&repo, "degraded", "rev-a", || Ok((
                "recomputed".into(),
                true
            )))
            .unwrap(),
        "recomputed"
    );
    let other = MemoryBlockCache::with_options(MemoryBlockCacheOptions {
        build: "build-b".into(),
        ..options
    });
    assert_eq!(
        other
            .remember(&repo, "estimate", "rev-a", || Ok((
                "new-build".into(),
                true
            )))
            .unwrap(),
        "new-build"
    );
    fresh.settled();
    other.settled();
}

#[test]
fn a_block_is_cached_per_expiry_slot() {
    use crate::compile::cache::MemoryBlockCacheOptions;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};
    let outage = memory("Outage", "outage body\n").replacen(
        "description: Outage",
        "description: Outage\nexpires: 2026-10-27T06:33Z",
        1,
    );
    let (_temp, repo) = repo_with(vec![("system/outage.md", &outage)]).expect("repo init");
    let expires = 20_753 * 86_400_000 + (6 * 60 + 33) * 60_000;
    let clock = Arc::new(AtomicI64::new(expires - 1000));
    let cache = MemoryBlockCache::with_options(MemoryBlockCacheOptions {
        now: Some({
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        }),
        ..Default::default()
    });
    let options = CompileMemoryBlockOptions {
        agent_id: "agent-expiry".to_string(),
        projection: None,
    };
    let live = cache.compile(&repo, "template", &options).unwrap();
    assert!(live.contains("outage body"));
    clock.store(expires, Ordering::SeqCst);
    let expired = cache.compile(&repo, "template", &options).unwrap();
    assert!(!expired.contains("outage body"));
    clock.store(expires - 1000, Ordering::SeqCst);
    assert_eq!(cache.compile(&repo, "template", &options).unwrap(), live);
}

struct FailFirstShowExec {
    inner: std::sync::Arc<dyn crate::git::GitExec>,
    suffix: String,
    fail_once: std::sync::atomic::AtomicBool,
}

impl crate::git::GitExec for FailFirstShowExec {
    fn run(
        &self,
        argv: &[String],
        options: &crate::git::GitExecOptions,
    ) -> std::io::Result<crate::git::GitExecResult> {
        if argv.iter().any(|arg| arg == "show")
            && argv.iter().any(|arg| arg.ends_with(&self.suffix))
            && self
                .fail_once
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(crate::git::GitExecResult {
                code: 1,
                stdout: String::new(),
                stderr: "git show timed out".to_string(),
                termination: None,
            });
        }
        self.inner.run(argv, options)
    }
}

#[test]
fn given_first_compile_with_failed_expiring_file_read_when_compiled_again_before_and_after_expiry_then_expiry_still_applies()
 {
    use crate::compile::cache::MemoryBlockCacheOptions;
    use crate::git::{GitMemoryRepo, GitMemoryRepoOptions, system_git_exec};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    let outage = memory("Outage", "outage body\n").replacen(
        "description: Outage",
        "description: Outage\nexpires: 2026-10-27T06:33Z",
        1,
    );
    let freeze = memory("Freeze", "freeze body\n").replacen(
        "description: Freeze",
        "description: Freeze\nexpires: 2026-10-27T06:35Z",
        1,
    );
    let (_temp, seed_repo) = repo_with(vec![
        ("system/outage.md", &outage),
        ("system/freeze.md", &freeze),
    ])
    .expect("repo init");
    let revision = seed_repo.head().expect("head").expect("commit");
    let flaky_repo = GitMemoryRepo::new(GitMemoryRepoOptions {
        dir: seed_repo.dir.clone(),
        agent_id: "fixture-agent".to_string(),
        exec: Some(Arc::new(FailFirstShowExec {
            inner: system_git_exec(),
            suffix: ":system/outage.md".to_string(),
            fail_once: AtomicBool::new(true),
        })),
        install_hooks: None,
    })
    .expect("flaky repo");

    let first_expiry = 20_753 * 86_400_000 + (6 * 60 + 33) * 60_000;
    let degraded: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let degraded_sink = Arc::clone(&degraded);
    let cache = MemoryBlockCache::with_options(MemoryBlockCacheOptions {
        on_degraded: Some(Arc::new(move |_dir, _rev, reasons| {
            degraded_sink
                .lock()
                .expect("degraded lock")
                .push(reasons.to_vec());
        })),
        ..Default::default()
    });
    let options = CompileMemoryBlockOptions {
        agent_id: "agent-expiry-degraded".to_string(),
        projection: None,
    };

    let partial = cache
        .compile_with_expiries(
            &flaky_repo,
            Some(&revision),
            "template",
            &options,
            Some(first_expiry - 10),
        )
        .expect("partial compile");
    let before = cache
        .compile_with_expiries(
            &flaky_repo,
            Some(&revision),
            "template",
            &options,
            Some(first_expiry - 5),
        )
        .expect("retry before expiry");
    let after = cache
        .compile_with_expiries(
            &flaky_repo,
            Some(&revision),
            "template",
            &options,
            Some(first_expiry),
        )
        .expect("compile after expiry");

    let recorded = degraded.lock().expect("degraded lock");
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0][0].contains("system/outage.md unread"));
    assert!(!partial.block.contains("outage body"));
    assert!(partial.block.contains("freeze body"));
    assert!(before.block.contains("outage body"));
    assert!(before.block.contains("freeze body"));
    assert!(!after.block.contains("outage body"));
    assert!(after.block.contains("freeze body"));
}

#[test]
fn given_degraded_compile_at_pinned_revision_when_compiled_again_at_same_instant_then_cache_retries_and_recovers()
 {
    use crate::compile::cache::MemoryBlockCacheOptions;
    use crate::git::{GitMemoryRepo, GitMemoryRepoOptions, system_git_exec};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    let (_temp, seed_repo) = repo_with(vec![
        ("system/persona.md", &memory("PERSONA", "PERSONA_BODY\n")),
        ("system/human.md", &memory("HUMAN", "HUMAN_BODY\n")),
    ])
    .expect("repo init");
    let revision = seed_repo.head().expect("head").expect("commit");
    let flaky_repo = GitMemoryRepo::new(GitMemoryRepoOptions {
        dir: seed_repo.dir.clone(),
        agent_id: "fixture-agent".to_string(),
        exec: Some(Arc::new(FailFirstShowExec {
            inner: system_git_exec(),
            suffix: ":system/human.md".to_string(),
            fail_once: AtomicBool::new(true),
        })),
        install_hooks: None,
    })
    .expect("flaky repo");

    let degraded: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let degraded_sink = Arc::clone(&degraded);
    let cache = MemoryBlockCache::with_options(MemoryBlockCacheOptions {
        on_degraded: Some(Arc::new(move |_dir, _rev, reasons| {
            degraded_sink
                .lock()
                .expect("degraded lock")
                .push(reasons.to_vec());
        })),
        ..Default::default()
    });
    let options = CompileMemoryBlockOptions {
        agent_id: "agent-degraded-retry".to_string(),
        projection: None,
    };

    let first = cache
        .compile_with_expiries(
            &flaky_repo,
            Some(&revision),
            "template",
            &options,
            Some(1_000),
        )
        .expect("degraded compile");
    assert_eq!(cache.size(), 0);
    let next = cache
        .compile_with_expiries(
            &flaky_repo,
            Some(&revision),
            "template",
            &options,
            Some(1_000),
        )
        .expect("retried compile");
    assert_eq!(cache.size(), 1);

    let recorded = degraded.lock().expect("degraded lock");
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0][0].contains("system/human.md unread"));
    assert!(first.block.contains("PERSONA_BODY"));
    assert!(!first.block.contains("HUMAN_BODY"));
    assert!(next.block.contains("PERSONA_BODY"));
    assert!(next.block.contains("HUMAN_BODY"));
}
