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
