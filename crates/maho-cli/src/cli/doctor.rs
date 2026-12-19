//! Read-only native diagnostics for configuration, trust, task categories, package integrity,
//! and the per-identity memory runtime size.

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
    path::Path,
};

use memory_core::reflection::{
    HostSweepIdentity, HostSweepOptions, HostSweepResult, HostSweepStep,
    IdentityOrphanSweepOptions, IdentityOrphanSweepReport, StaleLockProbe, StaleLockReaperOptions,
    format_stale_lock_fix_lines, reclaim_dead_owner_locks, run_stale_lock_reaper,
    sweep_host_identities, sweep_identity_orphan_worktrees,
};

use memory_core::retention::{
    ForeignMemoryRuntimeSettings, RetentionHostSweepStepOptions, create_retention_host_sweep_step,
};

use crate::cli::doctor_memory_runtime::doctor_memory_runtime_lines;
fn severity(line: &str) -> bool {
    line.starts_with("FAIL ")
}

#[doc(hidden)]
pub fn package_lines(directory: &Path) -> Vec<String> {
    use sha2::{Digest, Sha256};
    let manifest_path = directory.join("manifest.json");
    if !manifest_path.exists() {
        return vec!["WARN native package: manifest unavailable".into()];
    }
    let manifest: serde_json::Value = match std::fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    {
        Some(manifest) => manifest,
        None => return vec!["FAIL native package: invalid manifest".into()],
    };
    let Some(executables) = manifest
        .get("executables")
        .and_then(serde_json::Value::as_array)
    else {
        return vec!["FAIL native package: executable manifest unavailable".into()];
    };
    let mut lines = Vec::new();
    for executable in executables {
        let Some(path) = executable.get("path").and_then(serde_json::Value::as_str) else {
            lines.push("FAIL native package: executable path missing".into());
            continue;
        };
        let relative = Path::new(path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            lines.push("FAIL native package: executable path escapes package".into());
            continue;
        }
        let expected = executable.get("sha256").and_then(serde_json::Value::as_str);
        let valid = std::fs::read(directory.join(relative))
            .ok()
            .is_some_and(|bytes| {
                let actual = format!("{:x}", Sha256::digest(bytes));
                expected == Some(actual.as_str())
            });
        lines.push(format!(
            "{} native executable: {path}",
            if valid { "PASS" } else { "FAIL" }
        ));
    }
    lines
}

fn env_map() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

