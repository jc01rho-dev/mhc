//! `~/.omo` holds an identity file and is where isolated tasks keep their worktrees: it is listed, globbed and searched
//! like any directory, and only the identity files in it stay hidden. HOME belongs to the whole process, so the checks
//! run in a child that has its own.

use maho_machine_ops::files::local_files::LocalFileOps;
use maho_machine_ops::{
    GlobRequest, GrepRequest, ListRequest, MachineOpError, OpContext, OpErrorCode, Principal,
    PrincipalKind, ReadRequest, Scope, identity_walk, with_device_identity_directory,
};
use std::path::{Path, PathBuf};

const PROBE: &str = "MAHO_IDENTITY_SHARED_HOME_PROBE";

fn context() -> OpContext {
    OpContext::new(
        Scope::unrooted("identity-shared-home"),
        Principal {
            kind: PrincipalKind::LocalSession,
            id: "test".to_owned(),
        },
    )
}

fn sorted_names(paths: impl Iterator<Item = PathBuf>) -> Vec<String> {
    let mut names: Vec<String> = paths
        .map(|path| {
            path.file_name()
                .expect("an entry has a name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

async fn list(files: &LocalFileOps, dir: &Path) -> Result<Vec<String>, MachineOpError> {
    let listed = files.list(&ListRequest::new(dir), &context()).await?;
    Ok(sorted_names(
        listed
            .entries
            .into_iter()
            .map(|entry| PathBuf::from(entry.name)),
    ))
}

async fn glob(files: &LocalFileOps, dir: &Path) -> Result<Vec<String>, MachineOpError> {
    let globbed = files
        .glob(
            &GlobRequest {
                pattern: "*".to_owned(),
                cwd: Some(dir.to_path_buf()),
                ..Default::default()
            },
            &context(),
        )
        .await?;
    Ok(sorted_names(
        globbed.entries.into_iter().map(|entry| entry.path),
    ))
}

async fn grep(files: &LocalFileOps, path: &Path) -> Result<Vec<String>, MachineOpError> {
    let grepped = files
        .grep(&GrepRequest::new(path, "needle"), &context())
        .await?;
    Ok(sorted_names(
        grepped.matches.into_iter().map(|found| found.path),
    ))
}

fn assert_refused<T: std::fmt::Debug>(outcome: Result<T, MachineOpError>, what: &Path) {
    let error = outcome.expect_err("a protected identity is refused");
    assert_eq!(error.code, OpErrorCode::PolicyDenied, "{error}");
    assert!(
        error.message.starts_with("IDENTITY_FILE_REFUSED"),
        "{}: {error}",
        what.display()
    );
}

async fn check_searches(omo: &Path, worktree: &Path) {
    let files = LocalFileOps::default();
    assert_eq!(list(&files, worktree).await.expect("list"), ["plain.txt"]);
    assert_eq!(glob(&files, worktree).await.expect("glob"), ["plain.txt"]);
    assert_eq!(grep(&files, worktree).await.expect("grep"), ["plain.txt"]);
    assert_eq!(
        list(&files, omo).await.expect("list ~/.omo"),
        ["agent", "settings.txt"]
    );
    assert_eq!(
        glob(&files, omo).await.expect("glob ~/.omo"),
        ["agent", "plain.txt", "settings.txt", "wt", "x"]
    );
    assert_eq!(
        grep(&files, omo).await.expect("grep ~/.omo"),
        ["plain.txt", "settings.txt"]
    );
}

async fn check(home: &Path) {
    // Given: the identity and its siblings beside a settings file, and a worktree holding a file and hard links to them
    let omo = home.join(".omo");
    let worktree = omo.join("agent").join("wt").join("x");
    let service = omo.join("device-service");
    std::fs::create_dir_all(&worktree).expect("mkdir worktree");
    std::fs::create_dir(&service).expect("mkdir service");
    let identities = [
        "device-identity.json",
        "device-identity.pending",
        "device-identity.json.bak",
        "device-identity.json.12.tmp",
    ]
    .map(|name| omo.join(name));
    for (index, identity) in identities.iter().enumerate() {
        std::fs::write(identity, format!("needle {index}\n")).expect("write identity");
        #[cfg(unix)]
        std::fs::hard_link(identity, worktree.join(format!("alias{index}.txt")))
            .expect("hard link");
    }
    #[cfg(unix)]
    for (name, target) in [
        ("device-link.txt", omo.join("device-identity.json")),
        ("pending-link.txt", omo.join("device-identity.pending")),
        ("service-link", service.clone()),
    ] {
        std::os::unix::fs::symlink(&target, worktree.join(name)).expect("symlink");
    }
    for path in [
        omo.join("settings.txt"),
        service.join("notes.txt"),
        worktree.join("plain.txt"),
    ] {
        std::fs::write(path, "needle\n").expect("write fixture");
    }

    // Then: each search answers without them, also when an override names ~/.omo itself
    check_searches(&omo, &worktree).await;
    with_device_identity_directory(Some(omo.clone()), check_searches(&omo, &worktree)).await;

    // And: the walk that native search helpers exclude keeps the identity files and the service directory, not the
    // shared home itself
    let mut globs = identity_walk(&omo).await.expect("walk").globs();
    globs.sort();
    assert_eq!(
        globs,
        [
            "/device-identity.json",
            "/device-identity.json.12.tmp",
            "/device-identity.json.bak",
            "/device-identity.pending",
            "/device-service",
        ]
    );

    // And: named directly they are still refused, as is the whole service directory
    let files = LocalFileOps::default();
    #[allow(clippy::unused_enumerate_index)]
    for (_index, identity) in identities.iter().enumerate() {
        #[cfg(unix)]
        let named = vec![
            identity.clone(),
            worktree.join(format!("alias{_index}.txt")),
        ];
        #[cfg(not(unix))]
        let named = vec![identity.clone()];
        for path in named {
            assert_refused(
                files
                    .read(&ReadRequest::new(path.clone()), &context())
                    .await,
                &path,
            );
            assert_refused(grep(&files, &path).await, &path);
        }
    }
    assert_refused(list(&files, &service).await, &service);
    assert_refused(glob(&files, &service).await, &service);
    assert_refused(grep(&files, &service).await, &service);
}

#[test]
fn a_directory_below_the_shared_home_is_searched_without_the_identity_files() {
    if let Some(home) = std::env::var_os(PROBE) {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(check(Path::new(&home)));
        return;
    }
    let home = tempfile::tempdir().expect("tempdir");
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "a_directory_below_the_shared_home_is_searched_without_the_identity_files",
            "--nocapture",
        ])
        .env(PROBE, home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("OMO_HOME")
        .env_remove("OMO_DEVICE_SERVICE_STATE_DIR")
        .output()
        .expect("run the child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
