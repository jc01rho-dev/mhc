//! Stable `mhc` launcher. It lives at the install root, reads `current.json` and hands over to the
//! payload at `versions/<current>/mhc`. Normal updates never replace it.
//!
//! The session ends with the launcher. Linux: they are one process. macOS: the launcher passes on the
//! signals it receives (see `signal_relay`). Windows: the payload is in a job that ends with the
//! launcher (see `end_with_launcher`). Two cases stay uncovered: SIGKILL on macOS, and a Windows
//! launcher killed between starting the payload and assigning it to the job.
//!
//! macOS: TCC charges a process's permission requests to its responsible process, which a child
//! inherits from its parent. Left alone, that is whatever started `mhc`: the terminal app, or a
//! bundle-less helper such as the one a remote session runs under, whose grants tccd cannot match.
//! So the launcher first makes itself responsible: it restarts its own executable with the disclaim
//! spawn attribute (`responsibility_spawnattrs_setdisclaim`, see the `responsibility` module), waits
//! for that copy and ends as it did. The copy, now responsible for itself, does not exec the
//! payload: it stays the running process as the payload's parent, waits for it and ends as it did:
//! with its exit code, or by the signal that ended it. The payload is a plain child and inherits the
//! launcher as its responsible process, so tccd charges the stable launcher at the install root,
//! which normal updates never replace, rather than `versions/<v>/mhc`, whose path changes every
//! release. A grant given to `mhc` is therefore meant to survive updates. The price is that grants of
//! the terminal app (Full Disk Access) do not reach mhc; `MAHO_MACOS_INHERIT_TCC=1` skips the restart
//! and keeps them. Both waiting launchers pass on the signals sent to them (see `signal_relay`).

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use serde::Deserialize;

const REINSTALL: &str = "reinstall mhc using the release installer";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pointer {
    schema_version: u32,
    current: String,
}

fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 128
        && !version.starts_with('.')
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
}

fn install_root() -> Result<PathBuf, String> {
    let executable = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| format!("cannot locate launcher: {error}"))?;
    executable
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "launcher has no parent directory".to_owned())
}

fn payload(root: &Path) -> Result<PathBuf, String> {
    let pointer_path = root.join("current.json");
    let bytes = std::fs::read(&pointer_path).map_err(|error| {
        format!(
            "cannot read {}: {error}; {REINSTALL}",
            pointer_path.display()
        )
    })?;
    let pointer: Pointer = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid {}: {error}; {REINSTALL}", pointer_path.display()))?;
    if pointer.schema_version != 1 || !valid_version(&pointer.current) {
        return Err(format!(
            "unsupported {}; {REINSTALL}",
            pointer_path.display()
        ));
    }
    let target = root
        .join("versions")
        .join(&pointer.current)
        .join(format!("mhc{}", std::env::consts::EXE_SUFFIX));
    if !target.is_file() {
        return Err(format!(
            "mhc {} is missing at {}; {REINSTALL}",
            pointer.current,
            target.display()
        ));
    }
    Ok(target)
}

/// Other Unix systems have no TCC, so the launcher hands its process over to the payload: a
/// running session's image stays the payload it started with across later updates.
#[cfg(all(unix, not(target_os = "macos")))]
fn launch(mut command: Command, target: &Path) -> Result<ExitStatus, String> {
    use std::os::unix::process::CommandExt;
    if let Some(argv0) = std::env::args_os().next() {
        command.arg0(argv0);
    }
    Err(format!(
        "cannot execute {}: {}",
        target.display(),
        command.exec()
    ))
}

/// macOS keeps the launcher running as the payload's parent (see the module docs) and returns how
/// the payload ended.
#[cfg(all(unix, target_os = "macos"))]
fn launch(mut command: Command, target: &Path) -> Result<ExitStatus, String> {
    use std::os::unix::process::CommandExt;

    if let Some(argv0) = std::env::args_os().next() {
        command.arg0(argv0);
    }
    command.env_remove(responsibility::DISCLAIMED);
    signal_relay::wait_relaying(move || {
        let mut child = command.spawn()?;
        let pid = child.id() as i32;
        Ok((pid, move || child.try_wait()))
    })
    .map_err(|error| format!("cannot run {}: {error}", target.display()))
}

/// A launcher that waits for its child must not die of a signal meant for it and leave the child
/// orphaned (omo `runChild`, omo#13650).
#[cfg(all(unix, any(target_os = "macos", test)))]
mod signal_relay {
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use nix::sys::signal::{SigSet, Signal, kill};
    use nix::unistd::Pid;
    use tokio::signal::unix::{Signal as Listener, SignalKind, signal};

