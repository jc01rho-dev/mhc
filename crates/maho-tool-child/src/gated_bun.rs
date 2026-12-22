//! Bun's launch globals behind the execution barrier (senpi `tool-child/gated-bun.ts`; senpi#3566, plan todo 4; DESIGN
//! PART 1 per-API table).
//!
//! mhc has no `Bun` global to patch; the same three launch APIs are a native gate over `std::process::Command`:
//! `spawn` without `detached` and with `detached: true` leads its own group through the POSIX shim, `spawn_sync` and
//! `shell` (`Bun.$`) stay in the child's ledgered group. The worker blocks until the ack in every case, so the real
//! call and every stdin write happen only after the server recorded the launch.
//!
//! Windows (senpi#4230): the tool job lets every process its members start leave silently, so a recorded command must
//! be assigned to it. `Bun.spawn` reports its pid for the server to assign; `Bun.spawnSync` runs through the job-mode
//! launch shim, which assigns the command before it runs; `Bun.$` starts commands whose pids nobody learns, so it is
//! refused.
//!
//! Upstream's `bypass` (a node:child_process launch that Bun routes through `Bun.spawn` must not be gated twice) has no
//! counterpart: `GatedChildProcess` here calls `std::process` directly, never this gate, so one launch is one gate.
use std::path::{Path, PathBuf};

use crate::gated_child_process::{
    GatedSpawn, GatedSpawnError, SharedClient, SpawnOptions, SyncOutput, inherited_spawn,
    own_group_spawn, run_inherited_sync,
};
use crate::go_shim::ErrnoException;
use crate::launch_env_names::process_env;
use crate::protocol::{LaunchApi, LaunchContainment, LaunchLifetime};
use crate::shim_launch::{ShimConfig, ShimLaunchError};
use crate::windows_command_line::windows_command_line;

/// The Bun launch globals, gated.
#[derive(Clone)]
pub struct GatedBun {
    client: SharedClient,
    posix: bool,
    /// Windows: the job-mode launch shim a synchronous launch runs through.
    shim: ShimConfig,
}

/// `installGatedBun(bun, client)`: `posix` is `process.platform !== "win32"`, injectable so both are testable anywhere.
pub fn install_gated_bun(client: SharedClient, posix: bool, shim: ShimConfig) -> GatedBun {
    GatedBun {
        client,
        posix,
        shim,
    }
}

/// Bun.spawn without an `env` hands the child the environment the process STARTED with; passing the current one keeps
/// every launch API equal: the tool child's scrubbed internals stay out.
fn with_current_env(options: &SpawnOptions) -> SpawnOptions {
    let mut options = options.clone();
    if options.env.is_none() {
        options.env = Some(process_env());
    }
    options
}

