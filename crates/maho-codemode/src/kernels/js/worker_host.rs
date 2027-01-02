use crate::kernels::shared::{
    runtime_asset::require_codemode_runtime_asset,
    subprocess_process::{ProcessError, SubprocessProcess},
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JavaScriptKernelMode {
    Worker,
    Inline,
    Process,
}

pub struct WorkerHost {
    pub mode: JavaScriptKernelMode,
    process: SubprocessProcess,
    pub(super) scope_root: Option<tempfile::TempDir>,
}

/// SAFETY-DIVERGENCE(senpi tools/bash.ts): drop secret-looking variables from the env the eval kernel
/// child receives, only when `env_passthrough` is `Some`.
pub fn scrub_host_env(
    env: &mut std::collections::HashMap<String, String>,
    env_passthrough: Option<&[String]>,
) {
    // senpi#5635: a host hand-off variable never reaches a model-run eval kernel.
    maho_process_env::host_identity_env::child_environment_of(env);
    if let Some(passthrough) = env_passthrough {
        let mut scrubbed: std::collections::BTreeMap<_, _> = env.drain().collect();
        maho_process_env::env_scrub::scrub_secrets(&mut scrubbed, passthrough);
        env.extend(scrubbed);
    }
    // senpi#7901: engine-only names never reach the eval kernel child, with or without a passthrough.
    maho_process_env::env_scrub::withhold_registered(env);
}

/// senpi#7901: removes the launch's engine-only names from a kernel's inherited environment, whatever the
/// caller's `env_passthrough` setting. A no-op when `names` is empty (a process that never registered a launch's
/// names; a registered launch always carries its list variables).
pub fn withhold_engine_only_env(
    env: &mut std::collections::HashMap<String, String>,
    names: &[String],
) {
    maho_process_env::env_scrub::withhold_names(env, names);
}

pub fn error_from_bridge(error: &Value) -> ProcessError {
    ProcessError::WorkerFailure {
        message: error["message"]
            .as_str()
            .unwrap_or("JavaScript worker failed")
            .into(),
        name: error["name"].as_str().map(str::to_owned),
        stack: error["stack"].as_str().map(str::to_owned),
    }
}

pub fn bridge_error(error: &ProcessError) -> Value {
    match error {
        ProcessError::WorkerFailure {
            message,
            name,
            stack,
        } => {
            let mut value = json!({"message":message});
            if let Some(name) = name {
                value["name"] = json!(name);
            }
            if let Some(stack) = stack {
                value["stack"] = json!(stack);
            }
            value
        }
        ProcessError::ExitedWithStatus(status) => {
            let code = status.code().unwrap_or(-1);
            #[cfg(unix)]
            let signal = {
                use std::os::unix::process::ExitStatusExt;
                status.signal()
            };
            #[cfg(not(unix))]
            let signal: Option<i32> = None;
            let message = match signal {
                Some(signal) => {
                    format!("JavaScript worker exited with signal {signal} (code {code})")
                }
                None => format!("JavaScript worker exited with code {code}"),
            };
            json!({"message":message,"name":"JavaScriptWorkerExitedError"})
        }
        ProcessError::Io(_)
        | ProcessError::Retirement
        | ProcessError::Closed
        | ProcessError::Startup(_)
        | ProcessError::Exited
        | ProcessError::Json(_) => {
            json!({"message":error.to_string(),"name":"Error"})
        }
    }
}

pub fn crashed_result(cell_id: &str, error: &ProcessError, duration_ms: f64) -> Value {
    json!({"type":"result","cellId":cell_id,"ok":false,"error":bridge_error(error),"durationMs":duration_ms})
}

impl WorkerHost {
    /// Attests the kernel process to the session it runs for (senpi#6978).
    pub fn attest_session(
        &mut self,
        session_env: Option<&crate::kernels::session_env::SessionEnvironment>,
    ) {
        self.process.attest_session(session_env);
    }
    pub(crate) fn from_process(process: SubprocessProcess) -> Self {
        Self {
            mode: JavaScriptKernelMode::Process,
            process,
            scope_root: None,
        }
    }
    pub fn spawn(
        entry: &Path,
        cwd: &Path,
        parallel_pool_width: u64,
        mode: JavaScriptKernelMode,
    ) -> Result<Self, ProcessError> {
        Self::spawn_scrubbed(entry, cwd, parallel_pool_width, mode, None)
    }
    /// Like [`Self::spawn`], dropping secret-looking host variables when `env_passthrough` is `Some`.
    pub fn spawn_scrubbed(
        entry: &Path,
        cwd: &Path,
        parallel_pool_width: u64,
        mode: JavaScriptKernelMode,
        env_passthrough: Option<&[String]>,
    ) -> Result<Self, ProcessError> {
        // senpi worker-slot.ts runs the kernel worker on the host main thread, which also serves Chrome-backed
        // Bun.WebViews (webview-host.ts). Here that main thread is the bun relay process: worker-relay.js forwards the
        // worker's frames and answers its `webview-connect` requests itself.
        let relay = require_codemode_runtime_asset(None, Path::new("kernels/js/worker-relay.js"))
            .map_err(|error| ProcessError::Startup(error.to_string()))?;
        let args = [
            relay.to_string_lossy().into_owned(),
            entry.to_string_lossy().into_owned(),
            cwd.to_string_lossy().into_owned(),
            parallel_pool_width.to_string(),
        ];
        // A senpi worker thread inherits the host `process.env`, extension writes included; declared credentials are
        // withheld from it and its children (senpi#6820).
        let mut env: std::collections::HashMap<String, String> =
            maho_tools::credential_proxy_holds::with_credential_proxy(
                maho_ext_api::process_env::vars(),
            );
        scrub_host_env(&mut env, env_passthrough);
        // senpi#7901: an eval kernel and its children never inherit a name the launch declared engine-only.
        withhold_engine_only_env(&mut env, &maho_process_env::env_scrub::engine_only_names());
        let process = SubprocessProcess::spawn(
            crate::interpreters::resolve_command::runtime_program("bun", &env, cwd, cfg!(windows)),
            &args,
            cwd,
            &env,
            &maho_process_env::env_scrub::non_utf8_env(env_passthrough),
        )
        .map_err(|error| crate::interpreters::resolve_command::bun_start_error(error, &env, cwd))?;
        Ok(Self {
            mode,
            process,
            scope_root: None,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.process.pid()
    }
    /// Process-group leader id, retained after the child is reaped so descendants can be killed.
    pub fn group_pid(&self) -> Option<u32> {
        self.process.group_pid()
    }
    pub async fn post_message(&mut self, message: &Value) -> Result<(), ProcessError> {
        self.process.send(message).await.map(|_| ())
    }
    pub async fn next_message(&mut self) -> Result<Value, ProcessError> {
        let message = self.process.next_message().await?;
        if message["type"] == "init-failed" {
            return Err(error_from_bridge(&message["error"]));
        }
        Ok(message)
    }
    pub async fn terminate(&mut self) -> Result<(), ProcessError> {
        self.process
            .terminate("TERM", Duration::from_millis(1500))
            .await
    }

    pub async fn initialize(
        &mut self,
        options: &super::worker_startup::WorkerStartupOptions<'_>,
        signal: &maho_ai::utils::abort::AbortSignal,
    ) -> Result<(), ProcessError> {
        let mut frame = json!({"type":"init","sessionId":options.session_id,"connection":options.connection,"kernelGeneration":options.generation,"hostToolNames":options.host_tool_names,"foreignLanguageNames":options.foreign_language_names});
        if let Some(environment) = options.session_env {
            frame["sessionEnv"] = serde_json::to_value(environment)?;
        }
        if let Some(memory) = options.memory {
            frame["memory"] = serde_json::to_value(memory)?;
        }
        if options.scope_helper {
            // The host owns this worker's root even when the VM cannot run release hooks.
            let root =
                tempfile::tempdir().map_err(|error| ProcessError::Startup(error.to_string()))?;
            frame["scopeRoot"] = json!(root.path());
            self.scope_root = Some(root);
            frame["scopeHelper"] = json!(true);
        }
        self.post_message(&frame).await?;
        loop {
            let message = tokio::select! {
                biased;
                () = signal.cancelled() => return Err(ProcessError::Startup("JavaScript worker startup was cancelled".into())),
                message = self.next_message() => message?,
            };
            match message["type"].as_str() {
                Some("ready") => return Ok(()),
                Some("init-failed") => {
                    return Err(ProcessError::Startup(
                        message["error"]["message"]
                            .as_str()
                            .unwrap_or("JavaScript worker initialization failed")
                            .into(),
                    ));
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::scrub_host_env;

    /// senpi `kernel-host-handoff-env.test.ts` (senpi#5635): a kernel's environment drops the host's hand-off
    /// names, carries the origin instead and keeps the rest, with or without secret scrubbing.
    #[test]
    fn a_kernel_environment_carries_the_origin_and_no_host_handoff() {
        for passthrough in [None, Some(&[] as &[String])] {
            let mut env = std::collections::HashMap::from(
                [
                    ("SENPI_RPC_HOST_DAEMON_DIR", "/synthetic/daemon"),
                    ("SENPI_RPC_HOST_INSTANCE_ID", "synthetic-host"),
                    ("SENPI_RPC_INTERNAL_KEY_FD", "5"),
                    ("SENPI_RPC_CLIENT_CAPABILITIES", "extension_events"),
                    ("ISSUE_5635_KEEP", "keep"),
                ]
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
            );
            scrub_host_env(&mut env, passthrough);
            let mut left: Vec<_> = env.into_iter().collect();
            left.sort();
            assert_eq!(
                left,
                [
                    ("ISSUE_5635_KEEP", "keep"),
                    ("SENPI_RPC_ORIGIN_HOST_INSTANCE", "synthetic-host"),
                ]
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
            );
        }
    }
}