    /// Runs `start`, which returns a child's pid and a non-blocking reap of it, and returns how
    /// that child ended. Meanwhile SIGTERM, SIGHUP, SIGUSR1 and SIGUSR2, which are sent to one
    /// process, are passed on to the child; SIGINT and SIGQUIT, which the terminal sends to the
    /// whole process group, are only outlived. The launcher listens before `start` runs, so an
    /// early signal is not lost, and a caught signal is back to its default in the child. A signal
    /// inherited ignored is left alone, so the child inherits that too.
    pub(super) fn wait_relaying<W>(
        start: impl FnOnce() -> io::Result<(i32, W)>,
    ) -> io::Result<ExitStatus>
    where
        W: FnMut() -> io::Result<Option<ExitStatus>>,
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(relay(start))
    }

    async fn relay<W>(start: impl FnOnce() -> io::Result<(i32, W)>) -> io::Result<ExitStatus>
    where
        W: FnMut() -> io::Result<Option<ExitStatus>>,
    {
        let mut terminate = listen(Signal::SIGTERM)?;
        let mut hangup = listen(Signal::SIGHUP)?;
        let mut user1 = listen(Signal::SIGUSR1)?;
        let mut user2 = listen(Signal::SIGUSR2)?;
        let mut interrupt = listen(Signal::SIGINT)?;
        let mut quit = listen(Signal::SIGQUIT)?;
        let mut child_changed = signal(SignalKind::child())?;
        let (pid, mut reap) = start()?;
        // A SIGCHLD inherited blocked would never arrive. Unblocked only after `start`, so the
        // child keeps the mask it was to have.
        SigSet::from(Signal::SIGCHLD).thread_unblock()?;
        loop {
            // The child is reaped here, on the thread that signals it, so its pid cannot have gone
            // to another process when a signal is passed on below.
            if let Some(status) = reap()? {
                return Ok(status);
            }
            let relayed = tokio::select! {
                biased;
                _ = child_changed.recv() => continue,
                () = received(&mut terminate) => Signal::SIGTERM,
                () = received(&mut hangup) => Signal::SIGHUP,
                () = received(&mut user1) => Signal::SIGUSR1,
                () = received(&mut user2) => Signal::SIGUSR2,
                () = received(&mut interrupt) => continue,
                () = received(&mut quit) => continue,
            };
            if let Err(error) = kill(Pid::from_raw(pid), relayed) {
                eprintln!("mhc: cannot pass {} on: {error}", relayed.as_str());
            }
        }
    }

    /// A listener for `wanted`, or `None` when this process inherited it ignored (`nohup`, a
    /// shell's background job): a caught signal is reset to its default in a child.
    fn listen(wanted: Signal) -> io::Result<Option<Listener>> {
        let number = wanted as libc::c_int;
        // SAFETY: all zeroes is a valid `sigaction`, which the call below overwrites.
        #[allow(unsafe_code)]
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: with a null new action the call only writes the disposition to `current`.
        #[allow(unsafe_code)]
        let status = unsafe { libc::sigaction(number, std::ptr::null(), &mut current) };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        if current.sa_sigaction == libc::SIG_IGN {
            return Ok(None);
        }
        signal(SignalKind::from_raw(number)).map(Some)
    }

    /// Completes when `listener`'s signal arrives, never for a signal not listened for.
    async fn received(listener: &mut Option<Listener>) {
        match listener {
            Some(listener) => {
                listener.recv().await;
            }
            None => std::future::pending().await,
        }
    }

    /// When a signal ended the child, ends this process by the same signal, so that its parent sees
    /// what it would have seen under `exec`: a shell stops its loop for a child killed by SIGINT,
    /// not for one that exits with a code. Returns when the child exited by itself.
    pub(super) fn die_of_the_childs_signal(status: ExitStatus) {
        let Some(number) = status.signal() else {
            return;
        };
        // SAFETY: restores the default disposition of the signal in place of the listener and
        // raises it; neither call touches memory of this program.
        #[allow(unsafe_code)]
        unsafe {
            libc::signal(number, libc::SIG_DFL);
            libc::raise(number);
        }
        // The signal is blocked here: report it the way a shell does.
        std::process::exit(128 + number);
    }
}

/// Makes the launcher the responsible process of the payload it starts (see the module docs).
///
/// The disclaim call is private libSystem API (LLDB and Chromium use it for the same reason), so it
/// is resolved with `dlsym`: when it is missing the launcher carries on undisclaimed.
#[cfg(all(unix, target_os = "macos"))]
mod responsibility {
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::ExitStatus;

    /// Set in the environment of the launcher copy started disclaimed, so that it does not restart
    /// itself again; the copy removes it from the payload's environment.
    pub(super) const DISCLAIMED: &str = "MHC_LAUNCHER_DISCLAIMED";

