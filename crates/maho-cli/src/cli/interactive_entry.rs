use super::quit_signals::{Quit, QuitSignal, QuitSignals};
use maho_tui::{
    components::editor::EditorTuiHost,
    terminal::Terminal,
    tui::{Component, RenderedFrame},
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

/// Longest an idle frame loop goes without rebuilding the mode's lines, for a change that reached
/// the mode without a repaint signal.
const IDLE_REBUILD_BACKSTOP_MS: u64 = 1_000;
/// Longest stdin wait while nothing on screen is animating. The loop used to wait one frame
/// interval (16 ms) forever, so an idle session ran its whole bookkeeping body ~40-60 times a
/// second and burned a fifth of a core with no input and no turn. `terminal.pump` still returns
/// early for input and for its own timers, and the render backstop above still runs on time.
const IDLE_POLL_INTERVAL_MS: u64 = 250;

struct EditorHost {
    rows: Cell<usize>,
    render: Cell<bool>,
    full_redraws: Cell<u64>,
    invalidate: Cell<bool>,
    full_redraw: Cell<bool>,
}
impl EditorTuiHost for EditorHost {
    fn request_render(&self) {
        self.render.set(true);
    }
    fn terminal_rows(&self) -> usize {
        self.rows.get()
    }
    fn full_redraws(&self) -> u64 {
        self.full_redraws.get()
    }
    fn invalidate(&self) {
        self.invalidate.set(true);
    }
    fn request_full_redraw(&self) {
        self.render.set(true);
        self.full_redraw.set(true);
    }
}

struct RenderedMode(RenderedFrame);
impl Component for RenderedMode {
    fn render(&mut self, _width: usize) -> Vec<String> {
        self.0.lines().to_vec()
    }
    fn render_frame(&mut self, _width: usize) -> RenderedFrame {
        self.0.clone()
    }
    fn invalidate(&mut self) {}
}

/// Waker for the turn and parked actions: records that one made progress so the main loop keeps
/// polling it within the frame instead of waiting a full frame per await, and ends the loop's
/// input wait so the progress is polled at once.
#[derive(Default)]
struct ParkedWake {
    woken: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}
impl std::task::Wake for ParkedWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_one();
    }
}

/// Whether the chunks carry key content. A terminal with `report_event_types` on sends the
/// release of every key as its own read: those still reach the focused component, but they must
/// not count as input, or a static screen rebuilds (and repaints) twice per keystroke.
fn input_has_content(chunks: &[String]) -> bool {
    chunks
        .iter()
        .any(|chunk| !maho_tui::keys::is_release_only(chunk))
}

/// Wait for the next widget request so a request queued off the render loop ends the host's
/// input wait. A closed channel parks forever instead of resolving at once: the loop's own
/// `try_recv` drain keeps whatever was queued before the close, and an always-ready arm would
/// spin the loop.
async fn recv_widget_request(
    requests: &mut tokio::sync::mpsc::UnboundedReceiver<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
) -> maho_interactive::interactive_extension_ui::UiRequest {
    match requests.recv().await {
        Some(request) => request,
        None => std::future::pending().await,
    }
}

/// The frame loop's stdin wait as a runtime await. A blocking `poll(2)` on stdin parks the
/// current-thread runtime for the whole wait, so a turn's await on a blocking-pool job, a spawned
/// task or a timer only resumed at the next frame, one frame (or one idle interval) per await.
/// Awaiting stdin readiness instead lets those complete during the wait, and the caller ends the
/// wait as soon as the work it polls is woken: senpi's event loop runs a settled promise at once.
#[cfg(unix)]
struct InputWait {
    stdin: tokio::io::unix::AsyncFd<std::os::fd::RawFd>,
    resize: Option<tokio::signal::unix::Signal>,
}
#[cfg(unix)]
impl InputWait {
    /// `None` when stdin cannot join the runtime's reactor; the loop then blocks in `pump`.
    fn new() -> Option<Self> {
        Self::on(0)
    }

    fn on(fd: std::os::fd::RawFd) -> Option<Self> {
        let stdin =
            tokio::io::unix::AsyncFd::with_interest(fd, tokio::io::Interest::READABLE).ok()?;
        let resize =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok();
        Some(Self { stdin, resize })
    }

    /// Waits up to `wait_ms` for stdin or a terminal resize (`SIGWINCH`). Readiness is
    /// edge-triggered, so bytes a read left behind end the wait before it starts.
    async fn wait(&mut self, wait_ms: u64) {
        if wait_ms == 0 || maho_tui::terminal::stdin_has_input() {
            return;
        }
        self.wait_inner(wait_ms).await;
    }