fn loaded_config(
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> maho_omo_config_resolution::SenpiOmoConfigResult {
    maho_omo_config_resolution::load_senpi_omo_config(omo_config_core::LoadOmoConfigOptions {
        cwd: Some(cwd.to_string_lossy().into_owned()),
        env: Some(env.clone()),
        ..Default::default()
    })
}

fn config_lines(
    loaded: &maho_omo_config_resolution::SenpiOmoConfigResult,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Vec<String> {
    let home = env.get("HOME").map(String::as_str);
    // The task engine drops an unreadable `agents.<name>.prompt_append` file reference; doctor
    // reports it from the same resolution (omo #9560).
    let prompt_appends = senpi_task::agents::resolve_agent_prompt_appends(
        &loaded.config,
        cwd,
        &loaded.loaded.layers,
        env,
    );
    omo_config_core::omo_config_diagnostic_lines(&loaded.loaded.diagnostics, home)
        .into_iter()
        .chain(prompt_appends.diagnostics.into_iter().map(|diagnostic| {
            format!(
                "config: {}: {}",
                omo_config_core::display_omo_config_path(&diagnostic.path, home),
                diagnostic.message
            )
        }))
        .map(|line| format!("WARN {line}"))
        .collect()
}

fn trust_lines(cwd: &Path, env: &BTreeMap<String, String>, agent_dir: &str) -> Vec<String> {
    let cwd = cwd.to_string_lossy();
    let home = env.get("HOME").map(String::as_str);
    let resources = maho_core::trust_manager::has_trust_requiring_project_resources(&cwd, home);
    if !resources {
        return vec!["PASS project resources: no project-local resources require trust".to_owned()];
    }
    let trust_path = Path::new(agent_dir).join("trust.json");
    let trust = match maho_core::trust_manager::read_trust_file(&trust_path.to_string_lossy()) {
        Ok(data) => maho_core::trust_manager::find_nearest_trust_entry(&data, &cwd)
            .map(|entry| entry.decision),
        Err(_) => {
            return vec![
                "WARN project resources: trust store is invalid or unavailable".to_owned(),
            ];
        }
    };
    match trust {
        Some(true) => vec!["PASS project resources: trusted".to_owned()],
        Some(false) => vec!["FAIL project resources: project is not trusted".to_owned()],
        None => vec!["WARN project resources: trust decision is not recorded".to_owned()],
    }
}

fn ast_grep_lines() -> Vec<String> {
    // Use the MCP server's resolver so doctor reports the binary ast-grep tools will use.
    match omo_utils::ast_grep::resolve_sg_binary_sync(
        &omo_utils::ast_grep::SgResolverOptions::default(),
    ) {
        omo_utils::ast_grep::SgResolution::Found { path, tier } => {
            let layer = match tier {
                omo_utils::ast_grep::SgResolutionTier::EnvOverride => "environment override",
                omo_utils::ast_grep::SgResolutionTier::OmoRuntime => "OMO runtime",
                omo_utils::ast_grep::SgResolutionTier::SkillBin => "skill bin",
                omo_utils::ast_grep::SgResolutionTier::Path => "PATH",
                omo_utils::ast_grep::SgResolutionTier::Homebrew => "Homebrew",
            };
            vec![format!("PASS ast-grep: {path} (found via {layer})")]
        }
        omo_utils::ast_grep::SgResolution::NotFound { error } => {
            // Missing ast-grep only disables its tools; it does not prevent the session working.
            let mut lines = vec![
                "WARN ast-grep: binary unavailable; install ast-grep or configure OMO_AST_GREP_SG_PATH"
                    .to_owned(),
            ];
            lines.extend(
                error
                    .hints
                    .into_iter()
                    .map(|hint| format!("  ast-grep hint: {hint}")),
            );
            lines
        }
    }
}

fn diagnostic_runtime(
    agent_dir: &Path,
    credentials: maho_core::auth_storage::AuthStorageData,
) -> Result<maho_core::model_runtime::ModelRuntime, maho_ai::models::ModelsError> {
    maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(agent_dir.join("models.json")),
            auth_path: Some(agent_dir.join("auth.json")),
            agent_dir: Some(agent_dir.to_path_buf()),
            credentials: Some(std::sync::Arc::new(
                maho_core::auth_storage::AuthStorage::in_memory(credentials),
            )),
            ..Default::default()
        },
    )
}

fn category_lines(config: &serde_json::Value, agent_dir: &str) -> Vec<String> {
    let auth_path = Path::new(agent_dir).join("auth.json");
    // The engine's store reads auth.json with `parse_auth_document`, so pooled entries whose tokens live only in
    // `accounts[]` count as connected exactly as they do for a session.
    let credentials = if auth_path.exists() {
        match std::fs::read_to_string(&auth_path)
            .ok()
            .and_then(|content| {
                maho_core::auth_store_load_error::parse_auth_document(&content).ok()
            }) {
            Some(data) => maho_core::auth_storage::repair_poisoned_pool_slots(&data).0,
            None => return vec!["FAIL credentials: invalid auth storage".to_owned()],
        }
    } else {
        Default::default()
    };
    let runtime = match diagnostic_runtime(Path::new(agent_dir), credentials) {
        Ok(runtime) => runtime,
        Err(error) => {
            return vec![format!(
                "FAIL task categories: could not construct model runtime: {error}"
            )];
        }
    };
    let (runtime, failures) =
        super::extension_providers::register_builtin_extension_providers(runtime, None);
    let registration_failures = failures
        .into_iter()
        .map(|(provider, error)| {
            format!("WARN task categories: could not register provider {provider}: {error}")
        })
        .collect::<Vec<_>>();
    let available = runtime
        .get_models(None)
        .into_iter()
        .filter(|model| runtime.get_provider_auth_status(&model.provider).configured)
        .map(|model| serde_json::json!(model))
        .collect::<Vec<_>>();
    category_coverage(config, available, registration_failures)
}