    /// Set to `1` by the user to keep the terminal app responsible, so that its grants apply to mhc
    /// and mhc's own do not.
    const INHERIT_TCC: &str = "MAHO_MACOS_INHERIT_TCC";

    pub(super) fn keeps_terminal_responsible(value: Option<&OsStr>) -> bool {
        value.is_some_and(|value| value == "1")
    }

    /// `responsibility_spawnattrs_setdisclaim`: makes the spawned process its own responsible
    /// process. Returns 0 on success.
    type SetDisclaim =
        unsafe extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int;

    fn lookup(name: &CStr) -> Option<*mut libc::c_void> {
        // SAFETY: `dlsym` only reads the NUL-terminated symbol name.
        #[allow(unsafe_code)]
        let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        (!symbol.is_null()).then_some(symbol)
    }

    fn set_disclaim() -> Option<SetDisclaim> {
        let symbol = lookup(c"responsibility_spawnattrs_setdisclaim")?;
        // SAFETY: libSystem exports this symbol with the `SetDisclaim` signature.
        #[allow(unsafe_code)]
        Some(unsafe { std::mem::transmute::<*mut libc::c_void, SetDisclaim>(symbol) })
    }

    /// Restarts the launcher as its own responsible process and returns how that copy ended, or
    /// `None` when this process should start the payload itself: it is the restarted copy, the user
    /// opted out with [`INHERIT_TCC`], or libSystem lacks the disclaim call.
    ///
    /// There is no check for a launcher that is already responsible for itself:
    /// `responsibility_get_pid_responsible_for_pid` answers with the caller's own pid both then and
    /// when no responsible process was ever set, while tccd still charges an ancestor (measured
    /// under a remote-session daemon), so the launcher always restarts once.
    pub(super) fn restart_disclaimed() -> Option<Result<ExitStatus, String>> {
        if std::env::var_os(DISCLAIMED).is_some()
            || keeps_terminal_responsible(std::env::var_os(INHERIT_TCC).as_deref())
        {
            return None;
        }
        let executable = match std::env::current_exe() {
            Ok(executable) => executable,
            Err(error) => return Some(Err(format!("cannot locate launcher: {error}"))),
        };
        let argv: Vec<OsString> = std::env::args_os().collect();
        let result = run_disclaimed(&executable, &argv)?;
        Some(result.map_err(|error| {
            format!(
                "cannot restart {} as its own responsible process: {error}",
                executable.display()
            )
        }))
    }

    /// Runs `executable` with `argv` (argv[0] included), this process's environment plus
    /// [`DISCLAIMED`], working directory, stdio and signal mask, as its own responsible process,
    /// waits for it and returns how it ended. `None` when libSystem lacks the disclaim call.
    pub(super) fn run_disclaimed(
        executable: &Path,
        argv: &[OsString],
    ) -> Option<io::Result<ExitStatus>> {
        let set_disclaim = set_disclaim()?;
        Some(super::signal_relay::wait_relaying(move || {
            let pid = spawn(executable, argv, set_disclaim)?;
            Ok((pid, move || try_wait(pid)))
        }))
    }

    /// A `posix_spawnattr_t` that is destroyed when dropped.
    struct SpawnAttr(libc::posix_spawnattr_t);

    impl SpawnAttr {
        fn new() -> io::Result<Self> {
            let mut raw: libc::posix_spawnattr_t = std::ptr::null_mut();
            // SAFETY: `raw` is a valid out-pointer; on success the call stores the attribute
            // object in it, and `Drop` destroys that object.
            #[allow(unsafe_code)]
            let status = unsafe { libc::posix_spawnattr_init(&mut raw) };
            errno_result(status)?;
            Ok(Self(raw))
        }
    }

