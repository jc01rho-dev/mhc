#![recursion_limit = "256"]
#[path = "cli/schedule_command.rs"]
mod schedule_command;

#[global_allocator]
static GLOBAL_ALLOCATOR: maho_tool_child::allocator::MahoAllocator =
    maho_tool_child::allocator::ALLOCATOR;

/// How long the process then waits for blocking work that outlived the teardown. Any `spawn_blocking`
/// closure still running at exit pins `Runtime::drop` forever, so the wait is bounded: blocking work
/// that survives the teardown budget is abandoned and the process exits without it.
const POST_SESSION_BLOCKING_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Stack of the thread that runs `run()`. Every tokio runtime this binary builds is current-thread,
/// so every future - the RPC host, its session workers, the TUI - is polled on that one thread. The
/// OS main-thread stack differs by platform (8 MiB on Linux and macOS, 1 MiB on Windows, which a
/// debug-build stdio host overflowed), so the entry thread gets one explicit size on every OS, with
/// headroom over the 8 MiB the Linux and macOS builds already run in. It is reserved, not committed.
const ENTRY_THREAD_STACK_BYTES: usize = 16 * 1024 * 1024;

fn main() {
    maho_core::engine_build_identity::set_engine_version(
        maho_cli::native_update::release::current_version(),
    );
    // senpi#7901: register the launch's engine-only names at binary entry before any child can
    // spawn, sharing the registration helper with `cli::runtime::run`.
    maho_cli::cli::runtime::register_launch_engine_only_env();
    // senpi#4170: the cwd guard comes first, as in senpi's entries. The kill guard, the memory hook and an internal role
    // all run before `run()`, and a deleted working directory must be recovered before any of them reads it.
    if let Err(error) = maho_cli::valid_cwd::ensure_valid_cwd() {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{error}");
        std::process::exit(1);
    }
    // omo#17049: parse --omo-home (and normalize any relative OMO_HOME env var) first while
    // single-threaded, so the CLI, internal roles, hooks, and every child process share one
    // absolute relocated omo home regardless of each child's working directory.
    let mut cli_args: Vec<String> = maho_support::args_lossy().skip(1).collect();
    {
        let before_env = maho_core::config::current_env();
        let mut next_env = before_env.clone();
        match maho_core::config::apply_omo_home_flag(&mut cli_args, &mut next_env) {
            Ok(applied) => {
                if applied.directory.is_some() && next_env != before_env {
                    maho_process_env::apply(&before_env, &next_env);
                }
            }
            Err(error) => {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "{}: {error}",
                    maho_core::config::app_command()
                );
                std::process::exit(2);
            }
        }
    }
    // The kill guard judges any command line, also one that is not UTF-8.
    if let Some(code) = maho_cli::cli::kill_guard_command::dispatch_kill_guard_command(&cli_args) {
        std::process::exit(code);
    }
    if let Err(message) = maho_support::utf8_args() {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{message}");
        std::process::exit(2);
    }
    #[cfg(feature = "omo")]
    {
        if cli_args.first().is_some_and(|arg| arg == "--memory-hook") {
            let cwd = match std::env::current_dir() {
                Ok(cwd) => cwd,
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            };
            std::process::exit(
                maho_omo_memory::worker::spawn_supervisor_support::run_memory_hook(
                    &cli_args[1..],
                    &cwd,
                ),
            );
        }
    }
    // senpi `internal-role.ts`: a process the engine started as a tool child becomes one before anything else runs.
    maho_cli::internal_role::run_internal_role();
    maho_cli::open_file_limit::raise_open_file_limit();
    // The build links rustls with both `ring` and `aws-lc-rs`, so rustls cannot pick a provider on its
    // own and panics on the first TLS handshake that relies on the process default used by reqwest.
    // An `Err` only means a provider is already installed.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // senpi `stale-extension-containment.ts`: a retired generation's background task that touches
    // its ctx must not surface as a crash report.
    maho_core::stale_extension_containment::install_stale_extension_panic_containment();
    // Before anything can spawn: no descendant may keep a pipe of this process's caller open behind its
    // back (Windows inherits every inheritable handle; see `private_stdio`). A failure only loses
    // that guarantee, so it is reported and startup continues.
    if let Err(error) = maho_cli::private_stdio::keep_inherited_handles_private() {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "Warning: could not keep stdio private from child processes: {error}"
        );
    }
    // Named "main" so panic reports read exactly as they did on the OS main thread. The OS main
    // thread only waits in `join`, so the process stays effectively single-threaded through the
    // startup environment edits `run()` makes before it starts any other thread.
    let entry = std::thread::Builder::new()
        .name("main".to_owned())
        .stack_size(ENTRY_THREAD_STACK_BYTES)
        .spawn(move || run(cli_args));
    let result = match entry {
        Ok(entry) => match entry.join() {
            Ok(result) => result,
            // The panic hook already reported it, except a stale extension ctx, which it contains;
            // keep the exit code a main-thread panic has.
            Err(payload) => {
                if let Some(message) = contained_entry_panic_report(payload.as_ref()) {
                    use std::io::Write;
                    let _ = writeln!(std::io::stderr(), "{message}");
                }
                std::process::exit(101)
            }
        },
        Err(error) => Err(format!("failed to start the entry thread: {error}")),
    };
    // senpi#2955: `run()` hands back the code of an early branch instead of exiting inside it, so a caller that
    // owns the process (an embedder, or a test whose `exit` returns) regains control before the process ends.
    match result {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(error) => {
            // `eprintln!` panics when stderr is gone (a hung-up terminal), turning exit 1 into a 101
            // panic; report best-effort instead.
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "{error}");
            std::process::exit(1);
        }
    }
}
/// What is still unsaid about a panicked entry thread: the panic hook reported every payload except
/// a stale extension ctx, which it contains.
fn contained_entry_panic_report(payload: &(dyn std::any::Any + Send)) -> Option<&str> {
    let failure = payload.downcast_ref::<maho_ext_api::ExtensionFailure>()?;
    maho_core::stale_extension_containment::is_stale_extension_context_error(&failure.message)
        .then_some(failure.message.as_str())
}

#[cfg(feature = "omo")]
const SENPI_INSTALL_USAGE: &str = "Usage: mhc senpi-install <install|uninstall>
  install    register the Senpi companion plugin
  uninstall  remove it again
";

