use super::repo_maintenance::*;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn counts(repo: &Path) -> (usize, usize) {
    let output = git(repo, &["count-objects", "-v"]);
    let field = |name: &str| {
        output
            .lines()
            .find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|value| value.parse::<usize>().ok())
            })
            .unwrap_or(0)
    };
    (field("count: "), field("packs: "))
}

fn init_repo(root: &Path) {
    git(root, &["init", "-q", "--initial-branch=main"]);
    // Fixture commits must not leave detached auto-maintenance writers outside the test's control.
    git(root, &["config", "maintenance.auto", "false"]);
    git(root, &["config", "gc.auto", "0"]);
    git(root, &["config", "user.name", "Fixture"]);
    git(root, &["config", "user.email", "fixture@example.org"]);
}

fn options(min_loose_objects: usize) -> GitMaintenanceOptions {
    GitMaintenanceOptions {
        min_loose_objects,
        timeout_ms: 60_000,
        executable: None,
    }
}

#[test]
fn given_a_repo_at_sixteen_packs_when_maintenance_runs_then_the_transfer_packs_fold_into_one() {
    let root = tempfile::tempdir().unwrap();
    init_repo(root.path());
    for round in 0..16 {
        std::fs::write(root.path().join("memory.md"), format!("round {round}\n")).unwrap();
        git(root.path(), &["add", "-A"]);
        git(root.path(), &["commit", "-qm", &format!("round {round}")]);
        git(root.path(), &["repack", "-q"]);
    }
    let (_, packs_before) = counts(root.path());
    assert_eq!(packs_before, 16);

    let result =
        run_memory_repo_maintenance(root.path(), &options(usize::MAX), &AtomicBool::new(false))
            .expect("maintenance");

    let (_, packs_after) = counts(root.path());
    assert_eq!(packs_after, 1);
    match result {
        GitMaintenanceResult::Skipped {
            packs_before: before,
            packs_after: after,
            ..
        } => assert_eq!((before, after), (16, 1)),
        other => panic!("expected a skipped loose pass, got {other:?}"),
    }
    assert!(
        !git(root.path(), &["log", "--format=%s"]).is_empty(),
        "history survives the fold"
    );
}

#[test]
fn given_a_repo_with_loose_objects_under_the_pack_bound_when_maintenance_runs_then_the_loose_pass_packs_them()
 {
    let root = tempfile::tempdir().unwrap();
    init_repo(root.path());
    for index in 0..8 {
        std::fs::write(root.path().join(format!("note-{index}.md")), "note\n").unwrap();
    }
    git(root.path(), &["add", "-A"]);
    git(root.path(), &["commit", "-qm", "loose"]);
    let (loose_before, packs_before) = counts(root.path());
    assert!(loose_before > 0);
    assert!(packs_before < 16);

    let result = run_memory_repo_maintenance(root.path(), &options(1), &AtomicBool::new(false))
        .expect("maintenance");

    let (loose_after, _) = counts(root.path());
    assert!(loose_after < loose_before);
    assert_eq!(
        result,
        GitMaintenanceResult::Packed {
            loose_objects_before: loose_before,
            loose_objects_after: loose_after,
        }
    );
}

#[test]
fn given_a_healthy_repo_under_the_pack_bound_when_maintenance_runs_then_no_repack_happens() {
    let root = tempfile::tempdir().unwrap();
    init_repo(root.path());
    std::fs::write(root.path().join("memory.md"), "one\n").unwrap();
    git(root.path(), &["add", "-A"]);
    git(root.path(), &["commit", "-qm", "one"]);
    git(root.path(), &["repack", "-q"]);
    let (_, packs_before) = counts(root.path());
    assert_eq!(packs_before, 1);

    let result =
        run_memory_repo_maintenance(root.path(), &options(usize::MAX), &AtomicBool::new(false))
            .expect("maintenance");

    let (_, packs_after) = counts(root.path());
    assert_eq!(packs_after, packs_before);
    match result {
        GitMaintenanceResult::Skipped {
            packs_before: before,
            packs_after: after,
            ..
        } => assert_eq!((before, after), (1, 1)),
        other => panic!("expected a skipped loose pass, got {other:?}"),
    }
}

#[test]
fn given_a_fold_that_packs_the_loose_objects_when_maintenance_runs_then_the_loose_pass_is_decided_after_it()
 {
    let root = tempfile::tempdir().unwrap();
    init_repo(root.path());
    for round in 0..16 {
        std::fs::write(root.path().join("memory.md"), format!("round {round}\n")).unwrap();
        git(root.path(), &["add", "-A"]);
        git(root.path(), &["commit", "-qm", &format!("round {round}")]);
        git(root.path(), &["repack", "-q"]);
    }
    // A fresh commit after the last repack leaves loose objects the fold packs (#15429).
    for index in 0..5 {
        std::fs::write(root.path().join(format!("extra-{index}.md")), "extra\n").unwrap();
    }
    git(root.path(), &["add", "-A"]);
    git(root.path(), &["commit", "-qm", "loose"]);
    let (loose_before, packs_before) = counts(root.path());
    assert_eq!(packs_before, 16);
    assert!(loose_before > 0);

    // The threshold is the pre-fold count: deciding on it runs the loose pass, while deciding on
    // the count after the fold skips it.
    let result =
        run_memory_repo_maintenance(root.path(), &options(loose_before), &AtomicBool::new(false))
            .expect("maintenance");

    let (loose_after, packs_after) = counts(root.path());
    assert!(packs_after < packs_before, "the fold ran");
    assert!(
        loose_after < loose_before,
        "the fold packed the loose objects"
    );
    assert_eq!(
        result,
        GitMaintenanceResult::Skipped {
            loose_objects: loose_after,
            packs_before,
            packs_after,
        }
    );
}