    impl Drop for SpawnAttr {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from a successful `posix_spawnattr_init` and is destroyed only
            // here, after `posix_spawn` has returned.
            #[allow(unsafe_code)]
            let _ = unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
        }
    }

    fn spawn(
        executable: &Path,
        argv: &[OsString],
        set_disclaim: SetDisclaim,
    ) -> io::Result<libc::pid_t> {
        let path = c_string(executable.as_os_str())?;
        let argv = argv
            .iter()
            .map(|argument| c_string(argument))
            .collect::<io::Result<Vec<_>>>()?;
        let envp = std::env::vars_os()
            .filter(|(name, _)| name != DISCLAIMED)
            .chain(std::iter::once((DISCLAIMED.into(), "1".into())))
            .map(|(mut entry, value)| {
                entry.push("=");
                entry.push(value);
                c_string(&entry)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let argv_ptrs = null_terminated(&argv);
        let envp_ptrs = null_terminated(&envp);

        let mut attr = SpawnAttr::new()?;
        // SAFETY: `attr.0` is an initialized attribute object that the call only sets a flag in.
        #[allow(unsafe_code)]
        let disclaimed = unsafe { set_disclaim(&mut attr.0, 1) };
        errno_result(disclaimed)?;
        let mut pid: libc::pid_t = 0;
        // SAFETY: `path`, `argv` and `envp` own the strings the pointers reference and outlive the
        // call; both pointer arrays end in NULL; `attr` is an initialized attribute object; `pid`
        // is a valid out-pointer; a null file-actions pointer means no file actions.
        #[allow(unsafe_code)]
        let status = unsafe {
            libc::posix_spawn(
                &mut pid,
                path.as_ptr(),
                std::ptr::null(),
                &attr.0,
                argv_ptrs.as_ptr(),
                envp_ptrs.as_ptr(),
            )
        };
        errno_result(status)?;
        Ok(pid)
    }

    /// Reaps `pid` if it has terminated, without waiting for it.
    fn try_wait(pid: libc::pid_t) -> io::Result<Option<ExitStatus>> {
        let mut status: libc::c_int = 0;
        // SAFETY: `status` is a live c_int that the kernel fills in; `pid` is this process's
        // child.
        #[allow(unsafe_code)]
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        match waited {
            -1 => Err(io::Error::last_os_error()),
            0 => Ok(None),
            _ => Ok(Some(ExitStatus::from_raw(status))),
        }
    }

    fn c_string(value: &OsStr) -> io::Result<CString> {
        CString::new(value.as_bytes()).map_err(io::Error::from)
    }

    /// Turns the errno-style status the spawn calls return into a result.
    fn errno_result(status: libc::c_int) -> io::Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status))
        }
    }

    /// The NULL-terminated pointer array `posix_spawn` takes for argv and envp.
    fn null_terminated(strings: &[CString]) -> Vec<*mut libc::c_char> {
        strings
            .iter()
            .map(|string| string.as_ptr().cast_mut())
            .chain(std::iter::once(std::ptr::null_mut()))
            .collect()
    }
}

#[cfg(windows)]
fn launch(mut command: Command, target: &Path) -> Result<ExitStatus, String> {
    // The child owns the console: keep Ctrl+C / Ctrl+Break from terminating the launcher first.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let _runtime = runtime.enter();
    // without a console there is no Ctrl+C to forward.
    let _ctrl_c = tokio::signal::windows::ctrl_c().ok();
    let _ctrl_break = tokio::signal::windows::ctrl_break().ok();
    // The same when the window closes or the user logs off: the payload ends with the launcher, and
    // must first get the few seconds Windows gives it to save its session.
    let _ctrl_close = tokio::signal::windows::ctrl_close().ok();
    let _ctrl_logoff = tokio::signal::windows::ctrl_logoff().ok();
    let _ctrl_shutdown = tokio::signal::windows::ctrl_shutdown().ok();
    // The payload gets inheritable duplicates of the standard handles. Left inheritable, the launcher's
    // own would reach it as well, unknown to it, and through it every process it starts.
    if let Err(error) = maho_tool_child::std_handles::make_inherited_handles_private() {
        warn(&format!(
            "could not keep stdio private from child processes: {error}"
        ));
    }
    let failed = |error: std::io::Error| format!("cannot run {}: {error}", target.display());
    let mut child = command.spawn().map_err(failed)?;
    end_with_launcher(&mut child);
    let status = child.wait().map_err(failed)?;
    Ok(status)
}

#[cfg(windows)]
fn warn(message: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "Warning: {message}");
}

/// Puts the payload in a job that Windows ends together with this process, however that ends. The
/// processes the payload starts are not in the job: a detached host outlives the session as before.
///
/// Nothing closes the job here. This process holds its only handle until it is gone, also after a
/// failed assignment, because closing it would end a payload that did join.
#[cfg(windows)]
fn end_with_launcher(child: &mut std::process::Child) {
    use maho_tool_child::windows_job::{WindowsJob, load_kernel32_job};
    let Some(kernel) = load_kernel32_job() else {
        return;
    };
    let assigned =
        WindowsJob::create_without_children(kernel).and_then(|job| job.assign(child.id()));
    if let Err(error) = assigned
        // A payload that has already ended cannot join a job and needs none.
        && !matches!(child.try_wait(), Ok(Some(_)))
    {
        warn(&format!(
            "mhc keeps running if its launcher is killed: {error}"
        ));
    }
}

