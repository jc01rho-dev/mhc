//! Integration tests for evidence retention config resolution and session-start sweep logging
//! (omo #10799, up:bd0d4c7524, 1e03245586).

use crate::support::{RecordingLogger, logger_entries};
use filetime::FileTime;
use maho_ext_api::ComponentLogger;
use maho_omo_ulw_loop::evidence_retention::{
    DEFAULT_RETENTION_DAYS, retention_days, sweep_project_with,
};
use omo_config_core::{LoadOmoConfigOptions, OmoConfigEnv, load_omo_config};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(86_400);

fn load_project(config: Option<&str>) -> omo_config_core::LoadOmoConfigResult {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().canonicalize().expect("canonical");
    let project = home.join("project");
    std::fs::create_dir_all(project.join(".omo")).expect("mkdir");
    if let Some(text) = config {
        std::fs::write(project.join(".omo/omo.jsonc"), text).expect("config");
    }
    let mut env = OmoConfigEnv::new();
    env.insert("HOME".into(), home.to_string_lossy().into_owned());
    load_omo_config(&LoadOmoConfigOptions {
        cwd: Some(project.to_string_lossy().into_owned()),
        env: Some(env),
        ..Default::default()
    })
}

fn age(path: &Path, now: SystemTime, days: u64) {
    let at = FileTime::from_system_time(now - DAY * u32::try_from(days).expect("days"));
    filetime::set_file_mtime(path, at).expect("set mtime");
}

#[test]
fn retention_days_defaults_to_thirty_and_reads_the_evidence_section() {
    assert_eq!(
        retention_days(&load_project(None)),
        Ok(DEFAULT_RETENTION_DAYS)
    );
    assert_eq!(
        retention_days(&load_project(Some(
            r#"{"evidence": {"retention_days": 7}}"#
        ))),
        Ok(7)
    );
    assert_eq!(
        retention_days(&load_project(Some(
            r#"{"evidence": {"retention_days": 0}}"#
        ))),
        Ok(0)
    );
}

#[test]
fn retention_days_refuses_a_config_that_did_not_load_instead_of_using_the_default() {
    let parse_error = load_project(Some(r#"{"evidence": {"retention_days": 7"#));
    assert!(retention_days(&parse_error).is_err());

    let invalid_value = load_project(Some(r#"{"evidence": {"retention_days": -1}}"#));
    assert!(retention_days(&invalid_value).is_err());
}

#[test]
fn sweep_project_skips_and_warns_when_config_is_unreadable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().canonicalize().expect("canonical");
    let project = home.join("project");
    let old = project.join(".omo/evidence/20250101-expired");
    std::fs::create_dir_all(&old).expect("mkdir");
    let now = SystemTime::now();
    std::fs::write(old.join("log.txt"), "old\n").expect("write");
    age(&old.join("log.txt"), now, 400);
    age(&old, now, 400);
    std::fs::write(
        project.join(".omo/omo.jsonc"),
        r#"{"evidence": {"retention_days": 0}, "task":"#,
    )
    .expect("broken config");

    let mut env = OmoConfigEnv::new();
    env.insert("HOME".into(), home.to_string_lossy().into_owned());
    let logger = Arc::new(RecordingLogger::default());
    let outcome = sweep_project_with(
        &project,
        &env,
        Some(home.clone()),
        now,
        Some(logger.as_ref() as &dyn ComponentLogger),
    );

    assert!(outcome.is_none());
    assert!(old.exists());
    let entries = logger_entries(&logger);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "warn");
    assert!(
        entries[0]
            .1
            .starts_with("evidence retention skipped: configuration unreadable:"),
        "{:?}",
        entries[0]
    );
}

#[test]
fn sweep_project_removes_expired_folders_and_logs_info() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().canonicalize().expect("canonical");
    let project = home.join("project");
    let old = project.join(".omo/evidence/20250101-expired");
    std::fs::create_dir_all(&old).expect("mkdir");
    let now = SystemTime::now();
    std::fs::write(old.join("log.txt"), "old\n").expect("write");
    age(&old.join("log.txt"), now, 40);
    age(&old, now, 40);
    std::fs::write(
        project.join(".omo/omo.jsonc"),
        r#"{"evidence": {"retention_days": 14}}"#,
    )
    .expect("config");

    let mut env = OmoConfigEnv::new();
    env.insert("HOME".into(), home.to_string_lossy().into_owned());
    let logger = Arc::new(RecordingLogger::default());
    let outcome = sweep_project_with(
        &project,
        &env,
        Some(home.clone()),
        now,
        Some(logger.as_ref() as &dyn ComponentLogger),
    )
    .expect("swept");

    assert!(!old.exists());
    assert_eq!(outcome.removed, [".omo/evidence/20250101-expired"]);
    let entries = logger_entries(&logger);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "info");
    assert_eq!(entries[0].1, "evidence retention removed expired folders");
}
