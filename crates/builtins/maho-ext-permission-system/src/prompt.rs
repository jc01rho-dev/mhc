use crate::types::{Reply, ReplyInput, Request};
use maho_ext_api::{
    ExtensionContext, ExtensionUiDialogOptions, PermissionPromptPreview, PermissionPromptRequest,
    PermissionPromptTarget, PermissionPromptTargetKind, PermissionPromptWiderAlways,
};
use serde_json::Value;

fn text(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .into_iter()
        .collect()
}

/// What the call acts on, read from the request the way the title has always shown it.
fn target_of(request: &Request) -> PermissionPromptTarget {
    let meta = &request.metadata;
    let (kind, values) = match request.permission.as_str() {
        "edit" => (PermissionPromptTargetKind::File, text(meta.get("filepath"))),
        "read" => (PermissionPromptTargetKind::Path, text(meta.get("filePath"))),
        "list" => (PermissionPromptTargetKind::Path, text(meta.get("path"))),
        "glob" | "grep" => (
            PermissionPromptTargetKind::Pattern,
            text(meta.get("pattern")),
        ),
        "bash" => (
            PermissionPromptTargetKind::Command,
            text(meta.get("command")),
        ),
        "websearch" | "codesearch" => (PermissionPromptTargetKind::Query, text(meta.get("query"))),
        // These are resolved targets, not approval globs. Caller metadata cannot name the
        // approved directory, and a literal '*' in a filename must survive (senpi#4316).
        "external_directory" => (
            PermissionPromptTargetKind::Directory,
            request.patterns.clone(),
        ),
        _ => (
            PermissionPromptTargetKind::Tool,
            vec![request.permission.clone()],
        ),
    };
    PermissionPromptTarget { kind, values }
}

/// The code or command the call runs, for the kinds that run one.
fn preview_of(request: &Request) -> Option<PermissionPromptPreview> {
    let meta = &request.metadata;
    if request.permission == "bash"
        && let Some(command) = meta.get("command").and_then(Value::as_str)
    {
        return Some(PermissionPromptPreview {
            language: "bash".into(),
            text: command.to_owned(),
        });
    }
    if request.permission == "eval"
        && let Some(code) = meta.get("code").and_then(Value::as_str)
    {
        return Some(PermissionPromptPreview {
            language: meta
                .get("language")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            text: code.to_owned(),
        });
    }
    None
}

/// The request as fields (senpi `structuredRequest`); `pending_reject_count` is how many other requests of the
/// session are pending, because a "Deny" refuses them too.
pub fn structured_request(
    request: &Request,
    pending_reject_count: usize,
) -> PermissionPromptRequest {
    let description = if request.permission == "bash" {
        text(request.metadata.get("description")).into_iter().next()
    } else {
        None
    };
    PermissionPromptRequest {
        permission: request.permission.clone(),
        patterns: request.patterns.clone(),
        always: request.always.clone(),
        wider_always: request
            .wider_always
            .as_ref()
            .map(|scope| PermissionPromptWiderAlways {
                label: scope.label.clone(),
                patterns: scope.patterns.clone(),
            }),
        target: target_of(request),
        description,
        requested_paths: request
            .original_paths
            .clone()
            .filter(|paths| request.permission == "external_directory" && !paths.is_empty()),
        preview: preview_of(request),
        pending_reject_count,
    }
}

const fn target_label(kind: PermissionPromptTargetKind) -> &'static str {
    match kind {
        PermissionPromptTargetKind::File => "File",
        PermissionPromptTargetKind::Path => "Path",
        PermissionPromptTargetKind::Pattern => "Pattern",
        PermissionPromptTargetKind::Command => "Command",
        PermissionPromptTargetKind::Query => "Query",
        PermissionPromptTargetKind::Directory => "Directory",
        PermissionPromptTargetKind::Tool => "Tool",
    }
}

/// The title's body, written from the structured request so the two never disagree.
fn format_prompt_request(request: &PermissionPromptRequest) -> String {
    let mut parts = Vec::new();
    let kind = request.target.kind;
    let label = target_label(kind);
    if let Some(description) = &request.description {
        parts.push(format!("Description: {description}"));
    }
    if request.target.values.is_empty() {
        parts.push(format!("{label}: Unknown"));
    }
    for value in &request.target.values {
        parts.push(if kind == PermissionPromptTargetKind::Command {
            format!("{label}: $ {value}")
        } else {
            format!("{label}: {value}")
        });
    }
    if let Some(paths) = &request.requested_paths {
        parts.push(format!(
            "Requested paths:\n{}",
            paths
                .iter()
                .map(|path| format!("  - {path}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    if !request.patterns.is_empty() {
        parts.push(format!(
            "\nPatterns:\n{}",
            request
                .patterns
                .iter()
                .map(|pattern| format!("  - {pattern}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    parts.join("\n")
}

pub fn format_request_for_display(request: &Request) -> String {
    format_prompt_request(&structured_request(request, 0))
}

pub async fn show_permission_prompt(ctx: &ExtensionContext, request: &Request) -> ReplyInput {
    show_permission_prompt_with_pending(ctx, request, 0).await
}

/// senpi `showPermissionPrompt`: `pending_reject_count` is how many other requests of the session are pending, so a
/// client can say that a "Deny" refuses them too.
pub async fn show_permission_prompt_with_pending(
    ctx: &ExtensionContext,
    request: &Request,
    pending_reject_count: usize,
) -> ReplyInput {
    let permission_request = structured_request(request, pending_reject_count);
    let title = format!(
        "Permission required: {}\n\n{}",
        request.permission,
        format_prompt_request(&permission_request)
    );
    // senpi `showPermissionPrompt`: the wider scope is a separate labelled choice, never a silent
    // widening of "Allow always" (senpi#3403).
    let wider = request.wider_always.as_ref();
    let mut labels = vec!["Allow once".to_owned(), "Allow always".to_owned()];
    if let Some(wider) = wider {
        labels.push(wider.label.clone());
    }
    labels.push("Deny".into());
    labels.push("Deny with feedback".into());
    // Clients bind the dialog to the call it approves by this id; with several calls of one tool in
    // flight (the engine prepares a message's calls before running them), nothing else says which.
    // The structured request lets them render it without parsing the title (senpi#2710).
    let call = ExtensionUiDialogOptions {
        tool_call_id: request.tool.as_ref().map(|tool| tool.call_id.clone()),
        parent_tool_call_id: request
            .tool
            .as_ref()
            .and_then(|tool| tool.parent_call_id.clone()),
        permission_request: Some(Box::new(permission_request)),
        ..Default::default()
    };
    let choice = ctx.ui.select(&title, &labels, call.clone()).await;
    let (reply, message, always) = match choice.as_deref() {
        Some("Allow once") => (Reply::Once, None, None),
        Some("Allow always") => (Reply::Always, None, None),
        Some("Deny with feedback") => (
            Reply::Reject,
            ctx.ui
                .input(
                    "Feedback",
                    Some("Why are you denying this permission? (optional)"),
                    call,
                )
                .await
                .filter(|message| !message.is_empty()),
            None,
        ),
        // A labelled wider scope stores its own patterns, not the request's exact-arg ones.
        Some(chosen) if wider.is_some_and(|scope| scope.label == chosen) => (
            Reply::Always,
            None,
            wider.map(|scope| scope.patterns.clone()),
        ),
        _ => (Reply::Reject, None, None),
    };
    ReplyInput {
        refusal: None,
        request_id: request.id.clone(),
        reply,
        message,
        always,
    }
}
