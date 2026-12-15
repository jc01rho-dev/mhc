//! Port of senpi `extensions/builtin/stop/index.ts`: one stop for everything a session owns — `/stop all` for a
//! person, the `stop_session` tool for the model (senpi#7084, ledger rows 16/17).

use std::sync::Arc;

use maho_ext_api::{
    Extension, ExtensionApi, ExtensionContext, ExtensionFailure, NotificationType,
    SessionStopReport,
};

pub const STOP_USAGE: &str = "Usage: /stop all - end the goal, every monitor (persistent ones included), background shells and child tasks, so nothing resumes or comes back after a restart.";
const LABEL_MAX: usize = 60;

/// `<builtin:goal>` -> `goal`; an extension file path -> its file name without the extension.
fn owner_name(extension_path: &str) -> String {
    let builtin = extension_path
        .strip_prefix("<")
        .and_then(|rest| rest.strip_suffix(">"))
        .and_then(|rest| rest.split_once(':'))
        .map(|(_, name)| name.to_owned());
    if let Some(name) = builtin {
        return name;
    }
    let file = extension_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(extension_path);
    match file.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_owned(),
        _ => extension_path.to_owned(),
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn item_text(stopped: &str) -> String {
    let label = one_line(stopped);
    let short = if label.chars().count() > LABEL_MAX {
        format!(
            "{}...",
            label.chars().take(LABEL_MAX - 3).collect::<String>()
        )
    } else {
        label
    };
    format!("stopped \"{short}\"")
}

/// The stop's own report: what each owner stopped, then everything that could not be stopped and why.
pub fn format_stop_report(report: &SessionStopReport) -> String {
    let stopped_owners: Vec<_> = report
        .owners
        .iter()
        .filter(|owner| !owner.stopped.is_empty())
        .collect();
    let failed_lines: Vec<String> = report
        .owners
        .iter()
        .flat_map(|owner| {
            owner
                .failed
                .iter()
                .map(move |failure| format!("- {}: {}", owner_name(&owner.owner), failure))
        })
        .collect();
    let mut lines = Vec::new();
    let failed_count: usize = report.owners.iter().map(|owner| owner.failed.len()).sum();
    if stopped_owners.is_empty() && failed_count == 0 {
        return "Stopped: nothing was running.".to_owned();
    }
    if stopped_owners.is_empty() {
        lines.push("Stopped: 0 item(s).".to_owned());
    } else {
        let count: usize = stopped_owners.iter().map(|owner| owner.stopped.len()).sum();
        lines.push(format!("Stopped {count} item(s):"));
        for owner in &stopped_owners {
            let items: Vec<String> = owner.stopped.iter().map(|item| item_text(item)).collect();
            lines.push(format!(
                "- {}: {}",
                owner_name(&owner.owner),
                items.join(", ")
            ));
        }
    }
    if failed_count > 0 {
        lines.push(format!("Could not stop {failed_count} item(s):"));
        lines.extend(failed_lines);
    }
    lines.join("\n")
}

/// Whether `/stop` got its one argument.
pub fn is_stop_all(args: &str) -> bool {
    args.trim().to_lowercase() == "all"
}

/// What the person is told once `/stop all` ran: the report, as a warning when some work could not be stopped, or
/// the reason the stop could not run at all.
pub fn stop_notification(
    stop: Result<SessionStopReport, maho_ext_api::ExtensionFailure>,
) -> (String, NotificationType) {
    match stop {
        Ok(report) => {
            let severity = if report.failed() {
                NotificationType::Warning
            } else {
                NotificationType::Info
            };
            (format_stop_report(&report), severity)
        }
        Err(error) => (error.message, NotificationType::Error),
    }
}

/// The `stop_session` tool's result: the report as text and as details, ending the turn, and an error result when
/// some work could not be stopped.
pub fn stop_tool_result(report: &SessionStopReport) -> maho_ext_api::AgentToolResult {
    maho_ext_api::AgentToolResult {
        content: vec![maho_ai::types::ContentBlock::text(format_stop_report(
            report,
        ))],
        details: serde_json::to_value(report).unwrap_or(serde_json::Value::Null),
        structured_content: None,
        usage: None,
        nested_calls: None,
        added_tool_names: None,
        terminate: Some(true),
        is_error: Some(report.failed()),
    }
}

/// Default budget for waiting on an active turn to settle after aborting in `/stop all`,
/// matching `ExtensionRunner::shutdown_timeout_ms` so a stuck turn cannot block owner cleanup.
pub const STOP_WAIT_FOR_IDLE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(10_000);

/// `/stop all`: end the turn in flight first, so it cannot arm a monitor or spawn a child after the owners were
/// stopped, then stop every owner and print what each one answered.
pub async fn stop_all_for_user(
    ctx: &ExtensionContext,
) -> Result<SessionStopReport, ExtensionFailure> {
    stop_all_for_user_with_timeout(ctx, STOP_WAIT_FOR_IDLE_TIMEOUT).await
}

/// `stop_all_for_user` with an explicit wait budget for the active turn to become idle.
pub async fn stop_all_for_user_with_timeout(
    ctx: &ExtensionContext,
    idle_timeout: std::time::Duration,
) -> Result<SessionStopReport, ExtensionFailure> {
    let mut turn_failures: Vec<String> = Vec::new();
    if !ctx.is_idle() {
        // Use a full user abort (`None` -> `begin_user_abort(false)`), which suppresses queued
        // message drain instead of keeping queued follow-ups ready to start a new turn.
        match ctx.abort(None) {
            Ok(()) => {
                if tokio::time::timeout(idle_timeout, ctx.wait_for_idle())
                    .await
                    .is_err()
                {
                    turn_failures.push(format!(
                        "timed out waiting for the active turn to finish after {}ms",
                        idle_timeout.as_millis()
                    ));
                }
            }
            Err(error) => {
                turn_failures.push(format!("abort failed: {}", error.message));
            }
        }
    }
    let mut report = ctx.stop_session("user").await?;
    if !turn_failures.is_empty() {
        report.owners.push(maho_ext_api::SessionStopOwnerReport {
            owner: "<builtin:stop>".into(),
            stopped: Vec::new(),
            failed: turn_failures,
        });
    }
    Ok(report)
}

#[derive(Default, Debug)]
pub struct StopExtension;

impl Extension for StopExtension {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_command(
            "stop",
            Some("Stop everything this session runs: /stop all".into()),
            None,
            Arc::new(|args, ctx| {
                Box::pin(async move {
                    if !is_stop_all(args) {
                        ctx.ui.notify(STOP_USAGE, NotificationType::Warning);
                        return Ok(());
                    }
                    let (text, severity) = stop_notification(stop_all_for_user(ctx).await);
                    ctx.ui.notify(&text, severity);
                    Ok(())
                })
            }),
        );

        let mut definition = maho_ext_api::ToolDefinition::new(
            "stop_session",
            "Stop everything this session runs, for good: clears the goal, kills every monitor (persistent ones included, so none is restored after a restart), every background shell, and every child task. Use it when the user asked to stop after the current step. Returns what was stopped and what could not be.",
            serde_json::json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            Arc::new(|_| {
                Box::pin(async {
                    Err(maho_ext_api::ToolError::Message(
                        "stop_session requires an extension context".into(),
                    ))
                })
            }),
        );
        definition.label = "Stop Session".into();
        let execute: maho_ext_api::ExtensionToolExecutor =
            Arc::new(move |_id, _params, _signal, _on_update, context| {
                Box::pin(async move {
                    let report = context.stop_session("agent").await?;
                    Ok(stop_tool_result(&report))
                })
            });
        if let Err(error) = api.register_tool_with_extension_context(definition, execute) {
            std::panic::panic_any(error);
        }
    }
}
