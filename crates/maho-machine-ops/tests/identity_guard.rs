use std::path::PathBuf;

use maho_machine_ops::files::glob::local_glob;
use maho_machine_ops::{
    AccessMode, CancellationToken, EditRequest, GlobRequest, GrepRequest, Limits, ListRequest,
    LocalMachineOpsOptions, MachineOps, OpContext, OpErrorCode, Principal, PrincipalKind,
    ReadRequest, Scope, StatRequest, WriteRequest, create_local_machine_ops,
    with_device_identity_directory,
};

struct GuardFixture {
    _base: tempfile::TempDir,
    root: PathBuf,
    ops: MachineOps,
}

impl GuardFixture {
    fn create() -> Self {
        let base = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(base.path()).expect("canonical tempdir");
        Self {
            _base: base,
            root,
            ops: create_local_machine_ops(LocalMachineOpsOptions::default()),
        }
    }

    fn ctx(&self) -> OpContext {
        let mut ctx = OpContext::new(
            Scope::rooted("identity-guard", &self.root),
            Principal {
                kind: PrincipalKind::RemoteDevice,
                id: "identity-guard-test".to_owned(),
            },
        );
        ctx.limits = Limits {
            read_max_bytes: 4096,
        };
        ctx
    }
}

fn assert_identity_refused<T: std::fmt::Debug>(
    result: Result<T, maho_machine_ops::MachineOpError>,
    label: &str,
) {
    let error = result.expect_err(label);
    assert_eq!(error.code, OpErrorCode::PolicyDenied, "{label}: {error}");
    assert!(
        error.message.contains("IDENTITY_FILE_REFUSED"),
        "{label}: {error}"
    );
}

#[tokio::test]
async fn direct_read_write_edit_stat_and_variants_are_refused_without_truncation() {
    let f = GuardFixture::create();
    let state = f.root.join("state");
    std::fs::create_dir_all(&state).expect("create state dir");
    let id_file = state.join("device-identity.json");
    let pending = state.join("device-identity.pending");
    let bak_upper = state.join("device-identity.json.BAK");
    std::fs::write(&id_file, "PRIVATE_KEY").expect("write identity");
    std::fs::write(&pending, "PENDING_KEY").expect("write pending");
    std::fs::write(&bak_upper, "BACKUP_KEY").expect("write backup");
    let ctx = f.ctx();

    with_device_identity_directory(Some(state), async {
        assert_identity_refused(
            f.ops
                .files
                .read(&ReadRequest::new("state/device-identity.json"), &ctx)
                .await,
            "read direct",
        );
        assert_identity_refused(
            f.ops
                .files
                .write(
                    &WriteRequest::new("state/device-identity.json", "overwrite"),
                    &ctx,
                )
                .await,
            "write whole direct",
        );
        let mut ranged = WriteRequest::new("state/device-identity.json", "xx");
        ranged.offset = Some(0);
        assert_identity_refused(f.ops.files.write(&ranged, &ctx).await, "write range direct");
        assert_identity_refused(
            f.ops
                .files
                .edit(
                    &EditRequest::new("state/device-identity.json", "PRIVATE", "LEAK"),
                    &ctx,
                )
                .await,
            "edit direct",
        );
        let mut stat_req = StatRequest::new("state/device-identity.json");
        stat_req.access = Some(AccessMode::Read);
        assert_identity_refused(f.ops.files.stat(&stat_req, &ctx).await, "stat direct");
        assert_identity_refused(
            f.ops
                .files
                .read(&ReadRequest::new("state/device-identity.pending"), &ctx)
                .await,
            "read pending",
        );
        assert_identity_refused(
            f.ops
                .files
                .read(&ReadRequest::new("state/device-identity.json.BAK"), &ctx)
                .await,
            "read uppercase backup",
        );
    })
    .await;

    assert_eq!(
        std::fs::read_to_string(&id_file).expect("identity intact"),
        "PRIVATE_KEY"
    );
}

#[tokio::test]
async fn write_refuses_missing_identity_file_before_creating_parent_directories() {
    let f = GuardFixture::create();
    let missing_state = f.root.join("missing-state");
    let ctx = f.ctx();
    let mut write_req = WriteRequest::new("missing-state/device-identity.json", "tamper");
    write_req.create_parent_dirs = true;

    with_device_identity_directory(Some(missing_state.clone()), async {
        assert_identity_refused(
            f.ops.files.write(&write_req, &ctx).await,
            "write into missing identity dir",
        );
    })
    .await;

    assert!(
        !missing_state.exists(),
        "identity parent directory must not be created when write is refused"
    );
}