#[test]
fn given_an_abandoned_commit_with_an_old_reflog_entry_when_maintenance_runs_then_it_is_pruned_and_a_fresh_object_survives()
 {
    let root = tempfile::tempdir().unwrap();
    init_repo(root.path());
    let old_seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 60 * 24 * 60 * 60;
    let old_date = format!("{old_seconds} +0000");
    std::fs::write(root.path().join("draft.md"), "abandoned draft\n").unwrap();
    git(root.path(), &["add", "draft.md"]);
    let env = [
        ("GIT_AUTHOR_DATE", old_date.clone()),
        ("GIT_COMMITTER_DATE", old_date.clone()),
    ];
    let commit = |args: &[&str]| {
        let mut command = Command::new("git");
        command.args(args).current_dir(root.path());
        for (key, value) in &env {
            command.env(key, value);
        }
        let output = command.output().expect("git");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    commit(&["commit", "-qm", "draft"]);
    let abandoned = commit(&["rev-parse", "HEAD"]);
    let abandoned_tree = commit(&["rev-parse", "HEAD^{tree}"]);
    let abandoned_blob = commit(&["rev-parse", "HEAD:draft.md"]);
    std::fs::write(root.path().join("draft.md"), "kept memory\n").unwrap();
    git(root.path(), &["add", "draft.md"]);
    commit(&["commit", "--amend", "-qm", "kept"]);
    // Backdate the abandoned objects' files so the prune grace period has passed.
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 24 * 60 * 60);
    for oid in [&abandoned, &abandoned_tree, &abandoned_blob] {
        let path = root
            .path()
            .join(".git")
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..]);
        filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(old_time)).unwrap();
    }
    let mut fresh = Command::new("git")
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(root.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("hash-object");
    {
        use std::io::Write;
        fresh
            .stdin
            .take()
            .expect("stdin")
            .write_all(b"written by a concurrent writer\n")
            .unwrap();
    }
    let fresh = String::from_utf8_lossy(&fresh.wait_with_output().unwrap().stdout)
        .trim()
        .to_owned();

    run_memory_repo_maintenance(root.path(), &options(1), &AtomicBool::new(false))
        .expect("maintenance");

    let exists = |oid: &str| {
        Command::new("git")
            .args(["cat-file", "-e", oid])
            .current_dir(root.path())
            .output()
            .expect("cat-file")
            .status
            .success()
    };
    assert_eq!(
        [&abandoned, &abandoned_tree, &abandoned_blob].map(|oid| exists(oid)),
        [false, false, false]
    );
    assert!(exists(&fresh));
    assert_eq!(
        git(root.path(), &["show", "main:draft.md"]),
        "kept memory\n"
    );
    assert!(!git(root.path(), &["reflog", "show", "--format=%H", "main"]).contains(&abandoned));
}

