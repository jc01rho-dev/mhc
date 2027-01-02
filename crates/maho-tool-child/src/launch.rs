//! How the engine re-enters itself as a tool child. In senpi a compiled binary boots its embedded entry and an
//! interpreted install runs its own CLI entry under the same runtime; mhc is always the compiled executable, so the
//! child is this very binary (`std::env::current_exe()`) started with the internal-role environment variable. The
//! interpreted-install half (`toolChildEntryPath`, `runtimeExecArgv`, `resolveCliMainPathAsync`) has no Rust analogue.
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};

use crate::channel::TOOL_CHILD_ROLE_ENV;
use crate::entry::TOOL_CHILD_GENERATION_ENV;
use crate::launch_env_names::{
    ProcessEnv, TOOL_CHILD_JOB_ENV, TOOL_CHILD_LEDGER_ENV, TOOL_CHILD_REENTRY_ENV,
    TOOL_CHILD_REFS_ROOT_ENV,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolChildCommand {
    pub command: String,
    pub args: Vec<String>,
}

/// How this engine re-enters itself as a tool child: the running executable, with the role in its environment.
/// Never a PATH lookup.
pub fn tool_child_command() -> std::io::Result<ToolChildCommand> {
    let executable: PathBuf = std::env::current_exe()?;
    Ok(ToolChildCommand {
        command: executable.to_string_lossy().into_owned(),
        args: Vec::new(),
    })
}

pub struct SpawnToolChildOptions {
    pub generation: u32,
    pub channel_env: HashMap<String, String>,
    pub env: ProcessEnv,
    pub command: ToolChildCommand,
    pub cwd: PathBuf,
    /// Where both sides write payload references (`<root>/<generation>/`); the server owns and tears it down.
    pub refs_root: String,
    /// This generation's ledger: the child sweeps the owned groups it names if its host disappears.
    pub ledger_path: String,
    /// Windows: the name the server gives this generation's Job Object (the launch shim opens it by name).
    pub job_name: Option<String>,
}

pub fn spawn_tool_child(options: SpawnToolChildOptions) -> std::io::Result<Child> {
    spawn_tool_child_withholding(options, &maho_process_env::env_scrub::engine_only_names())
}

/// [`spawn_tool_child`] with the launch's engine-only names passed in, so a test needs no process-global registry.
fn spawn_tool_child_withholding(
    options: SpawnToolChildOptions,
    engine_only: &[String],
) -> std::io::Result<Child> {
    let mut env = options.env;
    // senpi#5635: whatever the env's source, the host's hand-off never reaches the tool child, whose
    // jobs inherit its view; they get the origin instead (senpi `tool-child/client.ts`).
    maho_process_env::host_identity_env::child_environment_of(&mut env);
    env.extend(options.channel_env);
    env.insert(TOOL_CHILD_ROLE_ENV.to_string(), "tool-child".to_string());
    env.insert(
        TOOL_CHILD_GENERATION_ENV.to_string(),
        options.generation.to_string(),
    );
    env.insert(TOOL_CHILD_REFS_ROOT_ENV.to_string(), options.refs_root);
    // How to re-enter this engine: the Windows launch shim is started the same way the child was.
    let reentry = serde_json::to_string(&options.command).map_err(std::io::Error::other)?;
    env.insert(TOOL_CHILD_REENTRY_ENV.to_string(), reentry);
    env.insert(TOOL_CHILD_LEDGER_ENV.to_string(), options.ledger_path);
    if let Some(job_name) = options.job_name {
        env.insert(TOOL_CHILD_JOB_ENV.to_string(), job_name);
    }
    // senpi#7901: names the launch declared engine-only stay in the engine and its extensions; the tool child
    // runs the model's terminal jobs, so every child it starts inherits this view (senpi `tool-child/client.ts`).
    maho_process_env::env_scrub::withhold_names(&mut env, engine_only);
    // The values the text map cannot hold follow the same withholding: a host hand-off name (senpi#5635) and an
    // engine-only name (senpi#7901) never reach the tool child through the process environment either.
    let mut non_utf8_env = maho_support::non_utf8_env(|_| true);
    maho_process_env::env_scrub::retain_child_names(&mut non_utf8_env, None, engine_only);

    let mut command = Command::new(&options.command.command);
    command
        .args(&options.command.args)
        .current_dir(&options.cwd)
        .env_clear()
        .envs(non_utf8_env)
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    // POSIX: the child leads its own group, so its whole tree can be signalled as one. Windows: the job is the handle.
    #[cfg(unix)]
    command.process_group(0);
    // `windowsHide: true`.
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_child_is_this_executable_with_no_arguments() {
        let command = tool_child_command().expect("current exe");
        assert_eq!(command.args, Vec::<String>::new());
        assert_eq!(
            std::path::Path::new(&command.command),
            std::env::current_exe().expect("current exe").as_path()
        );
    }

    #[test]
    fn the_reentry_command_round_trips_through_json() {
        let command = ToolChildCommand {
            command: "/bin/mhc".into(),
            args: vec!["a".into()],
        };
        let raw = serde_json::to_string(&command).expect("serialize");
        assert_eq!(raw, r#"{"command":"/bin/mhc","args":["a"]}"#);
        assert_eq!(
            serde_json::from_str::<ToolChildCommand>(&raw).expect("parse"),
            command
        );
    }

    /// senpi#7901 (`modes/rpc/tool-child/client.ts`): the tool child runs the model's terminal jobs, so an
    /// engine-only name the launch declared is absent from its environment - and so from every child it starts.
    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_withholds_a_launch_declared_engine_only_name() {
        let engine_only = [
            "X_SECRET_SOCKET".to_owned(),
            "SENPI_ENGINE_ONLY_ENV".to_owned(),
        ];
        let dir = tempfile::tempdir().expect("tempdir");
        let command = ToolChildCommand {
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "printf '%s|%s|%s' \"${X_SECRET_SOCKET:-unset}\" \"${SENPI_ENGINE_ONLY_ENV:-unset}\" \"${ENGINE_ONLY_KEEP:-unset}\"".into(),
            ],
        };
        let child = spawn_tool_child_withholding(
            SpawnToolChildOptions {
                generation: 1,
                channel_env: HashMap::new(),
                env: HashMap::from([
                    (
                        "X_SECRET_SOCKET".to_string(),
                        "/synthetic/engine-only.sock".to_string(),
                    ),
                    (
                        "SENPI_ENGINE_ONLY_ENV".to_string(),
                        " X_SECRET_SOCKET ".to_string(),
                    ),
                    ("ENGINE_ONLY_KEEP".to_string(), "keep".to_string()),
                ]),
                command,
                cwd: dir.path().to_path_buf(),
                refs_root: "/refs".into(),
                ledger_path: "/ledger".into(),
                job_name: None,
            },
            &engine_only,
        )
        .expect("spawn");
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
                .await
                .expect("exit in time")
                .expect("output");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "unset|unset|keep");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_withholds_a_launch_declared_engine_only_name_whose_value_is_not_utf8() {
        use maho_support::test_env::has_not_utf8_variables_with;
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        if !has_not_utf8_variables_with(
            concat!(
                module_path!(),
                "::spawn_withholds_a_launch_declared_engine_only_name_whose_value_is_not_utf8"
            ),
            &[
                ("X_SECRET_SOCKET", OsStr::from_bytes(b"sock\xff")),
                ("SENPI_RPC_HOST_INSTANCE_ID", OsStr::from_bytes(b"host\xff")),
            ],
        ) {
            return;
        }
        let engine_only = ["X_SECRET_SOCKET".to_owned()];
        let dir = tempfile::tempdir().expect("tempdir");
        let command = ToolChildCommand {
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "printf '%s|%s' \"${X_SECRET_SOCKET:-unset}\" \"${SENPI_RPC_HOST_INSTANCE_ID:-unset}\"".into(),
            ],
        };
        let child = spawn_tool_child_withholding(
            SpawnToolChildOptions {
                generation: 1,
                channel_env: HashMap::new(),
                env: HashMap::new(),
                command,
                cwd: dir.path().to_path_buf(),
                refs_root: "/refs".into(),
                ledger_path: "/ledger".into(),
                job_name: None,
            },
            &engine_only,
        )
        .expect("spawn");
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
                .await
                .expect("exit in time")
                .expect("output");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "unset|unset");
    }

    /// senpi#5635 (`modes/rpc/tool-child/client.ts`): the tool child gets the origin attribution instead of the
    /// host's hand-off names.
    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_replaces_the_host_handoff_with_the_origin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let command = ToolChildCommand {
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "printf '%s|%s|%s' \"${SENPI_RPC_HOST_INSTANCE_ID:-unset}\" \"${SENPI_RPC_HOST_DAEMON_DIR:-unset}\" \"${SENPI_RPC_ORIGIN_HOST_INSTANCE:-unset}\"".into(),
            ],
        };
        let child = spawn_tool_child(SpawnToolChildOptions {
            generation: 1,
            channel_env: HashMap::new(),
            env: HashMap::from([
                (
                    "SENPI_RPC_HOST_INSTANCE_ID".to_string(),
                    "host-1".to_string(),
                ),
                (
                    "SENPI_RPC_HOST_DAEMON_DIR".to_string(),
                    "/daemon".to_string(),
                ),
            ]),
            command,
            cwd: dir.path().to_path_buf(),
            refs_root: "/refs".into(),
            ledger_path: "/ledger".into(),
            job_name: None,
        })
        .expect("spawn");
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
                .await
                .expect("exit in time")
                .expect("output");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "unset|unset|host-1"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_sets_the_role_generation_and_reentry_environment_and_leads_its_own_group() {
        let dir = tempfile::tempdir().expect("tempdir");
        let command = ToolChildCommand {
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!(
                    "printf '%s|%s|%s|%s|%s|%s' \"${TOOL_CHILD_ROLE_ENV}\" \"${TOOL_CHILD_GENERATION_ENV}\" \
                     \"${TOOL_CHILD_REFS_ROOT_ENV}\" \"${TOOL_CHILD_LEDGER_ENV}\" \"$CHANNEL\" \"${TOOL_CHILD_REENTRY_ENV}\""
                ),
            ],
        };
        let reentry = serde_json::to_string(&command).expect("serialize");
        let child = spawn_tool_child(SpawnToolChildOptions {
            generation: 3,
            channel_env: HashMap::from([("CHANNEL".to_string(), "c".to_string())]),
            env: HashMap::new(),
            command,
            cwd: dir.path().to_path_buf(),
            refs_root: "/refs".into(),
            ledger_path: "/ledger".into(),
            job_name: None,
        })
        .expect("spawn");
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
                .await
                .expect("exit in time")
                .expect("output");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("tool-child|3|/refs|/ledger|c|{reentry}")
        );
    }
}
