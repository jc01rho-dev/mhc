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

pub struct CommentChecker {
    pub source_path: PathBuf,
}
impl Extension for CommentChecker {
    fn register(&self, api: &mut ExtensionApi) {
        api.on(
            EventKind::SessionStart,
            Arc::new(|_, ctx| {
                Box::pin(async move {
                    crate::ui::sync_comment_checker_widget(ctx.ui.as_ref());
                    Ok(EventResult::None)
                })
            }),
        );
        let source = self.source_path.clone();
        api.on(
            EventKind::ToolResult,
            create_comment_checker_tool_result_handler(Arc::new(move |input| {
                let source = source.clone();
                Box::pin(async move {
                    let binary = resolve_binary(&source);
                    run_checker(&input, binary.as_deref()).await
                })
            })),
        );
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