#[cfg(unix)]
#[test]
fn given_a_running_maintenance_git_when_the_pass_is_stopped_then_its_grandchild_is_stopped_too() {
    let root = tempfile::tempdir().unwrap();
    // A fake git that starts a grandchild holding a marker file, then waits on it forever.
    let marker = root.path().join("grandchild.pid");
    let executable = root.path().join("git");
    std::fs::write(
        &executable,
        format!(
            "#!/bin/sh\nsh -c 'echo $$ > {}; while :; do sleep 1; done' &\nwait\n",
            marker.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut command = Command::new(&executable);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    use std::os::unix::process::CommandExt;
    command.process_group(0);
    let mut child = command.spawn().expect("spawn fake git");
    let cancelled = std::sync::Arc::new(AtomicBool::new(false));
    let signal = cancelled.clone();
    let runner = std::thread::spawn(move || {
        let result = run_child(&mut child, &["slow"], 0, &signal);
        (result, child)
    });
    // The grandchild publishes its pid; wait for that file, then for the pid to vanish after the
    // stop. Both waits are bounded by a timeout, never by a fixed delay.
    let published = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let grandchild = loop {
        if let Ok(raw) = std::fs::read_to_string(&marker)
            && let Ok(pid) = raw.trim().parse::<i32>()
        {
            break pid;
        }
        assert!(
            std::time::Instant::now() < published,
            "the grandchild never published its pid"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    };

    cancelled.store(true, std::sync::atomic::Ordering::Release);
    let (result, mut child) = runner.join().unwrap();

    assert!(matches!(result, Err(GitMaintenanceError::Aborted)));
    assert!(child.try_wait().unwrap().is_some());
    let gone = || {
        // SAFETY: signal 0 only probes whether the pid exists. The grandchild is a child of this
        // test's own fake git, which the stopped pass reaps, so no zombie keeps the pid alive.
        #[allow(unsafe_code)]
        let probe = unsafe { libc::kill(grandchild, 0) };
        probe != 0
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !gone() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        gone(),
        "the grandchild {grandchild} outlived the stopped pass"
    );
}

#[test]
fn cancellation_is_checked_before_git_spawn() {
    let cancelled = AtomicBool::new(true);
    assert!(matches!(
        run_memory_repo_maintenance(
            Path::new("."),
            &GitMaintenanceOptions {
                min_loose_objects: 0,
                timeout_ms: 100,
                executable: None
            },
            &cancelled
        ),
        Err(GitMaintenanceError::Aborted)
    ));
}

#[test]
fn interval_stamp_suppresses_a_second_pass() {
    let root = tempfile::tempdir().unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root.path())
        .status()
        .unwrap();
    assert!(init.success());
    let config = std::process::Command::new("git")
        .args(["config", "--local", "omo.maintenanceAt", "100"])
        .current_dir(root.path())
        .status()
        .unwrap();
    assert!(config.success());
    let result = maintain_repository(
        root.path(),
        "omo.maintenanceAt",
        101,
        1000,
        &GitMaintenanceOptions {
            min_loose_objects: 1,
            timeout_ms: 1000,
            executable: None,
        },
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(result, GitMaintenanceResult::IntervalSuppressed);
}

#[test]
fn timeout_kills_and_reaps_stalled_git_child() {
    #[cfg(windows)]
    let mut child = std::process::Command::new("node")
        .args([
            "-e",
            "process.stdout.write('READY\\n'); process.stdin.resume();",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    #[cfg(not(windows))]
    let (_root, mut child) = {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("git");
        std::fs::write(
            &executable,
            "#!/bin/sh\nprintf 'READY\\n'\nIFS= read -r line\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let child = std::process::Command::new(&executable)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        (root, child)
    };
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
        sender.send((line, reader.into_inner())).unwrap();
    });
    let (line, stdout) = receiver
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    assert_eq!(line.trim(), "READY");
    reader.join().unwrap();
    child.stdout = Some(stdout);
    let cancelled = std::sync::Arc::new(AtomicBool::new(false));
    let signal = cancelled.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let runner = std::thread::spawn(move || {
        let mut child = child;
        let result = run_child_with_start(&mut child, &["timeout"], 0, &signal, || {
            started_tx.send(()).unwrap()
        });
        (result, child)
    });
    started_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    cancelled.store(true, std::sync::atomic::Ordering::Release);
    let (result, mut child) = runner.join().unwrap();
    assert!(matches!(result, Err(GitMaintenanceError::Aborted)));
    assert!(child.try_wait().unwrap().is_some());
}

#[test]
fn injected_git_emits_ready_before_cancellation_and_is_reaped() {
    #[cfg(not(windows))]
    let (_root, exe_for_thread) = {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("git-worker");
        std::fs::write(
            &executable,
            "#!/bin/sh\nprintf 'READY\\n'\nIFS= read -r line\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        (root, executable)
    };
    let cancelled = std::sync::Arc::new(AtomicBool::new(false));
    let child_pid = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let cancel_for_thread = cancelled.clone();
    let pid_for_thread = child_pid.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let runner = std::thread::spawn(move || {
        #[cfg(windows)]
        let child = std::process::Command::new("node")
            .args([
                "-e",
                "process.stdout.write('READY\\n'); process.stdin.resume();",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = std::process::Command::new(exe_for_thread)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        pid_for_thread.store(u64::from(child.id()), std::sync::atomic::Ordering::Release);
        let mut child = child;
        let stdout = child.stdout.take().unwrap();
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
        assert_eq!(line.trim(), "READY");
        child.stdout = Some(reader.into_inner());
        ready_tx.send(()).unwrap();
        run_child(&mut child, &["held"], 0, &cancel_for_thread)
    });
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    cancelled.store(true, std::sync::atomic::Ordering::Release);
    assert!(matches!(
        runner.join().unwrap(),
        Err(GitMaintenanceError::Aborted)
    ));
    let pid = child_pid.load(std::sync::atomic::Ordering::Acquire) as u32;
    #[cfg(not(unix))]
    let _ = pid;
    #[cfg(target_os = "linux")]
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    #[cfg(all(unix, not(target_os = "linux")))]
    assert!(
        !std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn large_stdout_and_stderr_are_drained_concurrently() {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("node");
        c.args([
            "-e",
            "const b = Buffer.alloc(131072); process.stdout.write(b); process.stderr.write(b);",
        ]);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = std::process::Command::new("/bin/sh");
        c.args([
            "-c",
            "head -c 131072 /dev/zero; head -c 131072 /dev/zero >&2",
        ]);
        c
    };
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let result = run_child(&mut child, &["large"], 10_000, &AtomicBool::new(false)).unwrap();
    assert_eq!(result.len(), 131072);
}