    async fn wait_inner(&mut self, wait_ms: u64) {
        let resize = async {
            match &mut self.resize {
                Some(signal) => {
                    let _ = signal.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            ready = self.stdin.readable() => {
                if let Ok(mut guard) = ready {
                    guard.clear_ready();
                }
            }
            () = resize => {}
            () = tokio::time::sleep(std::time::Duration::from_millis(wait_ms)) => {}
        }
    }
}

/// The same wait for a Windows console, which no reactor can watch: a thread waits on the input
/// handle and ends the await.
#[cfg(windows)]
struct InputWait {
    watch: maho_tui::terminal::ConsoleInputWatch,
    arrived: Arc<tokio::sync::Notify>,
}
#[cfg(windows)]
impl InputWait {
    /// `None` when the input handle cannot be waited on; the loop then blocks in `pump`.
    fn new() -> Option<Self> {
        use std::os::windows::io::AsHandle;
        // A redirected stdin, a pipe or NUL is no console input handle, and WaitForMultipleObjects
        // reports it as signalled at once, which would turn every wait into a busy frame.
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            return None;
        }
        Self::on(std::io::stdin().as_handle().try_clone_to_owned().ok()?)
    }

    fn on(input: std::os::windows::io::OwnedHandle) -> Option<Self> {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let wake = arrived.clone();
        let watch =
            maho_tui::terminal::ConsoleInputWatch::start(input, move || wake.notify_one()).ok()?;
        Some(Self { watch, arrived })
    }

    /// Waits up to `wait_ms` for a console record. Input that arrived while nobody waited may have
    /// left a notification behind; it ends one later wait early, which costs one frame.
    async fn wait(&self, wait_ms: u64) {
        if wait_ms == 0 || self.watch.has_input() {
            return;
        }
        // If the watch cannot be armed, the time limit alone ends the wait.
        let _ = self.watch.arm();
        tokio::select! {
            () = self.arrived.notified() => {}
            () = tokio::time::sleep(std::time::Duration::from_millis(wait_ms)) => {}
        }
    }
}

/// What ended the frame loop's wait.
enum Wake {
    /// Input arrived, the time is up, or the turn or a parked action made progress.
    Ready,
    Widget(Box<maho_interactive::interactive_extension_ui::UiRequest>),
    Quit(QuitSignal),
}

/// The frame loop's wait: `input` bounds it, and everything else that needs the loop ends it.
async fn next_wake(
    parked: &ParkedWake,
    widget_requests: &mut tokio::sync::mpsc::UnboundedReceiver<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    quit: impl Future<Output = QuitSignal>,
    input: impl Future<Output = ()>,
) -> Wake {
    tokio::select! {
        biased;
        () = parked.notify.notified() => Wake::Ready,
        request = recv_widget_request(widget_requests) => Wake::Widget(Box::new(request)),
        signal = quit => Wake::Quit(signal),
        () = input => Wake::Ready,
    }
}

/// Poll both native-renderer snapshot futures once. `None` when either is not ready: the runner
/// lock is not free, so the frame keeps the installed snapshot instead of awaiting it.
fn native_snapshots_if_lock_free<T, U>(
    native: impl std::future::Future<Output = T>,
    patch: impl std::future::Future<Output = U>,
) -> Option<(T, U)> {
    let native = poll_now(native)?;
    Some((native, poll_now(patch)?))
}

fn frame_wait_ms(
    shutdown_requested: bool,
    had_parked_actions: bool,
    animating: bool,
    has_parked_actions: bool,
    has_pending_autocomplete: bool,
    frame_ms: u64,
) -> u64 {
    if shutdown_requested {
        0
    } else if had_parked_actions || animating || has_parked_actions || has_pending_autocomplete {
        frame_ms
    } else {
        frame_ms.max(IDLE_POLL_INTERVAL_MS)
    }
}

fn poll_now<T>(fut: impl std::future::Future<Output = T>) -> Option<T> {
    let mut fut = std::pin::pin!(fut);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match fut.as_mut().poll(&mut context) {
        std::task::Poll::Ready(value) => Some(value),
        std::task::Poll::Pending => None,
    }
}

/// A leaf component that renders a line buffer the render loop refreshes each frame. The fullscreen
/// chat viewport mounts two: the transcript document (inside its follow-end scroll view) and the
/// fixed input dock (pinned below it), so the dock stays visible once the document exceeds the
/// terminal height (senpi `chat-viewport.ts` `follow: "end"`).
struct LinesBuffer(Rc<RefCell<Vec<String>>>);
impl Component for LinesBuffer {
    fn render(&mut self, _width: usize) -> Vec<String> {
        self.0.borrow().clone()
    }
    fn invalidate(&mut self) {}
}

/// senpi `interactive-mode.ts:7160-7161`: only an explicit user exit (not a signal shutdown, and not a failed
/// exit) clears the terminal resume record; signal shutdowns and error exits keep it.
fn clear_resume_record_on_exit(
    keep_record: bool,
    resume_reporter: &mut Option<maho_tui::program_resume_reporter::ProgramResumeReporter>,
) {
    if !keep_record && let Some(reporter) = resume_reporter.as_mut() {
        reporter.clear();
    }
}

#[allow(clippy::too_many_arguments)]
/// `quit` receives the quit that a signal asked for, also when the result is an error.
pub async fn run(
    session: Arc<maho_core::agent_session::AgentSession>,
    parsed: &super::args::Args,
    initial: super::initial_message::InitialMessageResult,
    extensions: Vec<maho_ext_api::LoadedExtension>,
    mut widget_requests: tokio::sync::mpsc::UnboundedReceiver<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    migrated_providers: Vec<String>,
    model_fallback_message: Option<String>,
    startup_benchmark: bool,
    // senpi#7494: read and removed from the process environment on the single-threaded entry thread in
    // `main::run`, before the runtime and any child exist. `None` when the terminal exported no usable token.
    resume_token: Option<String>,
    quit: &mut Option<Quit>,
) -> Result<i32, String> {
    use maho_interactive::{
        interactive_mode::{InteractiveMode, InteractiveModeOptions},
        tui_renderer::TuiMode,
    };
    // The first prompt's echo would otherwise compile the markdown rules on the render thread.
    maho_tui::components::markdown::warm_lexer();
    let (notice_sender, mut notices) = tokio::sync::mpsc::unbounded_channel::<StartupNotice>();
    let version_sender = notice_sender.clone();
    let auto_update = session
        .with_settings_manager(|settings| settings.get_bool("autoUpdate"))
        .unwrap_or(true);
    tokio::spawn(async move {
        if auto_update && let Err(error) = crate::native_update::auto_refresh_launcher().await {
            let _ = version_sender.send(StartupNotice::Warning(format!(
                "Could not update the mhc launcher: {error}"
            )));
        }
        watch_releases(
            version_sender,
            crate::native_update::release::available_cached,
            move |release| startup_update(release, auto_update),
        )
        .await;
    });
    let theme_setting = parsed
        .use_theme
        .clone()
        .or_else(|| session.with_settings_manager(|settings| settings.get_string("theme")));
    // senpi `applyGrokNeoThemeFallback`: grok-night until the user chooses a theme (never persisted).
    let theme_setting = theme_setting.or_else(|| parsed.grok_neo.then(|| "grok-night".to_owned()));
    let (theme, registered_themes) =
        resolve_interactive_startup_theme(&session, parsed, theme_setting.as_deref()).await?;
    let mut terminal = maho_interactive::tui_renderer::create_process_terminal();
    let host = Rc::new(EditorHost {
        rows: Cell::new(usize::from(terminal.rows())),
        render: Cell::new(true),
        full_redraws: Cell::new(0),
        invalidate: Cell::new(false),
        full_redraw: Cell::new(false),
    });
    // senpi main.ts:1192-1195 `autoTrustOnReloadCwd`.
    let session_cwd = session.with_session_manager(|manager| manager.cwd().to_owned());
    let auto_trust_on_reload_cwd = (parsed.project_trust_override.is_none()
        && !maho_core::trust_manager::has_trust_requiring_project_resources(&session_cwd, None))
    .then_some(session_cwd);
    // senpi `interactiveAuthNotices`: shown once at startup, then recorded as seen.
    let auth_storage = session.model_registry().auth_storage.clone();
    let (auth_messages, auth_notice_ids) = super::runtime::interactive_auth_notices(&auth_storage);
    let auth_notices = (!auth_messages.is_empty() || !auth_notice_ids.is_empty()).then(|| {
        maho_interactive::interactive_mode::AuthNotices {
            messages: auth_messages,
            // A failed seen-file write is recorded as an auth error; it comes back to the
            // TUI to show (senpi#3499).
            mark_seen: Some(Box::new(move || {
                auth_storage.mark_notices_seen(&auth_notice_ids);
                auth_storage.drain_errors()
            })),
        }
    });
    // Declared before the mode: the extension UI's wake hook is installed right after it exists,
    // so a request queued off the render loop ends the loop's input wait at once.
    let parked_wake = std::sync::Arc::new(ParkedWake::default());
    let parked_waker = std::task::Waker::from(parked_wake.clone());
    let mut mode = InteractiveMode::new_with_options(
        session.clone(),
        theme.clone(),
        host.clone(),
        InteractiveModeOptions {
            verbose: parsed.verbose,
            chrome: parsed
                .grok_neo
                .then(|| maho_interactive::grok::chrome::GrokChrome::new(theme.clone())),
            migrated_providers,
            model_fallback_message,
            auth_notices,
            auto_trust_on_reload_cwd,
            initial_title_prompt: initial.initial_title_prompt.clone(),
            mcp_presenter_enforcement: parsed.mcp_presenter_enforcement,
            local_mcp_presenter: Some(Arc::new(
                crate::cli::mcp_local_presenter::register_local_mcp_presenter,
            )),
            resolve_account_pin: Some(Arc::new({
                let agent_dir = session.agent_dir();
                let home_dir = maho_core::config::home_dir();
                let environment = super::oauth_providers::environment_from_process();
                let trusted_session = session.clone();
                move |session_id: &str, cwd: &str| {
                    let cli_pin = maho_ext_anthropic_subscription::account_command::session_pin(
                        Some(session_id),
                    );
                    // senpi `resolveAccountPin`: the project's settings count only when the session trusted it.
                    // The bare captured session can be a different project than `cwd` (the session was replaced, or
                    // the mode now serves another folder), so a cwd that is not the active session's own counts as
                    // untrusted and the project's settings file is not read at all.
                    let project_trusted = active_session_cwd(&trusted_session)
                        == Some(cwd.to_owned())
                        && trusted_session.is_project_trusted();
                    let settings_pin = maho_ext_anthropic_subscription::settings::load_from_disk(
                        std::path::Path::new(cwd),
                        std::path::Path::new(&agent_dir),
                        std::path::Path::new(&home_dir),
                        &environment,
                        project_trusted,
                    )
                    .ok()
                    .and_then(|settings| {
                        settings
                            .values
                            .get("pinnedAccount")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    });
                    cli_pin.or(settings_pin)
                }
            })),
        },
    );
    mode.set_ui_request_wake(Arc::new({
        let parked_wake = parked_wake.clone();
        move || std::task::Wake::wake_by_ref(&parked_wake)
    }));
    *mode
        .extension_ui
        .registered_themes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = registered_themes;
    *mode
        .extension_ui
        .builtin_theme_directory
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(PathBuf::from(crate::config::get_themes_dir()));
    // senpi `options.tuiMode ?? settingsManager.getTuiMode()`: the flag, then the persisted setting.
    let fullscreen = parsed
        .tui_mode
        .clone()
        .or_else(|| session.with_settings_manager(|settings| settings.get_string("tuiMode")))
        .as_deref()
        != Some("regular");
    let document_lines = Rc::new(RefCell::new(Vec::<String>::new()));
    let dock_lines = Rc::new(RefCell::new(Vec::<String>::new()));
    let rendered = Rc::new(RefCell::new(RenderedMode(RenderedFrame::new(Vec::new()))));
    // senpi `onRightClickPaste`: the alternate screen flags the press; the loop reads the clipboard.
    let right_click_paste = Rc::new(Cell::new(false));
    let MountedScreen {
        screen,
        mut component,
        mut transcript,
    } = mount_screen(
        &session,
        &mode.extension_ui,
        if fullscreen {
            TuiMode::Fullscreen
        } else {
            TuiMode::Regular
        },
        theme,
        mode.terminal_settings().0,
        &right_click_paste,
        &document_lines,
        &dock_lines,
        &rendered,
    );
    // Shared with the mode, which mounts the extension side column and overlays in it. A borrow may
    // not span a call that can reach either, nor an await.
    let screen = Rc::new(RefCell::new(screen));
    mode.set_terminal_dimensions(terminal.columns(), terminal.rows());
    mode.set_mounted_renderer(screen.clone());
    let mut fullscreen = fullscreen;
    // senpi focuses the editor (`ui.setFocus(this.editor)`); a focused editor emits the cursor
    // marker the renderer turns into the per-frame hardware cursor restore (row move + absolute
    // column). The mounted root here is a line buffer, so focus is handed to the mode directly.
    maho_tui::tui::Component::focusable_set(&mut mode, true);
    let input = Rc::new(RefCell::new(Vec::<String>::new()));
    let captured = input.clone();
    // senpi `registerSignalHandlers`: SIGTERM/SIGHUP shut down gracefully (terminal restore,
    // then the caller's `session_shutdown`). SIGINT exits with the shell convention 130.
    let mut signals = QuitSignals::listen()?;
    // senpi `run()`: the version check and tmux probe start asynchronously; their notices land in
    // the transcript when they resolve.
    tokio::spawn(async move {
        if let Some(warning) = maho_interactive::interactive_mode::check_tmux_keyboard_setup().await
        {
            let _ = notice_sender.send(StartupNotice::Warning(warning));
        }
    });
    // senpi `TuiAltScreen` `mouse: terminalMouseMode !== "off"`; multiplexers get button-motion
    // tracking. The `TuiBase.start()` sequence brackets `terminal.start`.
    let mut mouse_enabled =
        session.with_settings_manager(|settings| settings.get_terminal_mouse()) != "off";
    // senpi `init()`: `takeOverInteractiveStderr()` immediately before `ui.start()`.
    maho_interactive::interactive_stderr_guard::take_over_interactive_stderr();
    screen.borrow_mut().base_mut().prepare_start();
    screen.borrow_mut().before_terminal_start(
        &mut terminal,
        mouse_enabled,
        maho_tui::tui_alt_screen::prefers_button_motion_mouse(),
    );
    terminal.start(
        Box::new(move |chunk| captured.borrow_mut().push(chunk.into())),
        Box::new(|| {}),
    );
    screen
        .borrow_mut()
        .base_mut()
        .after_terminal_start(&mut terminal);
    mode.resume_question_mouse_capture(&mut screen.borrow_mut(), &mut terminal);
    mode.bind_terminal_theme(&mut screen.borrow_mut(), theme_setting);
    // senpi `init()`: paint the header, editor and footer before the expensive history rebuild and
    // extension binding, so a large session shows the prompt immediately.
    mode.mount_startup_chrome();
    if fullscreen {
        let (document, dock) = mode.render_split(usize::from(terminal.columns()));
        *document_lines.borrow_mut() = document;
        *dock_lines.borrow_mut() = dock;
    } else {
        screen.borrow_mut().base_mut().clear_staged_raw_tail();
        rendered.borrow_mut().0 = mode.render_frame(usize::from(terminal.columns()));
    }
    screen.borrow_mut().do_render(&mut terminal);
    mode.after_frame_written();
    // Upstream defers one bounded prune of the bytecode cache this process chose past the first
    // paint (#11389), so a large cache never delays the prompt.
    crate::cli::pycache_prune::schedule_deferred_prune();
    // An installed fd is found with a local PATH/bin stat, so `@` mentions work from the first
    // keystroke; the background check below only re-installs the provider when it changes the path.
    let local_fd_path =
        crate::utils::tools_manager::get_tool_path(crate::utils::tools_manager::Tool::Fd);
    if local_fd_path.is_some() {
        mode.set_fd_path(local_fd_path.clone());
    }
    mode.rebuild_history();
    // senpi `init()` awaits `rebindCurrentSession()` with the editor already focused and its
    // event loop live, so keystrokes typed while extensions bind (the MCP startup race alone
    // can take 250ms) echo at once. Serve input and paint here until the binding settles.
    // An input or terminal error here is deferred to the main loop's result, so the terminal is
    // still restored on the way out (a hangup shuts down like the main loop does).
    let mut binding_error: Option<String> = None;
    let mut input_wait = InputWait::new();
    {
        let binding = mode.start_extension_binding();
        tokio::pin!(binding);
        let clock = std::time::Instant::now();
        loop {
            tokio::select! { biased; () = &mut binding => break, () = tokio::task::yield_now() => {} }
            if binding_error.is_some() || mode.shutdown_requested {
                binding.as_mut().await;
                break;
            }
            mode.drain_events();
            let now = u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX);
            let chunks = std::mem::take(&mut *input.borrow_mut());
            let had_input = input_has_content(&chunks);
            for chunk in chunks {
                if let Some(data) =
                    route_terminal_input(&screen, &mut terminal, &mut mode, &component, &chunk, now)
                    && let Err(error) = mode.handle_filtered_runtime_input(&data, now).await
                {
                    binding_error = Some(error);
                }
            }
            if fullscreen {
                let (document, dock) = mode.render_split(usize::from(terminal.columns()));
                *document_lines.borrow_mut() = document;
                *dock_lines.borrow_mut() = dock;
            } else {
                screen.borrow_mut().base_mut().clear_staged_raw_tail();
                rendered.borrow_mut().0 = mode.render_frame(usize::from(terminal.columns()));
            }
            if had_input {
                screen
                    .borrow_mut()
                    .base_mut()
                    .request_render_from(false, "input", now);
            }
            let due = screen
                .borrow_mut()
                .base_mut()
                .take_due_render_for_terminal(now, &terminal);
            if due {
                screen.borrow_mut().do_render(&mut terminal);
            }
            // The binding's session_start handlers progress during the input wait and end it.
            let pumped = match &mut input_wait {
                Some(input) => {
                    let wait_ms =
                        terminal.input_wait_ms(screen.borrow().base().min_render_interval_ms());
                    tokio::select! {
                        biased;
                        () = &mut binding => break,
                        () = input.wait(wait_ms) => {}
                    }
                    terminal.pump(0)
                }
                None => terminal.pump(screen.borrow().base().min_render_interval_ms()),
            };
            match pumped {
                Ok(()) => {}
                Err(error) if error.is_hangup() => {
                    crate::utils::shell::kill_tracked_detached_children();
                    mode.shutdown_requested = true;
                }
                Err(error) => binding_error = Some(error.to_string()),
            }
        }
    }
    mode.finish_extension_binding().await;
    mode.use_registered_markdown_transformers(&extensions);
    mode.initialize_startup_resources();
    mode.show_startup_model_warnings();
    // senpi: ensure fd and rg (download when missing, honouring offline mode) after the header is up;
    // fd feeds the `@` file-mention search. A missing tool is downloaded over the network, so the
    // check runs as a task and the input loop applies its result: keystrokes keep echoing while it
    // runs (senpi's event loop serves stdin during the same await).
    let mut managed_tools = Some(tokio::spawn(async {
        use crate::utils::tools_manager::{Tool, ensure_tool};
        let (mut fd_statuses, mut rg_statuses) = (Vec::new(), Vec::new());
        let (fd_path, _rg_path) = tokio::join!(
            ensure_tool(Tool::Fd, |status| fd_statuses.push(status)),
            ensure_tool(Tool::Rg, |status| rg_statuses.push(status)),
        );
        fd_statuses.extend(rg_statuses);
        (fd_path, fd_statuses)
    }));
    mode.show_startup_warnings();
    if let Some(notice) = crate::legacy_pi_edits::legacy_pi_edit_startup_notice(
        std::path::Path::new(&session.agent_dir()),
        std::path::Path::new(&maho_core::config::home_dir()),
    ) {
        mode.show_warning(&notice);
    }
    // senpi#7494 (row 239): report the current session to a supporting terminal via OSC 7577.
    // Token was already removed from the process environment at startup (take_program_resume_token).
    let app_command = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_else(|| "maho".to_owned());
    let mut resume_reporter = resume_token.map(|token| {
        maho_tui::program_resume_reporter::ProgramResumeReporter::new(
            token,
            std::process::id(),
            || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
            },
            // senpi writes the record with `ui.terminal.write`: clearing it on quit must not block
            // on a terminal that stopped reading.
            maho_tui::write_backpressure::write_terminal_sequence,
        )
    });
    let mut last_resume_session_file: Option<String> = None;
    let sync_resume =
        |mode: &maho_interactive::interactive_mode::InteractiveMode,
         reporter: &mut Option<maho_tui::program_resume_reporter::ProgramResumeReporter>,
         last: &mut Option<String>,
         refresh: bool| {
            let Some(reporter) = reporter.as_mut() else {
                return;
            };
            // One read per call: the file is the same value the change test and the target use.
            let session_file = mode.host_session_file();
            let cwd = std::path::PathBuf::from(mode.host_cwd());
            let target = maho_tui::program_resume_reporter::program_resume_target(
                &app_command,
                session_file.as_deref().map(std::path::Path::new),
                &cwd,
            );
            let changed = *last != session_file;
            if changed {
                *last = session_file;
            }
            reporter.sync(target.as_ref(), refresh || changed);
        };
    let mut progress_active = false;
    let stdout_is_tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let mut signal_exit = false;
    let mut exit_code = 0_i32;
    // Shared with the stop path below, which stamps the last deferred frame with the same clock.
    let clock = std::time::Instant::now();
    let mut quit_signal = None;
    let result = async {
        if let Some(error) = binding_error { return Err(error); }
        // senpi main.ts:1355-1370 `PI_STARTUP_BENCHMARK`: once the TUI is initialized, give stdin a
        // brief chance to consume terminal query replies, then stop instead of running the loop.
        if startup_benchmark {
            maho_core::timings::time("interactiveMode.init", maho_core::timings::TimingLabel::Main);
            rendered.borrow_mut().0 = mode.render_frame(usize::from(terminal.columns()));
            // senpi's `start()` requests an ordinary (unforced) first frame; paint it now.
            screen.borrow_mut().do_render(&mut terminal);
            terminal.pump(150).map_err(|error| error.to_string())?;
            return Ok(0);
        }
        let progress_active = &mut progress_active;
        // The first code block would otherwise load the syntax grammars on the render thread.
        maho_interactive::theme::highlight::warm_syntax_set();
        if let Some(text) = initial.initial_message { mode.enqueue_initial_message(&text, initial.initial_images, initial.initial_content); }
        for text in &parsed.messages { mode.enqueue_submission(text, None); }
        // senpi#7494: initial report once the session is ready (refresh on resume).
        sync_resume(&mode, &mut resume_reporter, &mut last_resume_session_file, true);
        let mut installed_native_renderers = Vec::new();
        let mut installed_renderer_revision: Option<(u64, u64)> = None;
        let mut last_size = (terminal.columns(), terminal.rows());
        let mut last_rebuild_ms = 0_u64;
        let mut right_click_target: Option<Rc<RefCell<dyn Component>>> = None;
        while !mode.shutdown_requested {
            if let Some(signal) = poll_now(signals.recv()) {
                quit_signal = Some(signal);
                signal_exit = true;
                if signal == QuitSignal::Interrupt {
                    exit_code = 130;
                }
                mode.shutdown_requested = true;
                break;
            }
            while let Ok(notice) = notices.try_recv() {
                match notice {
                    StartupNotice::NewVersion { release, failure } => {
                        if let Some(failure) = failure {
                            mode.show_warning(&format!(
                                "Automatic update to {} failed: {failure}",
                                release.version
                            ));
                        }
                        // senpi `BRAND?.update?.command ?? `${APP_NAME} update``. The shell
                        // command is the executable (`app_command`, `mhc`), not the display name.
                        let action = maho_core::brand::brand_profile()
                            .update
                            .map(|channel| channel.command)
                            .unwrap_or_else(|| format!("{} update", maho_core::config::app_command()));
                        mode.show_new_version_notification(
                            &release.version,
                            &action,
                            &release_url(&release.tag),
                        );
                    }
                    StartupNotice::Updated { installed, tag } => {
                        mode.show_update_installed_notification(
                            &installed.version,
                            &release_url(&tag),
                        );
                        for warning in &installed.warnings {
                            mode.show_warning(warning);
                        }
                    }
                    StartupNotice::Warning(warning) => mode.show_warning(&warning),
                }
            }
            if managed_tools.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
                && let Some(task) = managed_tools.take()
            {
                match task.await {
                    Ok((fd_path, statuses)) => {
                        for status in statuses { mode.show_managed_tool_status(status.kind, &status.message); }
                        if fd_path != local_fd_path { mode.set_fd_path(fd_path); }
                    }
                    Err(error) => mode.show_managed_tool_status("warning", &format!("Failed to check fd/rg: {error}")),
                }
            }
            mode.drain_events();
            while let Ok(request) = widget_requests.try_recv() { mode.handle_ui_request(request); }
            // Rebuild the renderer snapshots only when the bound runner or its live tools changed:
            // walking every extension's tools and renderers each frame kept an idle session busy.
            // `None` (no runner yet, or its lock is held this tick) keeps the installed set.
            if let Some(revision) = session.tool_renderers_revision() && installed_renderer_revision != Some(revision) {
                // Do not await the snapshot when the runner lock is not free. A pending poll means
                // the lock was taken after the revision try_lock; keep the installed set and retry.
                if let Some((native, patch)) = native_snapshots_if_lock_free(
                    session.native_tool_renderers_snapshot::<(), serde_json::Value>(),
                    session.native_tool_renderers_snapshot::<maho_ext_gpt_apply_patch::preview_format::ApplyPatchRenderState, serde_json::Value>(),
                ) {
                    installed_renderer_revision = Some(revision);
                    let inventory: Vec<_> = native.iter().map(|(name, renderers)| (name.clone(), Arc::as_ptr(renderers) as usize))
                        .chain(patch.iter().map(|(name, renderers)| (name.clone(), Arc::as_ptr(renderers) as usize))).collect();
                    if inventory != installed_native_renderers {
                        mode.install_native_tool_renderer_snapshot(native);
                        for (name, renderers) in patch { mode.install_native_tool_renderers(name, renderers); }
                        installed_native_renderers = inventory;
                    }
                }
            }
            host.rows.set(usize::from(terminal.rows()));
            let now = u64::try_from(clock.elapsed().as_millis()).map_err(|error| error.to_string())?;
            mode.deliver_reload_input().await?;
            let chunks = std::mem::take(&mut *input.borrow_mut());
            let had_input = input_has_content(&chunks);
            for chunk in chunks {
                if let Some(data) = route_terminal_input(&screen, &mut terminal, &mut mode, &component, &chunk, now) {
                    mode.set_selection_copy_available(!screen.borrow().get_copy_on_select() && screen.borrow().has_active_selection());
                    mode.handle_filtered_runtime_input(&data, now).await?;
                    // The key may have closed the dialog that held back what was typed during a reload.
                    mode.deliver_reload_input().await?;
                }
            }
            // senpi `handleRightClickPaste`: paste into the component that was focused at the
            // press, unless focus moved while the clipboard was read.
            if let Some(text) = mode.take_parked_clipboard_text() {
                let target = right_click_target.take();
                if let (Some(text), Some(target)) = (text, target)
                    && screen.borrow().base().get_focused_component().is_some_and(|focused| Rc::ptr_eq(&focused, &target))
                {
                    let paste = format!("\x1b[200~{text}\x1b[201~");
                    if Rc::ptr_eq(&target, &component) { mode.handle_filtered_runtime_input(&paste, now).await?; } else { target.borrow_mut().handle_input(&paste); }
                    screen.borrow_mut().base_mut().request_render(false, now);
                }
            }
            let pressed_on = right_click_paste
                .replace(false)
                .then(|| screen.borrow().base().get_focused_component())
                .flatten();
            if let Some(target) = pressed_on {
                right_click_target = Some(target);
                mode.park_external_clipboard_text(crate::utils::clipboard::read_clipboard_text());
            }
            // senpi `handleCopyCommand({ preferSelection: true })`: the selection copy needs the terminal.
            if mode.take_pending_selection_copy() { screen.borrow_mut().copy_active_selection_to_clipboard(&mut terminal); }
            if let Some(request) = mode.take_terminal_request() {
                // senpi `handleCtrlZ` / `handleOpenExternalEditor`: release the terminal (and the
                // stderr takeover), run the step, then restart and force a full redraw.
                mode.pause_question_mouse_capture(&mut screen.borrow_mut(), &mut terminal);
                screen.borrow_mut().base_mut().begin_stop(&mut terminal);
                screen.borrow_mut().before_terminal_stop(&mut terminal, mouse_enabled);
                screen.borrow_mut().base_mut().finish_stop_output(&mut terminal, fullscreen);
                terminal.stop().map_err(|error| error.to_string())?;
                screen.borrow_mut().after_terminal_stop(&mut terminal, fullscreen);
                maho_interactive::interactive_stderr_guard::restore_interactive_stderr();
                match request {
                    maho_interactive::interactive_mode::TerminalRequest::ExternalEditor => mode.open_external_editor().await,
                    maho_interactive::interactive_mode::TerminalRequest::Suspend => {
                        #[cfg(unix)]
                        loop {
                            suspend_process()?;
                            // A shell can continue a job without giving it the terminal (bg vs fg).
                            if owns_foreground_terminal() {
                                break;
                            }
                        }
                        #[cfg(not(unix))]
                        suspend_process()?;
                    }
                }
                signals.discard_interrupts().await;
                maho_interactive::interactive_stderr_guard::take_over_interactive_stderr();
                screen.borrow_mut().base_mut().reset_for_stop();
                screen.borrow_mut().base_mut().prepare_start();
                screen.borrow_mut().before_terminal_start(&mut terminal, mouse_enabled, maho_tui::tui_alt_screen::prefers_button_motion_mouse());
                let captured = input.clone();
                terminal.start(Box::new(move |chunk| captured.borrow_mut().push(chunk.into())), Box::new(|| {}));
                screen.borrow_mut().base_mut().after_terminal_start(&mut terminal);
                mode.resume_question_mouse_capture(&mut screen.borrow_mut(), &mut terminal);
                screen.borrow_mut().base_mut().invalidate();
                mode.mark_frame_dirty();
                if !fullscreen {
                    screen.borrow_mut().base_mut().request_render(true, now);
                }
            }
            mode.sync_question_mouse_capture(&mut screen.borrow_mut(), &mut terminal);
            // senpi `switchTuiMode` for `/settings` `tuiMode` / `terminalMouse`: refused while an
            // overlay is open; otherwise the setting is saved and the renderer is recreated in
            // place (the old one keeps the screen), keeping the mode mounted and focused.
            let current_mode = if screen.borrow().is_regular() { TuiMode::Regular } else { TuiMode::Fullscreen };
            if let Some((next_mode, next_mouse)) = mode.pending_terminal_setting(current_mode) {
                let next_mouse_enabled = next_mouse != "off";
                if next_mode == current_mode && next_mouse_enabled == mouse_enabled {
                    // senpi `switchTuiMode` returns early for the mounted mode; lease changes
                    // (`whilePending` <-> `always`) follow in `sync_question_mouse_capture`.
                    mode.commit_terminal_setting();
                } else if screen.borrow().base().has_overlay() {
                    mode.reject_terminal_setting(current_mode);
                } else if mode.commit_terminal_setting() {
                    mode.pause_question_mouse_capture(&mut screen.borrow_mut(), &mut terminal);
                    screen.borrow_mut().base_mut().begin_stop(&mut terminal);
                    screen.borrow_mut().before_terminal_stop(&mut terminal, mouse_enabled);
                    screen.borrow_mut().base_mut().finish_stop_output(&mut terminal, true);
                    screen.borrow_mut().after_terminal_stop(&mut terminal, true);
                    screen.borrow_mut().base_mut().reset_for_stop();
                    mouse_enabled = next_mouse_enabled;
                    let mut mounted = mount_screen(&session, &mode.extension_ui, next_mode, mode.active_theme().clone(), screen.borrow().base().get_show_hardware_cursor(), &right_click_paste, &document_lines, &dock_lines, &rendered);
                    mounted.screen.take_program_status_from(&mut screen.borrow_mut());
                    (component, transcript) = (mounted.component, mounted.transcript);
                    screen.replace(mounted.screen);
                    mode.set_mounted_renderer(screen.clone());
                    fullscreen = next_mode == TuiMode::Fullscreen;
                    screen.borrow_mut().base_mut().prepare_start();
                    screen.borrow_mut().before_terminal_start(&mut terminal, mouse_enabled, maho_tui::tui_alt_screen::prefers_button_motion_mouse());
                    screen.borrow_mut().base_mut().after_terminal_start(&mut terminal);
                    mode.resume_question_mouse_capture(&mut screen.borrow_mut(), &mut terminal);
                    mode.rebind_terminal_theme(&mut screen.borrow_mut(), &mut terminal);
                    screen.borrow_mut().base_mut().invalidate();
                    mode.mark_frame_dirty();
                    // senpi `switchTuiMode` only calls `nextUi.start()`, whose render is unforced.
                    screen.borrow_mut().base_mut().request_render(false, now);
                }
            }
            // senpi `applyFullscreenScrollbarSetting`.
            if let Some(transcript) = &transcript { transcript.borrow_mut().set_scrollbar(fullscreen_scrollbar(&session)); }
            // senpi `createInteractiveTui`'s `wheelScrollLines` option.
            screen.borrow_mut().set_fullscreen_wheel_scroll_lines(mode.fullscreen_wheel_scroll_lines());
            mode.poll_terminal_theme(&mut screen.borrow_mut(), &mut terminal);
            mode.pump_turn_with(&parked_waker).await;
            // senpi#7494: keep OSC 7577 resume record in sync (session file may change on switch/new/resume).
            sync_resume(&mode, &mut resume_reporter, &mut last_resume_session_file, false);
            // senpi `showHardwareCursor` / `clearOnShrink` (re-applied on settings changes), the
            // OSC 9;4 progress indicator and the window title.
            let (show_hardware_cursor, clear_on_shrink, _) = mode.terminal_settings();
            screen.borrow_mut().base_mut().set_show_hardware_cursor(show_hardware_cursor);
            screen.borrow_mut().base_mut().set_clear_on_shrink(clear_on_shrink);
            let progress = mode.terminal_progress_active();
            if progress != *progress_active { terminal.set_progress(progress); *progress_active = progress; }
            // senpi rings on ask-user question arrival (`ui.terminal.write("\x07")`), and OSC 52
            // copies go to the terminal this loop owns.
            mode.flush_terminal_writes(&mut terminal);
            // senpi `applyTerminalTitle`: the TUI writes the title with its next frame, and not at all when the
            // terminal already shows it.
            let title = mode.terminal_window_title();
            screen.borrow_mut().base_mut().set_title(&mut terminal, &title, now);
            // senpi repaints only on `requestRender`: the mode's lines are rebuilt when input, a
            // resize, a host repaint request or a mode state change asks for it, or while a
            // time-driven element runs. A long idle transcript is not re-laid-out every frame; a
            // once-per-second rebuild backs up any change that reached the mode without a signal.
            let size = (terminal.columns(), terminal.rows());
            let resized = size != last_size;
            last_size = size;
            mode.set_terminal_dimensions(size.0, size.1);
            let fullscreen_view = match &*screen.borrow() {
                maho_interactive::tui_renderer::InteractiveTui::Fullscreen(alt) => {
                    Some((!alt.is_following_output(), alt.is_search_active()))
                }
                _ => None,
            };
            if let Some((scrolled_up, searching)) = fullscreen_view {
                mode.set_transcript_rearm_on_resize_suppressed(scrolled_up || searching);
                if (searching || scrolled_up)
                    && mode.is_transcript_hydrating()
                    && mode.publish_all_transcript()
                {
                    mode.mark_frame_dirty();
                }
            } else {
                mode.set_transcript_rearm_on_resize_suppressed(true);
            }
            let host_requested = host.render.replace(false);
            let host_invalidate = host.invalidate.replace(false);
            let full_redraw_requested = host.full_redraw.replace(false);
            if host_invalidate {
                mode.invalidate();
                mode.mark_frame_dirty();
                screen.borrow_mut().base_mut().invalidate();
            }
            let backstop = now.saturating_sub(last_rebuild_ms) >= IDLE_REBUILD_BACKSTOP_MS;
            let mode_requested = mode.take_frame_rebuild(clock.elapsed().as_secs_f64() * 1000.0);
            let mut content_changed = false;
            if had_input || resized || host_requested || full_redraw_requested || mode_requested || backstop {
                if resized || host_requested || full_redraw_requested || mode_requested || backstop {
                    mode.clear_cached_document_reuse();
                }
                last_rebuild_ms = now;
                let width = usize::from(terminal.columns());
                let cached_dock = if had_input && !resized && !host_requested && !full_redraw_requested && !mode_requested && !backstop {
                    mode.render_dialog_dock_if_cached(width, !fullscreen)
                } else {
                    None
                };
                if let Some((doc_len, dock)) = cached_dock {
                    if fullscreen && document_lines.borrow().len() == doc_len {
                        if *dock_lines.borrow() != dock { *dock_lines.borrow_mut() = dock; content_changed = true; }
                    } else if !fullscreen && rendered.borrow().0.lines().len() >= doc_len {
                        let mut rendered = rendered.borrow_mut();
                        if rendered.0.lines()[doc_len..] != dock[..] {
                            rendered.0.replace_rows_from(doc_len, dock.clone());
                            screen.borrow_mut().base_mut().stage_raw_tail_update(doc_len, dock);
                            content_changed = true;
                        }
                    } else if fullscreen {
                        let (document, dock) = mode.render_split(width);
                        if *document_lines.borrow() != document { *document_lines.borrow_mut() = document; content_changed = true; }
                        if *dock_lines.borrow() != dock { *dock_lines.borrow_mut() = dock; content_changed = true; }
                    } else {
                        screen.borrow_mut().base_mut().clear_staged_raw_tail();
                        let frame = mode.render_frame(width);
                        let mut rendered = rendered.borrow_mut();
                        if rendered.0.lines() != frame.lines() { content_changed = true; }
                        rendered.0 = frame;
                    }
                } else if fullscreen {
                    let (document, dock) = mode.render_split(width);
                    if *document_lines.borrow() != document { *document_lines.borrow_mut() = document; content_changed = true; }
                    if *dock_lines.borrow() != dock { *dock_lines.borrow_mut() = dock; content_changed = true; }
                } else {
                    screen.borrow_mut().base_mut().clear_staged_raw_tail();
                    let frame = mode.render_frame(width);
                    let mut rendered = rendered.borrow_mut();
                    if rendered.0.lines() != frame.lines() { content_changed = true; }
                    rendered.0 = frame;
                }
            }
            // senpi `applySmoothStreamingRenderFps` + `requestRender(false, "input")`: the frame
            // cap follows the smooth-streaming FPS, and keystroke frames skip the throttle.
            screen.borrow_mut().poll_timers(now);
            screen.borrow_mut().tick(now);
            // `/settings` persists fullscreenCopyOnSelect; senpi pushes it with setCopyOnSelect.
            screen.borrow_mut().set_copy_on_select(session.with_settings_manager(|settings| settings.get_bool("fullscreenCopyOnSelect")).unwrap_or(true));
            screen.borrow_mut().base_mut().set_max_render_fps(mode.smooth_streaming_render_fps());
            if full_redraw_requested {
                screen.borrow_mut().base_mut().request_render(true, now);
            } else if had_input { screen.borrow_mut().base_mut().request_render_from(false, "input", now); } else if content_changed || resized || host_requested { screen.borrow_mut().base_mut().request_render(false, now); }
            let due = screen
                .borrow_mut()
                .base_mut()
                .take_due_render_for_terminal(now, &terminal);
            if due {
                screen.borrow_mut().do_render(&mut terminal);
                host.full_redraws.set(screen.borrow_mut().base_mut().full_redraws());
            }
            let mut warm_completed = false;
            if mode.can_warm_transcript()
                && mode.warm_transcript_chunk()
                && terminal.columns() == size.0
            {
                mode.mark_frame_dirty();
                warm_completed = true;
            }
            // After the frame, whose render drains the extension requests that carry the report.
            if stdout_is_tty { mode.write_program_status(&mut screen.borrow_mut(), &mut terminal); }
            // First poll of a turn started this iteration, and any action parked so this frame
            // could paint, run only after paint. Input is read next (`terminal.pump`).
            parked_wake.woken.store(false, std::sync::atomic::Ordering::SeqCst);
            mode.poll_after_paint(&parked_waker);
            // Parked work (`/new`, `/resume`, `/fork`, reload) is a chain of awaits; re-polling it
            // once per frame cost one frame of stdin wait per await. Keep advancing it while its
            // waker fires (the runtime's timers and IO run at each yield), up to one frame of
            // budget, then paint and read input.
            let frame_ms = screen.borrow().base().min_render_interval_ms();
            let budget = std::time::Instant::now() + std::time::Duration::from_millis(frame_ms);
            // Work that was parked when this frame painted may finish inside the loop below; the
            // frame that shows its result has not been requested yet, so the wait keeps the frame
            // cadence for it instead of the idle interval.
            let had_parked_actions = mode.has_parked_actions();
            while mode.has_parked_actions() && std::time::Instant::now() < budget {
                tokio::task::yield_now().await;
                if !parked_wake.woken.swap(false, std::sync::atomic::Ordering::SeqCst) { break; }
                mode.poll_turn_with(&parked_waker);
            }
            // The wait is chosen after that loop, so an exit or a throttled frame its polls left is
            // honoured.
            // While something on screen animates, keep the frame cadence. When nothing does, the
            // per-frame bookkeeping above (mode event drains, control-surface publishing, footer
            // polls, settings reads) is pure waste: wait for input up to a coarse idle interval
            // instead. Input and the terminal's own timers still cut the wait short. A pending
            // editor autocomplete (the `@` debounce or its fd walk) is polled by `drain_events`,
            // so it keeps the frame cadence too or its popup would trail the keystroke by up to
            // two idle intervals.
            // An exit (`app.exit`, `/quit`) handled this frame ends the loop at its next check;
            // waiting for input first held the exit for a whole idle interval.
            // A frame the throttle deferred (content changed within one frame interval of the last
            // paint) is due at a set time, like senpi's `scheduleRender` timer: the wait ends then,
            // or that paint would trail by a whole idle interval.
            let wait_ms = frame_wait_ms(
                mode.shutdown_requested,
                had_parked_actions,
                mode.frame_is_animating(),
                mode.has_parked_actions(),
                mode.has_pending_autocomplete(),
                frame_ms,
            );
            // While hydration is still in progress, keep the frame cadence for its next chunk
            // without dropping the input wait: `wait_ms == 0` skips stdin readiness, which would
            // spin the loop until hydration ends. Only the completion frame (about to publish the
            // full transcript) is due immediately.
            let wait_ms = if warm_completed {
                0
            } else if mode.can_warm_transcript() {
                wait_ms.min(frame_ms)
            } else {
                wait_ms
            };
            let wait_now = u64::try_from(clock.elapsed().as_millis()).map_err(|error| error.to_string())?;
            let wait_ms = mode.quit_window_wait_ms(wait_now).map_or(wait_ms, |due| due.min(wait_ms));
            let wait_ms = if terminal.is_write_backpressured() {
                // Coalesced frame: wake promptly to notice the drain (senpi#9405).
                wait_ms.min(WRITE_BACKPRESSURE_POLL_MS)
            } else {
                screen.borrow().base().render_wait_ms(wait_now).map_or(wait_ms, |due| due.min(wait_ms))
            };
            // A widget request raised off the render loop ends the wait like the parked waker:
            // the channel's other senders (a reloaded runtime's extension UI) carry no wake hook.
            let mut widget_request = None;
            let pumped = match &mut input_wait {
                Some(input) => {
                    let waited = input.wait(terminal.input_wait_ms(wait_ms));
                    match next_wake(&parked_wake, &mut widget_requests, signals.recv(), waited).await {
                        Wake::Ready => {}
                        Wake::Widget(request) => widget_request = Some(request),
                        Wake::Quit(signal) => {
                            quit_signal = Some(signal);
                            signal_exit = true;
                            if signal == QuitSignal::Interrupt {
                                exit_code = 130;
                            }
                            mode.shutdown_requested = true;
                            break;
                        }
                    }
                    terminal.pump(0)
                }
                None => terminal.pump(wait_ms),
            };
            if let Some(request) = widget_request {
                mode.handle_ui_request(*request);
            }
            match pumped {
                Ok(()) => {}
                // The terminal closed without a SIGHUP reaching this process (the PTY master went
                // away): shut down like the hangup signal instead of polling a dead stdin forever.
                Err(error) if error.is_hangup() => {
                    crate::utils::shell::kill_tracked_detached_children();
                    mode.shutdown_requested = true;
                    break;
                }
                Err(error) => return Err(error.to_string()),
            }
            tokio::task::yield_now().await;
        }
        Ok(0)
    }.await;
    if let Some(signal) = quit_signal {
        let signalled = Quit::new(signal);
        signalled.end_tracked_children().await;
        *quit = Some(signalled);
    }
    // senpi `shutdown` (senpi deb548609): the process exits right after this cleanup, so the exit ends
    // every file watch at once instead of closing each one first. Set before `mode` is dropped, whose
    // theme watcher is one of those watches.
    maho_core::fs_watch_exit::leave_watches_to_process_exit();
    // senpi `shutdown`: `sessionControlHost.disposeActive()` before the runtime is disposed, so the
    // endpoint's header-only rule and unregistration run while the session is still live.
    // Clear the terminal resume command only on an explicit user exit, where the turn ended and the user chose to
    // stop. A signal exit (hangup/SIGTERM) keeps it, because the record is what a restart resumes; an error exit
    // keeps it too, so a crashed or failed session can still be reopened rather than losing its resume target.
    clear_resume_record_on_exit(signal_exit || result.is_err(), &mut resume_reporter);
    let disposal = mode.dispose_session_control();
    match quit.as_ref() {
        Some(quit) => quit.step("releasing the session endpoint", disposal).await,
        None => disposal.await,
    }
    // A copy made just before the exit still has to reach the terminal.
    mode.flush_terminal_writes(&mut terminal);
    // senpi `shutdown`: drain in-flight Kitty key release events before stopping, so escape
    // sequences cannot leak to the parent shell over slow SSH (signal and interactive quit alike).
    terminal.drain_input(1000, 50);
    // senpi `stop()`: clear the progress indicator.
    if progress_active {
        terminal.set_progress(false);
    }
    // senpi `stop()`: clear the program status before handing the terminal back.
    screen.borrow_mut().set_program_status(
        None,
        Some(&maho_core::config::app_command()),
        &mut terminal,
    );
    // senpi `stopInteractiveTui`: the "transcript" exit output switches fullscreen to the regular
    // renderer (without starting it) and renders once, so the transcript lands in scrollback.
    if fullscreen && (mode.fatal_runtime_error || mode.fullscreen_exit_output() == maho_interactive::components::settings_selector::FullscreenExitOutput::Transcript) {
        while screen.borrow().base().has_overlay() { screen.borrow_mut().base_mut().hide_overlay(); }
        let show_hardware_cursor = screen.borrow().base().get_show_hardware_cursor();
        let clear_on_shrink = screen.borrow().base().get_clear_on_shrink();
        mode.pause_question_mouse_capture(&mut screen.borrow_mut(), &mut terminal);
        screen.borrow_mut().base_mut().begin_stop(&mut terminal);
        screen.borrow_mut().before_terminal_stop(&mut terminal, mouse_enabled);
        screen.borrow_mut().base_mut().finish_stop_output(&mut terminal, true);
        screen.borrow_mut().after_terminal_stop(&mut terminal, true);
        screen.borrow_mut().base_mut().reset_for_stop();
        screen.replace(mount_screen(&session, &mode.extension_ui, TuiMode::Regular, mode.active_theme().clone(), show_hardware_cursor, &right_click_paste, &document_lines, &dock_lines, &rendered).screen);
        mode.set_mounted_renderer(screen.clone());
        screen.borrow_mut().base_mut().set_clear_on_shrink(clear_on_shrink);
        fullscreen = false;
        rendered.borrow_mut().0 = mode.render_frame(usize::from(terminal.columns()));
        screen.borrow_mut().do_render(&mut terminal);
    }
    // senpi `stopInteractiveTui`: release mouse leases, then `ui.stop({ preserveScreen: fullscreen })`.
    mode.pause_question_mouse_capture(&mut screen.borrow_mut(), &mut terminal);
    let (stopped, last_write_ok) = stop_terminal_for_exit(
        &mut screen.borrow_mut(),
        &mut terminal,
        mouse_enabled,
        fullscreen,
        u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX),
    );
    // Everything below is for the terminal, which stdout and stderr have to reach again.
    maho_interactive::interactive_stderr_guard::restore_interactive_stderr();
    if startup_benchmark {
        // senpi: `interactiveMode.stop(); stopThemeWatcher(); printTimings(); process.exit(0)`.
        maho_core::timings::print_timings();
        result.and(stopped)?;
        std::process::exit(0);
    }
    // senpi `handleFatalRuntimeError`: `stop("transcript")` then `process.exit(1)`.
    if mode.fatal_runtime_error {
        result.and(stopped)?;
        std::process::exit(1);
    }
    // senpi `shutdown`: after the terminal stops, tell the user how to reopen this session.
    // A terminal nobody reads gets no further line (senpi#9545).
    let resume_command = if last_write_ok {
        session.with_session_manager(|manager| {
            maho_interactive::interactive_mode::format_resume_command(
                manager,
                std::io::IsTerminal::is_terminal(&std::io::stdout()),
            )
        })
    } else {
        None
    };
    // Through the terminal's non-blocking writer: a terminal that stopped reading before its buffer
    // filled still reports the last write as taken, and a blocking write here would hold the exit.
    if let Some(command) = resume_command {
        terminal.write(&format!(
            "\x1b[2mTo resume this session:\x1b[22m {command}\n"
        ));
        terminal.wait_for_last_write(LAST_WRITE_WAIT_MS);
    }
    // senpi `shutdown` keeps stderr hidden while the runtime is disposed. Here the caller does that,
    // and its guard gives stderr back before anything is reported.
    maho_interactive::interactive_stderr_guard::take_over_interactive_stderr();
    result.and(stopped)?;
    // The caller exits with this code after its `session_shutdown` and dispose. SIGINT keeps the
    // shell convention 130; every other exit here is 0.
    Ok(exit_code)
}