fn output(text: &str) -> Result<(), String> {
    use std::io::Write;
    match std::io::stdout().lock().write_all(text.as_bytes()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}
fn root_metadata_output(argv: &[String], grok: bool) -> Result<Option<String>, String> {
    if maho_cli::cli::models_command::is_models_discover_command(argv) {
        return Ok(None);
    }
    if argv.first().is_some_and(|arg| {
        matches!(
            arg.as_str(),
            "install"
                | "remove"
                | "uninstall"
                | "sync"
                | "update"
                | "list"
                | "config"
                | "remote"
                | "account"
                | "login"
                | "whoami"
                | "logout"
        )
    }) {
        return Ok(None);
    }
    if argv
        .iter()
        .any(|arg| matches!(arg.as_str(), "--version" | "-v"))
    {
        let verbose = if argv.iter().any(|arg| arg == "--verbose") {
            maho_cli::native_update::signature::build_info()
        } else {
            String::new()
        };
        return Ok(Some(format!(
            "{}\n{verbose}",
            maho_core::config::display_version(
                option_env!("MHC_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
            )
        )));
    }
    // A command listed in help answers its own `--help`; only the root and chat argv get the top-level help.
    if maho_cli::cli::command_words::leading_command_phrase(argv).is_none()
        && argv
            .iter()
            .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let agent = std::path::PathBuf::from(maho_core::config::get_agent_dir());
        if let Some(flags) = maho_cli::cli::help_fast_path::cached_help_flags(
            argv,
            grok,
            &cwd,
            &agent,
            env!("CARGO_PKG_VERSION"),
        ) {
            return Ok(Some(maho_cli::cli::args::help_text(
                grok,
                &maho_cli::cli::args::extension_flags_text(&flags),
            )));
        }
    }
    Ok(None)
}
/// senpi utils/tools-manager.ts `ensureTool`, installed as the resolver the find and grep tools use for fd/rg.
fn ensure_managed_tool(
    tool: maho_tools::managed_tools::ManagedTool,
    on_status: Option<maho_tools::managed_tools::ManagedToolStatusCallback>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>> {
    use maho_cli::utils::tools_manager::{Tool, ToolStatus, ensure_tool};
    let tool = match tool {
        maho_tools::managed_tools::ManagedTool::Fd => Tool::Fd,
        maho_tools::managed_tools::ManagedTool::Rg => Tool::Rg,
    };
    Box::pin(ensure_tool(tool, move |status: ToolStatus| {
        if let Some(on_status) = &on_status {
            on_status(maho_tools::managed_tools::ManagedToolStatus {
                warning: status.kind == "warning",
                message: status.message,
            });
        }
    }))
}
/// The process's work, on the entry thread. `Ok(code)` means "the process should exit with `code`": every early
/// branch - help, version, export, list-tips, list-models, host, schedule, a metadata command - returns its code
/// here instead of calling `std::process::exit`, so an embedding owner regains control and only `main()` ends the
/// process (senpi#2955). `Err(message)` is a startup failure that prints one line and exits 1.
fn run(mut argv: Vec<String>) -> Result<i32, String> {
    use std::path::PathBuf;
    // senpi main.ts `main()`: `resetTimings()` opens the startup phase timeline (`PI_TIMING=1`).
    maho_core::timings::reset_timings(maho_core::timings::TimingLabel::Main);
    // senpi rpc-entry.ts: the `<app>-rpc` entry is `main(["--mode", "rpc", ...argv])`; the single native
    // binary answers it when invoked through an argv0 ending in `-rpc` (a symlink or copy).
    if std::env::args_os()
        .next()
        .and_then(|argv0| {
            std::path::Path::new(&argv0)
                .file_stem()
                .map(|stem| stem.to_string_lossy().ends_with("-rpc"))
        })
        .unwrap_or(false)
    {
        argv.splice(0..0, ["--mode".to_owned(), "rpc".to_owned()]);
    }
    // senpi cli.ts/cli-main.ts/main.ts process setup, applied while the process is single-threaded:
    // resolve the brand before scrubbing it, mark the agent, and enter offline mode.
    let _ = maho_core::brand::brand_profile();
    let startup_env = maho_core::config::current_env();
    maho_core::config::require_home_dir(&startup_env)?;
    // senpi cli.ts/cli-main.ts `internal-bootstrap`: a supervised POSIX host consumes its 32-byte key
    // from the inherited descriptor before any thread or descendant can inherit it, and
    // `startup_process_env` below scrubs `SENPI_RPC_INTERNAL_KEY_FD` from the process environment.
    maho_rpc::internal_bootstrap::init_internal_host_bootstrap(&startup_env)
        .map_err(|error| error.to_string())?;
    // senpi cli.ts `dispatchAgentDirectoryCommand`: answered before settings, migrations, extensions
    // or hosts, and before the process env is rewritten.
    if let Some((record, code)) = maho_cli::cli::agent_dir_command::agent_directory_command_output(
        &argv,
        &startup_env,
        &maho_core::config::home_dir(),
    ) {
        output(&record)?;
        return Ok(code);
    }
    // senpi cli.ts `dispatchSessionOfPidCommand`: a metadata command answered right after the agent
    // directory one, before settings, migrations, extensions or hosts.
    if let Some((record, code)) = maho_cli::cli::session_of_pid::session_of_pid_command_output(
        &argv,
        &startup_env,
        &maho_core::config::home_dir(),
    ) {
        output(&record)?;
        return Ok(code);
    }
    maho_process_env::apply(
        &startup_env,
        &maho_cli::cli::setup::startup_process_env(&argv, &startup_env),
    );
    maho_process_env::remove([maho_core::brand::BRAND_ENV_VAR]);
    // The Python bytecode prefix this process chose (when the user set neither variable) is the
    // process's own cache: it is pruned once, after the first paint (#11389).
    maho_cli::cli::pycache_prune::record_owned_prefix(&startup_env);
    // Before the root `--help`/`--version` fast path, so `mhc ulw-loop --help` reports the entry is
    // missing instead of printing the root help.
    #[cfg(not(feature = "omo"))]
    if let Some(code) = omo_entry_unavailable(&argv) {
        return Ok(code);
    }
    #[cfg(not(feature = "omo"))]
    if let Some(result) = run_memory_entry(&argv) {
        return result;
    }
    #[cfg(not(feature = "omo"))]
    if argv.first().map(String::as_str) == Some("gateway") {
        let code = maho_cli::cli::session_gateway::run_gateway_command(&argv[1..]);
        return Ok(code);
    }
    maho_cli::cli::startup::require_console(maho_cli::cli::startup::command_app_mode(&argv))?;
    #[cfg(not(feature = "omo"))]
    if let Some(result) = run_mit_home_entry(&argv) {
        return result;
    }
    #[cfg(not(feature = "omo"))]
    if argv.first().map(String::as_str) == Some("usage") {
        return maho_cli::cli::usage_stats::run_usage_command(&argv[1..]);
    }
    if let Some(text) = root_metadata_output(
        &argv,
        maho_cli::cli::grok_neo_gate::is_grok_neo_enabled(&startup_env),
    )? {
        output(&text)?;
        return Ok(0);
    }
    let internal_role =
        std::env::var_os(maho_cli::internal_process::INTERNAL_PROCESS_ENV).is_some();
    let version_only =
        !internal_role && argv.len() == 1 && matches!(argv[0].as_str(), "--version" | "-v");
    let _installation_lease = if version_only {
        None
    } else {
        maho_cli::native_update::install::session_lease()?
    };
    // senpi bun/runtime-modules.ts `registerBunRuntimeModules`: the standalone binary registers its
    // statically embedded OAuth flows once per process before any login/auth resolution.
    maho_ai::bun_oauth::register_bun_oauth_flows();
    // senpi loads its prebuilt native platform addon on demand; the Rust ports are registered once.
    maho_tui::native_platform::register_builtin_native_platform_helper();
    maho_tools::managed_tools::set_managed_tool_resolver(std::sync::Arc::new(ensure_managed_tool));
    register_ultrawork_keywords();
    #[cfg(feature = "omo")]
    if let Some(result) = run_omo_entry(&argv) {
        return result;
    }
    use maho_cli::internal_process::{INTERNAL_PROCESS_ENV, parse_internal_process_role};
    if let Some(role) =
        parse_internal_process_role(std::env::var(INTERNAL_PROCESS_ENV).ok().as_deref())?
    {
        if let Some(error) = maho_cli::internal_process::unsupported_internal_role_error(role) {
            return Err(error);
        }
        run_rpc_session_worker_entry()?;
        return Ok(0);
    }
    // senpi main.ts:930: the internal supervisor route is answered before anything else runs. The
    // sentinel scan is a deliberate superset of the strict argv shape: argv that merely mentions the
    // sentinel still falls through to the public parser exactly as before.
    if argv
        .iter()
        .any(|arg| arg == maho_rpc::supervisor_route::INTERNAL_SUPERVISOR_ROUTE_FLAG)
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        if runtime.block_on(maho_rpc::supervisor_route::dispatch_internal_supervisor(
            &argv,
        )) {
            return Ok(0);
        }
    }
    if maho_cli::cli::auth_command::is_auth_command_help(&argv) {
        output(maho_cli::cli::auth_command::auth_command_help())?;
        return Ok(0);
    }
    // Before any command writes under it: a plain recursive create would give the agent dir the umask's
    // group bits, and the RPC host refuses such a dir as its key root (senpi#6560). A dir that cannot be
    // created only warns, because diagnostics such as help still answer without it. The read-only facts
    // bootstrap creates nothing.
    if std::env::var_os("MAHO_FACTS_READ_ONLY_BOOTSTRAP").is_none() {
        let agent_dir = maho_core::config::get_agent_dir();
        if let Err(error) = maho_core::config::ensure_agent_dir(&agent_dir) {
            eprintln!("Warning: could not create agent dir {agent_dir}: {error}");
        }
    }
    if argv.first().is_some_and(|arg| arg == "import-omo") {
        let home = maho_core::config::home_dir_in(&maho_core::config::current_env())
            .ok_or("Cannot find your home directory: set HOME or USERPROFILE")?;
        let mut from = home.join(".omo/agent");
        let mut from_given = false;
        let to = PathBuf::from(maho_core::config::get_agent_dir());
        let mut force = false;
        let mut args = argv.iter().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--from" => {
                    from = PathBuf::from(args.next().ok_or("--from requires a directory")?);
                    from_given = true;
                }
                "--force" => force = true,
                "--help" | "-h" => {
                    println!(
                        "Usage: mhc import-omo [--from <directory>] [--force]\nUse --force to overwrite existing destination entries."
                    );
                    return Ok(0);
                }
                _ => return Err(format!("Unknown import option: {arg}")),
            }
        }
        // SAFETY-DIVERGENCE(packages/coding-agent/src/commands/import-omo.ts): upstream's default import copies ~/.omo/agent onto itself and fails; mhc prints that it already reads the directory and exits 0 unless --from is given.
        if !from_given
            && (from == to
                || std::fs::canonicalize(&from)
                    .ok()
                    .zip(std::fs::canonicalize(&to).ok())
                    .is_some_and(|(a, b)| a == b))
        {
            println!(
                "mhc already reads ~/.omo/agent directly; nothing to import. Use --from <dir> to import from another directory."
            );
            return Ok(0);
        }
        let copied =
            maho_cli::import_omo::import_omo(&from, &to, force).map_err(|e| e.to_string())?;
        println!("Imported {} entries into {}", copied.len(), to.display());
        return Ok(0);
    }
    #[cfg(feature = "omo")]
    if argv.first().is_some_and(|arg| arg == "senpi-install") {
        if argv[1..].iter().any(|arg| arg == "--help" || arg == "-h") {
            output(SENPI_INSTALL_USAGE)?;
            return Ok(0);
        }
        let action = argv
            .get(1)
            .map(String::as_str)
            .ok_or("Expected positional action install|uninstall")?;
        if !matches!(action, "install" | "uninstall") {
            return Err("Expected positional action install|uninstall".into());
        }
        let home_dir = PathBuf::from(maho_core::config::home_dir());
        let agent_dir = PathBuf::from(maho_core::config::get_agent_dir());
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let plugin_path = std::env::var_os("OMO_SENPI_PLUGIN_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| cwd.join("packages/omo-senpi/plugin"));
        let options = maho_cli::senpi_install::InstallOptions {
            home_dir,
            agent_dir,
            repo_root: cwd,
            plugin_path,
            cli_path: std::env::current_exe().map_err(|error| error.to_string())?,
            validate_artifacts: true,
        };
        let result = if action == "install" {
            maho_cli::senpi_install::install(&options)
        } else {
            maho_cli::senpi_install::uninstall(&options)
        };
        match result {
            Ok(result) => {
                output(&format!(
                    "{}\n",
                    serde_json::to_string(&result).map_err(|error| error.to_string())?
                ))?;
                return Ok(0);
            }
            Err(error) => {
                output(&format!(
                    "{}\n",
                    serde_json::to_string(&serde_json::json!({"ok":false,"error":error}))
                        .map_err(|error| error.to_string())?
                ))?;
                return Ok(0);
            }
        }
    }
    let env = maho_core::config::current_env();
    let grok = maho_cli::cli::grok_neo_gate::is_grok_neo_enabled(&env);
    if maho_cli::cli::models_command::is_models_discover_command(&argv) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let code = runtime.block_on(maho_cli::cli::models_command::run_models_discover_command(
            &argv[2..],
        ));
        return Ok(code);
    }
    // senpi main.ts `runAuthCommand`: a parse failure or unknown option exits 1; a validation error
    // exits 2 for `auth check` (its "invalid" status code) and 1 for the credential printers.
    let command = match maho_cli::cli::auth_command::parse_auth_command(&argv) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("Error: {message}");
            return Ok(1);
        }
    };
    if let Some(command) = command {
        use maho_cli::cli::auth_command::{
            AuthCommandKind, get_auth_command_name, get_auth_command_usage,
        };
        let validation_exit = if command.kind == AuthCommandKind::Check {
            2
        } else {
            1
        };
        if command.kind == AuthCommandKind::Consent {
            use std::io::IsTerminal;
            let code = maho_cli::cli::auth_command::run_auth_consent(
                &command,
                &maho_core::config::get_agent_dir(),
                std::io::stdin().is_terminal(),
                &mut std::io::stdin().lock(),
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            );
            return Ok(code);
        }
        let parsed = match maho_cli::cli::args::parse_args(&command.args, grok) {
            Ok(parsed) => parsed,
            Err(message) => {
                eprintln!("Error: {message}");
                return Ok(validation_exit);
            }
        };
        if let Some(option) = parsed
            .unknown_flags
            .keys()
            .find(|name| !maho_cli::cli::held_session_attach::is_hidden_flag(name))
        {
            eprintln!(
                "Unknown option --{option} for \"{}\".",
                get_auth_command_name(command.kind)
            );
            eprintln!(
                "Use \"{} --help\" or \"{}\".",
                maho_core::config::app_command(),
                get_auth_command_usage(command.kind)
            );
            return Ok(1);
        }
        if !parsed.diagnostics.is_empty() {
            eprintln!(
                "Error: {}",
                parsed
                    .diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            return Ok(validation_exit);
        }
        if let Err(message) =
            maho_cli::cli::auth_command::validate_auth_command_args(&parsed, command.kind)
        {
            eprintln!("Error: {message}");
            return Ok(validation_exit);
        }
        let agent = PathBuf::from(maho_core::config::get_agent_dir());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        return runtime.block_on(async {
            if command.kind != maho_cli::cli::auth_command::AuthCommandKind::Check {
                // senpi main.ts:238: `ModelRuntime.create({ allowModelNetwork: false })` restores the stored catalogs offline.
                let model_runtime = maho_core::model_runtime::ModelRuntime::create(maho_core::model_runtime::CreateModelRuntimeOptions { models_path: Some(agent.join("models.json")), auth_path: Some(agent.join("auth.json")), agent_dir: Some(agent.clone()), allow_model_network: Some(false), ..Default::default() }).await.map_err(|error| error.to_string())?;
                let credential = match maho_cli::cli::credential_print::resolve_credential_for_print(&parsed, &model_runtime, command.kind, command.min_expiry_ms).await {
                    Ok(credential) => credential,
                    Err(message) => { eprintln!("Error: {message}"); return Ok(1); }
                };
                output(&format!("{credential}\n"))?;
                return Ok(0);
            }
            let auth_path = agent.join("auth.json");
            let model_runtime = maho_core::model_runtime::ModelRuntime::create_sync(maho_core::model_runtime::CreateModelRuntimeOptions { models_path: Some(agent.join("models.json")), auth_path: auth_path.exists().then_some(auth_path.clone()), ..Default::default() }).map_err(|error| error.to_string())?;
            // deviation (docs/divergences.md P2-AUTH): senpi's check runtime holds only the catalog providers, so an
            // extension-registered provider reports provider_not_found; this registers the builtin extension providers
            // as doctor does, so check, doctor and a session agree.
            let store = maho_cli::cli::credentials::AuthStorageCredentialStore::create(&auth_path.to_string_lossy()).into_shared();
            let (model_runtime, failures) = maho_cli::cli::extension_providers::register_builtin_extension_providers(model_runtime, Some(store));
            for (provider, error) in &failures {
                let mut redactor = maho_ext_api::RedactedStream::default();
                let safe = redactor.push_bytes(error.as_bytes()) + &redactor.finish_stream();
                eprintln!("Failed to register auth provider {provider}: {safe}");
            }
            let mut result = match maho_cli::cli::auth_check::check_provider_auth(&parsed, &model_runtime, !command.no_refresh).await {
                Ok(result) => result,
                Err(message) => { eprintln!("Error: {message}"); return Ok(validation_exit); }
            };
            maho_cli::cli::auth_check::mark_registration_failure(&mut result, &failures);
            let mut credential = None;
            if command.credentials && result.status == maho_cli::cli::auth_check::AuthCheckStatus::Ready {
                match maho_cli::cli::auth_check::provider_credential(&model_runtime, &result.provider, !command.no_refresh).await {
                    Ok(value) => {
                        credential = value;
                        if credential.is_none() { result.status = maho_cli::cli::auth_check::AuthCheckStatus::NotReady; result.reason = Some(maho_cli::cli::auth_check::AuthCheckReason::CredentialNotAvailable); }
                    }
                    // senpi: a failing credential read inside the check is an invalid auth state.
                    Err(_) => { result.status = maho_cli::cli::auth_check::AuthCheckStatus::Invalid; result.reason = Some(maho_cli::cli::auth_check::AuthCheckReason::InvalidState); result.auth_type = None; }
                }
            }
            let rendered = if command.json {
                let mut value = serde_json::to_value(&result).map_err(|error| error.to_string())?;
                // Account enrichment never turns a readable auth state into a failure.
                let mut accounts = Vec::new();
                if result.status != maho_cli::cli::auth_check::AuthCheckStatus::Invalid {
                    let storage = maho_core::auth_storage::AuthStorage::create(&auth_path.to_string_lossy());
                    let repository = maho_core::credential_pool::state_store::CredentialSlotRepository::new(
                        &maho_core::credential_pool::state_store::credential_pool_state_path(&agent.to_string_lossy()),
                    );
                    let env = |key: &str| std::env::var(key).ok();
                    let now = maho_ai::utils::diagnostics::now_ms().max(0) as u64;
                    let summaries = maho_core::credential_accounts::summarize_credential_accounts(&result.provider, storage.get(&result.provider).as_ref(), &env, &repository, now).await.unwrap_or_default();
                    accounts = summaries.iter().map(|account| {
                        let mut wire = serde_json::json!({"name": account.name, "source": account.source.as_str(), "blocked": account.blocked, "pinned": account.pinned});
                        if let Some(name) = &account.display_name { wire["displayName"] = serde_json::json!(name); }
                        wire
                    }).collect();
                }
                value["accounts"] = serde_json::Value::Array(accounts);
                if let Some(credential) = credential { value["credentials"] = serde_json::Value::String(credential); }
                serde_json::to_string(&value).map_err(|error| error.to_string())?
            } else if let Some(credential) = credential { credential } else { serde_json::to_value(&result.status).map_err(|error| error.to_string())?.as_str().unwrap_or("invalid").to_owned() };
            output(&format!("{rendered}\n"))?;
            let code = match result.status { maho_cli::cli::auth_check::AuthCheckStatus::Ready => 0, maho_cli::cli::auth_check::AuthCheckStatus::NotReady => 1, maho_cli::cli::auth_check::AuthCheckStatus::Invalid => 2 };
            Ok(code)
        });
    }
    // senpi main.ts:944-945: the bootstrap (project-untrusted) global `httpProxy` before package
    // commands and the runtime; still single-threaded here.
    {
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let current = maho_core::config::current_env();
        let next = maho_cli::cli::setup::bootstrap_http_proxy_env(
            &argv,
            &cwd.to_string_lossy(),
            &maho_core::config::get_agent_dir(),
            &maho_core::config::home_dir(),
            &current,
        )?;
        maho_process_env::apply(&current, &next);
    }
    if let Some(command) = maho_cli::package_manager_cli::parse_package_command(&argv) {
        use maho_cli::package_manager_cli::{
            PackageCommand, package_command_name, package_command_usage,
        };
        if command.help {
            output(&maho_cli::package_manager_cli::package_command_help(
                command.command,
            ))?;
            return Ok(0);
        }
        // senpi package-manager-cli.ts `handlePackageCommand`: each argument error names its problem on
        // one line and a usage hint on the next, then exits 1.
        let usage = package_command_usage(command.command);
        let usage_error = |message: String, hint: String| -> i32 {
            eprintln!("{message}");
            eprintln!("{hint}");
            1
        };
        if let Some(option) = command.invalid_option {
            return Ok(usage_error(
                format!(
                    "Unknown option {option} for \"{}\".",
                    package_command_name(command.command)
                ),
                format!(
                    "Use \"{} --help\" or \"{usage}\".",
                    maho_core::config::app_command()
                ),
            ));
        }
        if let Some(option) = command.missing_option_value {
            return Ok(usage_error(
                format!("Missing value for {option}."),
                format!("Usage: {usage}"),
            ));
        }
        if let Some(argument) = command.invalid_argument {
            return Ok(usage_error(
                format!("Unexpected argument {argument}."),
                format!("Usage: {usage}"),
            ));
        }
        if let Some(conflict) = command.conflicting_options {
            return Ok(usage_error(conflict, format!("Usage: {usage}")));
        }
        if matches!(
            command.command,
            PackageCommand::Install | PackageCommand::Remove
        ) && command.source.as_deref().is_none_or(str::is_empty)
        {
            return Ok(usage_error(
                format!("Missing {} source.", package_command_name(command.command)),
                format!("Usage: {usage}"),
            ));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        runtime
            .block_on(maho_cli::package_manager_cli::run_package_command(command))
            .map_err(|error| error.to_string())?;
        return Ok(0);
    }
    if maho_cli::cli::deferred_commands::is_schedule_command_argv(&argv) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let code = runtime.block_on(schedule_command::run_schedule_command(&argv[1..]))?;
        return Ok(code);
    }
    if argv.first().map(String::as_str) == Some("mcp") {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let code = runtime
            .block_on(maho_cli::cli::mcp_command::run_mcp_command(
                &argv,
                &startup_env,
                &maho_core::config::home_dir(),
            ))
            .unwrap_or(0);
        return Ok(code);
    }
    match argv.first().map(String::as_str) {
        Some("doctor") => {
            let code = maho_cli::cli::doctor::run_doctor(&argv[1..])?;
            return Ok(code);
        }
        Some("host") => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            let code =
                runtime.block_on(maho_cli::cli::host_command::run_host_command(&argv[1..]))?;
            return Ok(code);
        }
        Some("config") => {
            let options = maho_cli::package_manager_cli::parse_config_command(&argv)?
                .ok_or("Missing config command")?;
            if options.help {
                output(maho_cli::package_manager_cli::config_command_help())?;
                return Ok(0);
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime.block_on(maho_cli::package_manager_cli::run_config_command(options))?;
            return Ok(0);
        }
        _ => {}
    }
    let mut parsed = maho_cli::cli::args::parse_args(&argv, grok)?;
    if parsed.version {
        println!(
            "{}",
            maho_core::config::display_version(
                option_env!("MHC_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
            )
        );
        if parsed.verbose {
            print!("{}", maho_cli::native_update::signature::build_info());
        }
        return Ok(0);
    }
    if let Some(message) = &parsed.permission_conflict {
        eprintln!("Error: {message}");
        return Ok(2);
    }
    for diagnostic in &parsed.diagnostics {
        eprintln!(
            "{}: {}",
            if diagnostic.error { "Error" } else { "Warning" },
            diagnostic.message
        );
    }
    if parsed.diagnostics.iter().any(|d| d.error) {
        return Err("Invalid CLI arguments".to_owned());
    }
    // senpi main.ts:1197-1203: `--tool-runtime`, then the env, then `in-process`; `--version` and `--help` never run a
    // tool, so a bad tool-runtime env value must not block them. The resolved kind replaces the flag on `parsed`, so
    // every later `CliRuntimeConfiguration::from_parsed` and host core carries the resolution, never the raw flag.
    match maho_cli::cli::tool_runtime::resolve_tool_runtime(parsed.tool_runtime) {
        maho_cli::cli::tool_runtime::ToolRuntimeResolution::Ok(kind) => {
            parsed.tool_runtime = Some(kind);
        }
        maho_cli::cli::tool_runtime::ToolRuntimeResolution::Err(message) => {
            if !parsed.version && !parsed.help {
                return Err(format!("Error: {message}"));
            }
            parsed.tool_runtime = Some(maho_cli::cli::tool_runtime::ToolRuntimeKind::InProcess);
        }
    }
    maho_core::timings::time("parseArgs", maho_core::timings::TimingLabel::Main);
    if let (Some(address), Some(session), false) = (&parsed.attach, &parsed.session, parsed.help) {
        // senpi main.ts `parsed.attach`: a refusal or connection failure is the user's next step, one line.
        return maho_cli::cli::attach_run::run_attach(
            address,
            session,
            parsed.tui_mode.as_deref(),
            parsed.use_theme.as_deref(),
        )
        .map(|()| 0)
        .map_err(|error| format!("Error: {error}"));
    }
    if let Some(input) = parsed.export.as_deref() {
        // senpi main.ts `parsed.export`: export the session file before any session startup.
        // `exportFromFile` resolves the default (terminal-detected) theme's colors.
        let terminal = maho_interactive::theme::detection::detect_terminal_background_from_env(
            std::env::var("COLORFGBG").ok().as_deref(),
        )
        .theme;
        let colors = maho_interactive::theme::Theme::builtin(
            terminal.name(),
            maho_interactive::theme::ColorMode::Truecolor,
        )
        .ok()
        .map(|theme| (theme.resolved_colors(), theme.export_colors().clone()));
        match maho_core::export_html::index::export_from_file(
            input,
            parsed.messages.first().map(String::as_str),
            None,
            colors,
        ) {
            Ok(path) => {
                output(&format!("Exported to: {path}\n"))?;
                return Ok(0);
            }
            Err(error) => {
                eprintln!("\x1b[31mError: {error}\x1b[39m");
                return Ok(1);
            }
        }
    }
    if parsed.mode == Some(maho_cli::cli::args::Mode::Rpc) && !parsed.file_args.is_empty() {
        return Err("Error: @file arguments are not supported in RPC mode".to_owned());
    }
    maho_cli::cli::startup::validate_fork_flags(&parsed)
        .map_err(|error| format!("Error: {error}"))?;
    maho_cli::cli::startup::validate_session_id_flags(&parsed)
        .map_err(|error| format!("Error: {error}"))?;
    if std::env::var_os("MAHO_FACTS_READ_ONLY_BOOTSTRAP").is_some()
        || std::env::var_os("MAHO_FACTS_LOCK_BROKER").is_some()
    {
        #[cfg(unix)]
        {
            let config = maho_core::lockfile_policy::facts_lock_broker_config_from_environment()?
                .ok_or("facts bootstrap requires a lock broker endpoint")?;
            maho_core::lockfile_policy::install_facts_lock_broker(config);
        }
        #[cfg(not(unix))]
        return Err("facts read-only bootstrap broker requires Unix sockets".into());
    }
    if parsed.help {
        // senpi cli.ts `tryPrintHelpWithoutEngine` + main.ts:1043-1058: answer plain help from the
        // cached extension flags, else load the extensions for their flags and refill the cache.
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let agent = PathBuf::from(maho_core::config::get_agent_dir());
        let version = env!("CARGO_PKG_VERSION");
        use maho_cli::cli::{
            args::{extension_flags_text, help_text},
            help_extension_flags::resolve_help_extension_flags,
            help_fast_path,
        };
        if let Some(flags) = help_fast_path::cached_help_flags(&argv, grok, &cwd, &agent, version) {
            output(&help_text(grok, &extension_flags_text(&flags)))?;
            return Ok(0);
        }
        // senpi main.ts:1030: migrations run before the help answer that main.ts produces.
        // 마이그레이션은 agent dir를 만들려 하므로 실패해도 help를 막지 않는다(LOW 1).
        if let Err(error) = maho_cli::migrations::run_migrations(
            &cwd,
            std::path::Path::new(&maho_core::config::home_dir()),
            &agent,
        ) {
            eprintln!("Warning: migrations failed: {error}");
        }
        report_startup_settings_diagnostics(&cwd)?;
        let trusted = help_fast_path::resolve_help_project_trust(
            &parsed,
            &cwd.to_string_lossy(),
            &agent.to_string_lossy(),
        )
        .unwrap_or(false);
        let help_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let resolved = help_runtime.block_on(async {
            let cwd_text = cwd.to_string_lossy();
            let agent_dir = agent.to_string_lossy();
            let config = maho_cli::cli::host_runtime::CliRuntimeConfiguration::from_parsed(
                &parsed,
                &cwd_text,
                &agent_dir,
                maho_core::project_trust::AppMode::Print,
            );
            let settings = maho_core::settings_manager::SettingsManager::create(
                &cwd_text,
                &agent_dir,
                &maho_core::config::home_dir(),
                trusted,
            );
            resolve_help_extension_flags(
                &cwd,
                &agent_dir,
                settings,
                &config.resolved_extension_paths(),
                parsed.extension_switches(),
            )
            .await
        })?;
        if help_fast_path::is_plain_help_request(&parsed) {
            let scope = help_fast_path::help_flags_scope(&parsed, &cwd, &agent, trusted);
            maho_cli::cli::help_flags_cache::write_help_flags_cache(
                &scope,
                &resolved.flags,
                &resolved.extension_paths,
                version,
            );
            maho_core::timings::print_timings();
        }
        output(&help_text(grok, &extension_flags_text(&resolved.flags)))?;
        return Ok(0);
    }
    if parsed.list_tips {
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        // senpi main.ts:1030: migrations run before the list-tips answer.
        maho_cli::migrations::run_migrations(
            &cwd,
            std::path::Path::new(&maho_core::config::home_dir()),
            std::path::Path::new(&maho_core::config::get_agent_dir()),
        )
        .map_err(|error| error.to_string())?;
        report_startup_settings_diagnostics(&cwd)?;
        output(&format!(
            "{}\n",
            serde_json::to_string_pretty(&maho_cli::cli::list_tips::collect_tips())
                .map_err(|e| e.to_string())?
        ))?;
        return Ok(0);
    }
    if let Some(search) = parsed.list_models.as_deref() {
        let agent = PathBuf::from(maho_core::config::get_agent_dir());
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        // senpi main.ts:1030: migrations run before any runtime service, model listing included.
        maho_cli::migrations::run_migrations(
            &cwd,
            std::path::Path::new(&maho_core::config::home_dir()),
            &agent,
        )
        .map_err(|error| error.to_string())?;
        report_startup_settings_diagnostics(&cwd)?;
        let runtime_host = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        // senpi agent-session-services.ts:168: `ModelRuntime.create` restores the stored dynamic catalogs offline.
        let runtime = runtime_host
            .block_on(maho_core::model_runtime::ModelRuntime::create(
                maho_core::model_runtime::CreateModelRuntimeOptions {
                    models_path: Some(agent.join("models.json")),
                    auth_path: Some(agent.join("auth.json")),
                    agent_dir: Some(agent.clone()),
                    ..Default::default()
                },
            ))
            .map_err(|error| error.to_string())?;
        // senpi main.ts:1066-1092: model listing builds the full services, so every builtin
        // (OAuth lanes included) and every settings/`-e` extension contributes its providers.
        let (loaded, settings) = runtime_host.block_on(async {
            let cwd_text = cwd.to_string_lossy();
            let agent_dir = maho_core::config::get_agent_dir();
            let config = maho_cli::cli::host_runtime::CliRuntimeConfiguration::from_parsed(
                &parsed,
                &cwd_text,
                &agent_dir,
                maho_core::project_trust::AppMode::Print,
            );
            let trusted = maho_cli::cli::host_runtime::resolve_runtime_project_trust(
                &config,
                &cwd_text,
                config.trust_prompt_mode(),
                false,
                Box::new(|_, _| None),
            )
            .await;
            let mut settings = maho_core::settings_manager::SettingsManager::create(
                &cwd_text,
                &agent_dir,
                &maho_core::config::home_dir(),
                trusted,
            );
            let (widget_sender, _widget_requests) = tokio::sync::mpsc::unbounded_channel();
            let factories = maho_cli::cli::default_extensions::assembled_factories(
                widget_sender,
                std::sync::Arc::new(std::sync::OnceLock::new()),
                &settings,
                &cwd,
                &agent_dir,
            );
            let (factories, extension_errors) =
                maho_cli::cli::default_extensions::with_user_extensions(
                    factories,
                    &mut settings,
                    &cwd_text,
                    &agent_dir,
                    &config.resolved_extension_paths(),
                    parsed.extension_switches(),
                )
                .await?;
            // senpi main.ts:129-136 `collectExtensionLoadDiagnostics`: a failed load warns and listing continues.
            for error in &extension_errors {
                eprintln!(
                    "Warning: {}",
                    maho_cli::cli::default_extensions::extension_load_failure_message(
                        &error.path,
                        &error.message
                    )
                );
            }
            Ok::<_, String>((
                maho_ext_host::loader::load_extensions_async(factories, &cwd, Default::default())
                    .await,
                settings,
            ))
        })?;
        let providers = std::sync::Arc::new(
            maho_core::agent_session_runtime::ExtensionModelRuntimeActions(std::sync::Mutex::new(
                runtime,
            )),
        );
        loaded
            .runtime
            .bind_providers(providers.clone())
            .map_err(|error| error.message)?;
        let mut runtime = providers
            .0
            .lock()
            .map_err(|error| error.to_string())?
            .clone();
        // senpi agent-session-services.ts:218: after the extension providers register, an offline
        // refresh restores their stored catalogs too.
        runtime_host.block_on(runtime.refresh(maho_ai::models::ModelsRefreshOptions {
            allow_network: Some(false),
            ..Default::default()
        }));
        // senpi main.ts:1084-1089 `reportDiagnostics`: service, settings and auth diagnostics.
        // senpi main.ts:1071 passes `extensionFlagValues`, so unknown or value-less extension flags are
        // reported (`applyExtensionFlagValues`) before the listing, which still runs.
        let flag_values = parsed
            .unknown_flags
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    match value {
                        maho_cli::cli::args::FlagValue::Boolean(value) => {
                            maho_ext_api::FlagValue::Boolean(*value)
                        }
                        maho_cli::cli::args::FlagValue::String(value) => {
                            maho_ext_api::FlagValue::String(value.clone())
                        }
                    },
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        for diagnostic in maho_core::agent_session_services::apply_extension_flag_values(
            Some(&loaded),
            (!flag_values.is_empty()).then_some(&flag_values),
        ) {
            let prefix = match diagnostic.kind {
                maho_core::agent_session_services::AgentSessionRuntimeDiagnosticType::Error => {
                    "Error: "
                }
                maho_core::agent_session_services::AgentSessionRuntimeDiagnosticType::Warning => {
                    "Warning: "
                }
                maho_core::agent_session_services::AgentSessionRuntimeDiagnosticType::Info => "",
            };
            eprintln!("{prefix}{}", diagnostic.message);
        }
        for error in &loaded.errors {
            eprintln!(
                "Warning: Failed to load extension \"{}\": {}",
                error.extension_path, error.error
            );
        }
        for diagnostic in maho_core::settings_diagnostics::collect_settings_diagnostics_with_context(
            &settings,
            "model listing",
        ) {
            eprintln!("Warning: {}", diagnostic.message);
        }
        for message in maho_cli::cli::runtime::collect_auth_diagnostics(
            &runtime.credentials,
            "model listing",
            true,
        ) {
            eprintln!("Warning: {message}");
        }
        if let Some(error) = runtime.get_error() {
            eprintln!("Warning: errors loading models.json:\n{error}");
        }
        // senpi#7891: the renderer reads the listing from the model registry, whose available set is what
        // each row's `available` reports; the printed table is unchanged.
        output(&format!(
            "{}\n",
            maho_cli::cli::list_models::list_models(
                &maho_core::model_registry::ModelRegistry::new(runtime),
                Some(search),
            )
        ))?;
        return Ok(0);
    }
    {
        use std::io::IsTerminal;
        maho_cli::cli::startup::require_console(maho_cli::cli::startup::resolve_app_mode(
            &parsed,
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        ))?;
    }
    // MIT profile: first-run setup prompts before the first interactive session on a terminal.
    #[cfg(not(feature = "omo"))]
    maho_cli::cli::first_run::first_run_gate(&parsed);
    // senpi#7494: the OSC 7577 token is read and removed here, on the single-threaded entry thread and before the
    // runtime, `AgentSession`, or any child exists. Doing it inside the interactive loop would race `getenv`/spawn on
    // a multithreaded process and would leave children spawned earlier holding the token; only interactive mode can
    // write the report, so non-interactive runs just lose it from their environment.
    let resume_token = maho_tui::program_resume_reporter::take_program_resume_token();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let run = maho_cli::cli::runtime::run(parsed, resume_token);
    run_to_the_end(runtime, run).map(|()| 0)
}
/// senpi returns as soon as `dispose()` resolves; Rust's `Runtime::drop` waits forever for `spawn_blocking`
/// closures, so a memory settle save that outlived its deadline kept mhc alive after the TUI had already stopped and
/// printed its resume hint. Bound that wait here, also after a panic: nothing reports it before the runtime is gone.
fn run_to_the_end<T>(runtime: tokio::runtime::Runtime, run: impl Future<Output = T>) -> T {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(run)));
    let draining_at = std::time::Instant::now();
    runtime.shutdown_timeout(POST_SESSION_BLOCKING_GRACE);
    if draining_at.elapsed() >= POST_SESSION_BLOCKING_GRACE {
        maho_core::hidden_stdout_log::append_debug_note(&format!(
            "post-session blocking work overran {POST_SESSION_BLOCKING_GRACE:?}; exited without it"
        ));
    }
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}
/// senpi main.ts:1032-1034: the startup-cwd settings diagnostics precede the help, list-tips and
/// list-models answers.
fn report_startup_settings_diagnostics(cwd: &std::path::Path) -> Result<(), String> {
    let settings = maho_core::settings_manager::SettingsManager::create(
        &cwd.to_string_lossy(),
        &maho_core::config::get_agent_dir(),
        &maho_core::config::home_dir(),
        true,
    );
    maho_cli::cli::runtime::report_startup_settings_diagnostics(&settings);
    Ok(())
}
/// The MIT ultrawork engine's directive tag (the XML wrapper inside the hidden directive message,
/// not the message `customType` that names the session record) and mode keywords, registered in
/// both profiles. The MIT crates only collapse registered directive tags and light the prompt
/// border for registered keywords, so they name none of these themselves.
fn register_ultrawork_keywords() {
    maho_ext_anthropic_subscription::prompt_directive_dedupe::register_directive_tag(
        "omo-ultrawork-directive",
        "ultrawork",
    );
    // Every alias `maho_ultrawork` arms on lights the border, mass ones included, so the border
    // never stays cold on a prompt the engine acted on. `mass ulw` and `mass-ulw` need no entry
    // of their own (each separator ends the `ulw` word); `mass_ulw` does, because `_` is a word
    // character here and would glue the alias into one compound word.
    maho_interactive::components::neon_border::register_glow_keywords(&[
        "ultrawork",
        "ulw",
        "mulw",
        "meth",
        "massulw",
        "mass_ulw",
    ]);
}
/// Entries served by the oh-my-openagent port (crates/omo, `omo` feature): `mhc ulw-loop`, the
/// memory MCP stdio server, and the memory supervisor / child-bootstrap roles. `None` means argv
/// names none of them.
#[cfg(feature = "omo")]
fn run_omo_entry(argv: &[String]) -> Option<Result<i32, String>> {
    if let Some(verb) = argv.first().map(String::as_str)
        && matches!(verb, "remote" | "account" | "login" | "whoami" | "logout")
    {
        return Some(run_remote_entry(verb, &argv[1..]));
    }
    if argv.first().is_some_and(|arg| arg == "sync") {
        return Some(run_sync_entry(&argv[1..]));
    }
    if argv.first().is_some_and(|arg| arg == "ulw-loop") {
        return Some(Ok(ulw_loop_core::cli::main_cli(argv)));
    }
    let memory_role = argv.first().map(String::as_str);
    if memory_role == Some(maho_omo_memory::mcp_memory_server::MEMORY_MCP_ENTRY_FLAG) {
        return Some(maho_omo_memory::mcp_memory_server::run_memory_mcp_stdio_entry().map(|()| 0));
    }
    if memory_role == Some("--memory-supervisor")
        || memory_role == Some("--child-bootstrap")
        || memory_role == Some("--group-guard")
    {
        return Some((|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            let executable = std::env::current_exe().map_err(|error| error.to_string())?;
            let args: &[String] = if memory_role == Some("--memory-supervisor") {
                &argv[1..]
            } else {
                argv
            };
            runtime
                .block_on(maho_omo_memory::worker::memory_run_supervisor::run_entry(
                    args,
                    &executable,
                    &[],
                    memory_terminal_gate,
                ))
                .map(|()| 0)
        })());
    }
    None
}

