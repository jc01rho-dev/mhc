// senpi#7528: the rg engine is never handed a protected identity file, by name or through a hard link.
use maho_machine_ops::with_device_identity_directory;
use maho_tools::definition::AbortSignal;
use maho_tools::grep::engine::{GrepEngineRequest, GrepMode};
use maho_tools::grep::{native_engine, rg_engine};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// A device-service state directory with its identity file and a hard link to it named like an ordinary file.
fn identity_root() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(directory.path()).expect("canonicalize tempdir");
    let service = root.join("svc");
    std::fs::create_dir(&service).expect("mkdir svc");
    let identity = service.join("device-identity.json");
    std::fs::write(&identity, "{\"kind\":\"device\",\"v\":1}\n").expect("write identity");
    std::fs::hard_link(&identity, root.join("alias.txt")).expect("hard link");
    (directory, root, service)
}

#[tokio::test]
async fn the_rg_engine_neither_opens_nor_numbers_an_identity_or_its_alias() {
    // Given: svc/ holds the identity and a notes file, alias.txt hard-links the identity, and plain files sort around it
    let (_directory, root, service) = identity_root();
    let identity = service.join("device-identity.json");
    std::fs::write(
        service.join("notes.txt"),
        "device in the service directory\n",
    )
    .expect("write notes");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(root.join(name), "device in a normal file\n").expect("write plain");
    }
    // rg fails a whole search on a file it cannot read, so an identity nobody may read shows whether rg opens it.
    std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o0))
        .expect("lock the identity");
    let cwd = root.to_string_lossy().into_owned();
    let request = GrepEngineRequest {
        pattern: "device".into(),
        cwd: cwd.clone(),
        paths: vec![cwd],
        mode: Some(GrepMode::Files),
        ..Default::default()
    };
    let first_page = GrepEngineRequest {
        max_count: Some(2),
        ..request.clone()
    };

    // When: the rg engine is driven directly, as the tool does for a pattern the native engine rejects
    let (whole, page) = with_device_identity_directory(Some(service), async {
        (
            rg_engine::search(request, &AbortSignal::default()).await,
            rg_engine::search(first_page, &AbortSignal::default()).await,
        )
    })
    .await;

    // Then: only the plain files are walked and searched, and the identity is never opened
    let whole = whole.expect("the search never opens the unreadable identity");
    let names: Vec<_> = whole
        .file_counts
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(names, ["a.txt", "b.txt", "c.txt", "d.txt"]);
    assert_eq!(
        (whole.files_searched, whole.files_total, whole.resume_after),
        (4, Some(4), None)
    );
    // The hidden alias sorts before the stop point and shifts neither the walk position nor the resume cursor.
    let page = page.expect("the capped search never opens the unreadable identity");
    assert!(page.limit_reached);
    assert_eq!(
        (page.files_searched, page.files_total, page.resume_after),
        (2, Some(4), Some("b.txt".to_owned()))
    );
}

#[tokio::test]
async fn the_native_engine_excludes_the_identity_directory_and_refuses_it_as_root() {
    let (_directory, root, service) = identity_root();
    std::fs::write(service.join("notes.txt"), "device secret\n").unwrap();
    std::fs::write(root.join("plain.txt"), "device public\n").unwrap();
    let cwd = root.to_string_lossy().into_owned();
    let request = GrepEngineRequest {
        pattern: "device".into(),
        cwd: cwd.clone(),
        paths: vec![cwd],
        mode: Some(GrepMode::Files),
        ..Default::default()
    };
    let protected_request = GrepEngineRequest {
        paths: vec![service.to_string_lossy().into_owned()],
        ..request.clone()
    };
    let (result, refused) = with_device_identity_directory(Some(service), async {
        (
            native_engine::search(request, &AbortSignal::default()).await,
            native_engine::search(protected_request, &AbortSignal::default()).await,
        )
    })
    .await;
    let result = result.unwrap();
    assert_eq!(
        result
            .file_counts
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        ["plain.txt"]
    );
    assert_eq!((result.files_searched, result.files_total), (1, Some(1)));
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("IDENTITY_FILE_REFUSED")
    );
}
