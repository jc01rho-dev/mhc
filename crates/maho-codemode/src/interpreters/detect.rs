use super::probe_cache::{DEFAULT_INTERPRETER_PROBE_CACHE, InterpreterProbeCache};
use crate::tool::types::EvalLanguage;
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InterpreterDetection {
    Detected {
        path: String,
        version: String,
        resolved_path: Option<std::path::PathBuf>,
    },
    Unavailable,
}

pub type InterpreterProbe = std::sync::Arc<
    dyn Fn(
            String,
            Vec<String>,
            u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(String, String), String>> + Send>,
        > + Send
        + Sync,
>;

/// Resolves a command name to the executable it runs, without spawning it.
pub type CommandResolver = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

const PROBE_TIMEOUT_MS: u64 = 3000;
/// The command the bun/js kernel runs (`SubprocessProcess::spawn("bun", ..)`).
const JS_COMMAND: &str = "bun";

/// senpi#8110: session start only peeks (resolves the command on PATH, reads a cached version);
/// the `--version` probe runs on [`Self::detect`] and is cached per host process by the executable's
/// identity on disk (`mtime:size`, plus a content digest for a small wrapper — omo#16743).
pub struct InterpreterDetector {
    detected: Option<InterpreterDetection>,
    probe: InterpreterProbe,
    resolve: CommandResolver,
    cache: Arc<InterpreterProbeCache>,
    /// A probe the caller supplied answers for commands the resolver cannot find (upstream `customExec`).
    custom_probe: bool,
}

impl InterpreterDetector {
    pub fn new(_node_version: String, windows: bool) -> Self {
        let mut detector = Self::with_probe(Arc::new(|command, args, timeout_ms| {
            Box::pin(async move {
                let mut process = tokio::process::Command::new(command);
                process.args(args).kill_on_drop(true);
                let output =
                    tokio::time::timeout(Duration::from_millis(timeout_ms), process.output())
                        .await
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.to_string())?;
                if !output.status.success() {
                    return Err("bun probe failed".into());
                }
                Ok((
                    String::from_utf8_lossy(&output.stdout).into_owned(),
                    String::from_utf8_lossy(&output.stderr).into_owned(),
                ))
            })
        }));
        detector.resolve = default_resolver(windows);
        detector.cache = DEFAULT_INTERPRETER_PROBE_CACHE.clone();
        detector.custom_probe = false;
        detector
    }

    /// A detector that reports `detection` without resolving or probing anything.
    pub fn fixed(detection: InterpreterDetection) -> Self {
        let mut detector = Self::new(String::new(), cfg!(windows));
        detector.detected = Some(detection);
        detector
    }

    /// A detector with its own probe and its own cache (upstream: a custom `execFile` never shares
    /// the host-process cache).
    pub fn with_probe(probe: InterpreterProbe) -> Self {
        Self {
            detected: None,
            probe,
            resolve: default_resolver(cfg!(windows)),
            cache: Arc::new(InterpreterProbeCache::new()),
            custom_probe: true,
        }
    }

    /// Every part injectable: the probe, the PATH resolver and the cache shared across detectors.
    pub fn with_options(
        probe: InterpreterProbe,
        resolve: CommandResolver,
        cache: Arc<InterpreterProbeCache>,
    ) -> Self {
        Self {
            detected: None,
            probe,
            resolve,
            cache,
            custom_probe: true,
        }
    }

    /// What is known without spawning anything: the command resolves on PATH, with the version a
    /// previous probe of this exact executable cached (empty until one ran). Like upstream's `peek`,
    /// it never consults an injected probe (that answers [`Self::detect`] only), and the session cwd
    /// does not enter: the kernel command is the bare `bun`, which the resolver finds on PATH alone.
    pub fn peek(&self, language: EvalLanguage) -> InterpreterDetection {
        if let Some(detected) = &self.detected {
            return detected.clone();
        }
        let command = command_for(language);
        match (self.resolve)(command) {
            Some(resolved) => InterpreterDetection::Detected {
                path: command.into(),
                version: self.cache.peek(&resolved, &[]).unwrap_or_default(),
                resolved_path: Some(resolved),
            },
            None => InterpreterDetection::Unavailable,
        }
    }

    /// Probes `--version` at most once per executable identity (its path, `mtime:size`, and for a
    /// small wrapper a digest of its contents) in this host process; a failed probe is not
    /// remembered, so a later call retries it.
    pub async fn detect(&mut self, language: EvalLanguage) -> InterpreterDetection {
        if let Some(detected) = &self.detected {
            return detected.clone();
        }
        let command = command_for(language);
        let resolved = (self.resolve)(command);
        if resolved.is_none() && !self.custom_probe {
            return InterpreterDetection::Unavailable;
        }
        let probe = self.probe.clone();
        let run = move || async move {
            probe(command.into(), vec!["--version".into()], PROBE_TIMEOUT_MS)
                .await
                .map(|(stdout, _)| parse_version(&stdout))
        };
        let outcome = match &resolved {
            Some(resolved) => self.cache.get_or_probe(resolved, &[], run).await,
            None => run().await,
        };
        match outcome {
            Ok(version) => {
                let detected = InterpreterDetection::Detected {
                    path: command.into(),
                    version,
                    resolved_path: resolved,
                };
                self.detected = Some(detected.clone());
                detected
            }
            Err(_) => InterpreterDetection::Unavailable,
        }
    }
}

fn command_for(language: EvalLanguage) -> &'static str {
    match language {
        EvalLanguage::Js => JS_COMMAND,
    }
}

fn parse_version(stdout: &str) -> String {
    stdout.trim().trim_start_matches('v').to_owned()
}

fn default_resolver(windows: bool) -> CommandResolver {
    Arc::new(move |command: &str| {
        let env = maho_ext_api::process_env::vars().into_iter().collect();
        let cwd = std::env::current_dir().unwrap_or_default();
        super::resolve_command::resolve_command_path(command, &env, &cwd, windows)
    })
}