/// How long a coalesced frame waits for a backpressured terminal to drain before checking again.
const WRITE_BACKPRESSURE_POLL_MS: u64 = 10;
/// How long an exit waits for the terminal to take the last output (senpi's `LAST_WRITE_WAIT_MS`).
const LAST_WRITE_WAIT_MS: u64 = 1_000;

/// senpi `TuiBase.stop({ preserveScreen: fullscreen })`, then `waitForLastWrite`: paint the frame
/// write backpressure held back (senpi#9405), disable color-scheme notifications, hand terminal
/// modes back, park the cursor below the last frame and show it.
///
/// A process exit drops what the terminal has not taken yet, those sequences included
/// (senpi#9545), so the wait is part of the stop: every way out of [`run`] comes after it. A
/// terminal nobody reads holds the exit up for [`LAST_WRITE_WAIT_MS`] at most.
///
/// Returns what `Terminal::stop` returned and whether the terminal took the last write.
fn stop_terminal_for_exit(
    screen: &mut maho_interactive::tui_renderer::InteractiveTui,
    terminal: &mut dyn Terminal,
    mouse_enabled: bool,
    fullscreen: bool,
    now_ms: u64,
) -> (Result<(), String>, bool) {
    if !fullscreen && screen.base_mut().take_deferred_render_for_stop(now_ms) {
        screen.do_render(terminal);
    }
    screen.base_mut().begin_stop(terminal);
    screen.before_terminal_stop(terminal, mouse_enabled);
    screen.base_mut().finish_stop_output(terminal, fullscreen);
    let stopped = terminal.stop().map_err(|error| error.to_string());
    screen.after_terminal_stop(terminal, fullscreen);
    screen.base_mut().reset_for_stop();
    let last_write_ok = terminal.wait_for_last_write(LAST_WRITE_WAIT_MS);
    (stopped, last_write_ok)
}

