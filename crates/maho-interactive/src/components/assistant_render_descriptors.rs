use super::assistant_thinking_run::read_thinking_run;
use super::handoff_fold::{AssistantTextSegment, HandoffSegment, split_handoff_blocks};
use crate::theme::{Theme, ThemeColor};
use maho_ai::types::UsageLimitScope;
use maho_ai::utils::{
    provider_failure_description::{
        describe_provider_failure_for_user, strip_turn_retry_suppression_prefix,
    },
    retry::ProviderStallDescriptionOptions,
};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorKind {
    Spacer,
    TextMarkdown,
    ThinkingMarkdown,
    ThinkingLabel,
    ProviderNativeSummary,
    ProviderNativeBody,
    ErrorText,
    NoticeText,
    HandoffLine,
    HandoffBody,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistantRenderDescriptor {
    pub kind: DescriptorKind,
    pub text: String,
    pub thinking_run: Option<usize>,
    /// Index of the handoff block this fold line/body belongs to; set only for handoff descriptors.
    pub handoff_block: Option<usize>,
}
pub struct AssistantRenderDescriptorOptions<'a> {
    pub expanded: bool,
    pub provider_error_owned: bool,
    pub hidden_thinking_label: &'a str,
    pub hide_thinking_block: bool,
    pub thinking_visibility_overrides: &'a BTreeMap<usize, bool>,
    /// Per-block click overrides of `expanded` for handoff folds, keyed by handoff block index.
    pub handoff_open_overrides: &'a BTreeMap<usize, bool>,
    pub has_tool_calls: bool,
    /// Shows the turn-ending error or abort notice even though the row holds tool calls (a replayed turn).
    pub owns_turn_notice: bool,
}
fn described_provider_error(message: &Value, error: Option<&str>) -> Option<String> {
    let cause = &message["errorCause"];
    let usage_limit = match (cause["type"].as_str(), cause["scope"].as_str()) {
        // Account advice is published as written; model refusals retain their raw diagnostic.
        (Some("usage_limit"), Some("account")) => {
            return error.map(strip_turn_retry_suppression_prefix);
        }
        (Some("usage_limit"), Some("model")) => Some(UsageLimitScope::Model),
        (None, _) => maho_core::retry_fallback::usage_limit::credit_refusal_scope(error),
        _ => None,
    };
    let model = usage_limit.and_then(|_| message["provider"].as_str().map(str::to_owned));
    describe_provider_failure_for_user(
        error,
        &ProviderStallDescriptionOptions {
            model,
            usage_limit,
            ..Default::default()
        },
    )
}

fn visible(content: &Value, provider_native: bool) -> bool {
    match content["type"].as_str() {
        Some("text") => content["text"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty()),
        Some("thinking") => content["thinking"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty()),
        Some("providerNative") => provider_native,
        _ => false,
    }
}
fn duration(ms: f64) -> String {
    if ms < 1000. {
        format!("{ms}ms")
    } else if ms < 60000. {
        format!("{:.1}s", ms / 1000.)
    } else if ms < 3600000. {
        format!(
            "{}m {}s",
            (ms / 60000.).floor(),
            ((ms % 60000.) / 1000.).floor()
        )
    } else if ms < 86400000. {
        format!(
            "{}h {}m",
            (ms / 3600000.).floor(),
            ((ms % 3600000.) / 60000.).floor()
        )
    } else {
        format!(
            "{}d {}h",
            (ms / 86400000.).floor(),
            ((ms % 86400000.) / 3600000.).floor()
        )
    }
}
fn descriptor(
    kind: DescriptorKind,
    text: String,
    thinking_run: Option<usize>,
) -> AssistantRenderDescriptor {
    AssistantRenderDescriptor {
        kind,
        text,
        thinking_run,
        handoff_block: None,
    }
}
fn spacer() -> AssistantRenderDescriptor {
    descriptor(DescriptorKind::Spacer, String::new(), None)
}

