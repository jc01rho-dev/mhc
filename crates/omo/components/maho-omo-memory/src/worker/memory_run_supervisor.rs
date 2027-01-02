use super::{
    run_artifacts::{
        CHILD_EXIT_FILENAME, ChildExit, RunChildExit, RunLaunchManifest, RunOutcome, read_run_json,
        unlink_run_artifact, update_run_ledger, write_run_json_atomic,
    },
    supervisor_deadline::{SupervisorDeadline, supervisor_deadline},
    supervisor_group_guard::{GroupGuard, start_group_guard, wait_until_only_own_children_remain},
    supervisor_process_identity::{
        SupervisorRuntimePlatform, get_supervisor_process_start, get_supervisor_runtime_platform,
        parse_supervisor_child_exit, read_supervisor_clock_now,
        record_supervisor_graceful_deadline, schedule_supervisor_deadline,
        signal_own_supervisor_group, taskkill_tree, terminate_supervisor_child_hard,
    },
};
use std::time::Duration;
use std::{collections::BTreeMap, io::Write, path::Path, process::Stdio};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

fn wall_now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64
}
/// A clock the bootstrap cannot read counts as past the deadline, so recovery stays closed.
fn reached_deadline(now: f64, hard_deadline_at: f64) -> bool {
    !now.is_finite() || now >= hard_deadline_at
}
fn runtime_platform(env: &BTreeMap<String, String>) -> SupervisorRuntimePlatform {
    get_supervisor_runtime_platform(env, if cfg!(windows) { "win32" } else { "posix" })
}
fn exit_status(status: std::process::ExitStatus) -> ChildExit {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status
            .signal()
            .and_then(|number| nix::sys::signal::Signal::try_from(number).ok())
            .map(|signal| signal.to_string())
    };
    #[cfg(not(unix))]
    let signal = None;
    ChildExit {
        code: status.code(),
        signal,
    }
}
fn write_bootstrap_status(status: &serde_json::Value) -> std::io::Result<()> {
    let mut output = std::io::stdout().lock();
    match writeln!(output, "{status}").and_then(|()| output.flush()) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

#[cfg(unix)]
struct TerminationSignals {
    term: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}
#[cfg(unix)]
impl TerminationSignals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }
    async fn receive(&mut self) -> std::io::Result<i32> {
        tokio::select! { _ = self.term.recv() => Ok(143), _ = self.interrupt.recv() => Ok(130) }
    }
}
#[cfg(not(unix))]
struct TerminationSignals;
#[cfg(not(unix))]
impl TerminationSignals {
    fn new() -> std::io::Result<Self> {
        Ok(Self)
    }
    async fn receive(&mut self) -> std::io::Result<i32> {
        tokio::signal::ctrl_c().await?;
        Ok(130)
    }
}

/// The grace kill runs on a monotonic timer armed when the deadline fires: a clock that
/// steps back during termination cannot postpone it (dfa940a211). Arming is idempotent,
/// mirroring upstream `armGraceKill`; the slot holds the pending kill's abort handle.
struct GraceKill;
/// The slot holds the pending kill's cancel flag. A std thread (not tokio::spawn) backs the
/// timer because deadline callbacks can run on the notify watcher thread, off-runtime.
type GraceFlag = std::sync::Arc<std::sync::atomic::AtomicBool>;
type GraceSlotInner = Option<GraceFlag>;
impl GraceKill {
    fn arm<F>(slot: &std::sync::Arc<std::sync::Mutex<GraceSlotInner>>, delay_ms: f64, kill: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_some() {
            return;
        }
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        *guard = Some(cancelled.clone());
        drop(guard);
        let duration = std::time::Duration::from_secs_f64((delay_ms.max(0.0)) / 1000.0);
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + duration;
            loop {
                if cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    break;
                }
                std::thread::sleep(
                    Duration::from_millis(5).min(deadline.saturating_duration_since(now)),
                );
            }
            if !cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                kill();
            }
        });
    }
    fn cancel(slot: &std::sync::Arc<std::sync::Mutex<GraceSlotInner>>) {
        if let Some(flag) = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}
type GraceSlot = std::sync::Arc<std::sync::Mutex<GraceSlotInner>>;
fn grace_slot() -> GraceSlot {
    std::sync::Arc::new(std::sync::Mutex::new(None))
}
/// Arms the bootstrap's forced kill of its own group (upstream `armGraceKill`).
fn arm_bootstrap_grace_kill(
    slot: &GraceSlot,
    grace_ms: f64,
    own_pid: u32,
    env: &BTreeMap<String, String>,
) {
    let kill_platform = runtime_platform(env);
    let kill_env = env.clone();
    GraceKill::arm(slot, grace_ms, move || {
        let result = if kill_platform == SupervisorRuntimePlatform::Win32 {
            taskkill_tree(own_pid, false, &kill_env)
        } else {
            signal_own_supervisor_group(own_pid, "SIGKILL", &kill_env)
        };
        if let Err(error) = result {
            maho_ext_api::diagnostic(&error.to_string());
        }
    });
}
/// Startup deadline: the evidence is recorded before the group is killed, and the kill is
/// sent even when recording fails (upstream `stopStartup`).
fn stop_startup(
    deadline: &SupervisorDeadline,
    own_pid: u32,
    env: &BTreeMap<String, String>,
) -> std::io::Result<()> {
    let recorded = deadline.record();
    signal_own_supervisor_group(own_pid, "SIGKILL", env)?;
    recorded
}

/// The native bootstrap uses its stdout pipe for the source's fd 3 status
/// channel. Model stdout/stderr are opened separately from the launch manifest.
pub async fn run_child_bootstrap(run_dir: &Path) -> Result<(), String> {
    run_child_bootstrap_with_entry(run_dir, None, &[]).await
}