/// A startup check result delivered to the render loop (senpi's `.then` callbacks in `run()`).
enum StartupNotice {
    /// A newer release the user installs with `mhc update`; `failure` is why auto-update did not.
    NewVersion {
        release: crate::native_update::release::Release,
        failure: Option<String>,
    },
    /// Auto-update installed a release; new sessions use it.
    Updated {
        installed: crate::native_update::install::Installed,
        tag: String,
    },
    Warning(String),
}

/// How often a running session looks for a newer release. Sessions share the release cache, whose
/// lifetime bounds the actual requests.
const RELEASE_CHECK_PERIOD: std::time::Duration = std::time::Duration::from_secs(60);

/// Looks for a newer release at startup and then for as long as the session runs, and handles each
/// one once. `lookup` takes whether to bypass the cached answer, which only the first check does;
/// `handle` returns `None` while another updater is running, leaving the release for the next check.
async fn watch_releases<L, F, H, Fut>(
    sender: tokio::sync::mpsc::UnboundedSender<StartupNotice>,
    lookup: L,
    handle: H,
) where
    L: Fn(bool) -> F,
    F: std::future::Future<Output = Option<crate::native_update::release::Release>>,
    H: Fn(crate::native_update::release::Release) -> Fut,
    Fut: std::future::Future<Output = Option<StartupNotice>>,
{
    let mut handled = None;
    let mut recheck = true;
    loop {
        if let Some(release) = lookup(recheck).await
            && handled.as_ref() != Some(&release.tag)
        {
            let tag = release.tag.clone();
            // While another session installs it, leave the release for the next check.
            if let Some(notice) = handle(release).await {
                handled = Some(tag);
                let _ = sender.send(notice);
            }
        }
        recheck = false;
        tokio::select! {
            () = sender.closed() => return,
            () = tokio::time::sleep(RELEASE_CHECK_PERIOD) => {}
        }
    }
}