#[tokio::test]
async fn grep_refuses_missing_identity_path_instead_of_not_found() {
    let f = GuardFixture::create();
    let missing_state = f.root.join("missing-state");
    let ctx = f.ctx();

    with_device_identity_directory(Some(missing_state), async {
        assert_identity_refused(
            f.ops
                .files
                .grep(&GrepRequest::new("missing-state", "KEY"), &ctx)
                .await,
            "grep missing identity dir",
        );
        assert_identity_refused(
            f.ops
                .files
                .grep(
                    &GrepRequest::new("missing-state/device-identity.json", "KEY"),
                    &ctx,
                )
                .await,
            "grep missing identity file",
        );
    })
    .await;
}

#[tokio::test]
async fn list_glob_and_grep_skip_identity_directory_without_error() {
    let f = GuardFixture::create();
    let state = f.root.join("state");
    std::fs::create_dir_all(&state).expect("create state");
    std::fs::write(state.join("device-identity.json"), "SECRET_KEY").expect("write identity");
    std::fs::write(f.root.join("visible.txt"), "hello SECRET_KEY\n").expect("write visible");
    let ctx = f.ctx();

    with_device_identity_directory(Some(state), async {
        let listed = f
            .ops
            .files
            .list(&ListRequest::new("."), &ctx)
            .await
            .expect("list");
        let names: Vec<&str> = listed.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["visible.txt"]);

        let globbed = f
            .ops
            .files
            .glob(&GlobRequest::new("**/*"), &ctx)
            .await
            .expect("glob");
        assert_eq!(globbed.entries.len(), 1);
        assert_eq!(globbed.entries[0].path, f.root.join("visible.txt"));

        let direct_glob = local_glob("**/*", &f.root, None, &CancellationToken::new())
            .await
            .expect("local_glob");
        assert_eq!(direct_glob.entries.len(), 1);
        assert_eq!(direct_glob.entries[0].path, f.root.join("visible.txt"));

        let grepped = f
            .ops
            .files
            .grep(&GrepRequest::new(".", "SECRET_KEY"), &ctx)
            .await
            .expect("grep");
        assert_eq!(grepped.matches.len(), 1);
        assert_eq!(grepped.matches[0].path, f.root.join("visible.txt"));
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn hard_link_and_symlink_to_identity_file_are_refused_across_all_ops() {
    let f = GuardFixture::create();
    let state = f.root.join("state");
    std::fs::create_dir_all(&state).expect("create state");
    let id_file = state.join("device-identity.json");
    std::fs::write(&id_file, "PRIVATE_KEY").expect("write identity");
    std::fs::write(f.root.join("normal.txt"), "ordinary\n").expect("write normal");
    let hard = f.root.join("hard.txt");
    let sym = f.root.join("sym.txt");
    let dir_sym = f.root.join("dir_sym");
    std::fs::hard_link(&id_file, &hard).expect("hard link");
    std::os::unix::fs::symlink(&id_file, &sym).expect("symlink file");
    std::os::unix::fs::symlink(&state, &dir_sym).expect("symlink dir");
    let ctx = f.ctx();

    with_device_identity_directory(Some(state), async {
        assert_identity_refused(
            f.ops.files.read(&ReadRequest::new("hard.txt"), &ctx).await,
            "read hard link",
        );
        assert_identity_refused(
            f.ops
                .files
                .write(&WriteRequest::new("hard.txt", "clobber"), &ctx)
                .await,
            "write hard link",
        );
        assert_identity_refused(
            f.ops
                .files
                .edit(&EditRequest::new("hard.txt", "PRIVATE", "X"), &ctx)
                .await,
            "edit hard link",
        );
        assert_identity_refused(
            f.ops.files.stat(&StatRequest::new("hard.txt"), &ctx).await,
            "stat hard link",
        );
        // SAFETY-DIVERGENCE: a search below a shared root leaves an identity entry out instead of refusing.
        assert!(
            local_glob("hard.txt", &f.root, None, &CancellationToken::new())
                .await
                .expect("local_glob hides hard link")
                .entries
                .is_empty()
        );
        assert!(
            f.ops
                .files
                .glob(&GlobRequest::new("hard.txt"), &ctx)
                .await
                .expect("ops glob hides hard link")
                .entries
                .is_empty()
        );
        let listed = f
            .ops
            .files
            .list(&ListRequest::new("."), &ctx)
            .await
            .expect("list hides hard link");
        let list_names: Vec<&str> = listed.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(list_names, vec!["normal.txt"]);
        let grepped = f
            .ops
            .files
            .grep(&GrepRequest::new(".", "PRIVATE"), &ctx)
            .await
            .expect("grep hides hard link");
        assert!(grepped.matches.is_empty());
        assert_identity_refused(
            f.ops.files.read(&ReadRequest::new("sym.txt"), &ctx).await,
            "read symlink to identity",
        );
        assert_identity_refused(
            f.ops.files.list(&ListRequest::new("dir_sym"), &ctx).await,
            "list symlink to identity dir",
        );

        std::fs::remove_file(&hard).expect("remove hard link");

        let listed = f
            .ops
            .files
            .list(&ListRequest::new("."), &ctx)
            .await
            .expect("list");
        let list_names: Vec<&str> = listed.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(list_names, vec!["normal.txt"]);

        let globbed = local_glob("*", &f.root, None, &CancellationToken::new())
            .await
            .expect("local_glob hides symlinks to identity");
        assert_eq!(globbed.entries.len(), 1);
        assert_eq!(globbed.entries[0].path, f.root.join("normal.txt"));

        let grepped = f
            .ops
            .files
            .grep(&GrepRequest::new(".", "PRIVATE"), &ctx)
            .await
            .expect("grep skips identity dir");
        assert!(grepped.matches.is_empty());
    })
    .await;

    assert_eq!(
        std::fs::read_to_string(&id_file).expect("identity intact after hard-link attempts"),
        "PRIVATE_KEY"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn circular_and_unreadable_symlinks_do_not_break_glob_or_list() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    let f = GuardFixture::create();
    let state = f.root.join("state");
    let locked_dir = f.root.join("locked");
    std::fs::create_dir_all(&state).expect("create state");
    std::fs::create_dir_all(&locked_dir).expect("create locked");
    std::fs::write(locked_dir.join("inner.txt"), "nope").expect("write inner");
    std::fs::write(f.root.join("ok.txt"), "visible").expect("write ok");
    std::os::unix::fs::symlink("loop_b", f.root.join("loop_a")).expect("symlink loop_a");
    std::os::unix::fs::symlink("loop_a", f.root.join("loop_b")).expect("symlink loop_b");
    std::os::unix::fs::symlink(locked_dir.join("inner.txt"), f.root.join("unreadable_link"))
        .expect("symlink unreadable");
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 000");
    let _restore = RestoreMode(locked_dir.clone());
    let locked_enforced = std::fs::read_dir(&locked_dir).is_err();
    let ctx = f.ctx();

    with_device_identity_directory(Some(state), async {
        let direct = local_glob("*", &f.root, None, &CancellationToken::new())
            .await
            .expect("local_glob tolerates circular and unreadable symlinks");
        let direct_names: Vec<String> = direct
            .entries
            .iter()
            .filter_map(|e| e.path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        assert!(
            direct_names.contains(&"ok.txt".to_owned()),
            "{direct_names:?}"
        );
        assert!(
            direct_names.contains(&"loop_a".to_owned()),
            "{direct_names:?}"
        );
        assert!(
            direct_names.contains(&"loop_b".to_owned()),
            "{direct_names:?}"
        );
        if locked_enforced {
            assert!(
                !direct_names.contains(&"unreadable_link".to_owned()),
                "{direct_names:?}"
            );
        }

        let ops_glob = f
            .ops
            .files
            .glob(&GlobRequest::new("*"), &ctx)
            .await
            .expect("ops glob tolerates circular and unreadable symlinks");
        assert!(
            ops_glob
                .entries
                .iter()
                .any(|e| e.path == f.root.join("ok.txt"))
        );

        let listed = f
            .ops
            .files
            .list(&ListRequest::new("."), &ctx)
            .await
            .expect("list tolerates circular and unreadable symlinks");
        let list_names: Vec<&str> = listed.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(list_names.contains(&"ok.txt"), "{list_names:?}");
        assert!(list_names.contains(&"loop_a"), "{list_names:?}");
        assert!(list_names.contains(&"loop_b"), "{list_names:?}");
        if locked_enforced {
            assert!(!list_names.contains(&"unreadable_link"), "{list_names:?}");
        }
    })
    .await;
}