/// `mhc remote ...` and `mhc login|whoami|logout` (omo `remote-cli.ts`, `account-cli.ts`): the device
/// service's local API. The local-only remote verbs mark the process before anything runs (omo#13440).
#[cfg(feature = "omo")]
fn run_remote_entry(verb: &str, args: &[String]) -> Result<i32, String> {
    if verb == "remote"
        && args
            .first()
            .is_some_and(|first| maho_omo_remote::verbs::is_local_only_verb(first))
    {
        maho_omo_remote::mark_local_only_process();
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let context = maho_omo_remote::RemoteContext::for_process(
        std::path::PathBuf::from(maho_core::config::get_agent_dir()),
        option_env!("MHC_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
    );
    let code = runtime.block_on(async {
        if verb == "remote" {
            maho_omo_remote::run_remote(&context, args).await
        } else if verb == "account" {
            maho_omo_remote::run_account_cli(&context, args).await
        } else {
            maho_omo_remote::run_account_command(&context, verb, args).await
        }
    });
    Ok(code)
}

/// The MIT profile (no `omo` feature) links none of the omo entries; asking for one prints why and
/// exits non-zero instead of falling through to an interactive session.
#[cfg(not(feature = "omo"))]
fn omo_entry_unavailable(argv: &[String]) -> Option<i32> {
    let entry = argv.first().map(String::as_str)?;
    let name = match entry {
        "ulw-loop" => "mhc ulw-loop",
        "senpi-install" => "mhc senpi-install",
        "remote" => "mhc remote",
        "account" => "mhc account",
        "sync" => "mhc sync",
        "login" | "whoami" | "logout" => "mhc login, whoami and logout",
        "--memory-supervisor" | "--child-bootstrap" | "--group-guard" => "the memory supervisor",
        _ => return None,
    };
    maho_core::output_guard::maho_write_stderr(&format!(
        "{name} is not available in this build (MIT profile, built without the `omo` feature).\n"
    ));
    Some(1)
}
/// `mhc sync ...` (omo `sync-cli.ts`, `sync-status-cli.ts`): a read-only report of this device's
/// memory sync over the same sources `mhc remote` and `mhc login` read (omo#14437).
#[cfg(feature = "omo")]
fn run_sync_entry(args: &[String]) -> Result<i32, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let context = maho_omo_remote::RemoteContext::for_process(
        std::path::PathBuf::from(maho_core::config::get_agent_dir()),
        option_env!("MHC_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
    );
    Ok(runtime.block_on(maho_omo_remote::run_sync(&context, args)))
}

/// MIT profile entries for the agent home (`mhc home`), first-run setup (`mhc setup`) and project
/// context files (`mhc init-deep`). `None` means argv names none of them.
#[cfg(not(feature = "omo"))]
fn run_mit_home_entry(argv: &[String]) -> Option<Result<i32, String>> {
    let (entry, rest) = argv.split_first()?;
    let code = match entry.as_str() {
        "home" => Ok(maho_cli::cli::user_home::run_home_command(rest)),
        "setup" => maho_cli::cli::first_run::run_setup_command(rest),
        "init-deep" => maho_cli::cli::project_context::run_init_deep_command(rest),
        _ => return None,
    };
    Some(code)
}
/// MIT profile memory entries (`maho-memory`): `mhc memory ...` and the memory MCP stdio server
/// (`--memory-mcp`, or the legacy `--omo-memory-mcp` name). `None` means argv names neither.
#[cfg(not(feature = "omo"))]
fn run_memory_entry(argv: &[String]) -> Option<Result<i32, String>> {
    use maho_cli::cli::long_term_memory as memory;
    let first = argv.first().map(String::as_str)?;
    if memory::MCP_ENTRY_FLAGS.contains(&first) {
        return Some(memory::run_mcp(&argv[1..]).map(|()| 0));
    }
    if first != "memory" {
        return None;
    }
    Some(memory::run_memory_command(&argv[1..]))
}
#[cfg(feature = "omo")]
fn memory_terminal_gate(
    directory: &std::path::Path,
    operation: &mut dyn FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let record = memory_core::locks::create_lock_record("reflection-finalize", Default::default())
        .map_err(|error| error.to_string())?;
    let path = directory.join("terminalization.lock");
    loop {
        match memory_core::locks::acquire_lock(
            &path,
            &record,
            &memory_core::locks::AcquireLockOptions {
                wait_timeout_ms: Some(60_000),
                ..Default::default()
            },
        ) {
            Ok(()) => break,
            Err(memory_core::locks::AcquireLockError::Contention(_)) => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    let result = operation();
    memory_core::locks::release_lock(&path, &record).map_err(|error| error.to_string())?;
    result
}
/// senpi \`modes/rpc/session-worker.ts\`: one shared-host session in an isolated process. Stdout is the
/// protocol channel, so every stray write is routed to stderr first (senpi \`takeOverStdout()\`).
fn run_rpc_session_worker_entry() -> Result<(), String> {
    maho_cli::cli::setup::register_builtin_apis();
    maho_core::output_guard::take_over_stdout();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(maho_rpc::session_worker::run_session_worker(Box::new(
        maho_cli::cli::host_runtime::session_worker_configuration,
    )))
}

#[cfg(test)]
mod exit_tests {
    /// Blocking work that never ends must not keep the panic from the caller, which reports it.
    #[test]
    fn a_panic_leaves_the_runtime_although_blocking_work_goes_on() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (reported, report) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                super::run_to_the_end(runtime, async move {
                    let (running, started) = tokio::sync::oneshot::channel();
                    tokio::task::spawn_blocking(move || {
                        running.send(()).expect("the run waits for the start");
                        let _ = released.recv();
                    });
                    started.await.expect("the blocking work runs");
                    panic!("render boom")
                })
            }));
            reported.send(unwound.map(|(): ()| ()))
        });
        let unwound = report
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the panic comes through while the work still runs");
        assert_eq!(
            unwound.expect_err("a panic").downcast_ref(),
            Some(&"render boom")
        );
        drop(release);
    }
}
#[cfg(test)]
mod entry_panic_report_tests {
    use super::contained_entry_panic_report;
    use maho_core::stale_extension_containment::STALE_EXTENSION_CONTEXT_ERROR_PREFIX;
    use maho_ext_api::ExtensionFailure;

