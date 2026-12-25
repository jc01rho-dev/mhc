use crate::{
    cli::{RunStatus, resolve_binary, run_checker},
    core::{extract_comment_check_requests, to_hook_input},
};
use futures::stream::{self, StreamExt};
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, ExtensionHandler,
    NotificationType, ToolContent, ToolResultEventResult,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::OnceCell;

/// SHA-256 of the exact bytes [`run_checker`] writes to the checker's stdin.
fn payload_digest(input: &crate::checker::HookInput) -> Option<String> {
    serde_json::to_vec(input)
        .ok()
        .map(|payload| format!("{:x}", Sha256::digest(&payload)))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Checker runs one tool result keeps in flight at once.
const CHECK_CONCURRENCY: usize = 4;

pub type CheckerRunner = Arc<
    dyn Fn(
            crate::checker::HookInput,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = crate::cli::RunResult> + Send>>
        + Send
        + Sync,
>;

pub fn create_comment_checker_tool_result_handler(runner: CheckerRunner) -> ExtensionHandler {
    // SHA-256 of every stdin payload the checker passed for this handler's session.
    let passed: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    Arc::new(move |event, ctx| {
        let runner = Arc::clone(&runner);
        let passed = Arc::clone(&passed);
        Box::pin(async move {
            let ExtensionEvent::ToolResult(event) = event else {
                return Ok(EventResult::None);
            };
            let session_id = ctx.session_manager.session_id().to_owned();
            let cwd = ctx.cwd.to_string_lossy().into_owned();
            // PERF-DIVERGENCE(pi-comment-checker src/index.ts): upstream starts the checker for
            // every edited file on every tool result; a payload the checker already passed this
            // session is skipped. The checker reads only its argv and stdin and the program is
            // fixed for the session, so the same bytes pass again.
            let pending: Vec<_> = {
                let passed = lock(&passed);
                extract_comment_check_requests(event)
                    .into_iter()
                    .map(|request| {
                        let input = to_hook_input(&request, &session_id, &cwd);
                        let digest = payload_digest(&input);
                        (input, digest)
                    })
                    .filter(|(_, digest)| {
                        !digest
                            .as_ref()
                            .is_some_and(|digest| passed.contains(digest))
                    })
                    .collect()
            };
            if pending.is_empty() {
                return Ok(EventResult::None);
            }
            let mut warnings = Vec::new();
            // PERF-DIVERGENCE(pi-comment-checker src/index.ts): upstream awaits one checker run per
            // file before starting the next; up to CHECK_CONCURRENCY runs are in flight and their
            // results are read in file order, so the same warnings and the same stop at the first
            // failure come out. Runs still in flight at that stop are dropped instead of being left
            // to finish, as upstream's promises would.
            let mut results = stream::iter(pending)
                .map(|(input, digest)| {
                    let run = runner(input);
                    async move { (run.await, digest) }
                })
                .buffered(CHECK_CONCURRENCY);
            while let Some((result, digest)) = results.next().await {
                match result.status {
                    RunStatus::Missing | RunStatus::Error => {
                        crate::ui::sync_comment_checker_widget(ctx.ui.as_ref());
                        return Ok(EventResult::None);
                    }
                    RunStatus::Warning => {
                        if !result.message.trim().is_empty() {
                            warnings.push(result.message.trim().to_owned());
                        }
                    }
                    RunStatus::Pass => {
                        if let Some(digest) = digest {
                            lock(&passed).insert(digest);
                        }
                    }
                }
            }
            crate::ui::sync_comment_checker_widget(ctx.ui.as_ref());
            if warnings.is_empty() {
                return Ok(EventResult::None);
            }
            let mut content = event.content.clone();
            content.extend(
                warnings
                    .into_iter()
                    .map(|warning| ToolContent::text(format!("\n\n{warning}"))),
            );
            Ok(EventResult::ToolResult(ToolResultEventResult {
                content: Some(content),
                details: None,
                is_error: None,
                usage: None,
            }))
        })
    })
}

/// Finds the checker program; it stats files along `PATH`, so it runs on a blocking thread.
pub type CheckerLookup = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// The session's one checker lookup, shared by the background prefetch and every edit result.
#[derive(Clone)]
struct LocatedChecker {
    lookup: CheckerLookup,
    found: Arc<OnceCell<Option<PathBuf>>>,
}

impl LocatedChecker {
    /// `None` also when a closing runtime cancelled the lookup; that attempt is not cached, so a later call
    /// looks again.
    async fn get(&self) -> Option<PathBuf> {
        self.found
            .get_or_try_init(|| async {
                let lookup = Arc::clone(&self.lookup);
                tokio::task::spawn_blocking(move || lookup())
                    .await
                    .map_err(|error| match error.try_into_panic() {
                        Ok(panic) => std::panic::resume_unwind(panic),
                        Err(cancelled) => cancelled,
                    })
            })
            .await
            .ok()
            .cloned()
            .flatten()
    }

    /// Starts the lookup in the background unless it already ran; an edit result that needs the
    /// program meanwhile awaits that same attempt.
    fn prefetch(&self) {
        // Outside a runtime nothing starts here; the first edit result then looks it up.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.found.initialized() {
            return;
        }
        let checker = self.clone();
        drop(runtime.spawn(async move {
            checker.get().await;
        }));
    }
}

/// Wires the checker to the session: the program is located in the background at session start
/// (not for `sizes_only` starts) and at each turn start until it ran, once per registration.
pub fn register_checker(api: &mut ExtensionApi, lookup: CheckerLookup) {
    let checker = LocatedChecker {
        lookup,
        found: Arc::new(OnceCell::new()),
    };
    // PERF-DIVERGENCE(pi-comment-checker src/index.ts): upstream looks the program up when an edit
    // result arrives; here the one lookup starts earlier so the first edit result usually finds it
    // done. An edit result that arrives first awaits the same attempt.
    let start_checker = checker.clone();
    api.on(
        EventKind::SessionStart,
        Arc::new(move |event, ctx| {
            if !matches!(&*event, ExtensionEvent::SessionStart(start) if start.sizes_only) {
                start_checker.prefetch();
            }
            Box::pin(async move {
                crate::ui::sync_comment_checker_widget(ctx.ui.as_ref());
                Ok(EventResult::None)
            })
        }),
    );
    let turn_checker = checker.clone();
    api.on(
        EventKind::TurnStart,
        Arc::new(move |_, _| {
            turn_checker.prefetch();
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    api.on(
        EventKind::ToolResult,
        create_comment_checker_tool_result_handler(Arc::new(move |input| {
            let checker = checker.clone();
            Box::pin(async move {
                let binary = checker.get().await;
                run_checker(&input, binary.as_deref()).await
            })
        })),
    );
}

pub struct CommentChecker {
    pub source_path: PathBuf,
}
impl Extension for CommentChecker {
    fn register(&self, api: &mut ExtensionApi) {
        let source = self.source_path.clone();
        register_checker(api, Arc::new(move || resolve_binary(&source)));
        let source = self.source_path.clone();
        api.register_command("comment-checker", Some("Show comment-checker extension status and setup guidance.".into()), None, Arc::new(move |_, ctx| {
            let available = resolve_binary(&source).is_some();
            Box::pin(async move {
                crate::ui::sync_comment_checker_widget(ctx.ui.as_ref());
                if available { ctx.ui.notify("comment-checker binary is available.", NotificationType::Info); }
                else { ctx.ui.notify("comment-checker binary missing; reinstall/reload the extension package.", NotificationType::Warning); }
                Ok(())
            })
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lookup_a_closing_runtime_cancelled_reads_as_absent_and_is_looked_up_again() {
        let checker = LocatedChecker {
            lookup: Arc::new(|| Some(PathBuf::from("/checker"))),
            found: Arc::new(OnceCell::new()),
        };
        let closing = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let closed = closing.handle().clone();
        drop(closing);
        // A blocking task spawned on a runtime that shut down ends as cancelled, not as a panic.
        let (done, finished) = std::sync::mpsc::channel();
        let probe = checker.clone();
        std::thread::spawn(move || {
            let _closed = closed.enter();
            done.send(futures::executor::block_on(probe.get()))
                .expect("the test is still waiting");
        });
        assert_eq!(
            finished
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the cancelled lookup resolves"),
            None
        );
        assert!(!checker.found.initialized());
        let live = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        assert_eq!(
            live.block_on(checker.get()),
            Some(PathBuf::from("/checker"))
        );
    }
}