/// The notice for a newer `release`: installed in the background when `auto_update` (the `autoUpdate`
/// setting, default on) allows it and this install can update itself, else the manual-update notice.
/// `None` while another updater is running.
async fn startup_update(
    release: crate::native_update::release::Release,
    auto_update: bool,
) -> Option<StartupNotice> {
    startup_update_with(release, auto_update, |release| async move {
        crate::native_update::auto_update(&release).await
    })
    .await
}

/// [`startup_update`] with the installer passed in: `autoUpdate: false` never calls it.
async fn startup_update_with<F, Fut>(
    release: crate::native_update::release::Release,
    auto_update: bool,
    install: F,
) -> Option<StartupNotice>
where
    F: FnOnce(crate::native_update::release::Release) -> Fut,
    Fut: std::future::Future<Output = Result<crate::native_update::AutoUpdate, String>>,
{
    if !auto_update {
        return Some(StartupNotice::NewVersion {
            release,
            failure: None,
        });
    }
    let installed = install(release.clone()).await;
    update_notice(release, installed)
}

/// The notice an attempted background install leaves: the installed release, or the manual-update
/// notice carrying why the install did not happen (`None` when this install cannot update itself).
/// `None` while another updater is running.
fn update_notice(
    release: crate::native_update::release::Release,
    installed: Result<crate::native_update::AutoUpdate, String>,
) -> Option<StartupNotice> {
    use crate::native_update::AutoUpdate;
    match installed {
        Ok(AutoUpdate::Installed(installed)) => Some(StartupNotice::Updated {
            installed,
            tag: release.tag,
        }),
        Ok(AutoUpdate::Busy) => None,
        Ok(AutoUpdate::Unsupported) => Some(StartupNotice::NewVersion {
            release,
            failure: None,
        }),
        Err(error) => Some(StartupNotice::NewVersion {
            release,
            failure: Some(error),
        }),
    }
}

fn release_url(tag: &str) -> String {
    format!("https://github.com/jc01rho-dev/mhc/releases/tag/{tag}")
}

/// The renderer the interactive loop draws into, with its mounted root and, in fullscreen, the
/// transcript scroll view.
struct MountedScreen {
    screen: maho_interactive::tui_renderer::InteractiveTui,
    component: Rc<RefCell<dyn Component>>,
    transcript: Option<Rc<RefCell<maho_tui::components::scroll_view::ScrollView>>>,
}

/// senpi `settingsManager.getFullscreenScrollbar()`.
fn fullscreen_scrollbar(
    session: &maho_core::agent_session::AgentSession,
) -> maho_tui::components::scroll_view::ScrollViewScrollbar {
    use maho_tui::components::scroll_view::ScrollViewScrollbar;
    match session
        .with_settings_manager(|settings| settings.get_string("fullscreenScrollbar"))
        .as_deref()
    {
        Some("always") => ScrollViewScrollbar::Always,
        Some("hidden") => ScrollViewScrollbar::Hidden,
        _ => ScrollViewScrollbar::Auto,
    }
}

/// Opens a clicked link and says so when that fails, with the address to open by hand.
fn link_opener<E: std::fmt::Display>(
    ui: Arc<maho_interactive::interactive_extension_ui::InteractiveExtensionUi>,
    open: impl Fn(&str) -> Result<(), E> + 'static,
) -> Rc<dyn Fn(&str)> {
    Rc::new(move |url| {
        if let Err(error) = open(url) {
            maho_ext_api::ExtensionUi::notify(
                ui.as_ref(),
                &format!("Could not open the link: {error}. {url}"),
                maho_ext_api::NotificationType::Warning,
            );
        }
    })
}

/// senpi `createInteractiveTui` + `mountInteractiveTui` for this entry: build the renderer for
/// `tui_mode` and mount the line buffers the loop fills each frame.
#[allow(clippy::too_many_arguments)]
fn mount_screen(
    session: &maho_core::agent_session::AgentSession,
    ui: &Arc<maho_interactive::interactive_extension_ui::InteractiveExtensionUi>,
    tui_mode: maho_interactive::tui_renderer::TuiMode,
    theme: maho_interactive::theme::Theme,
    show_hardware_cursor: bool,
    right_click_paste: &Rc<Cell<bool>>,
    document_lines: &Rc<RefCell<Vec<String>>>,
    dock_lines: &Rc<RefCell<Vec<String>>>,
    rendered: &Rc<RefCell<RenderedMode>>,
) -> MountedScreen {
    use maho_interactive::tui_renderer::{InteractiveTuiOptions, TuiMode, create_interactive_tui};
    let mut screen = create_interactive_tui(
        InteractiveTuiOptions {
            tui_mode,
            show_hardware_cursor,
            bottom_shortcut: String::new(),
        },
        theme,
    );
    // senpi interactive-mode.ts `logDirectory: getAgentDir()`.
    screen
        .base_mut()
        .set_log_directory(PathBuf::from(maho_core::config::get_agent_dir()));
    // senpi tui-renderer.ts: fullscreen opens OSC 8 links in the browser, copies selections
    // through the platform clipboard (flashing the real outcome) and honors fullscreenCopyOnSelect.
    if let maho_interactive::tui_renderer::InteractiveTui::Fullscreen(alt) = &mut screen {
        alt.set_open_url(Some(link_opener(
            ui.clone(),
            crate::utils::open_browser::open_browser,
        )));
        let paste = right_click_paste.clone();
        alt.set_on_right_click_paste(Some(Rc::new(move || paste.set(true))));
        let ui_requests = ui.sender.clone();
        alt.set_copy_selection_with_error(Some(Rc::new(move |text: String| {
            let (sender, receiver) = std::sync::mpsc::channel();
            let ui_requests = ui_requests.clone();
            std::thread::spawn(move || {
                let copied = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())
                    .and_then(|runtime| runtime.block_on(crate::utils::clipboard::copy_text(&text)))
                    .and_then(|copy| {
                        maho_interactive::interactive_extension_ui::hand_copy_to_terminal(
                            &copy,
                            &ui_requests,
                        )
                    });
                // The flash says "Copied!" for `Ok` only; a notice replaces that claim.
                let _ = sender.send(match copied {
                    Ok(None) => Ok(()),
                    Ok(Some(message)) | Err(message) => Err(message),
                });
            });
            receiver
        })));
        alt.set_copy_on_select(
            session
                .with_settings_manager(|settings| settings.get_bool("fullscreenCopyOnSelect"))
                .unwrap_or(true),
        );
    }
    // senpi mounts the fullscreen render root as the chat viewport (interactive-mode.ts
    // `mountInteractiveTui` -> `setLayoutRoot(this.fullscreenLayoutRoot)`), whose transcript scroll
    // view follows the end (chat-viewport.ts `follow: "end"`). Mounting the flat `mode.render()`
    // line list instead discards that scroll view, so the alternate screen lays the document out
    // top-anchored and the input dock falls below the fold once the document exceeds the terminal
    // height. The two `LinesBuffer`s reproduce the split: the loop fills the document and dock
    // buffers separately, the transcript follows the end, and the dock stays pinned.
    let (component, transcript): (Rc<RefCell<dyn Component>>, _) =
        if tui_mode == TuiMode::Fullscreen {
            let empty = || {
                Rc::new(RefCell::new(
                    maho_tui::components::text::Text::with_padding("", 0, 0),
                )) as Rc<RefCell<dyn Component>>
            };
            let viewport = maho_interactive::chat_viewport::create_chat_viewport(
                maho_interactive::chat_viewport::ChatViewportOptions {
                    document: Rc::new(RefCell::new(LinesBuffer(document_lines.clone()))),
                    editor: Rc::new(RefCell::new(LinesBuffer(dock_lines.clone()))),
                    pending_messages: empty(),
                    status: empty(),
                    footer: empty(),
                    hook_status: None,
                    widgets_above: None,
                    widgets_below: None,
                    scrollbar: Some(fullscreen_scrollbar(session)),
                    scrollbar_track_style: None,
                    scrollbar_thumb_style: None,
                },
            );
            (
                viewport.root as Rc<RefCell<dyn Component>>,
                Some(viewport.transcript),
            )
        } else {
            (rendered.clone() as Rc<RefCell<dyn Component>>, None)
        };
    screen.set_render_root(component.clone());
    screen.base_mut().set_focus(Some(component.clone()));
    MountedScreen {
        screen,
        component,
        transcript,
    }
}

