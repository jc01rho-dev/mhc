//! Acquisition hooks for the anthropic-subscription provider.
pub mod acquire;

use acquire::{
    AcquireHooks, ClaudeCodeDownloadProgress, ClaudeCodePin, Fetch, REGISTRY_URL,
    acquire_claude_code_with, claude_code_progress_line, is_executable,
};
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, ExtensionUi, NotificationType,
    ProviderLoginProgress,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub const CLAUDE_CODE_PROVIDER: &str = "anthropic-subscription";
pub const CLAUDE_CODE_PIN_FILE: &str = "claude-code-pin.json";
pub const CLAUDE_CODE_STATUS_KEY: &str = "omo-claude-code";
pub const CLAUDE_CODE_EXECUTABLE_ENV: &str = "CLAUDE_CODE_EXECUTABLE";

pub fn read_claude_code_pin(runtime: &Path) -> Result<Option<ClaudeCodePin>, String> {
    match std::fs::read(runtime.join(CLAUDE_CODE_PIN_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// Reads one environment variable.
pub type GetEnv = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Writes one environment variable.
pub type SetEnv = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// The environment the component reads and writes: the process overlay by default, a test map in
/// tests so a login can assert on `CLAUDE_CODE_EXECUTABLE` without touching global state.
#[derive(Clone)]
pub struct ClaudeCodeEnvironment {
    pub get: GetEnv,
    pub set: SetEnv,
}

impl Default for ClaudeCodeEnvironment {
    fn default() -> Self {
        Self {
            get: Arc::new(maho_ext_api::process_env::var),
            set: Arc::new(maho_ext_api::process_env::set),
        }
    }
}

/// Whether `claude` already exists, defaulting to an executable on `PATH`.
pub type Which = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

#[derive(Clone, Default)]
pub struct ClaudeCodeComponentOptions {
    pub env: Option<ClaudeCodeEnvironment>,
    pub exec_path: Option<PathBuf>,
    pub which: Option<Which>,
    pub fetch: Option<Fetch>,
}

pub fn create_claude_code_component(
    options: ClaudeCodeComponentOptions,
) -> ClaudeCodeComponentWithOptions {
    ClaudeCodeComponentWithOptions { options }
}

#[derive(Default)]
pub struct ClaudeCodeComponent;

#[derive(Default)]
pub struct ClaudeCodeComponentWithOptions {
    pub options: ClaudeCodeComponentOptions,
}

impl Extension for ClaudeCodeComponent {
    fn register(&self, api: &mut ExtensionApi) {
        ClaudeCodeComponentWithOptions::default().register(api);
    }
}

type Outcome = Result<PathBuf, String>;

struct SlotInner {
    sinks: Vec<Arc<ProgressSink>>,
    latest_status: Option<String>,
}

struct DownloadSlot {
    generation: u64,
    outcome: tokio::sync::watch::Receiver<Option<Outcome>>,
    inner: Arc<Mutex<SlotInner>>,
}

struct SinkGuard {
    inner: Arc<Mutex<SlotInner>>,
    sink: Arc<ProgressSink>,
}

impl Drop for SinkGuard {
    fn drop(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(position) = guard
            .sinks
            .iter()
            .position(|sink| Arc::ptr_eq(sink, &self.sink))
        {
            guard.sinks.remove(position);
        }
    }
}

struct ClearSlotGuard {
    state: Arc<AcquireState>,
    generation: u64,
    armed: bool,
}

impl Drop for ClearSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut slot = self
            .state
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|current| current.generation == self.generation)
        {
            *slot = None;
        }
    }
}

struct AcquireState {
    pin: ClaudeCodePin,
    root: PathBuf,
    env: ClaudeCodeEnvironment,
    which: Which,
    fetch: Option<Fetch>,
    slot: Mutex<Option<DownloadSlot>>,
    generation: AtomicU64,
}

#[derive(Clone)]
enum ProgressSink {
    Ui(Arc<dyn ExtensionUi>),
    Login(ProviderLoginProgress),
}