/// A handoff block folds into one muted line naming Now and Next (senpi#3323); its answer (the
/// For you slot, or the GPT outcome followed by the You need slot) stays as answer text below it,
/// so the reader sees the answer and nothing is lost. Ctrl+O (expand all) or a click on the line
/// opens the block as written, dimmed.
fn push_handoff_descriptors(
    descriptors: &mut Vec<AssistantRenderDescriptor>,
    segment: &HandoffSegment,
    handoff_block: usize,
    open: bool,
    theme: &Theme,
) {
    fn push(
        descriptors: &mut Vec<AssistantRenderDescriptor>,
        kind: DescriptorKind,
        text: String,
        handoff_block: usize,
    ) {
        descriptors.push(AssistantRenderDescriptor {
            kind,
            text,
            thinking_run: None,
            handoff_block: Some(handoff_block),
        });
    }
    if open {
        push(
            descriptors,
            DescriptorKind::HandoffLine,
            theme.fg(ThemeColor::Dim, "\u{25BE} Handoff"),
            handoff_block,
        );
        push(
            descriptors,
            DescriptorKind::HandoffBody,
            theme.fg(ThemeColor::Dim, &segment.block),
            handoff_block,
        );
        return;
    }
    let parts = [
        segment.now.as_ref().map(|now| format!("Now: {now}")),
        segment.next.as_ref().map(|next| format!("Next: {next}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let line = if parts.is_empty() {
        "\u{25B8} Handoff".to_string()
    } else {
        format!("\u{25B8} Handoff \u{00B7} {}", parts.join(" \u{00B7} "))
    };
    push(
        descriptors,
        DescriptorKind::HandoffLine,
        theme.fg(ThemeColor::Dim, &line),
        handoff_block,
    );
    if let Some(answer) = &segment.answer {
        descriptors.push(spacer());
        descriptors.push(descriptor(
            DescriptorKind::TextMarkdown,
            answer.clone(),
            None,
        ));
    }
}

/// Emits the buffered answer text: kept raw until we know a brief thought did not interrupt it.
fn flush_text(
    pending_text: &mut String,
    descriptors: &mut Vec<AssistantRenderDescriptor>,
    handoff_block_index: &mut usize,
    options: &AssistantRenderDescriptorOptions<'_>,
    theme: &Theme,
) {
    let raw = std::mem::take(pending_text);
    let text = raw.trim();
    if text.is_empty() {
        return;
    }
    for (at, segment) in split_handoff_blocks(text).into_iter().enumerate() {
        if at > 0 {
            descriptors.push(spacer());
        }
        match segment {
            AssistantTextSegment::Text(text) => {
                descriptors.push(descriptor(DescriptorKind::TextMarkdown, text, None));
            }
            AssistantTextSegment::Handoff(segment) => {
                let handoff_block = *handoff_block_index;
                *handoff_block_index += 1;
                let open = options
                    .handoff_open_overrides
                    .get(&handoff_block)
                    .copied()
                    .unwrap_or(options.expanded);
                push_handoff_descriptors(descriptors, &segment, handoff_block, open, theme);
            }
        }
    }
}

pub fn create_assistant_render_descriptors(
    message: &Value,
    options: &AssistantRenderDescriptorOptions<'_>,
    theme: &Theme,
) -> Vec<AssistantRenderDescriptor> {
    let content = message["content"].as_array().map_or(&[][..], Vec::as_slice);
    let mut descriptors = Vec::new();
    if content.iter().any(|c| visible(c, true)) {
        descriptors.push(spacer());
    }
    let mut index = 0;
    let mut thinking_run = 0;
    let mut handoff_block_index = 0;
    // Keep the original whitespace until we know whether a brief thought interrupted a text stream.
    let mut pending_text = String::new();
    while let Some(part) = content.get(index) {
        if part["type"] != "thinking" {
            flush_text(
                &mut pending_text,
                &mut descriptors,
                &mut handoff_block_index,
                options,
                theme,
            );
        }
        match part["type"].as_str() {
            Some("text") => pending_text = part["text"].as_str().unwrap_or_default().to_owned(),
            Some("thinking") => {
                let run = read_thinking_run(content, index);
                index = run.next;
                match content.get(index).filter(|p| p["type"] == "text") {
                    // Paint the reasoning above one intact Markdown answer, without editing the message.
                    Some(following) if run.compact && !pending_text.is_empty() => {
                        pending_text.push_str(following["text"].as_str().unwrap_or_default());
                        index += 1;
                    }
                    _ => flush_text(
                        &mut pending_text,
                        &mut descriptors,
                        &mut handoff_block_index,
                        options,
                        theme,
                    ),
                }
                if run.body.is_empty() {
                    continue;
                }
                let thinking_run_index = thinking_run;
                thinking_run += 1;
                let hidden = options
                    .thinking_visibility_overrides
                    .get(&thinking_run_index)
                    .copied()
                    .unwrap_or(options.hide_thinking_block);
                // A hidden run still needs its clickable label to reopen it.
                if hidden || run.active || (run.duration.is_some() && !run.compact) {
                    let label = match run.duration {
                        Some(ms) => format!("Thought: {}", duration(ms)),
                        None => options.hidden_thinking_label.to_owned(),
                    };
                    let label = theme.italic(&theme.fg(ThemeColor::ThinkingText, &label));
                    descriptors.push(descriptor(
                        DescriptorKind::ThinkingLabel,
                        label,
                        Some(thinking_run_index),
                    ));
                }
                if !hidden {
                    descriptors.push(descriptor(
                        DescriptorKind::ThinkingMarkdown,
                        run.body,
                        Some(thinking_run_index),
                    ));
                }
                if !pending_text.is_empty() || content[index..].iter().any(|c| visible(c, false)) {
                    descriptors.push(spacer());
                }
                continue;
            }
            Some("providerNative") => {
                let marker = if options.expanded { "▾" } else { "▸" };
                let provider = message["provider"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .map_or_else(String::new, |p| format!("{p} · "));
                let summary = format!(
                    "{marker} {provider}providerNative · {}",
                    part["subtype"].as_str().unwrap_or_default()
                );
                let body =
                    serde_json::to_string_pretty(&part["raw"]).unwrap_or_else(|_| "null".into());
                // senpi slices at 2000 UTF-16 code units, so a cut can land between a surrogate
                // pair; `from_utf16_lossy` yields the U+FFFD a terminal shows for that lone
                // surrogate, which is the closest representable match.
                let body = if !options.expanded && body.encode_utf16().count() > 2000 {
                    let units: Vec<u16> = body.encode_utf16().take(2000).collect();
                    format!("{}…", String::from_utf16_lossy(&units))
                } else {
                    body
                };
                descriptors.push(descriptor(
                    DescriptorKind::ProviderNativeSummary,
                    theme.fg(ThemeColor::Muted, &summary),
                    None,
                ));
                descriptors.push(descriptor(
                    DescriptorKind::ProviderNativeBody,
                    theme.fg(ThemeColor::Dim, &body),
                    None,
                ));
                if content[index + 1..].iter().any(|c| visible(c, true)) {
                    descriptors.push(spacer());
                }
            }
            _ => {}
        }
        index += 1;
    }
    flush_text(
        &mut pending_text,
        &mut descriptors,
        &mut handoff_block_index,
        options,
        theme,
    );
    // senpi#8286: a refused account pool is a wait, not a fault, so it reads as a muted notice.
    if let Some(pool) = maho_ai::provider_diagnostic_account_pool::parse_account_pool_diagnostic(
        &message["providerDiagnostic"]["accountPool"],
    )
    .as_ref()
    .and_then(|pool| super::account_pool_notice::account_pool_notice_text(Some(pool)))
    {
        descriptors.push(spacer());
        descriptors.push(descriptor(
            DescriptorKind::NoticeText,
            theme.fg(ThemeColor::Muted, &pool),
            None,
        ));
        return descriptors;
    }
    let error_message = message["errorMessage"].as_str();
    // The session stopped the turn on purpose, to compact (senpi#4172) or for a stream rule: a status, not
    // an error.
    let own_stop = match message["abortSource"].as_str() {
        Some("compaction") => Some("Paused to compact the conversation"),
        Some("stream_rule") => Some("Output interrupted by a stream rule"),
        _ => None,
    };
    if message["stopReason"].as_str() == Some("aborted")
        && let Some(own_stop) = own_stop
        && (!options.has_tool_calls || options.owns_turn_notice)
        && !options.provider_error_owned
    {
        descriptors.push(spacer());
        descriptors.push(descriptor(
            DescriptorKind::NoticeText,
            theme.fg(
                ThemeColor::Muted,
                error_message
                    .filter(|text| !text.is_empty())
                    .unwrap_or(own_stop),
            ),
            None,
        ));
        return descriptors;
    }
    let error = match message["stopReason"].as_str() {
        Some("length") if !options.provider_error_owned => Some("Error: Model stopped because it reached the maximum output token limit. The response may be incomplete.".into()),
        Some("aborted") if (!options.has_tool_calls || options.owns_turn_notice) && !options.provider_error_owned => Some(error_message.filter(|message| !message.is_empty() && *message != "Request was aborted").map_or_else(|| "Operation aborted".into(), strip_turn_retry_suppression_prefix)),
        Some("error") if (!options.has_tool_calls || options.owns_turn_notice) && !options.provider_error_owned && !message["diagnostics"].as_array().is_some_and(|ds| ds.iter().any(|d| d["type"] == "server_fallback_aborted")) => {
            Some(described_provider_error(message, error_message).unwrap_or_else(|| {
                let stripped = strip_turn_retry_suppression_prefix(error_message.unwrap_or_default());
                format!("Error: {}", if stripped.is_empty() { "Unknown error" } else { &stripped })
            }))
        }
        _ => None,
    };
    if let Some(error) = error {
        descriptors.push(spacer());
        descriptors.push(descriptor(
            DescriptorKind::ErrorText,
            theme.fg(ThemeColor::Error, &error),
            None,
        ));
    }
    descriptors
}
