use maho_tools::{
    definition::AbortSignal,
    grep::{engine::*, rg_engine},
};

#[tokio::test]
async fn ripgrep_batch_admits_ordered_files_at_cap() {
    let directory = tempfile::tempdir().unwrap();
    for name in ["c", "a", "b"] {
        std::fs::write(directory.path().join(name), "needle\nneedle\n").unwrap();
    }
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "needle".into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            paths: vec![directory.path().to_string_lossy().into_owned()],
            mode: Some(GrepMode::Files),
            max_count: Some(2),
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        result
            .file_counts
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(result.files_searched, 2);
    assert!(result.limit_reached);
}

#[tokio::test]
async fn ripgrep_batch_keeps_context_with_each_file() {
    let directory = tempfile::tempdir().unwrap();
    for name in ["b", "a"] {
        std::fs::write(directory.path().join(name), "before\nneedle\nafter\n").unwrap();
    }
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "needle".into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            paths: vec![directory.path().to_string_lossy().into_owned()],
            context_before: Some(1),
            context_after: Some(1),
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.counts.matches, Some(2));
    assert_eq!(result.matches.len(), 6);
    assert!(result.matches[..3].iter().all(|row| row.path == "a"));
    assert!(result.matches[3..].iter().all(|row| row.path == "b"));
}

#[tokio::test]
async fn ripgrep_reports_invalid_pattern_for_empty_corpus() {
    let directory = tempfile::tempdir().unwrap();
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "[".into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            paths: vec![directory.path().to_string_lossy().into_owned()],
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await;
    assert!(matches!(result, Err(GrepEngineError::InvalidPattern(_))));
}

/// senpi test/grep/engine-resume.test.ts: the resume cursor is part of the frozen engine contract.
#[tokio::test]
async fn ripgrep_resume_continues_the_ordered_walk_after_the_cursor() {
    let directory = tempfile::tempdir().unwrap();
    for name in ["a.ts", "b/c.ts", "b.ts", "d.ts"] {
        let path = directory.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "needle\n").unwrap();
    }
    let cwd = directory.path().to_string_lossy().into_owned();
    let request = |resume: Option<&str>, max_count: Option<u32>| GrepEngineRequest {
        pattern: "needle".into(),
        cwd: cwd.clone(),
        paths: vec![cwd.clone()],
        resume_after: resume.map(str::to_owned),
        max_count,
        ..Default::default()
    };
    let first = rg_engine::search(request(None, Some(1)), &AbortSignal::default())
        .await
        .unwrap();
    assert_eq!(
        (first.files_searched, first.files_total, first.resume_after),
        (1, Some(4), Some("a.ts".into()))
    );
    let rest = rg_engine::search(request(Some("a.ts"), None), &AbortSignal::default())
        .await
        .unwrap();
    assert_eq!(
        rest.matches
            .iter()
            .map(|row| row.path.as_str())
            .collect::<Vec<_>>(),
        ["b.ts", "b/c.ts", "d.ts"]
    );
    assert_eq!(
        (rest.files_searched, rest.files_total, rest.resume_after),
        (4, Some(4), None)
    );
    let past = rg_engine::search(request(Some("z"), None), &AbortSignal::default())
        .await
        .unwrap();
    assert!(past.matches.is_empty());
    assert_eq!((past.files_searched, past.resume_after), (4, None));
}

/// senpi#8025: rg searches a file past 4 MiB in full and still reports a late NUL as binary.
#[tokio::test]
async fn ripgrep_searches_a_large_file_in_full() {
    let directory = tempfile::tempdir().unwrap();
    let mut body = vec![b'a'; 9 * 1024 * 1024];
    body[8 * 1024 * 1024 - 7..8 * 1024 * 1024].copy_from_slice(b"\nneedle");
    std::fs::write(directory.path().join("big.txt"), &body).unwrap();
    let mut binary = body.clone();
    binary[8 * 1024 * 1024 - 200] = 0;
    std::fs::write(directory.path().join("big.bin"), binary).unwrap();
    let cwd = directory.path().to_string_lossy().into_owned();
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "needle".into(),
            cwd: cwd.clone(),
            paths: vec![cwd],
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.skipped_binary, 1,
        "a late NUL still marks the file binary"
    );
    assert_eq!(result.counts.files, 1);
    assert_eq!(result.counts.matches, Some(1));
    assert_eq!(result.matches[0].path, "big.txt");
    assert_eq!(result.matches[0].line, 2);
}