fn category_coverage(
    config: &serde_json::Value,
    available: Vec<serde_json::Value>,
    registration_failures: Vec<String>,
) -> Vec<String> {
    struct Registry(Vec<serde_json::Value>);
    impl senpi_task::host::SenpiModelRegistry for Registry {
        fn get_available(&self) -> Result<serde_json::Value, senpi_task::host::HostError> {
            Ok(serde_json::Value::Array(self.0.clone()))
        }
        fn find(&self, provider: &str, id: &str) -> Option<serde_json::Value> {
            self.0
                .iter()
                .find(|model| model["provider"] == provider && model["id"] == id)
                .cloned()
        }
    }
    fn unlisted_provider_model(
        chain: &[senpi_task::DelegateFallbackEntry],
        available: &[String],
    ) -> Option<String> {
        let available_models = available.iter().cloned().collect::<indexmap::IndexSet<_>>();
        let deps = delegate_core::DelegateModelResolutionDeps {
            connected_providers: None,
            has_provider_models_cache: true,
            has_connected_providers_cache: true,
            log: None,
        };
        chain.iter().find_map(|rung| {
            let result = delegate_core::resolve_model_for_delegate_task(
                &delegate_core::DelegateModelResolutionInput {
                    fallback_chain: Some(vec![delegate_core::DelegateFallbackEntry {
                        providers: rung.providers.clone(),
                        model: rung.model.clone(),
                        variant: rung.variant.clone(),
                    }]),
                    available_models: available_models.clone(),
                    ..Default::default()
                },
                &deps,
            );
            match result {
                Some(delegate_core::DelegateModelResolutionResult::Resolved(model)) => {
                    Some(model.model)
                }
                _ => None,
            }
        })
    }
    let available_model_names = available
        .iter()
        .filter_map(|model| {
            Some(format!(
                "{}/{}",
                model.get("provider")?.as_str()?,
                model.get("id")?.as_str()?
            ))
        })
        .collect::<Vec<_>>();
    let registry = Registry(available);
    let mut usable = Vec::new();
    let mut unavailable = Vec::new();
    let mut names = senpi_task::category::BUILTIN_CATEGORY_DEFAULTS
        .iter()
        .map(|definition| definition.name.to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    if let Some(custom) = config
        .get("categories")
        .and_then(serde_json::Value::as_object)
    {
        names.extend(custom.keys().cloned());
    }
    for name in &names {
        match senpi_task::category::resolve_category(name, config, &registry, &Default::default()) {
            Ok(senpi_task::category::CategoryResolutionResult::Resolved { .. }) => {
                usable.push(name.clone())
            }
            Ok(senpi_task::category::CategoryResolutionResult::Disabled { .. }) => {}
            Ok(senpi_task::category::CategoryResolutionResult::ModelUnavailable(details)) => {
                let providers = details.missing_providers.unwrap_or_default();
                let unlisted = details
                    .attempted_chain
                    .as_deref()
                    .and_then(|chain| unlisted_provider_model(chain, &available_model_names));
                let notice = if let Some(model) = unlisted {
                    let gateway = model
                        .split_once('/')
                        .map_or(model.as_str(), |(provider, _)| provider);
                    format!(
                        "Category \"{name}\" is unavailable: only {gateway}, which its chain does not list, serves its models, and omo never bills a builtin category to an unlisted provider. Connect one of its providers ({}) with /login <provider>, or opt in with categories.{name}.model = \"{model}\" in omo.json.",
                        providers.join(", ")
                    )
                } else if providers.is_empty() {
                    format!(
                        "Category \"{name}\" has no usable model: your connected providers serve none of its fallback-chain models. Pin categories.{name}.model in omo.json."
                    )
                } else {
                    format!(
                        "Category \"{name}\" has no usable model: none of its fallback-chain providers are connected ({}). Connect one with /login <provider>, or pin categories.{name}.model in omo.json.",
                        providers.join(", ")
                    )
                };
                unavailable.push(notice);
            }
            Ok(senpi_task::category::CategoryResolutionResult::NotFound { .. }) => {}
            Err(_) => return Vec::new(),
        }
    }
    if unavailable.is_empty() && registration_failures.is_empty() {
        vec![format!(
            "PASS task categories: all {} usable with your connected providers",
            usable.len()
        )]
    } else {
        let suffix = if usable.is_empty() {
            String::new()
        } else {
            format!(" ({})", usable.join(", "))
        };
        let mut lines = vec![format!(
            "WARN task categories: {} of {} usable with your connected providers{}",
            usable.len(),
            usable.len() + unavailable.len(),
            suffix
        )];
        lines.extend(registration_failures);
        lines.extend(
            unavailable
                .into_iter()
                .map(|notice| format!("WARN {notice}")),
        );
        lines
    }
}

pub fn doctor_lines(cwd: &Path, env: &BTreeMap<String, String>, agent_dir: &str) -> Vec<String> {
    let loaded = loaded_config(cwd, env);
    let mut lines = config_lines(&loaded, cwd, env);
    lines.extend(trust_lines(cwd, env, agent_dir));
    let now_ms = chrono::Utc::now().timestamp_millis();
    lines.extend(super::doctor_anthropic::anthropic_subscription_lines(
        Path::new(agent_dir),
        env,
        now_ms,
    ));
    lines.extend(category_lines(&loaded.config, agent_dir));
    lines.extend(doctor_memory_runtime_lines(cwd, env, &loaded.config));
    lines.extend(ast_grep_lines());
    lines
}

/// What `mhc doctor --fix` sweeps and with which seams (tests inject the clock and the process table).
pub struct ReflectionLockFixOptions<'a> {
    pub memory_root: &'a Path,
    pub dry_run: bool,
    pub probe: StaleLockProbe<'a>,
}