impl ProgressSink {
    fn notify_info(&self, message: &str) {
        match self {
            Self::Ui(ui) => ui.notify(message, NotificationType::Info),
            Self::Login(progress) => progress.report(message),
        }
    }
    fn notify_error(&self, message: &str) {
        match self {
            Self::Ui(ui) => ui.notify(message, NotificationType::Error),
            Self::Login(progress) => progress.report(message),
        }
    }
    fn set_status(&self, text: Option<&str>) {
        match self {
            Self::Ui(ui) => ui.set_status(CLAUDE_CODE_STATUS_KEY, text),
            Self::Login(progress) => {
                if let Some(text) = text {
                    progress.report(text);
                }
            }
        }
    }
}

fn progress_step(progress: ClaudeCodeDownloadProgress) -> u64 {
    match progress.total_bytes {
        None => progress.received_bytes / 10_485_760,
        Some(total) if total > 0 => {
            (u128::from(progress.received_bytes) * 10 / u128::from(total)) as u64
        }
        Some(_) => 0,
    }
}

async fn await_outcome(
    receiver: &mut tokio::sync::watch::Receiver<Option<Outcome>>,
) -> Option<Outcome> {
    loop {
        let current = receiver.borrow().clone();
        if let Some(outcome) = current {
            return Some(outcome);
        }
        if receiver.changed().await.is_err() {
            return None;
        }
    }
}

impl AcquireState {
    fn installed(&self) -> bool {
        (self.env.get)(CLAUDE_CODE_EXECUTABLE_ENV).is_some_and(|value| !value.is_empty())
            || (self.which)("claude").is_some()
    }

    fn spawned_download(
        self: &Arc<Self>,
        generation: u64,
        inner: Arc<Mutex<SlotInner>>,
        sender: tokio::sync::watch::Sender<Option<Outcome>>,
    ) {
        let state = Arc::clone(self);
        tokio::spawn(async move {
            let mut clear_guard = ClearSlotGuard {
                state: Arc::clone(&state),
                generation,
                armed: true,
            };
            let shown_step = Arc::new(Mutex::new(None::<u64>));
            let progress_inner = Arc::clone(&inner);
            let status_inner = Arc::clone(&inner);
            let notify_inner = Arc::clone(&inner);
            let progress_pin = state.pin.clone();
            let hooks = AcquireHooks {
                on_download_start: Some(Arc::new(move |message| {
                    let sinks = notify_inner
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .sinks
                        .clone();
                    for sink in sinks {
                        sink.notify_info(message);
                    }
                })),
                on_progress: Some(Arc::new(move |progress| {
                    let step = progress_step(progress);
                    let mut shown = shown_step.lock().unwrap_or_else(PoisonError::into_inner);
                    if *shown == Some(step) {
                        return;
                    }
                    *shown = Some(step);
                    let line = claude_code_progress_line(&progress_pin, progress);
                    let sinks = {
                        let mut guard = progress_inner
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        guard.latest_status = Some(line.clone());
                        guard.sinks.clone()
                    };
                    for sink in sinks {
                        sink.set_status(Some(&line));
                    }
                })),
                fetch: state.fetch.clone(),
            };
            let outcome =
                acquire_claude_code_with(&state.root, &state.pin, &hooks, REGISTRY_URL).await;
            {
                let sinks = {
                    let mut guard = status_inner.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.latest_status = None;
                    guard.sinks.clone()
                };
                for sink in sinks {
                    sink.set_status(None);
                }
            }
            if let Err(error) = &outcome {
                // Freed before anyone hears of the failure, so a retry starts a new download.
                drop(clear_guard);
                let sinks = inner
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .sinks
                    .clone();
                for sink in sinks {
                    sink.notify_error(error);
                }
                maho_ext_api::diagnostic(error);
            } else if let Ok(path) = &outcome {
                (state.env.set)(CLAUDE_CODE_EXECUTABLE_ENV, &path.to_string_lossy());
                clear_guard.armed = false;
            }
            let _ = sender.send_replace(Some(outcome));
        });
    }