    #[test]
    fn only_a_contained_stale_context_failure_is_reported_again() {
        let stale = format!("{STALE_EXTENSION_CONTEXT_ERROR_PREFIX} retired");
        assert_eq!(
            contained_entry_panic_report(&ExtensionFailure::new(stale.clone())),
            Some(stale.as_str())
        );
        assert_eq!(
            contained_entry_panic_report(&ExtensionFailure::new("boom")),
            None
        );
        assert_eq!(contained_entry_panic_report(&"plain"), None);
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::root_metadata_output;

    #[test]
    fn command_help_belongs_to_the_command_handler() {
        // Given help requests for listed commands, including one whose handler comes later in main.
        for argv in [
            vec!["doctor", "--help"],
            vec!["host", "-h"],
            vec!["models", "discover", "--help"],
            vec!["schedule", "--help"],
        ] {
            let argv: Vec<String> = argv.into_iter().map(str::to_owned).collect();
            // When considering the root metadata fast path.
            let text = root_metadata_output(&argv, false).expect("metadata response");
            // Then the top-level help does not answer them.
            assert!(text.is_none(), "{argv:?}");
        }
    }

    #[test]
    fn version_when_unrelated_startup_flags_are_present() {
        // Given flags whose runtime policy is unrelated to metadata.
        let argv = ["--version".to_owned(), "--multi-session".to_owned()];
        // When resolving the early metadata response.
        let text = root_metadata_output(&argv, false).expect("metadata response");
        // Then version output is available without bootstrap policy resolution.
        assert!(text.is_some());
    }

    #[test]
    fn help_when_fork_flags_conflict() {
        // Given eligible no-extension help with a semantic fork conflict.
        let argv = ["--help", "-ne", "--fork", "source", "--no-session"].map(str::to_owned);
        // When resolving metadata before session validation.
        let text = root_metadata_output(&argv, false).expect("metadata response");
        // Then help is handled rather than rejected by session validation.
        assert!(text.is_some());
    }

    #[test]
    fn package_help_when_version_flag_is_present() {
        // Given package help which belongs to the package command handler.
        let argv = ["update", "--help", "--version"].map(str::to_owned);
        // When considering the root metadata fast path.
        let text = root_metadata_output(&argv, false).expect("metadata response");
        // Then the package command retains ownership of the request.
        assert!(text.is_none());
    }
}

/// Runs in both profiles (the registration is profile-independent): `ulw` arms the MIT engine,
/// lights the prompt border and its replayed directive is collapsed on anthropic-subscription.
#[cfg(test)]
mod ultrawork_registration_tests {
    use super::register_ultrawork_keywords;
    use maho_ext_api::{InputSource, ToolContent};
    use maho_ultrawork::{DIRECTIVE_MESSAGE_TYPE, Engine, InputRequest, Sessions};
    use std::sync::Arc;

