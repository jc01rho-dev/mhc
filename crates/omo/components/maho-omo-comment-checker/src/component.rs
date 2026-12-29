use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use maho_ext_api::*;

use crate::constants::COMMENT_CHECKER_FEEDBACK_HEADER;
use crate::downloader::download_senpi_comment_checker_binary;
use crate::failure_notice::report_comment_checker_failure;
use crate::hook_input::{to_apply_patch_hook_inputs, to_hook_input};
use crate::resolver::resolve_senpi_comment_checker_binary;
use crate::runner::default_run_comment_checker;
use crate::types::{BinaryResolver, DownloadBinary, SenpiCommentCheckerDownloadOptions};
use crate::utils::normalize_feedback_text;

#[derive(Default)]
struct State {
    binary: Option<Option<PathBuf>>,
    inert_for_session: bool,
    missing_binary_notice_logged: bool,
    reported: BTreeSet<PathBuf>,
}

#[derive(Default)]
pub struct CommentCheckerComponent {
    pub package_binary: Option<PathBuf>,
    pub options: crate::types::CommentCheckerComponentOptions,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The session's binary resolution (ensureBinary): one lookup-then-download attempt whose result
/// is cached in `State::binary`; concurrent callers wait on `ensuring` and reuse that result.
#[derive(Clone)]
struct Locator {
    state: Arc<Mutex<State>>,
    // Held across awaits, so it lives outside the std Mutex.
    ensuring: Arc<tokio::sync::Mutex<()>>,
    package: Option<PathBuf>,
    resolve: Option<BinaryResolver>,
    download: Option<DownloadBinary>,
}

impl Locator {
    async fn ensure(&self, logger: Option<Arc<dyn ComponentLogger>>) -> Option<PathBuf> {
        let cached = lock(&self.state).binary.clone();
        if let Some(binary) = cached {
            return binary;
        }
        let _ensuring = self.ensuring.lock().await;
        let cached = lock(&self.state).binary.clone();
        if let Some(binary) = cached {
            return binary;
        }
        let resolved = match &self.resolve {
            Some(resolve) => resolve(),
            None => {
                let env = maho_support::env_vars().collect();
                resolve_senpi_comment_checker_binary(&env, self.package.as_deref())
            }
        };
        let final_binary = match resolved {
            Some(binary) => Some(binary),
            None => match &self.download {
                Some(download) => download(logger.clone()).await,
                None => {
                    download_senpi_comment_checker_binary(&SenpiCommentCheckerDownloadOptions {
                        logger: logger.clone(),
                        ..Default::default()
                    })
                    .await
                }
            },
        };
        let mut s = lock(&self.state);
        s.binary = Some(final_binary.clone());
        if final_binary.is_none() {
            s.inert_for_session = true;
            if !s.missing_binary_notice_logged {
                if let Some(logger) = &logger {
                    logger.warn(
                        "omo-senpi comment-checker binary unavailable; component disabled for this session",
                        None,
                    );
                }
                s.missing_binary_notice_logged = true;
            }
        }
        final_binary
    }

    /// Starts the session's single resolution in the background unless it already ran; a tool
    /// result that needs the binary meanwhile awaits that same attempt.
    fn prefetch(&self, logger: Option<Arc<dyn ComponentLogger>>) {
        // Outside a runtime nothing starts here; the first edit result then resolves as before.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if lock(&self.state).binary.is_some() {
            return;
        }
        let locator = self.clone();
        drop(runtime.spawn(async move {
            locator.ensure(logger).await;
        }));
    }
}