/// senpi `TuiBase.handleTerminalInput` for the mounted interactive renderer: terminal protocol
/// replies are consumed, the renderer's input listeners (mouse, focus reports and, in fullscreen,
/// the `tui.altScreen.*` viewport keys) and then the extension terminal-input listeners run before
/// focus delivery whichever component is focused, Shift+Ctrl+D writes the debug log
/// (`ui.onDebug = handleDebugCommand`), overlay focus is restored, and input for a focused overlay
/// is delivered through the renderer. Returns the (listener-filtered) input for the interactive
/// mode when the mounted root holds focus. The screen is borrowed per step: the mode renders for the
/// debug log, and rendering reaches the shared screen.
fn route_terminal_input(
    screen: &RefCell<maho_interactive::tui_renderer::InteractiveTui>,
    terminal: &mut dyn Terminal,
    mode: &mut maho_interactive::interactive_mode::InteractiveMode,
    root: &Rc<RefCell<dyn Component>>,
    chunk: &str,
    now_ms: u64,
) -> Option<String> {
    let root_focused = |screen: &maho_interactive::tui_renderer::InteractiveTui| {
        screen
            .base()
            .get_focused_component()
            .is_some_and(|focused| Rc::ptr_eq(&focused, root))
    };
    let data = {
        let mut screen = screen.borrow_mut();
        let data = screen.base_mut().consume_terminal_protocol_input(chunk)?;
        if screen.handle_mouse_input(&data, i64::try_from(now_ms).unwrap_or(i64::MAX), terminal) {
            return None;
        }
        // The mounted root is a line buffer, so the mode answers for the editor or dialog behind it.
        if root_focused(&screen)
            && let maho_interactive::tui_renderer::InteractiveTui::Fullscreen(alt) = &mut *screen
            && alt.handle_viewport_input_for(
                &data,
                maho_tui::keys::is_key_release(&data),
                mode.captures_viewport_input(),
            )
        {
            return None;
        }
        data
    };
    let data = mode.filter_terminal_input(&data)?;
    if data.is_empty() {
        return None;
    }
    if maho_tui::keys::matches_key(&data, "shift+ctrl+d") {
        mode.handle_debug_command();
        return None;
    }
    let mut screen = screen.borrow_mut();
    screen.base_mut().apply_input_focus_rules();
    if root_focused(&screen) {
        // senpi `handleTerminalInput`: key release events reach the focused component only when it
        // opts in with `wantsKeyRelease`.
        if maho_tui::keys::is_key_release(&data) && !root.borrow().wants_key_release() {
            return None;
        }
        return Some(data);
    }
    screen
        .base_mut()
        .handle_terminal_input(&data, maho_tui::keys::is_key_release(&data));
    None
}

/// senpi `terminal-foreground.ts` `ownsForegroundTerminal`: only a confirmed background job
/// should stop again; otherwise every `fg` could re-suspend the TUI.
#[cfg(unix)]
fn same_process_group(group: &str, foreground: &str) -> Option<bool> {
    let valid = |value: &str| {
        !value.is_empty()
            && value.bytes().all(|byte| byte.is_ascii_digit())
            && !value.starts_with('0')
    };
    (valid(group) && valid(foreground)).then(|| group == foreground)
}

#[cfg(unix)]
fn owns_foreground_terminal() -> bool {
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string("/proc/self/stat")
            && let Some(end) = stat.rfind(") ")
        {
            // Fields 5 (pgrp) and 8 (tpgid); comm can itself contain spaces and parentheses.
            let rest = &stat[end + 2..];
            let fields: Vec<&str> = rest.split_whitespace().collect();
            if let (Some(group), Some(foreground)) = (fields.get(2), fields.get(5))
                && let Some(matches) = same_process_group(group, foreground)
            {
                return matches;
            }
        }
    }
    let pid = std::process::id().to_string();
    let args: Vec<String> = vec![
        "-p".to_string(),
        pid,
        "-o".to_string(),
        "pgid=".to_string(),
        "-o".to_string(),
        "tpgid=".to_string(),
    ];
    let Ok(output) = maho_tui::tmux_cursor_query::exec_file_sync("ps", &args, 1000) else {
        return true;
    };
    let groups: Vec<&str> = output.split_whitespace().collect();
    if groups.len() != 2 {
        return true;
    }
    same_process_group(groups[0], groups[1]).unwrap_or(true)
}

/// senpi `handleCtrlZ`: stop the whole process group with `SIGTSTP`. The kernel stops this process
/// before `kill` returns, so returning here means `SIGCONT` (`fg`) resumed it.
#[cfg(unix)]
fn suspend_process() -> Result<(), String> {
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(0),
        nix::sys::signal::Signal::SIGTSTP,
    )
    .map_err(|error| error.to_string())
}

#[cfg(not(unix))]
fn suspend_process() -> Result<(), String> {
    Ok(())
}

/// senpi `createStartupTui`'s theme half, owned by this interactive entry: register the
/// package/CLI-resolved theme resources before the first frame, then resolve the configured name.
/// The package manager is async and its `ResolvedPaths::themes` had no production consumer, so the
/// resources are loaded here (via task-2's `startup_ui::load_theme_resources` /
/// `resolve_startup_theme_with_registered`) instead of being dropped. Diagnostics are reported, not
/// swallowed, and the custom themes directory keeps the native `<agent_dir>/themes` contract.
async fn resolve_interactive_startup_theme(
    session: &maho_core::agent_session::AgentSession,
    parsed: &super::args::Args,
    setting: Option<&str>,
) -> Result<
    (
        maho_interactive::theme::Theme,
        Vec<maho_interactive::theme::Theme>,
    ),
    String,
> {
    let cwd = session.cwd();
    let agent_dir = session.agent_dir();
    let mut diagnostics: Vec<String> = Vec::new();
    // senpi `loadStartupThemes(settingsManager)`: package-resolved theme resources first, unless
    // `--no-themes` limits discovery to the explicit CLI theme paths (resource-loader.ts:758-760).
    let mut theme_paths: Vec<PathBuf> = Vec::new();
    if !parsed.no_themes {
        let settings = startup_theme_settings_manager(session);
        match maho_core::resource_loader::resolve_package_paths_memoized(
            &cwd,
            &agent_dir,
            &settings,
            &[],
            false,
        )
        .await
        {
            Ok((paths, _)) => theme_paths.extend(
                paths
                    .themes
                    .into_iter()
                    .filter(|resource| resource.enabled)
                    .map(|resource| PathBuf::from(resource.path)),
            ),
            Err(error) => diagnostics.push(format!("package themes: {error}")),
        }
    }
    // senpi `resolveCliPaths`: the `--theme` paths resolved against the launch cwd.
    let runtime_config = super::host_runtime::CliRuntimeConfiguration::from_parsed(
        parsed,
        &cwd,
        &agent_dir,
        maho_core::project_trust::AppMode::Interactive,
    );
    let cli_theme_paths = runtime_config.resolved_theme_paths();
    theme_paths.extend(cli_theme_paths.iter().map(PathBuf::from));
    let (registered, mut theme_diagnostics) = super::startup_ui::load_theme_resources(
        theme_paths,
        maho_interactive::theme::detect_color_mode(),
    );
    // senpi resource-loader.ts:765-770: a missing additional (`--theme`) path is an error unless
    // the load already reported that path.
    for path in cli_theme_paths {
        if !std::path::Path::new(&path).exists()
            && !theme_diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path.as_deref() == Some(path.as_str()))
        {
            theme_diagnostics.push(maho_core::diagnostics::ResourceDiagnostic {
                category: None,
                diagnostic_type: maho_core::diagnostics::ResourceDiagnosticType::Error,
                kind: None,
                hint: None,
                message: "Theme path does not exist".into(),
                path: Some(path),
                collision: None,
            });
        }
    }
    // senpi shows these in the loaded-resources "Theme conflicts" notice (interactive-mode.ts:2580).
    session.set_theme_diagnostics(theme_diagnostics);
    let custom_directory = PathBuf::from(crate::config::get_custom_themes_dir());
    let resolution = super::startup_ui::resolve_startup_theme_with_registered(
        setting,
        std::env::var("COLORFGBG").ok().as_deref(),
        &custom_directory,
        registered.clone(),
    )?;
    // senpi `applyFromSettings` reports a configured theme that fails to load in the TUI
    // (`poll_terminal_theme`), so only the resource diagnostics go to stderr here.
    diagnostics.extend(
        resolution
            .diagnostics
            .into_iter()
            .filter(|diagnostic| resolution.load_error.as_ref() != Some(diagnostic)),
    );
    for diagnostic in &diagnostics {
        maho_core::output_guard::maho_write_stderr(&format!("theme: {diagnostic}\n"));
    }
    Ok((resolution.theme, registered))
}