#[tokio::test]
async fn rg_engine_prunes_identity_directories_before_ignore_discovery() {
    let directory = tempfile::tempdir().expect("tempdir");
    let tree = directory.path().join("tree");
    let protected = tree.join("private[1]");
    let visible_dir = tree.join("elsewhere").join("private[1]");
    std::fs::create_dir_all(&protected).expect("protected");
    std::fs::create_dir_all(&visible_dir).expect("visible");
    std::fs::write(protected.join(".gitignore"), "*\n").expect("gitignore");
    std::fs::write(protected.join("not-for-discovery"), "needle\n").expect("hidden");
    std::fs::write(visible_dir.join("visible"), "needle\n").expect("visible file");

    maho_machine_ops::with_device_identity_directory(Some(protected.clone()), async {
        let cwd = tree.to_string_lossy().into_owned();
        let result = rg_engine::search(
            GrepEngineRequest {
                pattern: "needle".into(),
                cwd: cwd.clone(),
                paths: vec![cwd],
                ..Default::default()
            },
            &AbortSignal::default(),
        )
        .await
        .expect("search");
        let matched: Vec<&str> = result.matches.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(matched, vec!["elsewhere/private[1]/visible"]);
        assert!(result.warnings.is_empty());

        let direct = rg_engine::search(
            GrepEngineRequest {
                pattern: "needle".into(),
                cwd: protected.to_string_lossy().into_owned(),
                paths: vec![protected.to_string_lossy().into_owned()],
                ..Default::default()
            },
            &AbortSignal::default(),
        )
        .await
        .expect_err("direct search of protected dir must be refused");
        assert!(
            direct.to_string().contains("IDENTITY_FILE_REFUSED"),
            "{direct}"
        );
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn rg_engine_skips_a_hard_link_to_an_identity_outside_the_tree() {
    let directory = tempfile::tempdir().expect("tempdir");
    let secret_dir = directory.path().join("secret");
    let tree = directory.path().join("tree");
    std::fs::create_dir_all(&secret_dir).expect("secret dir");
    std::fs::create_dir_all(&tree).expect("tree dir");
    let identity = secret_dir.join("device-identity.json");
    std::fs::write(&identity, r#"{"signing":"needle"}"#).expect("identity");
    std::fs::hard_link(&identity, tree.join("ordinary-name")).expect("hard link");
    std::fs::write(tree.join("plain.txt"), "needle\n").expect("plain");

    maho_machine_ops::with_device_identity_directory(Some(secret_dir.clone()), async {
        let cwd = tree.to_string_lossy().into_owned();
        let result = rg_engine::search(
            GrepEngineRequest {
                pattern: "needle".into(),
                cwd: cwd.clone(),
                paths: vec![cwd],
                ..Default::default()
            },
            &AbortSignal::default(),
        )
        .await
        .expect("search");
        let matched: Vec<&str> = result.matches.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(matched, vec!["plain.txt"]);
        assert_eq!(result.files_searched, 1);
    })
    .await;
}

#[tokio::test]
async fn ripgrep_searches_more_than_one_descriptor_batch() {
    let directory = tempfile::tempdir().expect("tempdir");
    let mut paths = Vec::new();
    for index in 0..205 {
        let path = directory.path().join(format!("f-{index:03}.txt"));
        if index == 100 {
            std::fs::write(&path, b"needle\0binary\n").expect("binary");
        } else {
            std::fs::write(&path, "needle\n").expect("text");
        }
        paths.push(path.to_string_lossy().into_owned());
    }
    let cwd = directory.path().to_string_lossy().into_owned();
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "needle".into(),
            cwd,
            paths,
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await
    .expect("search");
    assert_eq!(result.skipped_binary, 1);
    assert_eq!(result.files_searched, 205);
    assert_eq!(result.counts.matches, Some(204));
}

#[cfg(unix)]
#[tokio::test]
async fn rg_engine_warns_and_continues_past_unreadable_sibling_file() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().expect("tempdir");
    let tree = directory.path().join("tree");
    std::fs::create_dir_all(&tree).expect("tree");
    let readable = tree.join("good.txt");
    let unreadable = tree.join("locked.txt");
    std::fs::write(&readable, "needle\n").expect("readable");
    std::fs::write(&unreadable, "needle\n").expect("unreadable");
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 000");
    if std::fs::File::open(&unreadable).is_ok() {
        let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644));
        return;
    }

    let cwd = tree.to_string_lossy().into_owned();
    let outcome = rg_engine::search(
        GrepEngineRequest {
            pattern: "needle".into(),
            cwd: cwd.clone(),
            paths: vec![cwd],
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await;
    let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644));
    let result = outcome.expect("unreadable sibling must warn, not abort rg search");
    let matched: Vec<&str> = result.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(matched, vec!["good.txt"]);
    assert!(
        result
            .warnings
            .iter()
            .any(|warning| warning.path.as_deref() == Some("locked.txt")
                && warning.code == "IO_ERROR"),
        "{:?}",
        result.warnings
    );
}
