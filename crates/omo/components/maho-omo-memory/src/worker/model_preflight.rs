use super::memory_model_attempts::ReflectionModelCandidate;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};
pub const PREFLIGHT_TIMEOUT_MS: u64 = 10_000;
pub const CATALOG_CACHE_TTL_MS: i64 = 120_000;
pub const MODEL_LIST_ARGS: [&str; 5] = [
    "--no-extensions",
    "--no-skills",
    "--no-prompt-templates",
    "--no-context-files",
    "--list-models",
];
pub const EXTENSION_MODEL_LIST_ARGS: [&str; 4] = [
    "--no-skills",
    "--no-prompt-templates",
    "--no-context-files",
    "--list-models",
];
#[derive(Clone, Debug)]
pub struct Launcher {
    pub command: String,
    pub prefix_args: Vec<String>,
}
pub struct ConfigSource {
    pub path: PathBuf,
    pub exists: bool,
}
#[derive(Debug)]
pub enum PreflightResult {
    Filtered {
        candidates: Vec<ReflectionModelCandidate>,
        rejected: Vec<String>,
    },
    NoneVisible {
        rejected: Vec<String>,
    },
    Unavailable {
        candidates: Vec<ReflectionModelCandidate>,
    },
}
#[derive(Default)]
pub struct ModelPreflight {
    cache: BTreeMap<String, CatalogCacheEntry>,
}
/// Upstream `CatalogCacheEntry`: the config fingerprint the cached catalog was probed under, the
/// probe time and the visible model ids.
struct CatalogCacheEntry {
    fingerprint: Vec<Option<SystemTime>>,
    probed_at: i64,
    visible: BTreeSet<String>,
}
/// What one child model probe reads: the launcher, the child env, the config files that bound
/// the cache and the clock/deadline it runs under.
pub struct Probe<'a> {
    pub launch: &'a Launcher,
    pub env: &'a BTreeMap<String, String>,
    pub sources: &'a [ConfigSource],
    pub now: i64,
    pub timeout_ms: u64,
}
impl ModelPreflight {
    async fn visible_models(
        &mut self,
        probe: &Probe<'_>,
        extensions: bool,
        bypass_cache: bool,
    ) -> Result<BTreeSet<String>, String> {
        // Upstream `modelCatalogFingerprint`: every source contributes its mtime, `None` when it is
        // absent or cannot be statted; the cache key names only the source paths, so an edited file
        // replaces the same entry instead of accumulating one entry per mtime.
        let fingerprint: Vec<Option<SystemTime>> = probe
            .sources
            .iter()
            .map(|source| {
                if !source.exists {
                    return None;
                }
                std::fs::metadata(&source.path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
            })
            .collect();
        let source_paths: Vec<&std::path::Path> = probe
            .sources
            .iter()
            .map(|source| source.path.as_path())
            .collect();
        let key = format!(
            "{extensions}:{:?}:{:?}:{source_paths:?}",
            probe.launch.command, probe.launch.prefix_args
        );
        if !bypass_cache
            && let Some(cached) = self.cache.get(&key)
            && cached.fingerprint == fingerprint
            && probe.now.saturating_sub(cached.probed_at) < CATALOG_CACHE_TTL_MS
        {
            return Ok(cached.visible.clone());
        }
        let visible =
            probe_child_models_mode(probe.launch, probe.env, probe.timeout_ms, extensions).await?;
        self.cache.insert(
            key,
            CatalogCacheEntry {
                fingerprint,
                probed_at: probe.now,
                visible: visible.clone(),
            },
        );
        Ok(visible)
    }
    async fn visible_catalogs(
        &mut self,
        candidates: &[ReflectionModelCandidate],
        probe: &Probe<'_>,
        bypass_cache: bool,
    ) -> Result<(BTreeSet<String>, BTreeSet<String>, Option<String>), String> {
        let core = self.visible_models(probe, false, bypass_cache).await?;
        if candidates
            .iter()
            .all(|candidate| core.contains(&candidate.model))
        {
            return Ok((core, BTreeSet::new(), None));
        }
        let (extended, warning) = match self.visible_models(probe, true, bypass_cache).await {
            Ok(models) => (models, None),
            Err(error) => (
                BTreeSet::new(),
                Some(format!(
                    "memory child model preflight with extensions failed; extension-registered models stay unrouted: {error}"
                )),
            ),
        };
        Ok((core, extended, warning))
    }
    pub async fn preflight(
        &mut self,
        candidates: &[ReflectionModelCandidate],
        launch: &Launcher,
        env: &BTreeMap<String, String>,
        sources: &[ConfigSource],
        now: i64,
        timeout_ms: u64,
    ) -> (PreflightResult, Option<String>) {
        let probe = Probe {
            launch,
            env,
            sources,
            now,
            timeout_ms,
        };
        self.preflight_with_catalog(candidates, &probe, None).await
    }
    /// Confirm a candidate both child catalogs omit against one parent catalog refresh before
    /// leaving it rejected (omo #16732): an extension persists its refreshed catalog where the
    /// extension-loading child reads it.
    pub async fn preflight_with_catalog(
        &mut self,
        candidates: &[ReflectionModelCandidate],
        probe: &Probe<'_>,
        catalog: Option<&std::sync::Arc<dyn senpi_task::senpi::RefreshableModelCatalog>>,
    ) -> (PreflightResult, Option<String>) {
        let mut warnings: Vec<String> = Vec::new();
        let (mut core, mut extended, mut ext_warning) = match self
            .visible_catalogs(candidates, probe, false)
            .await
        {
            Ok(catalogs) => catalogs,
            Err(error) => {
                return (
                    PreflightResult::Unavailable {
                        candidates: candidates.to_vec(),
                    },
                    Some(format!(
                        "memory child model preflight failed; falling back to reactive model retries: {error}"
                    )),
                );
            }
        };
        let missed = candidates.iter().any(|candidate| {
            !core.contains(&candidate.model) && !extended.contains(&candidate.model)
        });
        if missed && let Some(catalog) = catalog {
            let offline = ["OMO_OFFLINE", "SENPI_OFFLINE", "PI_OFFLINE"]
                .iter()
                .any(|name| {
                    probe.env.get(*name).is_some_and(|value| {
                        let trimmed = value.trim();
                        !trimmed.is_empty()
                            && !matches!(trimmed.to_ascii_lowercase().as_str(), "0" | "false")
                    })
                });
            let refresh_catalog = std::sync::Arc::clone(catalog);
            let options = senpi_task::host::CatalogRefreshOptions {
                allow_network: !offline,
                force: true,
            };
            match tokio::task::spawn_blocking(move || refresh_catalog.refresh_catalog(options))
                .await
            {
                Ok(Ok(report)) if !report.errors.is_empty() => {
                    let detail = report
                        .errors
                        .iter()
                        .map(|(provider, message)| format!("{provider}: {message}"))
                        .collect::<Vec<_>>()
                        .join("; ");
                    warnings.push(format!(
                        "model catalog refresh failed for some providers; their stored catalogs decide the re-check: {detail}"
                    ));
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    warnings.push(format!(
                        "model catalog refresh failed; the stored catalog decides the re-check: {error}"
                    ));
                }
                Err(error) => {
                    warnings.push(format!(
                        "model catalog refresh task failed; the stored catalog decides the re-check: {error}"
                    ));
                }
            }
            match self.visible_catalogs(candidates, probe, true).await {
                Ok(refreshed) => {
                    core = refreshed.0;
                    extended = refreshed.1;
                    ext_warning = refreshed.2;
                }
                Err(error) => {
                    warnings.push(format!(
                        "memory child model preflight failed; falling back to reactive model retries: {error}"
                    ));
                    return (
                        PreflightResult::Unavailable {
                            candidates: candidates.to_vec(),
                        },
                        Some(warnings.join("\n")),
                    );
                }
            }
        }
        if let Some(warning) = ext_warning {
            warnings.push(warning);
        }
        let warning = (!warnings.is_empty()).then(|| warnings.join("\n"));
        if candidates
            .iter()
            .all(|candidate| core.contains(&candidate.model))
        {
            return (
                PreflightResult::Filtered {
                    candidates: candidates.to_vec(),
                    rejected: vec![],
                },
                warning,
            );
        }
        let filtered: Vec<_> = candidates
            .iter()
            .filter_map(|candidate| {
                if core.contains(&candidate.model) {
                    Some(candidate.clone())
                } else if extended.contains(&candidate.model) {
                    let mut candidate = candidate.clone();
                    candidate.load_extensions = Some(true);
                    Some(candidate)
                } else {
                    None
                }
            })
            .collect();
        let rejected = candidates
            .iter()
            .filter(|candidate| {
                !core.contains(&candidate.model) && !extended.contains(&candidate.model)
            })
            .map(|candidate| candidate.model.clone())
            .collect();
        if filtered.is_empty() {
            let candidates = candidates
                .iter()
                .cloned()
                .map(|mut candidate| {
                    candidate.load_extensions = Some(true);
                    candidate
                })
                .collect();
            warnings.push(
                "memory child model catalog omits every candidate; falling back to reactive model retries"
                    .into(),
            );
            return (
                PreflightResult::Unavailable { candidates },
                Some(warnings.join("\n")),
            );
        }
        (
            PreflightResult::Filtered {
                candidates: filtered,
                rejected,
            },
            warning,
        )
    }
}
pub async fn probe_child_models(
    launch: &Launcher,
    env: &BTreeMap<String, String>,
    timeout_ms: u64,
) -> Result<BTreeSet<String>, String> {
    probe_child_models_mode(launch, env, timeout_ms, false).await
}
async fn probe_child_models_mode(
    launch: &Launcher,
    env: &BTreeMap<String, String>,
    timeout_ms: u64,
    extensions: bool,
) -> Result<BTreeSet<String>, String> {
    let mut command = tokio::process::Command::new(&launch.command);
    command
        .args(&launch.prefix_args)
        .args(if extensions {
            &EXTENSION_MODEL_LIST_ARGS[..]
        } else {
            &MODEL_LIST_ARGS[..]
        })
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    for key in ["SystemRoot", "PATH", "PATHEXT"] {
        if let Some(val) = std::env::var_os(key).filter(|_| !env.contains_key(key)) {
            command.env(key, val);
        }
    }
    if extensions {
        command.env("OMO_SENPI_DISABLED", "1");
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    // Held until the child is reaped, so a host exit before the deadline still ends it and the
    // exit hook never signals a pid this probe no longer owns.
    let mut registration = child.id().map(ProbeRegistration::register);
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let collected = {
        let run = async {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let wait_and_unregister = async {
                let status = child.wait().await;
                // Unregister as soon as the child is reaped so a grandchild keeping pipes open
                // cannot leave a reused PID in `LIVE_PROBES`.
                drop(registration.take());
                status
            };
            let (status, read_stdout, read_stderr) = tokio::join!(
                wait_and_unregister,
                read_pipe(stdout_pipe.as_mut(), &mut stdout),
                read_pipe(stderr_pipe.as_mut(), &mut stderr),
            );
            read_stdout?;
            read_stderr?;
            Ok::<_, std::io::Error>((status?, stdout, stderr))
        };
        tokio::time::timeout(Duration::from_millis(timeout_ms), run).await
    };
    let (status, stdout, stderr) = match collected {
        Ok(collected) => collected.map_err(|e| e.to_string())?,
        Err(_) => {
            // The deadline kills the child and reaps it; a grandchild holding the pipes is not awaited.
            let _ = child.start_kill();
            let _ = child.wait().await;
            drop(registration.take());
            return Err(format!(
                "model catalog probe timed out after {timeout_ms}ms"
            ));
        }
    };
    let output = std::process::Output {
        status,
        stdout,
        stderr,
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let code = output
            .status
            .code()
            .map_or_else(|| "null".into(), |code| code.to_string());
        return Err(format!(
            "model catalog probe exited with code {code}: {detail}"
        ));
    }
    let models = parse_model_catalog(&String::from_utf8_lossy(&output.stdout));
    if models.is_empty() {
        return Err("model catalog probe returned no parseable model ids".into());
    }
    Ok(models)
}
async fn read_pipe<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<&mut R>,
    buffer: &mut Vec<u8>,
) -> std::io::Result<()> {
    if let Some(pipe) = pipe {
        tokio::io::AsyncReadExt::read_to_end(pipe, buffer).await?;
    }
    Ok(())
}

/// Catalog probe children still running, by registration. omo `process.once("exit", killChild)`: a reserved
/// reflection may outlive the session that triggered it, and an explicit host exit drops no future, so
/// `kill_on_drop` alone would leave the probe behind.
static LIVE_PROBES: Mutex<BTreeMap<u64, u32>> = Mutex::new(BTreeMap::new());
static NEXT_PROBE: AtomicU64 = AtomicU64::new(0);

struct ProbeRegistration(u64);

impl ProbeRegistration {
    fn register(pid: u32) -> Self {
        let id = NEXT_PROBE.fetch_add(1, Ordering::Relaxed);
        LIVE_PROBES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, pid);
        Self(id)
    }
}