/// The error an ungated Bun.spawn throws for a program it cannot find.
pub fn bun_enoent_error(program: &str) -> ErrnoException {
    ErrnoException {
        message: format!("ENOENT: no such file or directory, posix_spawn '{program}'"),
        errno: -2,
        code: "ENOENT".to_string(),
        syscall: "posix_spawn".to_string(),
        path: program.to_string(),
        spawnargs: Vec::new(),
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// `Bun.which(program, { PATH, cwd })`: the file a program name resolves to, if any.
pub fn which(program: &str, path_env: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    if program.contains('/') {
        let candidate = match cwd {
            Some(cwd) if Path::new(program).is_relative() => cwd.join(program),
            _ => PathBuf::from(program),
        };
        return is_executable(&candidate).then_some(candidate);
    }
    std::env::split_paths(path_env)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

impl GatedBun {
    /// `Bun.spawn`.
    pub fn spawn(
        &self,
        cmd: &[String],
        options: &SpawnOptions,
    ) -> Result<GatedSpawn, GatedSpawnError> {
        if !self.posix || options.detached == Some(false) {
            return inherited_spawn(
                &self.client,
                LaunchApi::BunSpawn,
                self.inherited(),
                cmd.first().map_or("", String::as_str),
                cmd.get(1..).unwrap_or(&[]),
                &with_current_env(options),
            );
        }
        let program = cmd.first().map_or("", String::as_str);
        // A program Bun cannot find is refused here, before anything starts, exactly as an ungated Bun.spawn throws.
        let path_env = match &options.env {
            Some(env) => env.get("PATH").cloned().unwrap_or_default(),
            None => std::env::var("PATH").unwrap_or_default(),
        };
        if which(program, &path_env, options.cwd.as_deref()).is_none() {
            return Err(bun_enoent_error(program).into());
        }
        let lifetime = if options.detached == Some(true) {
            LaunchLifetime::Detached
        } else {
            LaunchLifetime::Owned
        };
        let mut options = with_current_env(options);
        options.shell = None;
        own_group_spawn(
            &self.client,
            LaunchApi::BunSpawn,
            program,
            cmd.get(1..).unwrap_or(&[]),
            &options,
            lifetime,
        )
    }

    fn inherited(&self) -> LaunchContainment {
        if self.posix {
            LaunchContainment::Inherited
        } else {
            LaunchContainment::Job
        }
    }

    /// `Bun.spawnSync`. On Windows it runs through the job-mode launch shim.
    pub fn spawn_sync(
        &self,
        cmd: &[String],
        options: &SpawnOptions,
    ) -> Result<SyncOutput, GatedSpawnError> {
        let program = cmd.first().map_or("", String::as_str);
        let args = cmd.get(1..).unwrap_or(&[]);
        let options = with_current_env(options);
        if self.posix {
            return run_inherited_sync(
                &self.client,
                LaunchApi::BunSpawnSync,
                LaunchContainment::Inherited,
                program,
                args,
                &options,
            );
        }
        let env = options.env.clone().unwrap_or_else(process_env);
        let mut argv = vec![program.to_string()];
        argv.extend(args.iter().cloned());
        let line = windows_command_line(&argv);
        match crate::gated_child_process::run_job_shim_sync(
            &self.client,
            LaunchApi::BunSpawnSync,
            &self.shim,
            &line,
            &env,
            options.cwd.as_deref(),
        ) {
            Ok(run) => Ok(SyncOutput {
                pid: run.pid,
                status: run.status,
                signal: None,
                stdout: run.stdout,
                stderr: run.stderr,
            }),
            Err(GatedSpawnError::Shim(error)) if error.code == "ENOENT" => {
                Err(GatedSpawnError::Enoent(Box::new(bun_enoent_error(program))))
            }
            Err(error) => Err(error),
        }
    }

    /// Bun's `$` shell: the interpolated line runs through the platform shell in the child's own group. On Windows it
    /// starts commands whose pids nobody learns, so it is refused.
    pub fn shell(&self, line: &str, options: &SpawnOptions) -> Result<SyncOutput, GatedSpawnError> {
        if !self.posix {
            return Err(GatedSpawnError::Shim(ShimLaunchError::new(
                "tool_child_launch_unsupported",
                "Bun.$ cannot keep its commands in the Windows tool job; use Bun.spawn or node:child_process",
            )));
        }
        run_inherited_sync(
            &self.client,
            LaunchApi::BunShell,
            LaunchContainment::Inherited,
            "/bin/sh",
            &["-c".to_string(), line.to_string()],
            &with_current_env(options),
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::barrier_clock::BarrierClock;
    use crate::launch_barrier::StdioKind;
    use crate::worker_launch::{
        WorkerLaunchClient, WorkerLaunchClientOptions, WorkerLaunchMessage,
    };
    use std::sync::{Arc, Mutex};

    fn rig() -> (GatedBun, Arc<Mutex<Vec<WorkerLaunchMessage>>>) {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&messages);
        let client = Arc::new(Mutex::new(WorkerLaunchClient::new(
            WorkerLaunchClientOptions {
                clock: BarrierClock::create(4).expect("clock"),
                post: Box::new(move |message| sink.lock().expect("lock").push(message)),
                job_id: Box::new(|| "j1".to_string()),
                skip_ack_wait: true,
                ack_timeout_ms: Some(5_000),
                worker_id: None,
            },
        )));
        (
            install_gated_bun(client, true, ShimConfig::default()),
            messages,
        )
    }

    fn launches(
        messages: &Arc<Mutex<Vec<WorkerLaunchMessage>>>,
    ) -> Vec<(LaunchApi, LaunchContainment, LaunchLifetime)> {
        messages
            .lock()
            .expect("lock")
            .iter()
            .filter_map(|message| match message {
                WorkerLaunchMessage::Launch { request, .. } => {
                    Some((request.api, request.containment, request.lifetime))
                }
                _ => None,
            })
            .collect()
    }

    fn cmd(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_string()).collect()
    }

    #[test]
    fn gates_spawn_own_group_detached_spawn_sync_and_shell_with_their_containment() {
        let (bun, messages) = rig();
        let quiet = SpawnOptions {
            stdio: [StdioKind::Ignore; 3],
            ..SpawnOptions::default()
        };
        assert_eq!(
            bun.spawn(&cmd(&["true"]), &quiet)
                .expect("spawn")
                .wait()
                .exit_code,
            Some(0)
        );
        let detached = SpawnOptions {
            detached: Some(true),
            ..quiet.clone()
        };
        assert_eq!(
            bun.spawn(&cmd(&["true"]), &detached)
                .expect("detached")
                .wait()
                .exit_code,
            Some(0)
        );
        assert_eq!(
            bun.spawn_sync(&cmd(&["true"]), &SpawnOptions::default())
                .expect("sync")
                .status,
            Some(0)
        );
        assert_eq!(
            bun.shell("exit 0", &SpawnOptions::default())
                .expect("shell")
                .status,
            Some(0)
        );
        use LaunchApi::{BunShell, BunSpawn, BunSpawnSync};
        use LaunchContainment::{Inherited, OwnGroup};
        use LaunchLifetime::{Detached, Owned};
        assert_eq!(
            launches(&messages),
            vec![
                (BunSpawn, OwnGroup, Owned),
                (BunSpawn, OwnGroup, Detached),
                (BunSpawnSync, Inherited, Owned),
                (BunShell, Inherited, Owned)
            ]
        );
    }

    #[test]
    fn refuses_a_missing_program_before_anything_starts() {
        let (bun, messages) = rig();
        let quiet = SpawnOptions {
            stdio: [StdioKind::Ignore; 3],
            ..SpawnOptions::default()
        };
        let error = match bun.spawn(&cmd(&["definitely-not-a-program-xyz"]), &quiet) {
            Err(error) => error,
            Ok(_) => panic!("a missing program must be refused"),
        };
        assert_eq!(
            error.to_string(),
            "ENOENT: no such file or directory, posix_spawn 'definitely-not-a-program-xyz'"
        );
        assert!(launches(&messages).is_empty());
    }

    #[test]
    fn an_explicit_non_detached_spawn_stays_in_the_childs_group() {
        let (bun, messages) = rig();
        let options = SpawnOptions {
            stdio: [StdioKind::Ignore; 3],
            detached: Some(false),
            ..SpawnOptions::default()
        };
        bun.spawn(&cmd(&["true"]), &options).expect("spawn").wait();
        assert_eq!(
            launches(&messages),
            vec![(
                LaunchApi::BunSpawn,
                LaunchContainment::Inherited,
                LaunchLifetime::Owned
            )]
        );
    }

    #[cfg(unix)]
    fn win32_job_shim(report: &str, exit: i32) -> ShimConfig {
        let script = format!(
            "printf '%s' '{report}' > \"$SENPI_LAUNCH_SHIM_REPORT\";              printf '%s\\n' \"$SENPI_INTERNAL_ROLE\" \"$SENPI_TOOL_CHILD_JOB\" \"$SENPI_LAUNCH_SHIM_COMMAND_LINE\";              exit {exit}"
        );
        let reentry = serde_json::json!({ "command": "/bin/sh", "args": ["-c", script] });
        ShimConfig {
            reentry: Some(reentry.to_string()),
            job_name: Some("Local\\senpi-tool-child-test".to_string()),
        }
    }

    #[cfg(unix)]
    fn win32_rig(shim: ShimConfig) -> (GatedBun, Arc<Mutex<Vec<WorkerLaunchMessage>>>) {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&messages);
        let client = Arc::new(Mutex::new(WorkerLaunchClient::new(
            WorkerLaunchClientOptions {
                clock: BarrierClock::create(4).expect("clock"),
                post: Box::new(move |message| sink.lock().expect("lock").push(message)),
                job_id: Box::new(|| "j1".to_string()),
                skip_ack_wait: true,
                ack_timeout_ms: Some(5_000),
                worker_id: None,
            },
        )));
        (install_gated_bun(client, false, shim), messages)
    }

    #[cfg(unix)]
    #[test]
    fn win32_spawn_records_job_containment_and_reports_started_pid() {
        let (bun, messages) = win32_rig(ShimConfig::default());
        let quiet = SpawnOptions {
            stdio: [StdioKind::Ignore; 3],
            ..SpawnOptions::default()
        };
        let child = bun.spawn(&cmd(&["true"]), &quiet).expect("spawn");
        assert_eq!(child.wait().exit_code, Some(0));
        assert_eq!(
            launches(&messages),
            vec![(
                LaunchApi::BunSpawn,
                LaunchContainment::Job,
                LaunchLifetime::Owned
            )]
        );
        let started: Vec<_> = messages
            .lock()
            .expect("lock")
            .iter()
            .filter_map(|message| match message {
                WorkerLaunchMessage::Started { pid, breakaway, .. } => Some((*pid, *breakaway)),
                _ => None,
            })
            .collect();
        assert_eq!(started, vec![(child.pid, false)]);
    }

    // senpi#8555 review P1: Windows Bun.spawnSync runs through the job shim; Bun.$ is refused.
    #[cfg(unix)]
    #[test]
    fn win32_spawn_sync_runs_through_job_shim_and_refuses_missing_or_unassignable() {
        let (bun, messages) = win32_rig(win32_job_shim(r#"{"pid":4321}"#, 5));
        let out = bun
            .spawn_sync(&cmd(&["x.exe", "a b"]), &SpawnOptions::default())
            .expect("spawn_sync");
        assert_eq!(out.pid, 4321);
        assert_eq!(out.status, Some(5));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "launch-shim\nLocal\\senpi-tool-child-test\nx.exe \"a b\"\n"
        );
        assert_eq!(
            launches(&messages),
            vec![(
                LaunchApi::BunSpawnSync,
                LaunchContainment::Job,
                LaunchLifetime::Owned
            )]
        );
        assert!(matches!(
            messages.lock().expect("lock").last(),
            Some(WorkerLaunchMessage::Done {
                exit_code: Some(5),
                ..
            })
        ));

        let (missing, _) = win32_rig(win32_job_shim(
            r#"{"code":"ENOENT","message":"CreateProcessW failed (win32 error 2)"}"#,
            70,
        ));
        let err = missing
            .spawn_sync(&cmd(&["missing.exe"]), &SpawnOptions::default())
            .expect_err("ENOENT");
        assert!(matches!(err, GatedSpawnError::Enoent(ref e) if e.code == "ENOENT"));

        let (refused, refused_msgs) = win32_rig(win32_job_shim(
            r#"{"code":"tool_child_job_assign_failed","message":"tool_child_job_assign_failed: no job"}"#,
            70,
        ));
        let err = refused
            .spawn_sync(&cmd(&["x.exe"]), &SpawnOptions::default())
            .expect_err("refusal");
        assert_eq!(err.to_string(), "tool_child_job_assign_failed: no job");
        assert!(matches!(
            refused_msgs.lock().expect("lock").last(),
            Some(WorkerLaunchMessage::Done {
                exit_code: Some(1),
                ..
            })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn win32_shell_is_refused_before_anything_starts() {
        let (bun, messages) = win32_rig(ShimConfig::default());
        let err = bun
            .shell("echo hi", &SpawnOptions::default())
            .expect_err("Bun.$ refused on win32");
        assert!(
            err.to_string()
                .starts_with("tool_child_launch_unsupported: "),
            "{err}"
        );
        assert!(launches(&messages).is_empty());
    }
}
