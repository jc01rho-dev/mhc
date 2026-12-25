//! Guards paths the OmO desktop moved with its data home (senpi#2898). File tools go through the filesystem
//! policy; every other tool that names paths is stopped by a blocking `tool_call` handler.

mod breadcrumb;
mod command_paths;
mod guard;
mod lookups;
mod network;
#[cfg(test)]
mod tests;
pub mod tool_classes;
mod walk;

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, FilesystemOperation,
    FilesystemPolicy, FilesystemPolicyDecision, ToolCallEventResult,
};

pub use guard::MovedPathGuard;

const STOPPED: &str = "The call was stopped before its paths were checked.";

/// The answer of `check`, or [`STOPPED`] when the call is stopped first.
async fn unless_stopped(
    stopped: Option<impl Future<Output = ()>>,
    check: impl Future<Output = Option<String>>,
) -> Option<String> {
    match stopped {
        Some(stopped) => tokio::select! {
            biased;
            () = stopped => Some(STOPPED.to_owned()),
            reason = check => reason,
        },
        None => check.await,
    }
}

pub struct MovedPathGuardExtension;

impl Extension for MovedPathGuardExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        // Without a home there is no data home the desktop could have moved.
        let Some(home) = home.filter(|home| !home.is_empty()) else {
            return;
        };
        register_guard(api, Arc::new(MovedPathGuard::new(PathBuf::from(home))));
    }
}

fn register_guard(api: &mut ExtensionApi, guard: Arc<MovedPathGuard>) {
    let policy_guard = Arc::clone(&guard);
    api.register_filesystem_policy(FilesystemPolicy {
        check: Arc::new(move |request| {
            let guard = Arc::clone(&policy_guard);
            Box::pin(async move {
                let writes = request.operation == FilesystemOperation::Write;
                Ok(
                    match guard.check_path(&request.canonical_path, writes).await {
                        Some(reason) => FilesystemPolicyDecision::Deny { reason },
                        None => FilesystemPolicyDecision::Allow,
                    },
                )
            })
        }),
        denied_roots: None,
        prunes_below: None,
        excludes_entry: None,
    });
    api.on(
        EventKind::ToolCall,
        Arc::new(move |event, ctx| {
            let guard = Arc::clone(&guard);
            let call = match event {
                ExtensionEvent::ToolCall(call) => {
                    Some((call.tool_name.clone(), call.input.clone()))
                }
                _ => None,
            };
            let cwd = ctx.cwd.clone();
            let signal = ctx.signal.clone();
            Box::pin(async move {
                let Some((tool_name, input)) = call else {
                    return Ok(EventResult::None);
                };
                let check = guard.check_call(&tool_name, &input, &cwd);
                let stopped = signal.as_ref().map(|signal| signal.cancelled());
                let reason = unless_stopped(stopped, check).await;
                Ok(reason.map_or(EventResult::None, |reason| {
                    EventResult::ToolCall(ToolCallEventResult {
                        block: Some(true),
                        reason: Some(reason),
                        terminate: None,
                    })
                }))
            })
        }),
    );
}