    #[test]
    fn ulw_arms_glows_and_dedupes_when_the_directive_is_replayed() {
        // Given the startup registration and an engine that armed a session on `ulw hello`.
        register_ultrawork_keywords();
        let engine = Engine::new(Arc::new(Sessions::default()));
        let request = InputRequest {
            session: "ulw-registration",
            text: "ulw hello",
            source: InputSource::Interactive,
            streaming: false,
        };
        let armed = engine.on_input(request, false);
        let message = engine
            .on_turn_start("ulw-registration", false)
            .expect("directive message");
        let directive = message
            .content
            .iter()
            .find_map(|part| match part {
                ToolContent::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .expect("directive text");

        // When the same directive is replayed twice in one prompt payload.
        let blocks = vec![
            serde_json::json!({"type": "text", "text": directive}),
            serde_json::json!({"type": "text", "text": directive}),
        ];
        let deduped = maho_ext_anthropic_subscription::prompt_directive_dedupe::dedupe_registered_directive_blocks(&blocks);

        // Then it armed, the record type differs from the XML tag, the border glows, one copy collapsed.
        assert!(armed.classification.effective);
        assert_eq!(message.custom_type, DIRECTIVE_MESSAGE_TYPE);
        assert!(!directive.starts_with(&format!("<{DIRECTIVE_MESSAGE_TYPE}>")));
        for text in [
            "ulw hello",
            "mulw hello",
            "mass ulw hello",
            "mass_ulw hello",
        ] {
            assert!(
                maho_interactive::components::neon_border::has_glow_keyword(text),
                "{text}"
            );
        }
        assert!(!maho_interactive::components::neon_border::has_glow_keyword("call the method"));
        assert_eq!(deduped.collapsed_directives, 1);
    }
}
