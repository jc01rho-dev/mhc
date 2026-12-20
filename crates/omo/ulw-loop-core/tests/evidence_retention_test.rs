//! Given/when/then tests for the `.omo/evidence` retention sweep (omo #10799, up:bd0d4c7524).

use filetime::FileTime;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use ulw_loop_core::evidence_retention::{SweepResult, sweep_expired_evidence};

const DAY: Duration = Duration::from_secs(86_400);

fn now() -> SystemTime {
    SystemTime::now()
}

fn age(path: &Path, days: u64) {
    let at = FileTime::from_system_time(now() - DAY * u32::try_from(days).expect("days"));
    filetime::set_file_mtime(path, at).expect("set mtime");
}

struct Repo {
    _dir: tempfile::TempDir,
    sandbox: PathBuf,
    root: PathBuf,
    evidence: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let sandbox = dir.path().canonicalize().expect("canonical");
        let root = sandbox.join("repo");
        let evidence = root.join(".omo").join("evidence");
        std::fs::create_dir_all(&evidence).expect("mkdir");
        std::fs::write(evidence.join(".gitignore"), "*\n").expect("gitignore");
        Self {
            _dir: dir,
            sandbox,
            root,
            evidence,
        }
    }

    /// A folder under `.omo/evidence` holding `files` (name, age in days), itself `days` old.
    fn folder(&self, relative: &str, days: u64, files: &[(&str, u64)]) -> PathBuf {
        let dir = self.evidence.join(relative);
        std::fs::create_dir_all(&dir).expect("mkdir");
        for (name, file_days) in files {
            std::fs::write(dir.join(name), "evidence\n").expect("write");
            age(&dir.join(name), *file_days);
        }
        age(&dir, days);
        dir
    }

    fn sweep(&self, retention_days: u64) -> SweepResult {
        sweep_expired_evidence(&self.root, retention_days, now(), &[])
    }
}

#[test]
fn removes_a_folder_whose_newest_file_is_older_than_the_retention_period() {
    let repo = Repo::new();
    let old = repo.folder("20261001-old-change", 40, &[("log.txt", 40)]);

    let result = repo.sweep(30);

    assert!(!old.exists());
    assert_eq!(result.removed, [".omo/evidence/20261001-old-change"]);
    assert!(result.failed.is_empty());
    assert!(repo.evidence.join(".gitignore").exists());
}

#[test]
fn keeps_a_recent_folder_and_an_old_folder_that_still_holds_one_recent_file() {
    let repo = Repo::new();
    let recent = repo.folder("20261125-recent", 5, &[("log.txt", 5)]);
    let mixed = repo.folder("20261001-mixed", 40, &[("old.txt", 40), ("new.txt", 2)]);

    let result = repo.sweep(30);

    assert!(recent.exists());
    assert!(mixed.exists());
    assert_eq!(result, SweepResult::default());
}

#[test]
fn ages_each_ulw_loop_session_folder_on_its_own() {
    let repo = Repo::new();
    let stale = repo.folder("ulw/stale-session/G001/a1", 45, &[("log.txt", 45)]);
    age(&repo.evidence.join("ulw/stale-session/G001"), 45);
    age(&repo.evidence.join("ulw/stale-session"), 45);
    let live = repo.folder("ulw/live-session/G001/a1", 1, &[("log.txt", 1)]);

    let result = repo.sweep(30);

    assert!(!repo.evidence.join("ulw/stale-session").exists());
    assert!(!stale.exists());
    assert!(live.exists());
    assert_eq!(result.removed, [".omo/evidence/ulw/stale-session"]);
}

#[test]
fn keeps_everything_when_retention_is_zero() {
    let repo = Repo::new();
    let ancient = repo.folder("20200101-ancient", 2000, &[("log.txt", 2000)]);

    let result = repo.sweep(0);

    assert!(ancient.exists());
    assert_eq!(result, SweepResult::default());
}