impl Drop for ProbeRegistration {
    fn drop(&mut self) {
        LIVE_PROBES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// The host's exit hook: SIGKILL every catalog probe child still running. Call it on the explicit
/// host exit path, right before `std::process::exit`.
pub fn kill_catalog_probes_at_exit() {
    kill_catalog_probes_matching(|_| true);
}

fn kill_catalog_probes_matching(selected: impl Fn(u32) -> bool) {
    let pids: Vec<u32> = LIVE_PROBES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .copied()
        .filter(|pid| selected(*pid))
        .collect();
    for pid in pids {
        kill_probe(pid);
    }
}

#[cfg(unix)]
fn kill_probe(pid: u32) {
    if let Ok(pid) = i32::try_from(pid) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

#[cfg(not(unix))]
fn kill_probe(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

pub fn parse_model_catalog(output: &str) -> BTreeSet<String> {
    let mut clean = String::new();
    let mut chars = output.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            clean.push(ch);
        }
    }
    let lines: Vec<_> = clean
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let columns = |line: &str| -> Vec<String> {
        let mut result = Vec::new();
        let mut part = String::new();
        let mut spaces = 0;
        for ch in line.chars() {
            if ch.is_whitespace() {
                spaces += 1;
            } else {
                if spaces >= 2 {
                    result.push(std::mem::take(&mut part));
                } else if spaces == 1 {
                    part.push(' ');
                }
                spaces = 0;
                part.push(ch);
            }
        }
        result.push(part);
        result
    };
    if let Some(header) = lines.iter().position(|line| {
        let c = columns(line);
        c.len() >= 2 && c[0].eq_ignore_ascii_case("provider") && c[1].eq_ignore_ascii_case("model")
    }) {
        lines[header + 1..]
            .iter()
            .filter_map(|line| {
                let c = columns(line);
                if c.len() < 2
                    || c[0].is_empty()
                    || c[0].contains('/')
                    || c[0].chars().any(char::is_whitespace)
                    || c[1].is_empty()
                    || c[1].chars().any(char::is_whitespace)
                {
                    None
                } else {
                    Some(format!("{}/{}", c[0], c[1]))
                }
            })
            .collect()
    } else {
        lines
            .into_iter()
            .filter(|s| {
                s.split_once('/')
                    .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())
                    && !s.chars().any(char::is_whitespace)
            })
            .map(str::to_owned)
            .collect()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn extension_catalog_routes_in_order_and_disables_omo_only_in_probe() {
        let launch = if cfg!(windows) {
            Launcher{command:"node".into(),prefix_args:vec!["-e".into(),"const args=process.argv; if(args.includes('--no-extensions')){if(process.env.OMO_SENPI_DISABLED)process.exit(8);console.log('builtin/fallback');}else{if(process.env.OMO_SENPI_DISABLED!=='1')process.exit(9);console.log('extension-only/primary\\nbuiltin/fallback');}".into(),"--".into()]}
        } else {
            Launcher{command:"/bin/sh".into(),prefix_args:vec!["-c".into(),"if [ \"$1\" = --no-extensions ]; then [ -z \"$OMO_SENPI_DISABLED\" ] || exit 8; printf 'builtin/fallback\\n'; else [ \"$OMO_SENPI_DISABLED\" = 1 ] || exit 9; printf 'extension-only/primary\\nbuiltin/fallback\\n'; fi".into(),"--".into()]}
        };
        let env = BTreeMap::new();
        let (result, warning) = ModelPreflight::default()
            .preflight(&candidates(), &launch, &env, &[], 0, 10000)
            .await;
        assert!(warning.is_none());
        let PreflightResult::Filtered {
            candidates,
            rejected,
        } = result
        else {
            panic!("expected filtered chain")
        };
        assert!(rejected.is_empty());
        assert_eq!(candidates[0].model, "extension-only/primary");
        assert_eq!(candidates[0].load_extensions, Some(true));
        assert_eq!(candidates[1].model, "builtin/fallback");
        assert_eq!(candidates[1].load_extensions, None);
        assert!(env.is_empty());
    }
    #[tokio::test]
    async fn core_visible_chain_never_probes_extensions() {
        let launch = if cfg!(windows) {
            Launcher{command:"node".into(),prefix_args:vec!["-e".into(),"if(!process.argv.includes('--no-extensions'))process.exit(9);console.log('extension-only/primary\\nbuiltin/fallback');".into(),"--".into()]}
        } else {
            Launcher{command:"/bin/sh".into(),prefix_args:vec!["-c".into(),"[ \"$1\" = --no-extensions ] || exit 9; printf 'extension-only/primary\\nbuiltin/fallback\\n'".into(),"--".into()]}
        };
        let (result, warning) = ModelPreflight::default()
            .preflight(&candidates(), &launch, &BTreeMap::new(), &[], 0, 10000)
            .await;
        assert!(warning.is_none());
        let PreflightResult::Filtered {
            candidates,
            rejected,
        } = result
        else {
            panic!("expected filtered chain")
        };
        assert!(rejected.is_empty());
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.load_extensions.is_none())
        );
    }
    #[tokio::test]
    async fn failed_extension_catalog_keeps_core_candidate_and_reports_cause() {
        let launch = if cfg!(windows) {
            Launcher{command:"node".into(),prefix_args:vec!["-e".into(),"if(process.argv.includes('--no-extensions')){console.log('builtin/fallback');}else{process.stderr.write('extension boom');process.exit(3);}".into(),"--".into()]}
        } else {
            Launcher{command:"/bin/sh".into(),prefix_args:vec!["-c".into(),"if [ \"$1\" = --no-extensions ]; then printf 'builtin/fallback\\n'; else printf 'extension boom' >&2; exit 3; fi".into(),"--".into()]}
        };
        let (result, warning) = ModelPreflight::default()
            .preflight(&candidates(), &launch, &BTreeMap::new(), &[], 0, 10000)
            .await;
        assert!(warning.unwrap().contains("extension boom"));
        let PreflightResult::Filtered {
            candidates,
            rejected,
        } = result
        else {
            panic!("expected core candidate")
        };
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].model, "builtin/fallback");
        assert_eq!(candidates[0].load_extensions, None);
        assert_eq!(rejected, ["extension-only/primary"]);
    }
    fn candidates() -> Vec<ReflectionModelCandidate> {
        ["extension-only/primary", "builtin/fallback"]
            .map(|model| ReflectionModelCandidate {
                model: model.into(),
                thinking: None,
                load_extensions: None,
            })
            .into()
    }
    fn launch(text: &str) -> Launcher {
        if cfg!(windows) {
            Launcher {
                command: "node".into(),
                prefix_args: vec!["-e".into(), format!("console.log('{text}')"), "--".into()],
            }
        } else {
            Launcher {
                command: "/bin/sh".into(),
                prefix_args: vec!["-c".into(), format!("printf '%s\\n' '{text}'")],
            }
        }
    }
    #[test]
    fn table_preserves_nested_model_ids() {
        assert_eq!(
            parse_model_catalog(
                "\u{1b}[32mprovider  model  context\u{1b}[0m\nbuiltin  z-ai/glm  32000\n"
            ),
            BTreeSet::from(["builtin/z-ai/glm".into()])
        );
    }
    #[test]
    fn malformed_and_duplicates() {
        assert_eq!(
            parse_model_catalog("bad\np/model\np/model\n/p\np/\np/model words"),
            BTreeSet::from(["p/model".into()])
        );
    }
    #[test]
    fn malformed_table_provider_is_rejected() {
        assert_eq!(
            parse_model_catalog("provider  model\nbad/provider  some-model\ngood  nested/model"),
            BTreeSet::from(["good/nested/model".into()])
        );
    }
    #[test]
    fn headerless_nested_ids_remain_visible() {
        assert_eq!(
            parse_model_catalog("provider/nested/model\nbuiltin/fallback"),
            BTreeSet::from(["provider/nested/model".into(), "builtin/fallback".into()])
        );
    }
    #[tokio::test]
    async fn nonzero_catalog_exit_degrades() {
        let launcher = if cfg!(windows) {
            Launcher {
                command: "node".into(),
                prefix_args: vec![
                    "-e".into(),
                    "process.stderr.write('failure'); process.exit(7);".into(),
                    "--".into(),
                ],
            }
        } else {
            Launcher {
                command: "/bin/sh".into(),
                prefix_args: vec!["-c".into(), "printf failure >&2; exit 7".into()],
            }
        };
        let (result, warn) = ModelPreflight::default()
            .preflight(&candidates(), &launcher, &BTreeMap::new(), &[], 0, 10000)
            .await;
        assert!(matches!(result, PreflightResult::Unavailable { .. }));
        assert!(warn.unwrap().contains("7"));
    }
    #[tokio::test]
    async fn failed_probe_retains_stdout_when_stderr_is_empty() {
        let launcher = if cfg!(windows) {
            Launcher {
                command: "node".into(),
                prefix_args: vec![
                    "-e".into(),
                    "process.stdout.write('catalog-failure'); process.exit(7);".into(),
                    "--".into(),
                ],
            }
        } else {
            Launcher {
                command: "/bin/sh".into(),
                prefix_args: vec!["-c".into(), "printf catalog-failure; exit 7".into()],
            }
        };
        let error = probe_child_models(&launcher, &BTreeMap::new(), 10000)
            .await
            .unwrap_err();
        assert!(error.contains("catalog-failure"));
    }
    #[tokio::test]
    async fn cache_hit_avoids_second_child() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let launcher = if cfg!(windows) {
            let log_escaped = log.to_string_lossy().replace('\\', "\\\\");
            Launcher {
                command: "node".into(),
                prefix_args: vec![
                    "-e".into(),
                    format!(
                        "require('fs').appendFileSync('{log_escaped}', 'x'); console.log('builtin/fallback');"
                    ),
                    "--".into(),
                ],
            }
        } else {
            Launcher {
                command: "/bin/sh".into(),
                prefix_args: vec![
                    "-c".into(),
                    format!(
                        "printf x >> '{}'; printf 'builtin/fallback\\n'",
                        log.display()
                    ),
                ],
            }
        };
        let mut cache = ModelPreflight::default();
        for now in [0, 1] {
            cache
                .preflight(&candidates(), &launcher, &BTreeMap::new(), &[], now, 10000)
                .await;
        }
        assert_eq!(std::fs::read_to_string(log).unwrap(), "xx");
    }
    #[tokio::test]
    async fn changed_config_sources_invalidate_cache() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let config = dir.path().join("config");
        let launcher = if cfg!(windows) {
            let log_escaped = log.to_string_lossy().replace('\\', "\\\\");
            Launcher {
                command: "node".into(),
                prefix_args: vec![
                    "-e".into(),
                    format!(
                        "require('fs').appendFileSync('{log_escaped}', 'x'); console.log('builtin/fallback');"
                    ),
                    "--".into(),
                ],
            }
        } else {
            Launcher {
                command: "/bin/sh".into(),
                prefix_args: vec![
                    "-c".into(),
                    format!(
                        "printf x >> '{}'; printf 'builtin/fallback\\n'",
                        log.display()
                    ),
                ],
            }
        };
        let sources = [ConfigSource {
            path: config.clone(),
            exists: true,
        }];
        let mut cache = ModelPreflight::default();
        cache
            .preflight(
                &candidates(),
                &launcher,
                &BTreeMap::new(),
                &sources,
                0,
                10000,
            )
            .await;
        std::fs::write(config, b"{}").unwrap();
        cache
            .preflight(
                &candidates(),
                &launcher,
                &BTreeMap::new(),
                &sources,
                1,
                10000,
            )
            .await;
        assert_eq!(std::fs::read_to_string(log).unwrap(), "xxxx");
    }
    #[tokio::test]
    async fn successive_config_fingerprints_keep_only_the_current_catalog_entry() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::write(&config, b"first").unwrap();
        let launcher = launch("builtin/fallback");
        let candidates = candidates();
        let sources = [ConfigSource {
            path: config.clone(),
            exists: true,
        }];
        let mut cache = ModelPreflight::default();
        let (first, _) = cache
            .preflight(&candidates, &launcher, &BTreeMap::new(), &sources, 0, 10000)
            .await;
        assert!(matches!(first, PreflightResult::Filtered { .. }));
        let before = cache.cache.len();
        for index in 0..4 {
            std::fs::File::options()
                .write(true)
                .open(&config)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(100 + index))
                .unwrap();
            let (result, _) = cache
                .preflight(
                    &candidates,
                    &launcher,
                    &BTreeMap::new(),
                    &sources,
                    1000,
                    10000,
                )
                .await;
            assert!(matches!(result, PreflightResult::Filtered { .. }));
        }
        assert_eq!(cache.cache.len(), before);
    }
    #[tokio::test]
    async fn real_catalog_filters_candidates() {
        let (result, warn) = ModelPreflight::default()
            .preflight(
                &candidates(),
                &launch("builtin/fallback"),
                &BTreeMap::new(),
                &[],
                0,
                10000,
            )
            .await;
        assert!(warn.is_none());
        match result {
            PreflightResult::Filtered {
                candidates,
                rejected,
            } => {
                assert_eq!(candidates[0].model, "builtin/fallback");
                assert_eq!(rejected, ["extension-only/primary"]);
            }
            _ => panic!("not filtered"),
        }
    }
    #[tokio::test]
    async fn cached_negative_retains_reactive_chain() {
        let mut cache = ModelPreflight::default();
        let launch = launch("other/model");
        let (fresh, _) = cache
            .preflight(&candidates(), &launch, &BTreeMap::new(), &[], 1000, 10000)
            .await;
        assert!(matches!(fresh, PreflightResult::Unavailable { .. }));
        let (cached, _) = cache
            .preflight(&candidates(), &launch, &BTreeMap::new(), &[], 1001, 10000)
            .await;
        assert!(matches!(cached, PreflightResult::Unavailable { .. }));
        let (expired, _) = cache
            .preflight(&candidates(), &launch, &BTreeMap::new(), &[], 121000, 10000)
            .await;
        assert!(matches!(expired, PreflightResult::Unavailable { .. }));
    }
    /// A hung catalog child that reports its pid on a fifo, so the test waits on that exact signal.
    #[cfg(unix)]
    fn hung_catalog(dir: &std::path::Path) -> (Launcher, PathBuf) {
        let fifo = dir.join("catalog.pid");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo failed for {}", fifo.display());
        let launcher = Launcher {
            command: "/bin/sh".into(),
            prefix_args: vec![
                "-c".into(),
                format!("printf %s $$ > '{}'; exec sleep 60", fifo.display()),
            ],
        };
        (launcher, fifo)
    }

    #[cfg(unix)]
    async fn read_pid(fifo: PathBuf) -> i32 {
        let read = tokio::task::spawn_blocking(move || std::fs::read_to_string(fifo));
        tokio::time::timeout(Duration::from_secs(3), read)
            .await
            .expect("catalog child reports its pid")
            .expect("pid reader")
            .expect("pid fifo")
            .trim()
            .parse()
            .expect("numeric pid")
    }

    #[cfg(unix)]
    fn pid_alive(pid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
    }

    // omo `a hung catalog still reaches its kill deadline after the triggering session releases its timers`:
    // the session's waiter goes away, but the probe owns its own deadline and still kills and reaps the child.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hung_catalog_still_reaches_its_kill_deadline_after_the_triggering_session_releases_its_timers()
     {
        let dir = tempfile::tempdir().unwrap();
        let (launcher, fifo) = hung_catalog(dir.path());
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let probe = tokio::spawn(async move {
            let result = ModelPreflight::default()
                .preflight(&candidates(), &launcher, &BTreeMap::new(), &[], 0, 1_000)
                .await;
            let _ = done_tx.send(result);
        });
        let session = tokio::spawn(probe);
        let pid = read_pid(fifo).await;
        session.abort();
        let (result, warning) = tokio::time::timeout(Duration::from_secs(10), done_rx)
            .await
            .expect("probe reaches its deadline")
            .expect("probe reports");
        assert!(matches!(result, PreflightResult::Unavailable { .. }));
        assert!(
            warning
                .expect("timeout warning")
                .contains("model catalog probe timed out after 1000ms")
        );
        assert!(
            !pid_alive(pid),
            "the timed-out catalog child is killed and reaped"
        );
    }

    // omo `process.once("exit", killChild)`: an explicit host exit before the deadline still ends the probe.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_exit_before_the_deadline_kills_the_catalog_probe() {
        let dir = tempfile::tempdir().unwrap();
        let (launcher, fifo) = hung_catalog(dir.path());
        let probe = tokio::spawn(async move {
            ModelPreflight::default()
                .preflight(&candidates(), &launcher, &BTreeMap::new(), &[], 0, 60_000)
                .await
        });
        let pid = read_pid(fifo).await;
        // The production hook kills every registered probe; this test scopes it to its own child.
        kill_catalog_probes_matching(|registered| i32::try_from(registered) == Ok(pid));
        let (result, warning) = tokio::time::timeout(Duration::from_secs(10), probe)
            .await
            .expect("probe ends with its killed child")
            .expect("probe task");
        assert!(matches!(result, PreflightResult::Unavailable { .. }));
        assert!(
            warning
                .expect("exit warning")
                .contains("exited with code null")
        );
        assert!(!pid_alive(pid), "the killed catalog child is reaped");
        assert!(
            !LIVE_PROBES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .any(|registered| i32::try_from(*registered) == Ok(pid)),
            "a reaped probe leaves the exit registry"
        );
    }

    #[tokio::test]
    async fn probe_failure_keeps_candidates() {
        let (result, warn) = ModelPreflight::default()
            .preflight(
                &candidates(),
                &launch("malformed"),
                &BTreeMap::new(),
                &[],
                0,
                10000,
            )
            .await;
        assert!(matches!(result, PreflightResult::Unavailable { .. }));
        assert!(warn.is_some());
    }

    struct StaleExtensionCatalog {
        store: PathBuf,
        append: String,
        refreshes: std::sync::atomic::AtomicUsize,
    }

    impl senpi_task::senpi::RefreshableModelCatalog for StaleExtensionCatalog {
        fn refresh_catalog(
            &self,
            _options: senpi_task::host::CatalogRefreshOptions,
        ) -> Result<senpi_task::host::CatalogRefreshReport, String> {
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            if !self.append.is_empty() {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&self.store)
                    .map_err(|error| error.to_string())?;
                file.write_all(self.append.as_bytes())
                    .map_err(|error| error.to_string())?;
            }
            Ok(senpi_task::host::CatalogRefreshReport::default())
        }
    }

    fn stale_extension_world(
        dir: &std::path::Path,
        refreshed: &str,
    ) -> (
        Launcher,
        BTreeMap<String, String>,
        Vec<ConfigSource>,
        std::sync::Arc<StaleExtensionCatalog>,
        PathBuf,
    ) {
        let store = dir.join("extension-store.txt");
        let probe_log = dir.join("probes.log");
        let config = dir.join("config.json");
        std::fs::write(&store, "builtin/fallback\n").unwrap();
        std::fs::write(&config, "{}").unwrap();
        let launcher = if cfg!(windows) {
            Launcher {
                command: "node".into(),
                prefix_args: vec![
                    "-e".into(),
                    "const fs = require('fs'); const ext = !process.argv.includes('--no-extensions'); fs.appendFileSync(process.env.PROBE_LOG, ext ? 'extensions\\n' : 'core\\n'); process.stdout.write(ext ? fs.readFileSync(process.env.EXTENSION_STORE, 'utf8') : 'builtin/fallback\\n');".into(),
                    "--".into(),
                ],
            }
        } else {
            Launcher {
                command: "/bin/sh".into(),
                prefix_args: vec![
                    "-c".into(),
                    "if [ \"$1\" = --no-extensions ]; then printf 'core\\n' >> \"$PROBE_LOG\"; printf 'builtin/fallback\\n'; else printf 'extensions\\n' >> \"$PROBE_LOG\"; cat \"$EXTENSION_STORE\"; fi".into(),
                    "--".into(),
                ],
            }
        };
        let mut env = BTreeMap::new();
        if let Some(path) = std::env::var_os("PATH") {
            env.insert("PATH".into(), path.to_string_lossy().into_owned());
        }
        env.insert("PROBE_LOG".into(), probe_log.to_string_lossy().into_owned());
        env.insert(
            "EXTENSION_STORE".into(),
            store.to_string_lossy().into_owned(),
        );
        let catalog = std::sync::Arc::new(StaleExtensionCatalog {
            store,
            append: refreshed.to_owned(),
            refreshes: std::sync::atomic::AtomicUsize::new(0),
        });
        (
            launcher,
            env,
            vec![ConfigSource {
                path: config,
                exists: true,
            }],
            catalog,
            probe_log,
        )
    }

    // omo #16732 (`model-preflight-extensions.test.ts`): a candidate omitted by the extension's
    // stored catalog is routed to load extensions after one refresh and a cache-bypassing re-probe.
    #[tokio::test]
    async fn candidate_listed_after_one_catalog_refresh_is_routed_to_load_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let (launcher, env, sources, catalog, probe_log) =
            stale_extension_world(dir.path(), "extension-only/primary\n");
        let dyn_catalog: std::sync::Arc<dyn senpi_task::senpi::RefreshableModelCatalog> =
            catalog.clone();
        let (result, warning) = ModelPreflight::default()
            .preflight_with_catalog(
                &candidates(),
                &Probe {
                    launch: &launcher,
                    env: &env,
                    sources: &sources,
                    now: 0,
                    timeout_ms: 10_000,
                },
                Some(&dyn_catalog),
            )
            .await;
        assert!(warning.is_none(), "unexpected warning: {warning:?}");
        let PreflightResult::Filtered {
            candidates,
            rejected,
        } = result
        else {
            panic!("expected filtered candidates after refresh");
        };
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].model, "extension-only/primary");
        assert_eq!(candidates[0].load_extensions, Some(true));
        assert_eq!(candidates[1].model, "builtin/fallback");
        assert_eq!(candidates[1].load_extensions, None);
        assert!(rejected.is_empty());
        assert_eq!(catalog.refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read_to_string(probe_log).unwrap(),
            "core\nextensions\ncore\nextensions\n"
        );
    }

    #[tokio::test]
    async fn candidate_absent_after_refresh_stays_rejected_after_exactly_one_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let (launcher, env, sources, catalog, _probe_log) = stale_extension_world(dir.path(), "");
        let dyn_catalog: std::sync::Arc<dyn senpi_task::senpi::RefreshableModelCatalog> =
            catalog.clone();
        let (result, warning) = ModelPreflight::default()
            .preflight_with_catalog(
                &candidates(),
                &Probe {
                    launch: &launcher,
                    env: &env,
                    sources: &sources,
                    now: 0,
                    timeout_ms: 10_000,
                },
                Some(&dyn_catalog),
            )
            .await;
        assert!(warning.is_none(), "unexpected warning: {warning:?}");
        let PreflightResult::Filtered {
            candidates,
            rejected,
        } = result
        else {
            panic!("expected filtered candidates");
        };
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].model, "builtin/fallback");
        assert_eq!(rejected, ["extension-only/primary"]);
        assert_eq!(catalog.refreshes.load(Ordering::SeqCst), 1);
    }
}