    fn ensure_download(self: &Arc<Self>, sink: ProgressSink) -> Option<SinkGuard> {
        if self.installed() {
            return None;
        }
        let sink = Arc::new(sink);
        let mut slot_lock = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let (inner, generation, sender) = if let Some(current) = slot_lock.as_ref() {
            (Arc::clone(&current.inner), current.generation, None)
        } else {
            let generation = self.generation.fetch_add(1, Ordering::SeqCst);
            let inner = Arc::new(Mutex::new(SlotInner {
                sinks: Vec::new(),
                latest_status: None,
            }));
            let (sender, receiver) = tokio::sync::watch::channel(None);
            *slot_lock = Some(DownloadSlot {
                generation,
                outcome: receiver,
                inner: Arc::clone(&inner),
            });
            (inner, generation, Some(sender))
        };
        let latest_status = {
            let mut guard = inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.sinks.push(Arc::clone(&sink));
            guard.latest_status.clone()
        };
        drop(slot_lock);
        if let Some(sender) = sender {
            self.spawned_download(generation, Arc::clone(&inner), sender);
        }
        if let Some(status) = latest_status {
            sink.set_status(Some(&status));
        }
        Some(SinkGuard { inner, sink })
    }

    async fn acquire_for(self: &Arc<Self>, sink: ProgressSink) {
        let guard = self.ensure_download(sink);
        if self.installed() {
            return;
        }
        let mut receiver = {
            let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            match slot.as_ref() {
                Some(current) => current.outcome.clone(),
                None => return,
            }
        };
        let _guard = guard;
        let _ = await_outcome(&mut receiver).await;
    }
}

impl Extension for ClaudeCodeComponentWithOptions {
    fn register(&self, api: &mut ExtensionApi) {
        let env = self.options.env.clone().unwrap_or_default();
        let exec_path = self.options.exec_path.clone().or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|current| current.parent().map(Path::to_path_buf))
        });
        let runtime = (env.get)("OMO_PACKAGE_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or(exec_path);
        let Some(runtime) = runtime else {
            return;
        };
        let pin = match read_claude_code_pin(&runtime) {
            Ok(Some(pin)) => pin,
            Ok(None) => return,
            Err(error) => {
                maho_ext_api::diagnostic(&format!("Claude Code pin: {error}"));
                return;
            }
        };
        let which: Which = self.options.which.clone().unwrap_or_else(|| {
            let env = env.clone();
            Arc::new(move |command: &str| {
                let path = (env.get)("PATH")?;
                std::env::split_paths(&path)
                    .map(|directory| {
                        directory.join(if command == "claude" {
                            acquire::executable_name()
                        } else {
                            command
                        })
                    })
                    .find(|candidate| is_executable(candidate))
            })
        });
        let state = Arc::new(AcquireState {
            pin,
            root: runtime.join("claude-code"),
            env,
            which,
            fetch: self.options.fetch.clone(),
            slot: Mutex::new(None),
            generation: AtomicU64::new(0),
        });
        for kind in [EventKind::Input, EventKind::BeforeAgentStart] {
            let state = Arc::clone(&state);
            api.on(
                kind,
                Arc::new(move |event, ctx| {
                    let state = Arc::clone(&state);
                    let preview = matches!(
                        event,
                        ExtensionEvent::BeforeAgentStart(payload) if payload.preview
                    );
                    let provider_matches = ctx
                        .model
                        .as_ref()
                        .is_some_and(|model| model.provider == CLAUDE_CODE_PROVIDER);
                    Box::pin(async move {
                        if preview || !provider_matches {
                            return Ok(EventResult::None);
                        }
                        state
                            .acquire_for(ProgressSink::Ui(Arc::clone(&ctx.ui)))
                            .await;
                        Ok(EventResult::None)
                    })
                }),
            );
        }
        let state_for_login = Arc::clone(&state);
        api.on(
            EventKind::ProviderLoginStart,
            Arc::new(move |event, _| {
                let state = Arc::clone(&state_for_login);
                let payload = match event {
                    ExtensionEvent::ProviderLoginStart(start)
                        if start.provider == CLAUDE_CODE_PROVIDER =>
                    {
                        Some((start.signal.clone(), start.progress.clone()))
                    }
                    _ => None,
                };
                Box::pin(async move {
                    let Some((signal, progress)) = payload else {
                        return Ok(EventResult::None);
                    };
                    let _ = maho_ext_api::provider_login_start::until_aborted(
                        async move { state.acquire_for(ProgressSink::Login(progress)).await },
                        &signal,
                    )
                    .await;
                    Ok(EventResult::None)
                })
            }),
        );
    }
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