#[test]
fn never_sweeps_the_home_directory_or_a_directory_that_contains_it() {
    let repo = Repo::new();
    let ancient = repo.folder("20200101-ancient", 2000, &[("log.txt", 2000)]);

    let as_home = sweep_expired_evidence(&repo.root, 30, now(), std::slice::from_ref(&repo.root));
    let above_home =
        sweep_expired_evidence(&repo.root, 30, now(), &[repo.root.join("users").join("me")]);

    assert!(ancient.exists());
    assert_eq!(as_home, SweepResult::default());
    assert_eq!(above_home, SweepResult::default());
}

#[test]
fn still_sweeps_a_project_that_lives_under_the_home_directory() {
    let repo = Repo::new();
    let old = repo.folder("20261001-old-change", 40, &[("log.txt", 40)]);

    let result = sweep_expired_evidence(&repo.root, 30, now(), std::slice::from_ref(&repo.sandbox));

    assert!(!old.exists());
    assert_eq!(result.removed, [".omo/evidence/20261001-old-change"]);
}

#[test]
fn does_nothing_in_a_project_without_omo_evidence() {
    let repo = Repo::new();
    std::fs::remove_dir_all(repo.root.join(".omo")).expect("rm");

    assert_eq!(repo.sweep(30), SweepResult::default());
}

#[cfg(unix)]
#[test]
fn never_follows_or_deletes_through_a_symlink_that_points_outside_the_evidence_root() {
    use std::os::unix::fs::symlink;

    let repo = Repo::new();
    let outside = repo.sandbox.join("outside");
    std::fs::create_dir(&outside).expect("mkdir");
    std::fs::write(outside.join("precious.txt"), "keep me\n").expect("write");
    age(&outside.join("precious.txt"), 400);
    age(&outside, 400);
    let top_link = repo.evidence.join("linked-out");
    symlink(&outside, &top_link).expect("top link");
    let holder = repo.folder("20260901-holder", 90, &[]);
    let inner_link = holder.join("out");
    symlink(&outside, &inner_link).expect("inner link");
    let at = FileTime::from_system_time(now() - DAY * 90);
    filetime::set_symlink_file_times(&inner_link, at, at).expect("link time");
    age(&holder, 90);

    let result = repo.sweep(30);

    assert!(outside.join("precious.txt").exists());
    assert!(top_link.symlink_metadata().is_ok());
    assert!(!holder.exists());
    assert_eq!(result.removed, [".omo/evidence/20260901-holder"]);
}

#[cfg(unix)]
#[test]
fn leaves_everything_alone_when_omo_evidence_itself_is_a_symlink() {
    use std::os::unix::fs::symlink;

    let repo = Repo::new();
    let outside = repo.sandbox.join("elsewhere");
    let foreign = outside.join("20260101-foreign");
    std::fs::create_dir_all(&foreign).expect("mkdir");
    std::fs::write(foreign.join("data.txt"), "x\n").expect("write");
    age(&foreign.join("data.txt"), 300);
    age(&foreign, 300);
    std::fs::remove_dir_all(&repo.evidence).expect("rm");
    symlink(&outside, &repo.evidence).expect("link");

    let result = repo.sweep(30);

    assert!(foreign.join("data.txt").exists());
    assert_eq!(result, SweepResult::default());
}

#[cfg(unix)]
#[test]
fn recognizes_the_home_directory_through_a_symlinked_path_form() {
    use std::os::unix::fs::symlink;

    let repo = Repo::new();
    let ancient = repo.folder("20200101-ancient", 2000, &[("log.txt", 2000)]);
    let linked_home = repo.sandbox.join("linked-home");
    symlink(&repo.root, &linked_home).expect("link");

    let via_link =
        sweep_expired_evidence(&linked_home, 30, now(), std::slice::from_ref(&repo.root));
    let to_link = sweep_expired_evidence(&repo.root, 30, now(), &[linked_home]);

    assert!(ancient.exists());
    assert_eq!(via_link, SweepResult::default());
    assert_eq!(to_link, SweepResult::default());
}
