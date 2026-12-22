//! Regression tests for the filesystem-answer seams behind machine-ops rows 7/23/24:
//! a cancelled open must not truncate an existing file.

#![allow(clippy::unwrap_used)]

use maho_machine_ops::files::glob::local_glob;
use maho_machine_ops::files::grep::local_grep;
use maho_machine_ops::files::identity_access::{
    ToolFileOpen, open_tool_file_with_signal, write_whole_with_signal,
};
use maho_machine_ops::{
    CancellationToken, LocalMachineOpsOptions, OpContext, OpErrorCode, WriteRequest,
    create_local_machine_ops,
};

#[tokio::test]
async fn a_cancelled_write_does_not_truncate_an_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.txt");
    std::fs::write(&path, "original contents").unwrap();

    let signal = CancellationToken::new();
    signal.cancel();

    let ops = create_local_machine_ops(LocalMachineOpsOptions::default());
    let mut ctx = OpContext::new(
        maho_machine_ops::Scope::rooted("conformance", dir.path()),
        maho_machine_ops::Principal {
            kind: maho_machine_ops::PrincipalKind::RemoteDevice,
            id: "conformance-device".to_owned(),
        },
    );
    ctx.signal = signal.clone();

    let req = WriteRequest {
        path: path.clone(),
        bytes: b"replacement".to_vec(),
        offset: None,
        create_parent_dirs: false,
        total: None,
    };
    let err = ops
        .files
        .write(&req, &ctx)
        .await
        .expect_err("cancelled write must fail");
    assert_eq!(err.code, OpErrorCode::Aborted);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original contents");

    let err2 = open_tool_file_with_signal(&path, ToolFileOpen::write(), Some(&signal), 20)
        .await
        .expect_err("cancelled open must fail");
    assert_eq!(err2.code, OpErrorCode::Aborted);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original contents");

    let err3 = write_whole_with_signal(&path, b"replacement", Some(&signal), 20)
        .await
        .expect_err("cancelled whole write must fail");
    assert_eq!(err3.code, OpErrorCode::Aborted);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original contents");
}

#[tokio::test]
async fn a_cancelled_ranged_write_does_not_modify_an_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.txt");
    std::fs::write(&path, "original contents").unwrap();

    let signal = CancellationToken::new();
    signal.cancel();

    let ops = create_local_machine_ops(LocalMachineOpsOptions::default());
    let mut ctx = OpContext::new(
        maho_machine_ops::Scope::rooted("conformance", dir.path()),
        maho_machine_ops::Principal {
            kind: maho_machine_ops::PrincipalKind::RemoteDevice,
            id: "conformance-device".to_owned(),
        },
    );
    ctx.signal = signal.clone();

    let req = WriteRequest {
        path: path.clone(),
        bytes: b"REPLACED".to_vec(),
        offset: Some(2),
        create_parent_dirs: false,
        total: Some(10),
    };
    let err = ops
        .files
        .write(&req, &ctx)
        .await
        .expect_err("cancelled ranged write must fail");
    assert_eq!(err.code, OpErrorCode::Aborted);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original contents");
}

#[tokio::test]
async fn a_pre_cancelled_direct_glob_aborts_instead_of_returning_empty() {
    let dir = tempfile::tempdir().unwrap();
    let signal = CancellationToken::new();
    signal.cancel();

    let error = local_glob("*", dir.path(), Some(0), &signal)
        .await
        .expect_err("a pre-cancelled direct glob must abort");
    assert_eq!(error.code, OpErrorCode::Aborted);
}

#[tokio::test]
async fn a_pre_cancelled_direct_grep_aborts_instead_of_returning_empty() {
    let dir = tempfile::tempdir().unwrap();
    let signal = CancellationToken::new();
    signal.cancel();

    let error = local_grep(dir.path(), "needle", None, 1024, &signal)
        .await
        .expect_err("a pre-cancelled direct grep must abort");
    assert_eq!(error.code, OpErrorCode::Aborted);
}