/// `--child-bootstrap` body. `executable`/`prefix` name the engine binary the group guard is
/// spawned from (upstream passes `fileURLToPath(import.meta.url)`); `None` skips the guard,
/// the shape the supervisor's containment path only takes on Windows.
pub async fn run_child_bootstrap_with_entry(
    run_dir: &Path,
    executable: Option<&Path>,
    prefix: &[String],
) -> Result<(), String> {
    let mut signals = TerminationSignals::new().map_err(|error| error.to_string())?;
    let mut release = [0_u8; 1];
    if tokio::io::stdin()
        .read(&mut release)
        .await
        .map_err(|error| error.to_string())?
        == 0
    {
        return Ok(());
    }
    let manifest: RunLaunchManifest =
        read_run_json(&run_dir.join("launch.json")).map_err(|error| error.to_string())?;
    let deadline = supervisor_deadline(run_dir, &manifest);
    let mut env: BTreeMap<String, String> = maho_support::env_vars().collect();
    // Test seam (upstream `supervisor-split-clock.cjs`): pin the bootstrap to its own clock so
    // only one enforcer observes the deadline.
    if env
        .get("OMO_MEMORY_SUPERVISOR_ALLOW_TEST_SEAMS")
        .is_some_and(|value| value == "1")
        && let Some(clock) = env.get("TEST_BOOTSTRAP_CLOCK").cloned()
    {
        env.insert("OMO_MEMORY_SUPERVISOR_CLOCK_PATH".into(), clock);
    }
    let platform = runtime_platform(&env);
    let own_pid = std::process::id();

    // POSIX: start the group guard before the model exists, under a bounded startup deadline.
    // No model exists yet and the guard may not even be reading commands; only this detached
    // bootstrap can enforce the deadline without relying on the handshake (b0d3c14f7d).
    let mut finish_guard: Option<GroupGuard> = None;
    if platform == SupervisorRuntimePlatform::Posix
        && let Some(executable) = executable
    {
        let startup_env = env.clone();
        let startup_deadline = deadline.clone();
        let mut cancel_startup =
            schedule_supervisor_deadline(manifest.hard_deadline_at, &env, wall_now, move || {
                if let Err(error) = stop_startup(&startup_deadline, own_pid, &startup_env) {
                    maho_ext_api::diagnostic(&error.to_string());
                }
            })
            .map_err(|error| error.to_string())?;
        let started = start_group_guard(executable, prefix, own_pid).await;
        cancel_startup.cancel();
        finish_guard = Some(started?);
        if read_supervisor_clock_now(&env, wall_now) >= manifest.hard_deadline_at
            || deadline.fired().map_err(|error| error.to_string())?
        {
            stop_startup(&deadline, own_pid, &env).map_err(|error| error.to_string())?;
        }
    }

    let mut command = tokio::process::Command::new(&manifest.command);
    command
        .args(&manifest.args)
        .current_dir(&manifest.cwd)
        .env_clear()
        .envs(&manifest.env)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&manifest.stdout_path).map_err(|error| error.to_string())?)
        .stderr(std::fs::File::create(&manifest.stderr_path).map_err(|error| error.to_string())?);
    // The bootstrap runs without a console on Windows, so a console-subsystem child would allocate
    // a fresh visible one for the whole run unless it is created hidden.
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            write_bootstrap_status(&serde_json::json!({"code":null,"signal":null}))
                .map_err(|error| error.to_string())?;
            return Ok(());
        }
    };
    write_bootstrap_status(&serde_json::json!({"code":child.id(),"signal":"MODEL_PID"}))
        .map_err(|error| error.to_string())?;
    let model_pid = child.id();

    let grace = grace_slot();
    let term_grace = grace.clone();
    let term_env = env.clone();
    let (graceful_sent, mut graceful_received) = tokio::sync::oneshot::channel();
    let graceful = graceful_sent;
    let grace_ms = manifest.termination_grace_ms;
    let term_deadline = deadline.clone();
    let mut cancel_term =
        schedule_supervisor_deadline(manifest.hard_deadline_at, &env, wall_now, move || {
            // The grace runs on a monotonic timer from the moment the deadline fired, so a clock
            // that steps back during termination cannot postpone the forced kill (dfa940a211).
            arm_bootstrap_grace_kill(&term_grace, grace_ms, own_pid, &term_env);
            // The evidence is published before the TERM, so the supervisor and a later signal
            // handler see this deadline even if this clock steps back (4bdf2cef7f).
            if runtime_platform(&term_env) == SupervisorRuntimePlatform::Posix {
                if let Err(error) = term_deadline.record() {
                    maho_ext_api::diagnostic(&error.to_string());
                }
                if let Err(error) = signal_own_supervisor_group(own_pid, "SIGTERM", &term_env) {
                    maho_ext_api::diagnostic(&error.to_string());
                }
            } else {
                if let Err(error) = term_deadline.record() {
                    maho_ext_api::diagnostic(&error.to_string());
                }
                if graceful.send(()).is_err() {
                    maho_ext_api::diagnostic("bootstrap graceful deadline receiver closed");
                }
            }
        })
        .map_err(|error| error.to_string())?;

    let mut tree_kill: Option<bool> = None;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status.map_err(|error| error.to_string()),
            signal = signals.receive() => {
                signal.map_err(|error| error.to_string())?;
                // A plain TERM is not a timeout. A TERM backed by the supervisor's deadline keeps
                // its grace bound even if the supervisor dies and this clock never sees the crossing.
                if runtime_platform(&env) == SupervisorRuntimePlatform::Win32 || cfg!(windows) {
                    kill_model_tree(&mut tree_kill, model_pid, &env).await?;
                } else if deadline.fired().map_err(|error| error.to_string())? {
                    arm_bootstrap_grace_kill(&grace, grace_ms, own_pid, &env);
                }
            }
            _ = &mut graceful_received, if runtime_platform(&env) == SupervisorRuntimePlatform::Win32 => {
                // A bare kill only terminates the model CLI; its descendants survive and keep writing
                // after the supervisor publishes timed_out. The bootstrap stays alive to record child-exit.
                record_supervisor_graceful_deadline(model_pid, &env)
                    .map_err(|error| error.to_string())?;
                kill_model_tree(&mut tree_kill, model_pid, &env).await?;
                break child.wait().await.map_err(|error| error.to_string());
            }
        }
    };
    cancel_term.cancel();
    // The model can close while taskkill is still killing its descendants, so the tree kill finishes
    // before child-exit is recorded. If it failed, record nothing: without a child exit the timed-out
    // supervisor still runs its own forced tree kill at the grace deadline.
    if tree_kill == Some(false) {
        GraceKill::cancel(&grace);
        return Err("the model's process tree could not be terminated".into());
    }
    let status = exit_status(status?);
    // Durable before it is reported: a supervisor that dies after this point loses the pipe message,
    // and recovery may only trust a tip whose child is recorded as having finished cleanly in time.
    let timed_out = deadline.fired().map_err(|error| error.to_string())?
        || reached_deadline(
            read_supervisor_clock_now(&env, wall_now),
            manifest.hard_deadline_at,
        );
    if timed_out {
        deadline.record().map_err(|error| error.to_string())?;
    }
    let child_exit = RunChildExit {
        version: 1,
        run_id: manifest.run_id.clone(),
        attempt: manifest.attempt,
        code: status.code,
        signal: status.signal.clone(),
        finished_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        timed_out,
    };
    write_run_json_atomic(&run_dir.join(CHILD_EXIT_FILENAME), &child_exit, 0o600)
        .map_err(|error| error.to_string())?;
    write_bootstrap_status(&serde_json::json!({"code":status.code,"signal":status.signal}))
        .map_err(|error| error.to_string())?;

    if platform == SupervisorRuntimePlatform::Posix && timed_out {
        // The POSIX model can exit on SIGTERM while descendants in our group are still running:
        // they keep the rest of the grace, and this group leader stays to enforce it without the
        // supervisor. It ends the group as soon as nothing else is left in it, since the
        // supervisor waits for the group (de6b26b0bd).
        let kill_env = env.clone();
        GraceKill::arm(&grace, manifest.termination_grace_ms, move || {
            let result = signal_own_supervisor_group(own_pid, "SIGKILL", &kill_env);
            if let Err(error) = result {
                maho_ext_api::diagnostic(&error.to_string());
            }
        });
        if !cfg!(windows) {
            wait_until_only_own_children_remain().await;
            GraceKill::cancel(&grace);
            signal_own_supervisor_group(own_pid, "SIGKILL", &env)
                .map_err(|error| error.to_string())?;
        }
        return Ok(());
    }
    // The model closed in time and its exit is durable, so contain the group now, whatever the
    // clock reads by this point: the deadline may cross while the exit is being published
    // (de6b26b0bd). Our command pipe closes on exit; the guard contains any remaining group
    // members before its witness disappears. The model's exit is already durable.
    if let Some(mut guard) = finish_guard.take() {
        GraceKill::cancel(&grace);
        if !cfg!(windows) {
            // In-time containment (de6b26b0bd): model descendants that outlived a clean model
            // exit are still group members. Send SIGKILL to the owned group explicitly BEFORE
            // finishing the guard; merely sending `finished` would strand them running.
            signal_own_supervisor_group(own_pid, "SIGKILL", &env)
                .map_err(|error| error.to_string())?;
            guard.finish().await;
            return Ok(());
        }
        guard.finish().await;
    }
    Ok(())
}
/// Kills the model's whole tree once and remembers whether taskkill exited 0 (upstream `killModelTree`).
async fn kill_model_tree(
    done: &mut Option<bool>,
    pid: Option<u32>,
    env: &BTreeMap<String, String>,
) -> Result<(), String> {
    if done.is_none() {
        *done = Some(
            crate::worker::supervisor_process_identity::terminate_supervisor_win32_tree(pid, env)
                .await
                .map_err(|error| error.to_string())?,
        );
    }
    Ok(())
}