fn run() -> Result<ExitStatus, String> {
    #[cfg(all(unix, target_os = "macos"))]
    if let Some(restarted) = responsibility::restart_disclaimed() {
        return restarted;
    }
    let root = install_root()?;
    let target = payload(&root)?;
    let mut command = Command::new(&target);
    command
        .args(std::env::args_os().skip(1))
        .env("MHC_INSTALL_ROOT", &root);
    launch(command, &target)
}

/// Ends the launcher as its child ended: with the same exit code, or by the same signal.
fn end_like(status: ExitStatus) -> ! {
    #[cfg(all(unix, any(target_os = "macos", test)))]
    signal_relay::die_of_the_childs_signal(status);
    std::process::exit(status.code().unwrap_or(1))
}

fn main() {
    match run() {
        Ok(status) => end_like(status),
        Err(error) => {
            eprintln!("mhc: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(all(test, unix))]
mod launch_tests {
    use super::*;
    use nix::sys::signal::{SigSet, Signal, kill};
    use nix::unistd::Pid;
    use std::os::unix::process::ExitStatusExt;

    /// Set for the copy of this test binary that stands in for a waiting launcher, so that the
    /// signals sent to it and what it inherits stay out of the test runner, whose other tests
    /// relay signals too.
    const STAND_IN: &str = "MHC_LAUNCHER_TEST_STAND_IN";

    /// The stand-in's exit code after its own assertions passed.
    const PASSED: i32 = 23;

    const LISTENED: [Signal; 6] = [
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGUSR1,
        Signal::SIGUSR2,
        Signal::SIGINT,
        Signal::SIGQUIT,
    ];

    /// Runs the test `name` again in a process of its own, with the default disposition for every
    /// signal the launcher listens for unless `configure` says otherwise, and returns how it ended.
    fn run_stand_in(
        name: &str,
        configure: impl FnOnce(&mut tokio::process::Command),
    ) -> std::process::Output {
        let mut command =
            tokio::process::Command::new(std::env::current_exe().expect("test binary"));
        let filter = format!("launch_tests::{name}");
        command
            .args(["--exact", filter.as_str(), "--nocapture"])
            .env(STAND_IN, "1")
            .kill_on_drop(true);
        set_dispositions(&mut command, libc::SIG_DFL);
        configure(&mut command);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(60), command.output()).await
            })
            .expect("the stand-in launcher ends")
            .expect("the stand-in launcher runs")
    }

    fn set_dispositions(command: &mut tokio::process::Command, disposition: libc::sighandler_t) {
        // SAFETY: the closure only calls `signal`, which is async-signal-safe.
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(move || {
                for signal in LISTENED {
                    libc::signal(signal as libc::c_int, disposition);
                }
                Ok(())
            })
        };
    }

    /// The stand-in's side: waits for `child` the way the launcher does, running `meanwhile` once
    /// the launcher listens and the child is started.
    fn wait_as_launcher(
        mut child: Command,
        meanwhile: impl FnOnce(&mut std::process::Child) -> std::io::Result<()>,
    ) -> ExitStatus {
        signal_relay::wait_relaying(move || {
            let mut child = child.spawn()?;
            meanwhile(&mut child)?;
            let pid = child.id() as i32;
            Ok((pid, move || child.try_wait()))
        })
        .expect("the launcher waits for its child")
    }

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    /// The signals reach the stand-in launcher; the shell stands in for the payload and leaves with
    /// 42 only when the signal is passed on to it.
    #[test]
    fn a_waiting_launcher_passes_its_signals_on_and_outlives_an_interrupt() {
        use std::io::BufRead;

        if std::env::var_os(STAND_IN).is_none() {
            let output = run_stand_in(
                "a_waiting_launcher_passes_its_signals_on_and_outlives_an_interrupt",
                |_| {},
            );
            assert_eq!(output.status.code(), Some(PASSED), "{output:?}");
            return;
        }
        for relayed in [
            Signal::SIGTERM,
            Signal::SIGHUP,
            Signal::SIGUSR1,
            Signal::SIGUSR2,
        ] {
            let name = relayed.as_str().trim_start_matches("SIG");
            // `wait` returns on a trapped signal; the background sleep ends a broken relay.
            let script = format!("trap 'kill $!; exit 42' {name}; sleep 30 & echo ready; wait");
            let mut payload = shell(&script);
            payload.stdout(std::process::Stdio::piped());
            let status = wait_as_launcher(payload, |child| {
                let mut ready = String::new();
                if let Some(stdout) = child.stdout.take() {
                    std::io::BufReader::new(stdout).read_line(&mut ready)?;
                }
                assert_eq!(ready, "ready\n");
                kill(Pid::this(), Signal::SIGINT)?;
                kill(Pid::this(), relayed)?;
                Ok(())
            });
            assert_eq!(status.code(), Some(42), "{name}");
        }
        std::process::exit(PASSED);
    }

    /// `nohup` and a shell's background job start `mhc` with signals ignored, which the payload
    /// must inherit: each signal here would end a payload that got its default back.
    #[test]
    fn signals_the_launcher_inherits_ignored_stay_ignored_in_the_payload() {
        if std::env::var_os(STAND_IN).is_none() {
            let output = run_stand_in(
                "signals_the_launcher_inherits_ignored_stay_ignored_in_the_payload",
                |command| set_dispositions(command, libc::SIG_IGN),
            );
            assert_eq!(output.status.code(), Some(7), "{output:?}");
            return;
        }
        let payload = shell("for s in TERM HUP USR1 USR2 INT QUIT; do kill -$s $$; done; exit 7");
        end_like(wait_as_launcher(payload, |_| Ok(())));
    }

    /// A shell stops its loop for a child killed by SIGINT, not for one that exits with a code.
    #[test]
    fn the_launcher_ends_by_the_signal_that_ended_the_payload() {
        if let Ok(name) = std::env::var(STAND_IN) {
            let payload = shell(&format!("kill -{name} $$"));
            end_like(wait_as_launcher(payload, |_| Ok(())));
        }
        for ended_by in [Signal::SIGINT, Signal::SIGTERM] {
            let name = ended_by.as_str().trim_start_matches("SIG");
            let output = run_stand_in(
                "the_launcher_ends_by_the_signal_that_ended_the_payload",
                |command| {
                    command.env(STAND_IN, name);
                },
            );
            assert_eq!(output.status.signal(), Some(ended_by as i32), "{output:?}");
        }
    }

    /// A parent may hand `mhc` a blocked SIGCHLD, which must not leave the launcher waiting for a
    /// payload that has already ended.
    #[test]
    fn a_blocked_sigchld_does_not_keep_the_launcher_waiting() {
        if std::env::var_os(STAND_IN).is_none() {
            let output = run_stand_in(
                "a_blocked_sigchld_does_not_keep_the_launcher_waiting",
                |command| {
                    // SAFETY: the closure only changes the signal mask, which is
                    // async-signal-safe.
                    #[allow(unsafe_code)]
                    unsafe {
                        command.pre_exec(|| Ok(SigSet::from(Signal::SIGCHLD).thread_block()?))
                    };
                },
            );
            assert_eq!(
                output.status.signal(),
                Some(Signal::SIGTERM as i32),
                "{output:?}"
            );
            return;
        }
        // Still running when the launcher first looks, so only SIGCHLD reports its end.
        let mut payload = Command::new("sleep");
        payload.arg("30");
        end_like(wait_as_launcher(payload, |_| {
            Ok(kill(Pid::this(), Signal::SIGTERM)?)
        }));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn exec_launch_reports_exec_failures() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("missing-payload");
        let command = Command::new(&target);
        let error = launch(command, &target).unwrap_err();
        assert!(
            error.starts_with("cannot execute "),
            "exec failure should surface as an execute error: {error}"
        );
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn spawn_launch_reports_spawn_failures_instead_of_claiming_exec_failed() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("missing-payload");
        let command = Command::new(&target);
        let error = launch(command, &target).unwrap_err();
        assert!(
            error.starts_with("cannot run "),
            "spawn failure should surface as a run error: {error}"
        );
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn spawn_launch_runs_the_payload_as_a_child_and_returns_its_exit_code() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("payload.sh");
        std::fs::write(&target, "#!/bin/sh\nexit 41\n").unwrap();
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        #[allow(unused_imports)]
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&target, perms).unwrap();
        let status = launch(Command::new(&target), &target).unwrap();
        assert_eq!(status.code(), Some(41));
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn spawn_launch_keeps_the_disclaim_marker_from_the_payload() {
        let mut command = shell("test -z \"${MHC_LAUNCHER_DISCLAIMED+set}\" && exit 41");
        command.env(responsibility::DISCLAIMED, "1");
        let status = launch(command, Path::new("/bin/sh")).unwrap();
        assert_eq!(status.code(), Some(41));
    }

    /// A stand-in for the restarted launcher copy. It writes its pid, its responsible pid, its argv
    /// and environment, and the responsible pid of a plain child it starts (the stand-in for the
    /// payload) to the file named by argv[1] as NUL-terminated `name=value` fields.
    #[cfg(all(unix, target_os = "macos"))]
    const PROBE_C: &str = r#"
#include <limits.h>
#include <mach-o/dyld.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
extern int responsibility_get_pid_responsible_for_pid(int);

static void field(FILE *out, const char *name, const char *value) {
    fprintf(out, "%s=%s%c", name, value, 0);
}

static void pid_field(FILE *out, const char *name, int pid) {
    char text[16];
    snprintf(text, sizeof text, "%d", pid);
    field(out, name, text);
}

int main(int argc, char **argv) {
    int payload = argc > 2 && strcmp(argv[1], "--payload") == 0;
    const char *report = argc > 1 ? argv[payload ? 2 : 1] : NULL;
    FILE *out = report ? fopen(report, payload ? "a" : "w") : NULL;
    if (!out) return 70;
    int self = getpid();
    int responsible = responsibility_get_pid_responsible_for_pid(self);
    if (payload) {
        pid_field(out, "payload_responsible", responsible);
        return fclose(out) == 0 ? 0 : 71;
    }
    pid_field(out, "self", self);
    pid_field(out, "responsible", responsible);
    for (int i = 0; i < argc; i++) field(out, "argv", argv[i]);
    for (char **entry = environ; *entry; entry++) field(out, "env", *entry);
    if (fclose(out) != 0) return 71;

    char exe[PATH_MAX];
    uint32_t size = sizeof exe;
    char *args[] = {exe, "--payload", (char *)report, NULL};
    pid_t pid;
    int status;
    if (_NSGetExecutablePath(exe, &size) != 0) return 72;
    if (posix_spawn(&pid, exe, NULL, NULL, args, environ) != 0) return 73;
    if (waitpid(pid, &status, 0) != pid) return 74;
    return WIFEXITED(status) && WEXITSTATUS(status) == 0 ? 0 : 75;
}
"#;

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn the_restarted_launcher_is_responsible_for_itself_and_for_the_payload_it_starts() {
        // Without the disclaim the probe inherits the test runner's responsible process: then it is
        // not its own, and neither is the payload's. When the runner has none (every process names
        // itself), the first assertion holds anyway and the payload's answer tells the two apart.
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("probe.c");
        std::fs::write(&source, PROBE_C).unwrap();
        let probe = dir.path().join("probe");
        let compiled = Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&probe)
            .status()
            .unwrap();
        assert!(compiled.success());
        let report = dir.path().join("report");
        let argv = [
            std::ffi::OsString::from("mhc"),
            report.clone().into_os_string(),
            std::ffi::OsString::from("second arg"),
        ];
        let status = responsibility::run_disclaimed(&probe, &argv)
            .expect("libSystem has responsibility_spawnattrs_setdisclaim");
        assert_eq!(status.unwrap().code(), Some(0));
        let fields: Vec<String> = std::fs::read(&report)
            .unwrap()
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty())
            .map(|field| String::from_utf8_lossy(field).into_owned())
            .collect();
        let field = |name: &str| -> Vec<&str> {
            fields
                .iter()
                .filter_map(|line| line.strip_prefix(name)?.strip_prefix('='))
                .collect()
        };
        let own = field("self");
        assert_eq!(own.len(), 1, "{fields:?}");
        assert_eq!(
            field("responsible"),
            own,
            "the copy is not its own responsible process"
        );
        assert_eq!(
            field("payload_responsible"),
            own,
            "the payload does not inherit the copy as its responsible process"
        );
        let report = report.to_string_lossy();
        assert_eq!(field("argv"), ["mhc", report.as_ref(), "second arg"]);
        let environment = field("env");
        assert!(
            environment.contains(&"MHC_LAUNCHER_DISCLAIMED=1"),
            "{environment:?}"
        );
        for (name, value) in
            std::env::vars_os().filter(|(name, _)| name != "MHC_LAUNCHER_DISCLAIMED")
        {
            let entry = format!("{}={}", name.to_string_lossy(), value.to_string_lossy());
            assert!(
                environment.contains(&entry.as_str()),
                "inherited {entry} is missing from {environment:?}"
            );
        }
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn the_restarted_launcher_reports_how_the_copy_ended() {
        let argv = ["sh", "-c", "exit 41"].map(std::ffi::OsString::from);
        let status = responsibility::run_disclaimed(Path::new("/bin/sh"), &argv)
            .expect("libSystem has responsibility_spawnattrs_setdisclaim");
        assert_eq!(status.unwrap().code(), Some(41));
        let killed = ["sh", "-c", "kill -KILL $$"].map(std::ffi::OsString::from);
        let status = responsibility::run_disclaimed(Path::new("/bin/sh"), &killed)
            .expect("libSystem has responsibility_spawnattrs_setdisclaim");
        assert_eq!(status.unwrap().signal(), Some(Signal::SIGKILL as i32));
        let missing = responsibility::run_disclaimed(Path::new("/nonexistent/mhc"), &argv)
            .expect("libSystem has responsibility_spawnattrs_setdisclaim");
        assert!(missing.is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_each_new_launch_from_current_pointer() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for version in ["1.0.0", "1.1.0"] {
            let directory = root.path().join("versions").join(version);
            std::fs::create_dir_all(&directory)?;
            std::fs::write(
                directory.join(format!("mhc{}", std::env::consts::EXE_SUFFIX)),
                version,
            )?;
        }
        let publish = |version: &str| -> Result<(), Box<dyn std::error::Error>> {
            std::fs::write(
                root.path().join("current.json"),
                serde_json::to_vec(
                    &serde_json::json!({"schemaVersion": 1, "current": version, "previous": null}),
                )?,
            )?;
            Ok(())
        };
        publish("1.0.0")?;
        let first = payload(root.path())?;
        let second = payload(root.path())?;
        publish("1.1.0")?;
        let third = payload(root.path())?;
        assert_eq!(first, second);
        assert_ne!(first, third);
        assert_eq!(std::fs::read(first)?, b"1.0.0");
        assert_eq!(std::fs::read(third)?, b"1.1.0");
        Ok(())
    }

    #[test]
    fn refuses_invalid_missing_or_unsupported_pointer() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        assert!(payload(root.path()).is_err());
        for body in [
            "not json",
            r#"{"schemaVersion":2,"current":"1.0.0"}"#,
            r#"{"schemaVersion":1,"current":"../outside"}"#,
            r#"{"schemaVersion":1,"current":"1.0.0"}"#,
        ] {
            std::fs::write(root.path().join("current.json"), body)?;
            assert!(payload(root.path()).is_err(), "{body}");
        }
        Ok(())
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn only_a_value_of_one_keeps_the_terminal_responsible() {
        let keeps = |value: Option<&str>| {
            responsibility::keeps_terminal_responsible(value.map(std::ffi::OsStr::new))
        };
        assert!(keeps(Some("1")));
        for value in [None, Some(""), Some("0"), Some("true")] {
            assert!(!keeps(value), "{value:?}");
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;

    const ROLE: &str = "MHC_LAUNCHER_TEST_ROLE";
    const ADDRESS: &str = "MHC_LAUNCHER_TEST_ADDRESS";
    const BOUND: Duration = Duration::from_secs(60);

    /// This test again, as one of the processes it is about.
    fn process(role: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("test executable"));
        command
            .args([
                "--exact",
                "windows_tests::a_killed_launcher_ends_the_payload_but_not_what_it_started",
                "--nocapture",
            ])
            .env(ROLE, role)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// Tells the test that this process has come this far.
    fn report(role: &str) -> TcpStream {
        let address = std::env::var(ADDRESS).expect("address");
        let mut stream = TcpStream::connect(address).expect("connect");
        stream.write_all(&role.as_bytes()[..1]).expect("report");
        stream
    }

    #[test]
    fn a_killed_launcher_ends_the_payload_but_not_what_it_started() {
        if let Ok(role) = std::env::var(ROLE) {
            match role.as_str() {
                "launcher" => {
                    let mut payload = process("payload").spawn().expect("start the payload");
                    end_with_launcher(&mut payload);
                    // Blocks until the test kills this process.
                    let _ = report("launcher").read_to_end(&mut Vec::new());
                }
                "payload" => {
                    let mut stream = report("payload");
                    stream.read_exact(&mut [0u8; 1]).expect("go ahead");
                    // It outlives this process on purpose; the test ends it.
                    std::mem::forget(process("host").spawn().expect("start the host"));
                    let _ = stream.read_to_end(&mut Vec::new());
                }
                _ => {
                    let mut stream = report("host");
                    let mut reader = stream.try_clone().expect("second handle");
                    std::io::copy(&mut reader, &mut stream).expect("echo");
                }
            }
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (sender, reports) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                stream.set_read_timeout(Some(BOUND)).expect("read timeout");
                let mut role = [0u8; 1];
                stream.read_exact(&mut role).expect("role");
                if sender.send((role[0], stream)).is_err() {
                    return;
                }
            }
        });
        let next = || reports.recv_timeout(BOUND).expect("a report in time");
        let mut launcher = process("launcher").env(ADDRESS, address).spawn().unwrap();
        // The launcher reports once the payload is in the job, so the kill cannot come too early.
        let mut started = BTreeMap::from([next(), next()]);
        let _launcher = started.remove(&b'l').expect("the launcher reports");
        let mut payload = started.remove(&b'p').expect("the payload reports");
        payload.write_all(b"!").unwrap();
        let (role, mut host) = next();
        assert_eq!(role, b'h');

        launcher.kill().unwrap();
        launcher.wait().unwrap();
        match payload.read(&mut [0u8; 1]) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("the payload still runs: {other:?}"),
        }
        host.write_all(b"?").unwrap();
        let mut answer = [0u8; 1];
        host.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"?");
    }
}