/// The lines `mhc doctor --fix` prints and whether a step failed (exit code 1).
#[derive(Debug, PartialEq, Eq)]
pub struct ReflectionLockFixResult {
    pub lines: Vec<String>,
    pub failed: bool,
}

fn orphan_lines(identity: &str, report: &IdentityOrphanSweepReport, dry_run: bool) -> Vec<String> {
    if report.skipped.is_some() {
        return Vec::new();
    }
    let verb = if dry_run { "WOULD FIX" } else { "FIXED" };
    let mut lines: Vec<String> = report
        .removed
        .iter()
        .map(|target| format!("{verb} {identity} removed orphan {target}"))
        .collect();
    if dry_run {
        lines.extend(report.kept.iter().map(|entry| {
            format!(
                "KEPT {identity} worktree {} ({})",
                entry.target, entry.reason
            )
        }));
    }
    lines.extend(
        report
            .failed
            .iter()
            .map(|entry| format!("KEPT {identity} orphan {} ({})", entry.target, entry.detail)),
    );
    lines
}

/// `memory.runtime` from the GLOBAL omo config only: the sweep visits identities this process does
/// not host, so another project's layer never decides what is deleted for them.
fn global_memory_runtime_settings() -> Option<ForeignMemoryRuntimeSettings> {
    let env = env_map();
    let home = env.get("HOME").or_else(|| env.get("USERPROFILE"))?;
    let loaded = loaded_config(Path::new(home), &env);
    loaded
        .config
        .get("memory")
        .map(ForeignMemoryRuntimeSettings::from_json)
}