struct ContainedBootstrap {
    pid: Option<u32>,
    env: BTreeMap<String, String>,
}
impl Drop for ContainedBootstrap {
    fn drop(&mut self) {
        let Some(pid) = self.pid else {
            return;
        };
        let result = if runtime_platform(&self.env) == SupervisorRuntimePlatform::Win32 {
            taskkill_tree(pid, true, &self.env)
        } else {
            terminate_supervisor_child_hard(runtime_platform(&self.env), Some(pid), true, &self.env)
        };
        if let Err(error) = result {
            maho_ext_api::diagnostic(&error.to_string());
        }
    }
}

/// The terminal lock remains supplied by the native owner until memory-core
/// exposes the upstream's unbounded cross-process gate.
#[allow(clippy::too_many_lines)]
pub async fn run_supervisor(
    run_dir: &Path,
    executable: &Path,
    prefix: &[String],
    gate: impl FnOnce(&mut dyn FnMut() -> Result<(), String>) -> Result<(), String>,
) -> Result<(), String> {
    let mut signals = TerminationSignals::new().map_err(|error| error.to_string())?;
    let launch_path = run_dir.join("launch.json");
    let ledger_path = run_dir.join("ledger.json");
    // Admission publishes this supervisor as queued, waits for a machine slot and rebases both durable
    // deadlines by the queue duration. The manifest the child reads is the rebased one.
    let admission = super::supervisor_admission::admit_supervisor(run_dir)?;
    let manifest: RunLaunchManifest = admission.manifest.clone();
    let deadline = supervisor_deadline(run_dir, &manifest);
    let env: BTreeMap<String, String> = maho_support::env_vars().collect();
    let platform = runtime_platform(&env);

    // Containment witness (b0d3c14f7d): a detached reader whose EOF proves every writer in the
    // bootstrap's group is gone. Only the detached group holds writers after spawn; reader
    // failure requests containment but neither that request nor the reader's disappearance
    // proves EOF (61d9f09187). The slot names this supervisor with the bootstrap's group, so a
    // queued contender cannot reclaim it just because the leader was already reaped.
    #[cfg(unix)]
    let mut witness = if platform == SupervisorRuntimePlatform::Posix {
        Some(start_containment_witness()?)
    } else {
        None
    };
    #[cfg(not(unix))]
    let witness: Option<()> = None;

    let mut command = tokio::process::Command::new(executable);
    command
        .args(prefix)
        .arg("--child-bootstrap")
        .arg(run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        command.process_group(0);
        if let Some(witness) = witness.as_ref() {
            let write_fd = witness.write_fd();
            // SAFETY: dup2/fcntl are async-signal-safe; the closure only touches integers.
            #[allow(unsafe_code)]
            unsafe {
                command.pre_exec(move || {
                    if write_fd != 5 && libc::dup2(write_fd, 5) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(5, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut bootstrap = match command.spawn() {
        Ok(bootstrap) => bootstrap,
        Err(error) => {
            admission.lease.release();
            return Err(error.to_string());
        }
    };
    let pid = bootstrap
        .id()
        .ok_or("child bootstrap did not receive a pid")?;
    // Only the detached group holds the write end now: EOF on the reader means every group
    // writer (bootstrap, guard, model descendants inheriting fd 5) is gone.
    #[cfg(unix)]
    if let Some(witness) = witness.as_mut() {
        witness.close_write();
    }
    let mut containment = ContainedBootstrap {
        pid: Some(pid),
        env: env.clone(),
    };
    // The pipe gate keeps the child idle until its lease ownership and ledger are durable: the
    // slot now belongs to this supervisor and its detached group, so the supervisor may die
    // without freeing the capacity its group still uses (upstream retainFor with the group).
    let retain_result = if witness.is_some() {
        admission.retain_for_supervisor_group(pid)
    } else {
        admission.retain_for_child(pid)
    };
    if let Err(error) = retain_result {
        admission.lease.release();
        return Err(error);
    }
    update_run_ledger(
        &ledger_path,
        &serde_json::Map::from_iter([
            ("childPid".into(), pid.into()),
            (
                "childProcessStart".into(),
                get_supervisor_process_start(pid).into(),
            ),
        ]),
    )
    .map_err(|error| error.to_string())?;
    let control = bootstrap
        .stdout
        .take()
        .ok_or("child bootstrap status pipe is unavailable")?;
    let mut release = bootstrap
        .stdin
        .take()
        .ok_or("child bootstrap release pipe is unavailable")?;
    release
        .write_all(b"1\n")
        .await
        .map_err(|error| error.to_string())?;
    release
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    drop(release);

    let timed_out = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let expired = timed_out.clone();
    let grace = grace_slot();
    let term_grace = grace.clone();
    let term_env = env.clone();
    let model_pid = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(pid));
    let kill_pid = model_pid.clone();
    let (kill_finished, killed) = tokio::sync::oneshot::channel();
    let term_deadline = deadline.clone();
    let mut cancel_term =
        schedule_supervisor_deadline(manifest.hard_deadline_at, &env, wall_now, move || {
            expired.store(true, std::sync::atomic::Ordering::SeqCst);
            // Monotonic grace from the moment the deadline fired: a clock step cannot postpone
            // the kill (dfa940a211).
            let kill_env = term_env.clone();
            let kill_platform = runtime_platform(&kill_env);
            let kill_finished = kill_finished;
            let kill_pid = kill_pid.clone();
            GraceKill::arm(&term_grace, manifest.termination_grace_ms, move || {
                let kill_model = kill_pid.load(std::sync::atomic::Ordering::SeqCst);
                let target = if kill_platform == SupervisorRuntimePlatform::Posix {
                    pid
                } else {
                    kill_model
                };
                let result = if kill_platform == SupervisorRuntimePlatform::Win32 {
                    taskkill_tree(target, false, &kill_env)
                } else {
                    terminate_supervisor_child_hard(kill_platform, Some(target), false, &kill_env)
                };
                if let Err(error) = result {
                    maho_ext_api::diagnostic(&error.to_string());
                }
                if kill_finished.send(()).is_err() {
                    maho_ext_api::diagnostic("supervisor hard-kill receiver closed");
                }
            });
            // Record the deadline before the TERM (4bdf2cef7f): the bootstrap's handler and both
            // durable results then keep the timeout even if a clock steps back.
            if let Err(error) = term_deadline.record() {
                maho_ext_api::diagnostic(&error.to_string());
            }
            let signal_result = match runtime_platform(&term_env) {
                SupervisorRuntimePlatform::Posix => {
                    crate::worker::supervisor_process_identity::signal_supervisor_process_group(
                        pid, "SIGTERM", &term_env,
                    )
                }
                SupervisorRuntimePlatform::Win32 => {
                    record_supervisor_graceful_deadline(Some(pid), &term_env)
                }
            };
            if let Err(error) = signal_result {
                maho_ext_api::diagnostic(&error.to_string());
            }
        })
        .map_err(|error| error.to_string())?;

    let read_status = async {
        let mut text = String::new();
        let mut lines = tokio::io::BufReader::new(control).lines();
        while let Some(line) = lines.next_line().await.map_err(|error| error.to_string())? {
            if let Ok(message) = serde_json::from_str::<serde_json::Value>(&line)
                && message["signal"] == "MODEL_PID"
                && let Some(pid) = message["code"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
            {
                model_pid.store(pid, std::sync::atomic::Ordering::SeqCst);
            }
            text.push_str(&line);
            text.push('\n');
        }
        Ok::<_, String>(text)
    };
    let (wrapper_exit, status_text) = tokio::select! {
        result = async { tokio::join!(bootstrap.wait(), read_status) } => result,
        signal = signals.receive() => return Err(format!("memory supervisor interrupted with {}", signal.map_err(|error| error.to_string())?)),
    };
    let status_text = status_text?;
    // Await the group's EOF before releasing the slot (b0d3c14f7d): the bootstrap can be reaped
    // while its POSIX group survives. A descendant that left the group (a daemon started with
    // process_group(0)) can keep fd 5 open after the group is gone; the child's exit is already
    // durable and the guard contained the group, so report the stuck witness and publish the
    // outcome instead of stalling the supervisor until the launcher's deadline.
    #[cfg(unix)]
    if let Some(witness) = witness.as_mut() {
        if let Err(error) = witness.wait_for_eof().await {
            maho_ext_api::diagnostic(&format!(
                "memory supervisor containment witness: {error}; publishing outcome anyway"
            ));
        }
    }
    let parsed = parse_supervisor_child_exit(&status_text);
    // Win32 lost-status path: await the hard kill BEFORE cancelling the grace timer, or the
    // abort drops the sender and `killed` resolves as a channel error instead of recording
    // the outcome (upstream order).
    if platform == SupervisorRuntimePlatform::Win32
        && timed_out.load(std::sync::atomic::Ordering::SeqCst)
        && parsed.is_none()
    {
        killed.await.map_err(|error| error.to_string())?;
    }
    cancel_term.cancel();
    GraceKill::cancel(&grace);
    let wrapper_exit = exit_status(wrapper_exit.map_err(|error| error.to_string())?);
    containment.pid = None;
    // The bootstrap can enforce the deadline and exit before our own timer ever runs.
    let clock_now = read_supervisor_clock_now(&env, wall_now);
    let deadline_reached = timed_out.load(std::sync::atomic::Ordering::SeqCst)
        || (clock_now.is_finite() && clock_now >= manifest.hard_deadline_at)
        || deadline.fired().map_err(|error| error.to_string())?;
    // If the pipe was lost after the atomic write, keep the model's recorded status, not the
    // bootstrap's exit code or the signal that ended the group (16cc79539c, da148eb298).
    let recorded_exit = if platform == SupervisorRuntimePlatform::Posix && parsed.is_none() {
        read_recorded_child_exit(run_dir, &manifest)
    } else {
        None
    };
    let child_exit = match parsed {
        Some(status) => ChildExit {
            code: status.code.map(|code| code as i32),
            signal: status.signal,
        },
        None => recorded_exit.unwrap_or(wrapper_exit),
    };
    let outcome = RunOutcome {
        version: 1,
        run_id: manifest.run_id.clone(),
        attempt: Some(manifest.attempt),
        finished_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        child_exit,
        timed_out: deadline_reached,
        recovered_from_worktree: None,
    };
    // Capacity is freed only now, after the child's completion is confirmed: a slot released earlier
    // would admit a second run while this one still writes the memory repository.
    admission.lease.release();
    super::run_outcome_publication::publish_run_outcome(run_dir, &manifest, &outcome, gate)?;
    unlink_run_artifact(&launch_path).map_err(|error| error.to_string())
}

/// A kernel EOF independent of stdio teardown: only the detached group has writers after spawn.
/// Reader failure requests containment, but neither that request nor the reader's disappearance
/// proves EOF (upstream `startContainmentWitness`, 61d9f09187).
#[cfg(unix)]
struct ContainmentWitness {
    /// Write end handed to the bootstrap group as fd 5; closed in the supervisor after spawn.
    write: Option<std::os::fd::OwnedFd>,
    /// EOF signal from the reader thread. A plain OS thread, not a tokio blocking task: the
    /// reader stays blocked while any group writer (or a leaked descendant) holds fd 5, and a
    /// tokio Runtime waits for its blocking tasks on drop, which kept the supervisor process
    /// alive past the launcher's deadline when a daemon outlived the run's process group.
    eof: tokio::sync::oneshot::Receiver<std::io::Result<()>>,
}

#[cfg(unix)]
fn start_containment_witness() -> Result<ContainmentWitness, String> {
    // std::io::pipe sets CLOEXEC on both ends on every Unix (pipe2 where it exists, pipe plus
    // FD_CLOEXEC on macOS), so the descriptors stay out of unrelated children.
    let (read, write) = std::io::pipe().map_err(|error| error.to_string())?;
    let write = std::os::fd::OwnedFd::from(write);
    let (sender, eof) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("memory-witness".into())
        .spawn(move || {
            // Await EOF directly on the read end: upstream spawns /bin/cat as the reader and
            // waits for its exit, which is exactly this kernel EOF event (all writers closed).
            let mut file = read;
            let mut buf = [0_u8; 4096];
            use std::io::Read as _;
            let result = loop {
                match file.read(&mut buf) {
                    Ok(0) => break Ok(()),
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => break Err(error),
                }
            };
            let _ = sender.send(result);
        })
        .map_err(|error| error.to_string())?;
    Ok(ContainmentWitness {
        write: Some(write),
        eof,
    })
}

#[cfg(unix)]
impl ContainmentWitness {
    fn write_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.write
            .as_ref()
            .map_or(-1, std::os::fd::OwnedFd::as_raw_fd)
    }
    fn close_write(&mut self) {
        self.write.take();
    }
    async fn wait_for_eof(&mut self) -> Result<(), String> {
        // The reader thread finishes only at writer EOF (every holder of fd 5 closed). Await
        // the oneshot, not the thread handle: a signal sent before or after the wait cannot
        // be missed, and dropping the handle never joins the blocked reader.
        match tokio::time::timeout(std::time::Duration::from_secs(30), &mut self.eof).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => Err(error.to_string()),
            Ok(Err(_closed)) => {
                Err("containment witness task failed: eof sender closed".to_string())
            }
            Err(_) => Err("containment witness EOF timed out".to_string()),
        }
    }
}

/// Reads the model's durable exit record when the status pipe was lost (upstream
/// `readRecordedChildExit`, 16cc79539c): run/attempt must match and the shapes must be sane.
fn read_recorded_child_exit(run_dir: &Path, manifest: &RunLaunchManifest) -> Option<ChildExit> {
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(run_dir.join(CHILD_EXIT_FILENAME)).ok()?)
            .ok()?;
    let exit = read_recorded_child_exit_value(&value, manifest)?;
    Some(exit)
}

fn read_recorded_child_exit_value(
    value: &serde_json::Value,
    manifest: &RunLaunchManifest,
) -> Option<ChildExit> {
    if value.get("version").and_then(serde_json::Value::as_u64) != Some(1)
        || value.get("runId").and_then(serde_json::Value::as_str) != Some(manifest.run_id.as_str())
        || value.get("attempt").and_then(serde_json::Value::as_u64)
            != Some(u64::from(manifest.attempt))
    {
        return None;
    }
    let code = value.get("code")?;
    let signal = value.get("signal")?;
    let code_ok = code.is_number() || code.is_null();
    let signal_ok = signal.is_string() || signal.is_null();
    if !code_ok || !signal_ok {
        return None;
    }
    Some(ChildExit {
        code: code.as_i64().and_then(|value| i32::try_from(value).ok()),
        signal: signal.as_str().map(str::to_owned),
    })
}

pub async fn run_entry(
    args: &[String],
    executable: &Path,
    prefix: &[String],
    gate: impl FnOnce(&Path, &mut dyn FnMut() -> Result<(), String>) -> Result<(), String>,
) -> Result<(), String> {
    if args.first().is_some_and(|arg| arg == "--memory-hook") {
        // Runtime commit validation, not JS packaging: the installed git hooks run the engine's own
        // executable, which validates the staged memory commit here and exits non-zero when it refuses.
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let code = memory_core::memfs::run_memory_hook(&args[1..], &cwd);
        return if code == 0 {
            Ok(())
        } else {
            Err(format!(
                "memory hook {} refused the commit",
                args.get(1).map(String::as_str).unwrap_or("")
            ))
        };
    }
    if args.first().is_some_and(|arg| arg == "--group-guard") {
        let leader_pid = args
            .get(1)
            .and_then(|raw| raw.parse::<u32>().ok())
            .ok_or("group guard leader pid is required")?;
        let env: BTreeMap<String, String> = maho_support::env_vars().collect();
        super::supervisor_group_guard::run_group_guard(leader_pid, &env);
        return Ok(());
    }
    if args.first().is_some_and(|arg| arg == "--child-bootstrap") {
        let directory = args.get(1).ok_or("run directory is required")?;
        return run_child_bootstrap_with_entry(Path::new(directory), Some(executable), prefix)
            .await;
    }
    let directory = Path::new(args.first().ok_or("run directory is required")?);
    run_supervisor(directory, executable, prefix, |operation| {
        gate(directory, operation)
    })
    .await
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::run_artifacts::{RunKind, write_run_json_atomic};
    use super::*;
    use std::os::fd::FromRawFd;

    fn fixture(root: &Path) -> RunLaunchManifest {
        let manifest = RunLaunchManifest {
            version: 1,
            run_id: "run".into(),
            attempt: 1,
            next_attempt: None,
            kind: RunKind::Facts,
            command: "/bin/sh".into(),
            args: vec![],
            cwd: root.to_string_lossy().into_owned(),
            env: BTreeMap::new(),
            hard_deadline_at: wall_now() + 60_000.0,
            queued_at: None,
            memory_root: Some(root.join("memory-root").to_string_lossy().into_owned()),
            max_concurrent_runs: None,
            termination_grace_ms: 100.0,
            max_output_bytes: 1024,
            stdout_path: root.join("stdout").to_string_lossy().into_owned(),
            stderr_path: root.join("stderr").to_string_lossy().into_owned(),
        };
        std::fs::write(&manifest.stdout_path, "")
            .unwrap_or_else(|error| panic!("stdout fixture: {error}"));
        std::fs::write(&manifest.stderr_path, "")
            .unwrap_or_else(|error| panic!("stderr fixture: {error}"));
        write_run_json_atomic(&root.join("launch.json"), &manifest, 0o600)
            .unwrap_or_else(|error| panic!("launch fixture: {error}"));
        write_run_json_atomic(
            &root.join("ledger.json"),
            &serde_json::json!({"version":1,"runId":"run"}),
            0o600,
        )
        .unwrap_or_else(|error| panic!("ledger fixture: {error}"));
        manifest
    }

    #[test]
    fn unreadable_or_expired_clock_counts_as_past_the_deadline() {
        assert!(reached_deadline(f64::NAN, 10.0));
        assert!(reached_deadline(10.0, 10.0));
        assert!(!reached_deadline(9.0, 10.0));
    }

    #[tokio::test]
    async fn release_handshake_records_identity_and_publishes_child_status() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let prefix = vec!["-c".into(), "read release; [ \"$release\" = 1 ] || exit 9; printf '%s\\n' '{\"code\":7,\"signal\":null}'".into()];
        run_supervisor(root.path(), Path::new("/bin/sh"), &prefix, |operation| {
            operation()
        })
        .await
        .unwrap();
        let outcome: RunOutcome = read_run_json(&root.path().join("outcome.json")).unwrap();
        assert_eq!(outcome.child_exit.code, Some(7));
        assert!(!outcome.timed_out);
        assert!(!root.path().join("launch.json").exists());
        let ledger: serde_json::Value = read_run_json(&root.path().join("ledger.json")).unwrap();
        assert_eq!(ledger["launching"], false);
        assert_eq!(ledger["pid"], std::process::id());
        assert!(ledger["childPid"].as_u64().is_some());
    }

    /// Supervisor half of upstream "#given the deadline fired (bootstrap) #when the clock steps
    /// back before the child closes #then both records retain timedOut": the supervisor's own
    /// clock never reaches the deadline, but the bootstrap's recorded evidence keeps the outcome
    /// timed out. The real-process cases live in examples/memory_worker_qa.rs.
    #[tokio::test]
    async fn the_bootstrap_deadline_evidence_retains_timed_out_without_the_supervisor_clock() {
        let root = tempfile::tempdir().unwrap();
        let mut manifest = fixture(root.path());
        // Keep admission from rebasing the deadline used by the bootstrap's marker.
        manifest.queued_at = Some(f64::MAX);
        write_run_json_atomic(&root.path().join("launch.json"), &manifest, 0o600).unwrap();
        let marker = supervisor_deadline(root.path(), &manifest);
        // The marker stands in for the bootstrap's exclusive-create evidence, as the upstream
        // integration test's bootstrap clock crossing would produce it.
        std::fs::write(marker.path(), b"").unwrap();
        let prefix = vec![
            "-c".into(),
            "read release; printf '%s\\n' '{\"code\":0,\"signal\":null}'".into(),
        ];
        run_supervisor(root.path(), Path::new("/bin/sh"), &prefix, |operation| {
            operation()
        })
        .await
        .unwrap();
        let outcome: RunOutcome = read_run_json(&root.path().join("outcome.json")).unwrap();
        assert_eq!(outcome.child_exit.code, Some(0));
        assert_eq!(outcome.child_exit.signal, None);
        assert!(outcome.timed_out);
    }

    #[tokio::test]
    async fn absent_bootstrap_status_uses_wrapper_exit() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let prefix = vec!["-c".into(), "read release; exit 4".into()];
        run_supervisor(root.path(), Path::new("/bin/sh"), &prefix, |operation| {
            operation()
        })
        .await
        .unwrap();
        let outcome: RunOutcome = read_run_json(&root.path().join("outcome.json")).unwrap();
        assert_eq!(outcome.child_exit.code, Some(4));
    }

    #[tokio::test]
    async fn terminal_gate_failure_keeps_launch_and_does_not_publish() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let prefix = vec![
            "-c".into(),
            "read release; printf '%s\\n' '{\"code\":0,\"signal\":null}'".into(),
        ];
        let result = run_supervisor(root.path(), Path::new("/bin/sh"), &prefix, |_| {
            Err("gate unavailable".into())
        })
        .await;
        assert_eq!(result.unwrap_err(), "gate unavailable");
        assert!(root.path().join("launch.json").exists());
        assert!(!root.path().join("outcome.json").exists());
    }
    #[tokio::test]
    async fn entry_requires_directory_before_spawning_or_acquiring_gate() {
        assert_eq!(
            run_entry(&[], Path::new("unused"), &[], |_, _| panic!("no directory"))
                .await
                .unwrap_err(),
            "run directory is required"
        );
        assert_eq!(
            run_entry(
                &["--child-bootstrap".into()],
                Path::new("unused"),
                &[],
                |_, _| panic!("bootstrap never locks")
            )
            .await
            .unwrap_err(),
            "run directory is required"
        );
    }

    #[test]
    fn recorded_child_exit_rejects_run_attempt_mismatch_and_bad_shapes() {
        let manifest = fixture_manifest();
        let good = serde_json::json!({
            "version": 1, "runId": manifest.run_id, "attempt": manifest.attempt,
            "code": 7, "signal": null
        });
        assert_eq!(
            read_recorded_child_exit_value(&good, &manifest),
            Some(ChildExit {
                code: Some(7),
                signal: None
            })
        );
        let mut wrong_run = good.clone();
        wrong_run["runId"] = serde_json::json!("other-run");
        assert_eq!(read_recorded_child_exit_value(&wrong_run, &manifest), None);
        let mut wrong_attempt = good.clone();
        wrong_attempt["attempt"] = serde_json::json!(manifest.attempt + 1);
        assert_eq!(
            read_recorded_child_exit_value(&wrong_attempt, &manifest),
            None
        );
        let mut bad_code = good.clone();
        bad_code["code"] = serde_json::json!("7");
        assert_eq!(read_recorded_child_exit_value(&bad_code, &manifest), None);
        let mut bad_signal = good.clone();
        bad_signal["signal"] = serde_json::json!(7);
        assert_eq!(read_recorded_child_exit_value(&bad_signal, &manifest), None);
        let mut no_code = good.clone();
        no_code.as_object_mut().expect("object").remove("code");
        assert_eq!(read_recorded_child_exit_value(&no_code, &manifest), None);
    }

    fn fixture_manifest() -> RunLaunchManifest {
        RunLaunchManifest {
            version: 1,
            run_id: "run-x".into(),
            attempt: 3,
            next_attempt: None,
            kind: RunKind::Reflection,
            command: "/bin/sh".into(),
            args: vec![],
            cwd: ".".into(),
            env: BTreeMap::new(),
            hard_deadline_at: 0.0,
            queued_at: None,
            memory_root: None,
            max_concurrent_runs: None,
            termination_grace_ms: 0.0,
            max_output_bytes: 1024,
            stdout_path: "out".into(),
            stderr_path: "err".into(),
        }
    }

    #[test]
    fn grace_kill_cancel_before_fire_suppresses_the_kill() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let fired = std::sync::Arc::new(AtomicUsize::new(0));
        let slot = grace_slot();
        let counter = fired.clone();
        GraceKill::arm(&slot, 30.0, move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        GraceKill::cancel(&slot);
        // Bounded event wait (no sleep-poll verdict): after cancel the worker must stay 0.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(fired.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn grace_kill_fires_once_after_the_relative_delay() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let fired = std::sync::Arc::new(AtomicUsize::new(0));
        let slot = grace_slot();
        let counter = fired.clone();
        let counter2 = counter.clone();
        GraceKill::arm(&slot, 20.0, move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        // Idempotent second arm must not double-fire.
        GraceKill::arm(&slot, 20.0, move || {
            counter2.fetch_add(100, Ordering::SeqCst);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while fired.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn containment_witness_waits_for_group_writer_eof() {
        // Real pipe: EOF arrives only after the inherited write end closes. Holding our own
        // write copy keeps EOF pending — exactly the grandchild-holds-fd case.
        let mut witness = start_containment_witness().expect("witness");
        let write_fd = witness.write_fd();
        assert!(write_fd >= 0);
        // Duplicate the write end into a grandchild stand-in: a second File owning a dup.
        let held = {
            // SAFETY: dup of a live owned fd.
            #[allow(unsafe_code)]
            let dup_fd = unsafe { libc::dup(write_fd) };
            assert!(dup_fd >= 0);
            // SAFETY: dup_fd is a fresh descriptor owned until dropped.
            #[allow(unsafe_code)]
            unsafe {
                std::fs::File::from_raw_fd(dup_fd)
            }
        };
        witness.close_write();
        // With `held` alive there is still a writer: wait_for_eof must not complete.
        let pending = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            witness.wait_for_eof(),
        )
        .await;
        assert!(
            pending.is_err(),
            "EOF must wait while a group member holds fd 5"
        );
        drop(held);
        witness
            .wait_for_eof()
            .await
            .expect("EOF after last writer closes");
    }

    #[tokio::test(start_paused = true)]
    async fn witness_timeout_does_not_hold_the_supervisor_runtime_open() {
        // A group-escaping daemon can hold fd 5 open forever. The reader must not be a tokio
        // blocking task: Runtime::drop waits for those, so the supervisor process would never
        // exit and the launcher would mark supervisor_failed at its 30-minute deadline.
        let mut witness = start_containment_witness().expect("witness");
        let write_fd = witness.write_fd();
        assert!(write_fd >= 0);
        // Duplicate the write end as a leaked descendant would keep it open.
        #[allow(unsafe_code)]
        // SAFETY: dup of a live owned fd.
        let held = unsafe { std::fs::File::from_raw_fd(libc::dup(write_fd)) };
        assert!(std::os::fd::AsRawFd::as_raw_fd(&held) >= 0);
        witness.close_write();
        assert_eq!(
            witness.wait_for_eof().await,
            Err("containment witness EOF timed out".to_string())
        );
        // Keep the writer alive across the runtime drop: a blocking-pool reader would hang
        // this test at teardown; the detached OS thread does not.
        std::mem::forget(held);
    }

    /// Leader pid handed to the guard child entry below.
    const GUARD_CHILD_LEADER: &str = "MAHO_TEST_GROUP_GUARD_LEADER";
    const GUARD_CHILD_TEST: &str = "worker::memory_run_supervisor::tests::group_guard_child_entry";

    /// Child-process entry for the group guard lifecycle test: runs the real `--group-guard`
    /// body under the same current-thread runtime `maho-cli` builds for it. Ignored, so it only
    /// runs when that test re-executes this binary with `--ignored --exact` inside a leader group.
    #[test]
    #[ignore = "child-process entry, re-executed by the group guard lifecycle test"]
    fn group_guard_child_entry() {
        let Ok(leader) = std::env::var(GUARD_CHILD_LEADER) else {
            return;
        };
        let leader_pid: u32 = leader.parse().expect("leader pid");
        let env: BTreeMap<String, String> = maho_support::env_vars().collect();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("guard runtime");
        runtime.block_on(async {
            super::super::supervisor_group_guard::run_group_guard(leader_pid, &env);
        });
    }

    /// A detached leader group (bootstrap stand-in) whose model already exited, leaving a
    /// descendant that outlives it, plus a real guard process that joined the group.
    struct GuardedGroup {
        leader: tokio::process::Child,
        pgid: i32,
        descendant: i32,
        guard: tokio::process::Child,
        guard_stdin: Option<tokio::process::ChildStdin>,
        witness: ContainmentWitness,
    }

    async fn start_guarded_group() -> GuardedGroup {
        let bound = Duration::from_secs(10);
        // The witness writer is the leader's stdout, inherited by the descendant: EOF (the
        // supervisor's slot-release condition) arrives only once every group holder is gone.
        let mut witness = start_containment_witness().expect("witness");
        let writer = witness
            .write
            .as_ref()
            .expect("witness writer")
            .try_clone()
            .expect("witness writer clone");
        let mut leader = {
            let mut command = tokio::process::Command::new("/bin/sh");
            command
                .args(["-c", "/bin/sh -c 'sleep 30 & echo $! >&2'; read line"])
                .stdin(Stdio::piped())
                .stdout(Stdio::from(writer))
                .stderr(Stdio::piped())
                .process_group(0);
            command.spawn().expect("leader")
        };
        witness.close_write();
        let pgid = i32::try_from(leader.id().expect("leader pid")).expect("leader pid fits");
        let mut line = String::new();
        let stderr = leader.stderr.take().expect("leader stderr");
        tokio::time::timeout(
            bound,
            tokio::io::BufReader::new(stderr).read_line(&mut line),
        )
        .await
        .expect("descendant started in time")
        .expect("descendant pid read");
        let descendant: i32 = line.trim().parse().expect("descendant pid");

        // The guard joins the leader's group, exactly like the bootstrap's non-detached child.
        let mut guard = {
            let mut command =
                tokio::process::Command::new(std::env::current_exe().expect("test binary"));
            command
                .args([
                    "--exact",
                    GUARD_CHILD_TEST,
                    "--ignored",
                    "--nocapture",
                    "--quiet",
                    "--test-threads=1",
                ])
                .env(GUARD_CHILD_LEADER, pgid.to_string())
                .env_remove("OMO_MEMORY_SUPERVISOR_ALLOW_TEST_SEAMS")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .process_group(pgid);
            command.spawn().expect("guard")
        };
        let guard_stdin = guard.stdin.take();
        let mut lines =
            tokio::io::BufReader::new(guard.stdout.take().expect("guard stdout")).lines();
        tokio::time::timeout(bound, async {
            loop {
                match lines.next_line().await.expect("guard stdout") {
                    Some(line) if line.trim_end().ends_with("ready") => return,
                    Some(_) => {}
                    None => panic!("guard exited before its ready handshake"),
                }
            }
        })
        .await
        .expect("guard ready in time");
        // Keep draining so the harness's own trailing output never hits a closed pipe.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        GuardedGroup {
            leader,
            pgid,
            descendant,
            guard,
            guard_stdin,
            witness,
        }
    }

    /// Guard lifecycle with real processes (no group of the test process is ever signalled):
    /// `finished` releases the guard and leaves the group alone; command-pipe EOF makes the
    /// guard SIGKILL the group it belongs to, which also ends the descendant that outlived the
    /// model, so the witness reaches EOF and the slot can be released. Every wait is an exit or
    /// EOF event under a bounded timeout.
    #[tokio::test]
    async fn group_guard_finish_spares_the_group_and_eof_contains_an_outliving_descendant() {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        use std::os::unix::process::ExitStatusExt;
        let bound = Duration::from_secs(10);

        // finished: clean guard exit, leader and descendant untouched.
        let mut group = start_guarded_group().await;
        assert_ne!(
            nix::unistd::getpgrp().as_raw(),
            group.pgid,
            "the test process stays outside the guarded group"
        );
        let mut stdin = group.guard_stdin.take().expect("guard stdin");
        stdin.write_all(b"finished\n").await.expect("finish write");
        stdin.flush().await.expect("finish flush");
        let status = tokio::time::timeout(bound, group.guard.wait())
            .await
            .expect("guard exit in time")
            .expect("guard wait");
        assert!(status.success(), "finished must not contain: {status:?}");
        drop(stdin);
        assert!(
            group.leader.try_wait().expect("leader state").is_none(),
            "finished leaves the leader alive"
        );
        assert!(
            kill(Pid::from_raw(group.descendant), None).is_ok(),
            "finished leaves the descendant alive"
        );
        // Cleanup names the leader's group explicitly, never kill(0, ...).
        kill(Pid::from_raw(-group.pgid), Signal::SIGKILL).expect("cleanup kill");
        group.witness.wait_for_eof().await.expect("cleanup EOF");
        let status = tokio::time::timeout(bound, group.leader.wait())
            .await
            .expect("leader exit in time")
            .expect("leader wait");
        assert_eq!(status.signal(), Some(9));

        // EOF: the guard contains its own group from inside it.
        let mut group = start_guarded_group().await;
        drop(group.guard_stdin.take());
        let status = tokio::time::timeout(bound, group.guard.wait())
            .await
            .expect("guard exit in time")
            .expect("guard wait");
        assert_eq!(
            status.signal(),
            Some(9),
            "the guard is a group member at the kill"
        );
        let status = tokio::time::timeout(bound, group.leader.wait())
            .await
            .expect("leader exit in time")
            .expect("leader wait");
        assert_eq!(status.signal(), Some(9), "containment SIGKILLs the leader");
        // The descendant held the witness writer: EOF proves it died with the group, so the
        // supervisor's slot release is no longer blocked by it.
        group
            .witness
            .wait_for_eof()
            .await
            .expect("containment ends the outliving descendant");
    }
}