/// senpi `loadStartupThemes` (startup-ui.ts:65-75):
/// `SettingsManager.inMemory(settingsManager.getGlobalSettings(), { projectTrusted: false })`.
/// The package-resolved theme paths come from the session's **live** global settings (honouring
/// unsaved in-memory overrides), with project settings excluded.
fn startup_theme_settings_manager(
    session: &maho_core::agent_session::AgentSession,
) -> maho_core::settings_manager::SettingsManager {
    maho_core::settings_manager::SettingsManager::in_memory(
        session.with_settings_manager(|settings| settings.get_global().clone()),
        false,
    )
}
/// The cwd the active session's manager was opened for, so a pin resolver must not read another project's
/// settings through a replaced session. (Named unlike the local `session_cwd` above so the closure can call it.)
fn active_session_cwd(session: &maho_core::agent_session::AgentSession) -> Option<String> {
    Some(session.with_session_manager(|manager| manager.cwd().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn same_process_group_rejects_unparsed_ids_and_matches_only_equal_groups() {
        assert_eq!(same_process_group("123", "123"), Some(true));
        assert_eq!(same_process_group("123", "456"), Some(false));
        assert_eq!(same_process_group("", "123"), None);
        assert_eq!(same_process_group("123", ""), None);
        assert_eq!(same_process_group("0123", "0123"), None);
        assert_eq!(same_process_group("-1", "123"), None);
        assert_eq!(same_process_group("12a", "123"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discard_interrupts_discards_a_sigint_delivered_while_the_terminal_was_handed_over() {
        let mut signals = QuitSignals::listen().expect("quit signals");
        let mut probe = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .expect("probe stream");
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(std::process::id()).expect("pid fits i32")),
            nix::sys::signal::Signal::SIGINT,
        )
        .expect("raise SIGINT");
        tokio::time::timeout(std::time::Duration::from_secs(5), probe.recv())
            .await
            .expect("signal delivered")
            .expect("signal stream open");
        signals.discard_interrupts().await;
        assert!(
            poll_now(signals.recv()).is_none(),
            "the handed-over program's Ctrl+C must not end the session"
        );
    }

    async fn bounded<T>(work: impl Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(10), work)
            .await
            .expect("the wait ended without input")
    }

    #[tokio::test]
    async fn a_quit_signal_and_finished_work_end_the_wait_without_input() {
        use std::future::pending;
        let parked = Arc::new(ParkedWake::default());
        let (_sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let quit = std::future::ready(QuitSignal::Terminate);
        assert!(matches!(
            bounded(next_wake(&parked, &mut requests, quit, pending())).await,
            Wake::Quit(QuitSignal::Terminate)
        ));

        // The task runs only while the loop waits.
        let waker = std::task::Waker::from(parked.clone());
        tokio::spawn(async move { waker.wake() });
        assert!(matches!(
            bounded(next_wake(&parked, &mut requests, pending(), pending())).await,
            Wake::Ready
        ));
    }

    /// The handle of a thread stands in for the console: it is signalled once the thread ends.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_console_wait_leaves_the_runtime_free_and_ends_with_input() {
        use std::os::windows::io::OwnedHandle;
        const IDLE_MS: u64 = 3_600_000;
        let (key, pressed) = std::sync::mpsc::channel::<()>();
        let console = std::thread::spawn(move || {
            // Ends when `key` is dropped.
            let _ = pressed.recv();
        });
        let input = InputWait::on(OwnedHandle::from(console)).expect("watch");

        let parked = Arc::new(ParkedWake::default());
        let (_sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let waker = std::task::Waker::from(parked.clone());
        tokio::spawn(async move { waker.wake() });
        let quit = std::future::pending();
        assert!(matches!(
            bounded(next_wake(&parked, &mut requests, quit, input.wait(IDLE_MS))).await,
            Wake::Ready
        ));

        // The task runs only while the wait below is pending.
        tokio::spawn(async move { drop(key) });
        bounded(input.wait(IDLE_MS)).await;
        assert!(input.watch.has_input());
    }

    #[test]
    fn a_link_that_cannot_be_opened_is_shown_as_a_warning() {
        use maho_interactive::interactive_extension_ui::{InteractiveExtensionUi, UiRequest};
        let (ui, mut requests) = InteractiveExtensionUi::channel(maho_ext_api::Theme::default());
        link_opener(ui.clone(), |_| Ok::<(), String>(()))("https://example.com/a");
        assert!(requests.try_recv().is_err());
        link_opener(ui, |_| Err("xdg-open was not found"))("https://example.com/a");
        let Ok(UiRequest::Notify(text, maho_ext_api::NotificationType::Warning)) =
            requests.try_recv()
        else {
            panic!("a warning");
        };
        assert!(text.contains("xdg-open was not found"), "{text}");
        assert!(text.contains("https://example.com/a"), "{text}");
    }

    #[test]
    fn release_url_points_at_our_repository() {
        assert_eq!(
            release_url("v2026.12.17-omomeow2"),
            "https://github.com/jc01rho-dev/mhc/releases/tag/v2026.12.17-omomeow2"
        );
    }

    #[test]
    fn active_session_cwd_names_the_folder_the_session_was_built_for() {
        let dir = tempfile::tempdir().expect("project");
        let session = theme_session(maho_core::settings_manager::Settings::default(), dir.path());
        // The pin resolver gates on this equality, so another folder must never compare equal.
        assert_eq!(
            active_session_cwd(&session),
            Some(dir.path().to_string_lossy().into_owned())
        );
        assert_ne!(
            active_session_cwd(&session),
            Some("another/project".to_owned())
        );
    }

    /// A real `AgentSession` whose settings manager holds `global` **in memory**
    /// (`SettingsManager::in_memory`), with `agent_dir` on an isolated temp dir. Building the real
    /// session is what makes the regression exercise the production seam instead of a wrapper.
    fn theme_session(
        global: maho_core::settings_manager::Settings,
        agent_dir: &std::path::Path,
    ) -> maho_core::agent_session::AgentSession {
        use maho_core::agent_session::{AgentSession, AgentSessionConfig};
        use std::sync::Arc;
        let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
            maho_core::model_runtime::CreateModelRuntimeOptions {
                providers: Some(Vec::new()),
                ..Default::default()
            },
        )
        .expect("model runtime");
        let stream_fn: maho_agent::types::StreamFn =
            Arc::new(|_, _, _| maho_ai::types::AssistantMessageEventStream::assistant());
        let cwd = agent_dir.to_string_lossy().into_owned();
        AgentSession::new(AgentSessionConfig {
            agent: maho_agent::Agent::new(maho_agent::AgentOptions {
                stream_fn: Some(stream_fn),
                ..Default::default()
            }),
            session_manager: maho_core::session_manager::SessionManager::in_memory(
                &cwd, None, None,
            ),
            settings_manager: maho_core::settings_manager::SettingsManager::in_memory(
                global, false,
            ),
            cwd: cwd.clone(),
            agent_dir: Some(cwd),
            fallback_now: None,
            retry_random: None,
            scoped_models: Vec::new(),
            favorite_models: Vec::new(),
            flag_values: Default::default(),
            custom_tools: Vec::new(),
            model_runtime: Some(runtime),
            model_registry: None,
            uses_default_stream_function: Some(false),
            initial_active_tool_names: None,
            default_tool_names: None,
            eval_only_tool_names: None,
            allowed_tool_names: None,
            excluded_tool_names: None,
            base_tools_override: None,
            session_start_event: None,
            auto_title_sessions: Some(false),
        })
        .expect("session")
    }

    #[test]
    fn startup_theme_settings_seam_reads_live_global_and_excludes_project() {
        let root = tempfile::tempdir().expect("temp root");
        let agent_dir = root.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        // The disk carries a DIFFERENT global with no theme sources; the seam must not read it.
        std::fs::write(agent_dir.join("settings.json"), r#"{"theme":"disk-theme"}"#)
            .expect("disk settings");

        let mut unsaved = maho_core::settings_manager::Settings::new();
        unsaved.insert("theme".to_owned(), serde_json::json!("unsaved-theme"));
        unsaved.insert(
            "themes".to_owned(),
            serde_json::json!([root.path().join("global-themes").to_string_lossy()]),
        );
        let session = theme_session(unsaved.clone(), &agent_dir);

        // The production seam behind `resolve_interactive_startup_theme`: the session's live global
        // settings, with project scope excluded.
        let manager = startup_theme_settings_manager(&session);
        assert_eq!(
            manager.get_global(),
            &unsaved,
            "the seam resolves from the session's live global settings"
        );
        assert!(
            manager.get_global().get("themes").is_some(),
            "the unsaved global theme source is preserved"
        );
        assert!(
            manager.get_project().is_empty(),
            "project theme sources are excluded"
        );
        assert!(
            !manager.is_project_trusted(),
            "project scope is not trusted for startup themes"
        );

        // A disk reload drops the unsaved global, so this fails if the seam reverts to
        // `SettingsManager::create` (it would carry the disk global, which has no theme sources).
        let disk = maho_core::settings_manager::SettingsManager::create(
            &session.cwd(),
            &agent_dir.to_string_lossy(),
            &root.path().to_string_lossy(),
            false,
        );
        assert!(
            disk.get_global().get("themes").is_none(),
            "a disk-create manager cannot see the unsaved global theme source"
        );
    }

    #[test]
    fn r14_pending_native_snapshot_is_not_awaited() {
        let root = tempfile::tempdir().expect("temp root");
        let session = theme_session(maho_core::settings_manager::Settings::new(), root.path());
        // The futures the frame loop passes. A free runner lock is Ready in one poll.
        let free = super::native_snapshots_if_lock_free(
            session.native_tool_renderers_snapshot::<(), serde_json::Value>(),
            session.native_tool_renderers_snapshot::<maho_ext_gpt_apply_patch::preview_format::ApplyPatchRenderState, serde_json::Value>(),
        );
        assert!(
            free.is_some(),
            "a free runner lock still returns both snapshots"
        );

        // Hold the REAL runner lock (the one the old frame loop awaited through these exact
        // futures). The helper must poll once, see Pending, and keep the installed set.
        let guard = super::poll_now(session.hold_extension_runner_lock_for_test())
            .expect("the free runner lock is acquired in one poll");
        let held = super::native_snapshots_if_lock_free(
            session.native_tool_renderers_snapshot::<(), serde_json::Value>(),
            session.native_tool_renderers_snapshot::<maho_ext_gpt_apply_patch::preview_format::ApplyPatchRenderState, serde_json::Value>(),
        );
        assert!(
            held.is_none(),
            "a held runner lock's pending snapshot poll is not awaited"
        );
        drop(guard);
        assert_eq!(super::poll_now(std::future::ready(7)), Some(7));
    }

    fn newer_release(version: &str) -> crate::native_update::release::Release {
        crate::native_update::release::Release {
            version: version.into(),
            tag: format!("v{version}"),
            asset_url: "https://invalid.example/mhc.tar.gz".into(),
            checksum_url: "https://invalid.example/SHA256SUMS".into(),
            signature_url: None,
            asset_name: "mhc.tar.gz".into(),
        }
    }

    fn test_release() -> crate::native_update::release::Release {
        newer_release("2099.1.1")
    }

    /// `autoUpdate: false` returns the manual notice without calling the installer; `true` calls it
    /// and reports what it installed.
    #[tokio::test]
    async fn auto_update_off_never_calls_the_installer_and_on_does() {
        let called = std::sync::atomic::AtomicBool::new(false);
        let notice = super::startup_update_with(test_release(), false, |_| {
            called.store(true, std::sync::atomic::Ordering::SeqCst);
            async { Ok(crate::native_update::AutoUpdate::Unsupported) }
        })
        .await;
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(matches!(
            notice,
            Some(super::StartupNotice::NewVersion { failure: None, .. })
        ));
        let notice = super::startup_update_with(test_release(), true, |release| async move {
            Ok(crate::native_update::AutoUpdate::Installed(
                crate::native_update::install::Installed {
                    version: release.version,
                    warnings: Vec::new(),
                    changed: true,
                },
            ))
        })
        .await;
        match notice {
            Some(super::StartupNotice::Updated { installed, tag }) => {
                assert_eq!(installed.version, "2099.1.1");
                assert_eq!(tag, "v2099.1.1");
            }
            _ => panic!("autoUpdate on installs through the installer"),
        }
    }

    #[test]
    fn each_install_outcome_maps_to_its_notice() {
        let installed = crate::native_update::install::Installed {
            version: "2099.1.1".into(),
            warnings: vec!["w".into()],
            changed: true,
        };
        match super::update_notice(
            test_release(),
            Ok(crate::native_update::AutoUpdate::Installed(installed)),
        ) {
            Some(super::StartupNotice::Updated {
                installed: got,
                tag,
            }) => {
                assert_eq!(got.version, "2099.1.1");
                assert_eq!(got.warnings, ["w"]);
                assert_eq!(tag, "v2099.1.1");
            }
            _ => panic!("an install is reported as installed"),
        }
        match super::update_notice(
            test_release(),
            Ok(crate::native_update::AutoUpdate::Unsupported),
        ) {
            Some(super::StartupNotice::NewVersion { failure: None, .. }) => {}
            _ => panic!("a non-self-updatable install falls back to the manual notice"),
        }
        assert!(
            super::update_notice(test_release(), Ok(crate::native_update::AutoUpdate::Busy))
                .is_none(),
            "another updater at work leaves the release for the next check"
        );
        match super::update_notice(test_release(), Err("boom".into())) {
            Some(super::StartupNotice::NewVersion {
                failure: Some(failure),
                ..
            }) => assert_eq!(failure, "boom"),
            _ => panic!("a failed install keeps its reason for the warning"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_session_hears_of_each_new_release_once() {
        let answers = std::cell::RefCell::new(std::collections::VecDeque::from([
            None,
            Some("2099.1.1"),
            Some("2099.1.1"),
            Some("2099.1.2"),
        ]));
        let rechecks = std::cell::RefCell::new(Vec::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watch = super::watch_releases(
            tx,
            |recheck| {
                rechecks.borrow_mut().push(recheck);
                let answer = answers.borrow_mut().pop_front().flatten();
                std::future::ready(answer.map(newer_release))
            },
            |release| {
                super::startup_update_with(release, false, |_| async {
                    Ok(crate::native_update::AutoUpdate::Unsupported)
                })
            },
        );
        let listen = async {
            let mut heard = Vec::new();
            while heard.len() < 2 {
                match rx.recv().await {
                    Some(super::StartupNotice::NewVersion { release, .. }) => {
                        heard.push(release.version);
                    }
                    _ => panic!("expected a new version notice"),
                }
            }
            drop(rx);
            heard
        };
        // The watch ends by itself once the session stops listening.
        let ((), heard) = tokio::join!(watch, listen);
        assert_eq!(heard, ["2099.1.1", "2099.1.2"]);
        assert_eq!(*rechecks.borrow(), [true, false, false, false]);
    }

    /// Another updater holding the install root leaves the release for the next check, which
    /// handles the same tag once the updater is done.
    #[tokio::test(start_paused = true)]
    async fn a_release_another_updater_is_installing_is_handled_by_the_next_check() {
        let attempts = std::cell::Cell::new(0);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watch = super::watch_releases(
            tx,
            |_| std::future::ready(Some(newer_release("2099.1.1"))),
            |release| {
                attempts.set(attempts.get() + 1);
                let busy = attempts.get() == 1;
                super::startup_update_with(release, true, move |release| async move {
                    if busy {
                        Ok(crate::native_update::AutoUpdate::Busy)
                    } else {
                        Ok(crate::native_update::AutoUpdate::Installed(
                            crate::native_update::install::Installed {
                                version: release.version,
                                warnings: Vec::new(),
                                changed: true,
                            },
                        ))
                    }
                })
            },
        );
        let listen = async {
            let notice = rx
                .recv()
                .await
                .expect("a notice once the release is installed");
            drop(rx);
            notice
        };
        // The watch ends by itself once the session stops listening; one that never handled the
        // release would keep sleeping on the paused clock.
        let ((), notice) = tokio::time::timeout(std::time::Duration::from_secs(3600), async {
            tokio::join!(watch, listen)
        })
        .await
        .expect("the next check handles the release");
        match notice {
            super::StartupNotice::Updated { installed, tag } => {
                assert_eq!(installed.version, "2099.1.1");
                assert_eq!(tag, "v2099.1.1");
            }
            _ => panic!("expected an installed notice"),
        }
        assert_eq!(attempts.get(), 2);
    }

    fn resume_target() -> maho_tui::program_resume_reporter::ProgramResumeTarget {
        maho_tui::program_resume_reporter::ProgramResumeTarget {
            argv: vec![
                "/usr/local/bin/maho".into(),
                "--session".into(),
                "s.jsonl".into(),
            ],
            cwd: "/work".into(),
        }
    }

    fn resume_reporter_with_record() -> maho_tui::program_resume_reporter::ProgramResumeReporter {
        const TOKEN: &str = "abcdefghijklmnopqrstuv";
        let target = resume_target();
        let mut reporter = maho_tui::program_resume_reporter::ProgramResumeReporter::new(
            TOKEN.to_string(),
            1,
            || 1_800_000_000,
            |sequence| {
                let _ = sequence;
            },
        );
        reporter.sync(Some(&target), false);
        assert!(reporter.is_reporting());
        reporter
    }

    #[test]
    fn clear_resume_record_on_exit_clears_only_on_user_exit() {
        // A signal or error exit keeps the resume record.
        let reporter = resume_reporter_with_record();
        let mut kept = Some(reporter);
        clear_resume_record_on_exit(true, &mut kept);
        assert!(kept.as_ref().expect("reporter").is_reporting());
        // A user exit clears the record.
        let reporter = resume_reporter_with_record();
        let mut released = Some(reporter);
        clear_resume_record_on_exit(false, &mut released);
        assert!(!released.as_ref().expect("reporter").is_reporting());
    }

    /// What an exit sends to the terminal, in order, with its stop and its last wait.
    #[derive(Default)]
    struct ExitTerminal {
        log: String,
        backpressured: bool,
    }

    impl Terminal for ExitTerminal {
        fn start(
            &mut self,
            _on_input: maho_tui::terminal::InputHandler,
            _on_resize: maho_tui::terminal::ResizeHandler,
        ) {
        }
        fn stop(&mut self) -> Result<(), maho_tui::terminal::TerminalError> {
            self.log.push_str("<stop>");
            Ok(())
        }
        fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
        fn write(&mut self, data: &str) {
            self.log.push_str(data);
        }
        fn columns(&self) -> u16 {
            40
        }
        fn rows(&self) -> u16 {
            10
        }
        fn kitty_protocol_active(&self) -> bool {
            false
        }
        fn move_by(&mut self, _lines: i64) {}
        fn hide_cursor(&mut self) {}
        fn show_cursor(&mut self) {
            self.log.push_str("<show cursor>");
        }
        fn clear_line(&mut self) {}
        fn clear_from_cursor(&mut self) {}
        fn clear_screen(&mut self) {}
        fn set_title(&mut self, _title: &str) {}
        fn set_progress(&mut self, _active: bool) {}
        fn is_write_backpressured(&self) -> bool {
            self.backpressured
        }
        fn wait_for_last_write(&mut self, _timeout_ms: u64) -> bool {
            self.log.push_str("<wait>");
            true
        }
    }

    fn started_screen(
        mut screen: maho_interactive::tui_renderer::InteractiveTui,
        lines: &Rc<RefCell<Vec<String>>>,
        terminal: &mut ExitTerminal,
    ) -> maho_interactive::tui_renderer::InteractiveTui {
        screen.set_render_root(Rc::new(RefCell::new(LinesBuffer(Rc::clone(lines)))));
        screen.base_mut().prepare_start();
        screen.before_terminal_start(terminal, true, false);
        screen.base_mut().after_terminal_start(terminal);
        screen.do_render(terminal);
        terminal.log.clear();
        screen
    }

    /// senpi#9545: an exit drops what the terminal has not taken yet. The wait therefore follows the
    /// very last restore sequence, and the fullscreen renderer writes its own after the stop.
    #[test]
    fn an_exit_waits_for_the_terminal_after_the_last_restore_sequence() {
        use maho_interactive::tui_renderer::InteractiveTui;
        for (screen, fullscreen) in [
            (InteractiveTui::Regular(Box::default()), false),
            (
                InteractiveTui::Fullscreen(Box::new(maho_tui::tui_alt_screen::TuiAltScreen::new())),
                true,
            ),
        ] {
            let lines = Rc::new(RefCell::new(vec!["frame".to_owned()]));
            let mut terminal = ExitTerminal::default();
            let mut screen = started_screen(screen, &lines, &mut terminal);

            let (stopped, last_write_ok) =
                stop_terminal_for_exit(&mut screen, &mut terminal, true, fullscreen, 0);

            assert_eq!(stopped, Ok(()));
            assert!(last_write_ok);
            let log = &terminal.log;
            let (output, after_stop) = log.split_once("<stop>").expect("the terminal stopped");
            assert!(output.contains("<show cursor>"), "{log:?}");
            assert_eq!(after_stop.contains("\x1b[?1049l"), fullscreen, "{log:?}");
            assert!(after_stop.ends_with("<wait>"), "{log:?}");
            assert_eq!(log.matches("<wait>").count(), 1, "{log:?}");
        }
    }

    /// senpi#9405: the writer thread can drain the terminal between the loop's last look and the
    /// stop. The frame that waited for it still goes out, ahead of the stop sequences.
    #[test]
    fn a_frame_held_back_by_backpressure_survives_a_drain_right_before_the_stop() {
        let lines = Rc::new(RefCell::new(vec!["first frame".to_owned()]));
        let mut terminal = ExitTerminal::default();
        let mut screen = started_screen(
            maho_interactive::tui_renderer::InteractiveTui::Regular(Box::default()),
            &lines,
            &mut terminal,
        );

        *lines.borrow_mut() = vec!["held frame".to_owned()];
        screen.base_mut().request_render(false, 100);
        terminal.backpressured = true;
        assert!(
            !screen
                .base_mut()
                .take_due_render_for_terminal(100, &terminal)
        );
        terminal.backpressured = false;
        let (stopped, _) = stop_terminal_for_exit(&mut screen, &mut terminal, true, false, 101);

        assert_eq!(stopped, Ok(()));
        let log = &terminal.log;
        let frame = log.find("held frame").expect("the held frame is painted");
        assert!(
            log.find("<show cursor>").is_some_and(|stop| frame < stop),
            "{log:?}"
        );
    }

    #[test]
    fn frame_wait_ms_chooses_zero_frame_or_idle_interval() {
        assert_eq!(frame_wait_ms(true, false, false, false, false, 16), 0);
        assert_eq!(frame_wait_ms(true, true, true, true, true, 16), 0);
        assert_eq!(frame_wait_ms(false, true, false, false, false, 16), 16);
        assert_eq!(frame_wait_ms(false, false, true, false, false, 16), 16);
        assert_eq!(frame_wait_ms(false, false, false, true, false, 16), 16);
        assert_eq!(frame_wait_ms(false, false, false, false, true, 16), 16);
        assert_eq!(
            frame_wait_ms(false, false, false, false, false, 16),
            IDLE_POLL_INTERVAL_MS
        );
        let long_frame = IDLE_POLL_INTERVAL_MS + 50;
        assert_eq!(
            frame_wait_ms(false, false, false, false, false, long_frame),
            long_frame
        );
    }

    #[test]
    fn editor_host_records_invalidate_and_full_redraw_requests() {
        let host = EditorHost {
            rows: std::cell::Cell::new(36),
            render: std::cell::Cell::new(false),
            full_redraws: std::cell::Cell::new(0),
            invalidate: std::cell::Cell::new(false),
            full_redraw: std::cell::Cell::new(false),
        };
        host.invalidate();
        assert!(host.invalidate.get());
        assert!(!host.render.get());
        host.request_full_redraw();
        assert!(host.render.get());
        assert!(host.full_redraw.get());
    }

    #[tokio::test]
    async fn parked_wake_records_woken_and_notifies_waiter() {
        use std::future::Future;
        use std::sync::Arc;
        use std::sync::atomic::Ordering;

        let wake = Arc::new(ParkedWake::default());
        let waker = std::task::Waker::from(Arc::clone(&wake));
        assert!(!wake.woken.load(Ordering::SeqCst));

        waker.wake_by_ref();
        assert!(wake.woken.load(Ordering::SeqCst));
        tokio::time::timeout(std::time::Duration::from_secs(5), wake.notify.notified())
            .await
            .expect("stored wake permit resolves immediately");

        wake.woken.store(false, Ordering::SeqCst);
        let mut parked = std::pin::pin!(wake.notify.notified());
        std::future::poll_fn(|cx| {
            assert!(parked.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        waker.wake();
        assert!(wake.woken.load(Ordering::SeqCst));
        tokio::time::timeout(std::time::Duration::from_secs(5), parked)
            .await
            .expect("waker notifies parked waiter");
    }

    /// A read that holds only Kitty key releases carries no key content: it must still reach the
    /// focused component, but it must not count as input, or a static screen rebuilds and
    /// repaints twice per keystroke.
    #[test]
    fn only_reads_with_key_content_count_as_input() {
        let chunks = |data: &[&str]| {
            data.iter()
                .map(|chunk| (*chunk).to_owned())
                .collect::<Vec<_>>()
        };
        assert!(!input_has_content(&[]));
        assert!(!input_has_content(&chunks(&["\x1b[97;1:3u"])));
        assert!(!input_has_content(&chunks(
            &["\x1b[1;1:3A", "\x1b[1;1:3B",]
        )));
        assert!(input_has_content(&chunks(&["a"])));
        assert!(input_has_content(&chunks(&["\x1b[97;1:1u"])));
        assert!(input_has_content(&chunks(&["\x1b[97;1:2u"])));
        assert!(input_has_content(&chunks(&[
            "\x1b[97;1:1u",
            "\x1b[97;1:3u"
        ])));
        assert!(input_has_content(&chunks(&["\x1b[200~paste\x1b[201~"])));
    }

    /// `SIGWINCH` is process-wide: every `Signal` stream in the test binary receives it. `cargo
    /// test` runs these two tests on parallel threads, so they take this lock for their whole body
    /// and each consumes its own signal before the next one starts.
    #[cfg(unix)]
    static SIGWINCH_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[cfg(unix)]
    #[tokio::test]
    async fn sigwinch_wakes_idle_input_wait() {
        use std::os::fd::AsRawFd;
        let _sigwinch = SIGWINCH_TEST_LOCK.lock().await;
        let (read_end, _write_end) =
            std::os::unix::net::UnixStream::pair().expect("unix socket pair");
        read_end.set_nonblocking(true).expect("nonblocking");
        let mut input = InputWait::on(read_end.as_raw_fd()).expect("input wait");
        let started = std::time::Instant::now();
        let sender = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            let pid = i32::try_from(std::process::id()).expect("pid fits i32");
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGWINCH,
            )
            .expect("send SIGWINCH");
        });
        tokio::time::timeout(
            std::time::Duration::from_millis(IDLE_POLL_INTERVAL_MS * 4),
            input.wait_inner(IDLE_POLL_INTERVAL_MS),
        )
        .await
        .expect("idle wait woke");
        sender.await.expect("signal task");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(150),
            "SIGWINCH should wake idle wait before the 250 ms poll timeout, got {elapsed:?}"
        );
        // The wake above consumed the broadcast. Should this wait have ended on its timeout
        // instead, the signal would still be pending for the next test, so drain it here.
        input.wait_inner(50).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sigwinch_burst_coalesces_and_idle_wait_does_not_spin() {
        use std::os::fd::AsRawFd;
        let _sigwinch = SIGWINCH_TEST_LOCK.lock().await;
        let (read_end, _write_end) =
            std::os::unix::net::UnixStream::pair().expect("unix socket pair");
        read_end.set_nonblocking(true).expect("nonblocking");
        let mut input = InputWait::on(read_end.as_raw_fd()).expect("input wait");
        // `raise` targets this thread, so every handler run lands before the first wait starts.
        // A process-directed `kill(getpid(), SIGWINCH)` is delivered to another thread of the
        // test process (the group leader) and can land after the first wake already consumed the
        // coalesced burst; that late signal would end the follow-up idle wait at once.
        for _ in 0..10 {
            nix::sys::signal::raise(nix::sys::signal::Signal::SIGWINCH).expect("raise SIGWINCH");
        }
        // First wait consumes the coalesced burst immediately.
        let first_start = std::time::Instant::now();
        tokio::time::timeout(
            std::time::Duration::from_millis(IDLE_POLL_INTERVAL_MS * 4),
            input.wait_inner(IDLE_POLL_INTERVAL_MS),
        )
        .await
        .expect("burst wait woke");
        assert!(
            first_start.elapsed() < std::time::Duration::from_millis(100),
            "coalesced SIGWINCH burst should wake immediately"
        );

        // A follow-up wait with no signal must sleep for the full interval rather than spinning.
        let idle_start = std::time::Instant::now();
        input.wait_inner(60).await;
        assert!(
            idle_start.elapsed() >= std::time::Duration::from_millis(45),
            "idle wait without SIGWINCH must not spin, elapsed {:?}",
            idle_start.elapsed()
        );
    }
    /// senpi writes the debug log on Shift+Ctrl+D. The mode renders through the screen the host
    /// shares with it, so the key must not be handled while that screen is borrowed.
    #[tokio::test]
    async fn the_debug_key_renders_through_the_shared_screen_without_a_reentrant_borrow() {
        use maho_interactive::interactive_mode::InteractiveMode;
        use maho_test_support::faux::FauxScript;
        use maho_test_support::faux_session::FauxSession;
        struct Host;
        impl EditorTuiHost for Host {
            fn request_render(&self) {}
            fn terminal_rows(&self) -> usize {
                24
            }
        }
        let handle = FauxSession::new(FauxScript {
            name: "debug-key".into(),
            prompt: String::new(),
            responses: vec![],
        })
        .run_native_handle()
        .await
        .expect("private session");
        let theme = maho_interactive::theme::Theme::builtin(
            "dark",
            maho_interactive::theme::ColorMode::Truecolor,
        )
        .expect("theme");
        let mut mode = InteractiveMode::new(
            Arc::new(handle.agent_session().clone()),
            theme.clone(),
            Rc::new(Host),
        );
        let directory = tempfile::tempdir().expect("directory");
        let log = directory.path().join("debug.log");
        mode.set_debug_log_path(Some(log.to_string_lossy().into_owned()));
        let screen = Rc::new(RefCell::new(
            maho_interactive::tui_renderer::create_interactive_tui(
                maho_interactive::tui_renderer::InteractiveTuiOptions {
                    tui_mode: maho_interactive::tui_renderer::TuiMode::Regular,
                    show_hardware_cursor: false,
                    bottom_shortcut: String::new(),
                },
                theme,
            ),
        ));
        mode.set_mounted_renderer(screen.clone());
        let root: Rc<RefCell<dyn Component>> = Rc::new(RefCell::new(
            maho_tui::components::text::Text::with_padding("root", 0, 0),
        ));
        screen.borrow_mut().base_mut().set_focus(Some(root.clone()));
        let mut terminal = ExitTerminal::default();
        let consumed = route_terminal_input(
            &screen,
            &mut terminal,
            &mut mode,
            &root,
            "\x1b[27;6;100~",
            0,
        );
        assert!(consumed.is_none(), "the debug key is consumed by the route");
        assert!(
            log.exists(),
            "the debug key renders through the shared screen and writes its log"
        );
    }
}