/// `mhc doctor --fix`: one host-wide sweep over every identity that has a `runtime/` (repo or not),
/// resuming at the persisted cursor. Each step is one closure in `steps`; the reaper and the
/// dead-owner lock sweep come first, then the git-backed orphan worktree sweep, which skips an
/// identity without a repo. Further steps join the same pass by being pushed onto `steps`.
pub fn reflection_lock_fix(options: &ReflectionLockFixOptions<'_>) -> ReflectionLockFixResult {
    let dry_run = options.dry_run;
    let failed = Cell::new(false);
    let reap = |identity: &HostSweepIdentity| -> Result<Vec<String>, String> {
        let mut reaper = StaleLockReaperOptions::new(&identity.runtime_dir);
        reaper.probe = options.probe;
        reaper.dry_run = dry_run;
        match run_stale_lock_reaper(&reaper) {
            Ok(report) => {
                let locks = (!dry_run)
                    .then(|| reclaim_dead_owner_locks(&identity.runtime_dir.join("locks")));
                Ok(format_stale_lock_fix_lines(
                    &identity.name,
                    &report,
                    locks.as_ref(),
                ))
            }
            Err(error) => {
                failed.set(true);
                Ok(vec![format!(
                    "FAIL {} reflection lock fix failed: {error}",
                    identity.name
                )])
            }
        }
    };
    let orphans = |identity: &HostSweepIdentity| -> Result<Vec<String>, String> {
        let now_ms = options.probe.now.map_or_else(
            || memory_core::support::time::now_millis() as f64,
            |clock| clock(),
        );
        let sweep = sweep_identity_orphan_worktrees(
            &identity.root,
            &IdentityOrphanSweepOptions { now_ms, dry_run },
        );
        match sweep {
            Ok(report) => Ok(orphan_lines(&identity.name, &report, dry_run)),
            Err(error) => {
                failed.set(true);
                Ok(vec![format!(
                    "FAIL {} orphan worktree sweep failed: {error}",
                    identity.name
                )])
            }
        }
    };
    let retention_settings = global_memory_runtime_settings();
    let retention_now: &dyn Fn() -> i64 = &|| {
        options
            .probe
            .now
            .map_or_else(memory_core::support::time::now_millis, |clock| {
                clock() as i64
            })
    };
    let mut retention_step = create_retention_host_sweep_step(RetentionHostSweepStepOptions {
        settings: retention_settings,
        now: Some(retention_now),
        dry_run,
        ..RetentionHostSweepStepOptions::default()
    });
    let retention = |identity: &HostSweepIdentity| -> Result<Vec<String>, String> {
        let lines = retention_step(identity)?;
        if lines.iter().any(|line| line.starts_with("FAIL ")) {
            failed.set(true);
        }
        Ok(lines)
    };
    let steps: Vec<HostSweepStep<'_>> =
        vec![Box::new(reap), Box::new(orphans), Box::new(retention)];
    let mut sweep = HostSweepOptions::new(options.memory_root);
    sweep.steps = steps;
    sweep.dry_run = dry_run;
    let result = sweep_host_identities(sweep);
    let mut lines = match result {
        Err(error) => {
            failed.set(true);
            vec![format!("FAIL host sweep failed: {error}")]
        }
        Ok(HostSweepResult::Busy) => {
            return ReflectionLockFixResult {
                lines: vec![
                    "INFO another sweep is running on this host; try again when it finishes".into(),
                ],
                failed: false,
            };
        }
        Ok(HostSweepResult::Swept { lines, .. }) => lines,
    };
    if lines.is_empty() {
        lines.push(
            if dry_run {
                "INFO nothing to fix"
            } else {
                "PASS no stale reflection locks"
            }
            .to_owned(),
        );
    }
    ReflectionLockFixResult {
        lines,
        failed: failed.get(),
    }
}

const DOCTOR_USAGE: &str = "Usage: mhc doctor [--fix [--dry-run]]

  --fix              Release reflection locks left behind by runs whose processes died,
                     move a torn active.lock aside, reclaim runtime locks whose owner is gone
                     and remove orphaned reflection worktrees, on every memory identity
  --dry-run          With --fix: print what would change and change nothing";

