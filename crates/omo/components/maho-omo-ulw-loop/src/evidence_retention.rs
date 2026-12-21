//! Session-start retention sweep for `.omo/evidence/` (omo #10799, up:bd0d4c7524, 1e03245586).

use maho_ext_api::ComponentLogger;
use omo_config_core::{
    LoadOmoConfigOptions, LoadOmoConfigResult, OmoConfigEnv, load_omo_config, process_env,
    resolve_evidence_retention_days,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use ulw_loop_core::evidence_retention::{SweepResult, sweep_expired_evidence};

pub use omo_config_core::DEFAULT_EVIDENCE_RETENTION_DAYS as DEFAULT_RETENTION_DAYS;

pub fn retention_days(loaded: &LoadOmoConfigResult) -> Result<u64, String> {
    resolve_evidence_retention_days(loaded)
}

pub fn default_home_dirs(env: &OmoConfigEnv, account_home: Option<PathBuf>) -> Vec<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(|key| env.get(key))
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .chain(account_home.filter(|dir| !dir.as_os_str().is_empty()))
        .collect()
}

/// Sweeps expired `.omo/evidence/` folders for `cwd` using the live process environment and OS
/// account home.
pub fn sweep_project(cwd: &Path, logger: Option<&dyn ComponentLogger>) {
    let env = process_env();
    let account_home = omo_config_core::internal::posix_path::account_home_dir();
    let account_home = (!account_home.is_empty()).then(|| PathBuf::from(account_home));
    sweep_project_with(cwd, &env, account_home, SystemTime::now(), logger);
}

/// Injectable form of [`sweep_project`] for deterministic tests.
pub fn sweep_project_with(
    cwd: &Path,
    env: &OmoConfigEnv,
    account_home: Option<PathBuf>,
    now: SystemTime,
    logger: Option<&dyn ComponentLogger>,
) -> Option<SweepResult> {
    let loaded = load_omo_config(&LoadOmoConfigOptions {
        cwd: Some(cwd.to_string_lossy().into_owned()),
        env: Some(env.clone()),
        ..Default::default()
    });
    let days = match retention_days(&loaded) {
        Ok(days) => days,
        Err(error) => {
            warn(
                logger,
                &format!("evidence retention skipped: configuration unreadable: {error}"),
            );
            return None;
        }
    };
    let home_dirs = default_home_dirs(env, account_home);
    let result = sweep_expired_evidence(cwd, days, now, &home_dirs);
    if !result.removed.is_empty()
        && let Some(logger) = logger
    {
        logger.info(
            "evidence retention removed expired folders",
            Some(&json!({"retentionDays": days, "removed": result.removed})),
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
    Some(result)
}

fn warn(logger: Option<&dyn ComponentLogger>, message: &str) {
    match logger {
        Some(logger) => logger.warn(message, None),
        None => maho_ext_api::diagnostic(message),
    }
}
