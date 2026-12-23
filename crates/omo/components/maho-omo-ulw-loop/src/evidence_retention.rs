//! Session-start retention for the project's `.omo/evidence/` (omo #10799).
//!
//! Port of omo-senpi `components/evidence-retention/index.ts` (`3a3e336c01`, `42799a27b7`) and the
//! Codex `ulw-execute-continuation` SessionStart `evidence-retention-hook.ts`: the sweep itself is
//! ulw-loop's (`ulw_loop_core::evidence_retention`), the setting is
//! `omo_config_core::resolve_evidence_retention_days`, and this module runs it once per session
//! start from the `ulw-loop` component's SessionStart hook, off the session-start critical path.

use std::path::Path;
use std::time::SystemTime;

use maho_ext_api::ComponentLogger;
use omo_config_core::{
    LoadOmoConfigOptions, OmoConfigEnv, load_omo_config, resolve_evidence_retention_days,
};
use ulw_loop_core::evidence_retention::{
    EvidenceRetentionOptions, default_home_dirs, sweep_expired_evidence,
};

/// `HOME`, `USERPROFILE` from the load's env plus the operating-system account home, the same home
/// set the upstream sweep refuses to sweep (`defaultHomeDirs`).
pub fn session_home_dirs(env: &OmoConfigEnv) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(|key| env.get(key))
        .filter(|dir| !dir.is_empty())
        .map(|dir| std::path::PathBuf::from(dir.as_str()))
        .collect();
    let account = omo_config_core::internal::posix_path::account_home_dir();
    if !account.is_empty() {
        dirs.push(std::path::PathBuf::from(account));
    }
    if dirs.is_empty() {
        dirs = default_home_dirs();
    }
    dirs
}

/// Runs the sweep for the session at `cwd`: reads `evidence.retention_days` from the plain
/// `load_omo_config` view (so model-reference diagnostics never block retention), skips the sweep
/// with a warning when the load dropped a file or a value, and logs every removal.
pub fn sweep_session_evidence(
    cwd: &Path,
    env: &OmoConfigEnv,
    now: SystemTime,
    logger: Option<&dyn ComponentLogger>,
) {
    let loaded = load_omo_config(&LoadOmoConfigOptions {
        cwd: Some(cwd.to_string_lossy().into_owned()),
        env: Some(env.clone()),
        harness: Some("native".into()),
        ..Default::default()
    });
    let retention_days = match resolve_evidence_retention_days(&loaded) {
        Ok(days) => days,
        Err(error) => {
            warn(
                logger,
                &format!("evidence retention skipped: configuration unreadable: {error}"),
            );
            return;
        }
    };
    let result = sweep_expired_evidence(
        cwd,
        &EvidenceRetentionOptions::new(retention_days, now).with_home_dirs(session_home_dirs(env)),
    );
    if !result.removed.is_empty()
        && let Some(logger) = logger
    {
        logger.info(
            "evidence retention removed expired folders",
            Some(&serde_json::json!({"retentionDays": retention_days, "removed": result.removed})),
        );
    }
    for failure in &result.failed {
        warn(
            logger,
            &format!(
                "evidence retention could not remove {}: {}",
                failure.path, failure.message
            ),
        );
    }
}

fn warn(logger: Option<&dyn ComponentLogger>, message: &str) {
    match logger {
        Some(logger) => logger.warn(message, None),
        None => maho_ext_api::diagnostic(message),
    }
}