pub fn run_doctor(args: &[String]) -> Result<i32, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{DOCTOR_USAGE}");
        return Ok(0);
    }
    let mut fix = false;
    let mut dry_run = false;
    for arg in args {
        match arg.as_str() {
            "--fix" => fix = true,
            "--dry-run" => dry_run = true,
            other => return Err(format!("Unknown doctor option: {other}")),
        }
    }
    if dry_run && !fix {
        return Err("--dry-run requires --fix".to_owned());
    }
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let env = env_map();
    if fix {
        let memory_root = memory_core::identity::layout::resolve_memory_root(&env, &cwd);
        let result = reflection_lock_fix(&ReflectionLockFixOptions {
            memory_root: &memory_root,
            dry_run,
            probe: StaleLockProbe::default(),
        });
        println!("{}", result.lines.join("\n"));
        return Ok(i32::from(result.failed));
    }
    let agent_dir_env: HashMap<_, _> = env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let agent_dir = maho_core::config::get_agent_dir_with(
        &cwd.to_string_lossy(),
        env.get("HOME").map(String::as_str).unwrap_or("."),
        &agent_dir_env,
    );
    let lines = doctor_lines(&cwd, &env, &agent_dir);
    let mut lines = lines;
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    lines.extend(package_lines(
        executable
            .parent()
            .ok_or("Executable directory unavailable")?,
    ));
    // The exit code comes from the lines above only; the shared report below is informational.
    let failed = lines.iter().any(|line| severity(line));
    println!("{}", lines.join("\n"));
    println!("\n{}", shared_report_lines(&cwd).join("\n"));
    Ok(i32::from(failed))
}

/// The configuration and model-profile report that `maho-doctor` shares with the MIT build.
/// A model runtime that cannot be created is not a doctor error: the report warns that the model
/// list is unreadable and the cause goes to stderr.
fn shared_report_lines(cwd: &Path) -> Vec<String> {
    let available = maho_doctor::available_models().unwrap_or_else(|error| {
        maho_core::output_guard::maho_write_stderr(&format!(
            "mhc doctor: cannot create the model runtime: {error}\n"
        ));
        None
    });
    maho_doctor::build_report(cwd, &maho_config::process_env(), available.as_deref()).lines
}

#[cfg(test)]
mod routing_tests {
    use super::{category_coverage, diagnostic_runtime};
    use serde_json::json;

    #[test]
    fn doctor_counts_all_nine_builtins_and_only_exact_gpt_lanes() {
        let report = |id| {
            category_coverage(
                &json!({}),
                vec![json!({"provider":"openai", "id": id})],
                vec![],
            )
        };
        assert_eq!(
            report("gpt-6.3-astra")[0],
            "WARN task categories: 2 of 10 usable with your connected providers (deep-high, ultrabrain)"
        );
        assert_eq!(
            report("gpt-6.2-astra")[0],
            "WARN task categories: 2 of 9 usable with your connected providers (deep, ultrabrain)"
        );
        assert_eq!(
            report("gpt-6.2-sol")[0],
            "WARN task categories: 1 of 9 usable with your connected providers (unspecified-low)"
        );
        assert!(report("gpt-6.2-sol-fast")[0].starts_with("WARN task categories: 0 of 9 "));
    }

    #[tokio::test]
    async fn diagnostic_runtime_resolves_credentials_relative_to_the_selected_auth_file() {
        let agent = tempfile::tempdir().expect("agent");
        let auth_path = agent.path().join("auth.json");
        let document = json!({"openai":{"type":"api_key","key":{"$file":"key.txt"}}});
        let auth = serde_json::to_string(&document).unwrap();
        std::fs::write(&auth_path, &auth).unwrap();
        std::fs::write(agent.path().join("key.txt"), "fixture-key").unwrap();
        let credentials = maho_core::auth_store_load_error::parse_auth_document(&auth).unwrap();
        let runtime = diagnostic_runtime(agent.path(), credentials).unwrap();
        let resolved = runtime.get_auth("openai").await.unwrap().unwrap();
        assert_eq!(resolved.auth.api_key.as_deref(), Some("fixture-key"));
        assert_eq!(std::fs::read_to_string(auth_path).unwrap(), auth);
    }
}