impl Extension for CommentCheckerComponent {
    fn register(&self, api: &mut ExtensionApi) {
        let state = Arc::new(Mutex::new(State::default()));
        let locator = Locator {
            state: Arc::clone(&state),
            ensuring: Arc::new(tokio::sync::Mutex::new(())),
            package: self.package_binary.clone(),
            resolve: self.options.resolve_binary.clone(),
            download: self.options.download_binary.clone(),
        };
        // PERF-DIVERGENCE(comment-checker component.ts): upstream resolves (and downloads) the
        // binary when the first edit result arrives; this starts that single attempt in the
        // background at the first turn start, since edits only happen inside turns, so the first
        // edit result usually finds it done. A session that never starts a turn downloads
        // nothing. An edit result that arrives first awaits the same attempt.
        let turn_locator = locator.clone();
        api.on(
            EventKind::TurnStart,
            Arc::new(move |_, ctx| {
                lock(&turn_locator.state).reported.clear();
                turn_locator.prefetch(ctx.logger.clone());
                Box::pin(async { Ok(EventResult::None) })
            }),
        );

        let check = self.options.run_comment_checker.clone();

        api.on(
            EventKind::ToolResult,
            Arc::new(move |event, ctx| {
                let state = Arc::clone(&state);
                let locator = locator.clone();
                let check = check.clone();
                Box::pin(async move {
                    let ExtensionEvent::ToolResult(event) = event else {
                        return Ok(EventResult::None);
                    };
                    if event.is_error
                        || !matches!(event.tool_name.as_str(), "edit" | "write" | "apply_patch")
                    {
                        return Ok(EventResult::None);
                    }
                    let patch_inputs = if event.tool_name == "apply_patch" {
                        to_apply_patch_hook_inputs(event, ctx)
                    } else {
                        Vec::new()
                    };
                    let paths = if event.tool_name == "apply_patch" {
                        patch_inputs
                            .iter()
                            .filter_map(|(_, input)| {
                                input.tool_input.file_path.as_ref().map(PathBuf::from)
                            })
                            .collect::<Vec<_>>()
                    } else if let Some(path) = event.input["path"].as_str() {
                        vec![normalize_path(&ctx.cwd.join(path))]
                    } else {
                        return Ok(EventResult::None);
                    };
                    if paths.is_empty() {
                        return Ok(EventResult::None);
                    }

                    // Check if already reported or if session is inert
                    {
                        let s = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if s.inert_for_session || paths.iter().all(|path| s.reported.contains(path))
                        {
                            return Ok(EventResult::None);
                        }
                    }

                    // Ensure binary path (cached per session, downloaded if missing)
                    let binary = locator.ensure(ctx.logger.clone()).await;

                    let Some(binary) = binary else {
                        return Ok(EventResult::None);
                    };

                    if let Some(update) = &ctx.update_tool_hook_status {
                        update("(OmO) Checking Comments");
                    }
                    let mut content = event.content.clone();
                    let inputs = if event.tool_name == "apply_patch" {
                        patch_inputs
                            .into_iter()
                            .map(|(_, hook_input)| hook_input)
                            .collect::<Vec<_>>()
                    } else {
                        vec![to_hook_input(event, ctx, &paths[0].to_string_lossy())]
                    };
                    for hook_input in inputs {
                        let Some(path) = hook_input.tool_input.file_path.as_ref() else {
                            continue;
                        };
                        let absolute = PathBuf::from(path);
                        if state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .reported
                            .contains(&absolute)
                        {
                            continue;
                        }
                        let input = comment_checker_core::RunCommentCheckerInput {
                            hook_input,
                            binary_path: Some(binary.to_string_lossy().into_owned()),
                            custom_prompt: None,
                        };
                        let result = match &check {
                            Some(check) => check(input).await,
                            None => default_run_comment_checker(&input).await,
                        }
                        .map_err(|e| ExtensionFailure::new(e.to_string()))?;
                        if let Some(failure) = &result.failure {
                            state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .inert_for_session = true;
                            report_comment_checker_failure(
                                ctx.logger.as_ref(),
                                Some(&ctx.ui),
                                &binary.to_string_lossy(),
                                failure,
                            );
                            return Ok(EventResult::None);
                        }
                        let message = normalize_feedback_text(&result.message);
                        if result.has_comments && !message.is_empty() {
                            state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .reported
                                .insert(absolute.clone());
                            content.push(ToolContent::text(format!(
                                "{COMMENT_CHECKER_FEEDBACK_HEADER} {}:
{message}",
                                absolute.display()
                            )));
                        }
                    }
                    if content.len() == event.content.len() {
                        return Ok(EventResult::None);
                    }
                    Ok(EventResult::ToolResult(ToolResultEventResult {
                        content: Some(content),
                        ..Default::default()
                    }))
                })
            }),
        );
    }
}

fn normalize_path(path: &std::path::Path) -> PathBuf {
    let mut absolute = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                absolute.pop();
            }
            other => absolute.push(other.as_os_str()),
        }
    }
    absolute
}
