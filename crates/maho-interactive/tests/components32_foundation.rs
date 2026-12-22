use maho_interactive::{
    components::{
        continuity_notice::ContinuityNoticeTracker,
        dynamic_border::DynamicBorder,
        markdown_transform::{MessageType, create_markdown_transform},
    },
    theme::{ColorMode, Theme},
};
use maho_tui::tui::Component;
use serde_json::Value;
use std::rc::Rc;

fn theme() -> Theme {
    Theme::builtin("dark", ColorMode::Color256).expect("builtin theme")
}

#[test]
fn transformed_markdown_marks_in_place_updates_as_streaming() {
    use maho_interactive::components::markdown_transform::{
        TransformedMarkdown, get_markdown_theme,
    };
    use maho_tui::components::markdown::MarkdownOptions;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let mut markdown_theme = get_markdown_theme(&theme());
    let observed = Arc::clone(&calls);
    markdown_theme.highlight_code = Some(Arc::new(move |code, _| {
        observed.fetch_add(1, Ordering::SeqCst);
        code.lines().map(str::to_owned).collect()
    }));
    let mut markdown = TransformedMarkdown::new(
        "draft",
        0,
        0,
        markdown_theme,
        None,
        MarkdownOptions::default(),
        Rc::new(|text, _| text.to_owned()),
    );
    markdown.render(80);
    markdown.set_raw("```rust\nlet x = 1;\n```", true);
    let first = markdown.render(80);
    markdown.invalidate();
    assert_eq!(markdown.render(80), first);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn unchanged_markdown_can_transition_from_settled_to_streaming() {
    use maho_interactive::components::markdown_transform::{
        TransformedMarkdown, get_markdown_theme,
    };
    use maho_tui::components::markdown::MarkdownOptions;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let mut markdown_theme = get_markdown_theme(&theme());
    let observed = Arc::clone(&calls);
    markdown_theme.highlight_code = Some(Arc::new(move |code, _| {
        observed.fetch_add(1, Ordering::SeqCst);
        code.lines().map(str::to_owned).collect()
    }));
    let source = "```rust\nlet x = 1;\n```";
    let mut markdown = TransformedMarkdown::new(
        source,
        0,
        0,
        markdown_theme,
        None,
        MarkdownOptions::default(),
        Rc::new(|text, _| text.to_owned()),
    );
    let settled = markdown.render(80);
    markdown.set_raw(source, true);
    assert_eq!(markdown.render(80), settled);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("golden/components32-foundation.json"))
        .expect("pinned fixture")
}
#[test]
fn borders_match_pinned_senpi_at_zero_and_regular_widths() {
    for case in fixture()["borders"].as_array().expect("borders") {
        let width = usize::try_from(case["width"].as_u64().expect("width")).expect("width fits");
        assert_eq!(
            serde_json::json!(DynamicBorder::new(theme()).render(width)),
            case["lines"]
        );
    }
}
#[test]
fn continuity_notices_match_all_pinned_metrics_and_diagnostics() {
    for case in fixture()["continuity"].as_array().expect("continuity") {
        assert_eq!(
            serde_json::json!(
                ContinuityNoticeTracker::default().notice_for(&case["message"], &theme())
            ),
            case["notice"]
        );
    }
}
#[test]
fn disabled_notice_is_suppressed_until_transcript_reset() {
    let mut tracker = ContinuityNoticeTracker::default();
    let message = serde_json::json!({"diagnostics":[{"type":"claude_sdk_oauth_session_continuity","details":{"kind":"disabled"}}]});
    assert!(tracker.notice_for(&message, &theme()).is_some());
    assert!(tracker.notice_for(&message, &theme()).is_none());
    tracker.reset();
    assert!(tracker.notice_for(&message, &theme()).is_some());
}
#[test]
fn an_expected_rebuild_is_named_apart_from_lost_continuity() {
    let notice = |details: Value| -> String {
        let message = serde_json::json!({
            "diagnostics":[{"type":"claude_sdk_oauth_session_continuity","details":details}]
        });
        let theme = theme();
        stripped(
            &ContinuityNoticeTracker::default()
                .notice_for(&message, &theme)
                .expect("notice"),
        )
    };
    let rebuilt = notice(serde_json::json!({
        "kind":"flatten","reason":"tainted_compaction","expectedRebuild":true,"payloadBytes":99_430
    }));
    assert!(!rebuilt.contains("continuity lost"), "{rebuilt}");
    assert!(!rebuilt.contains("tainted_compaction"), "{rebuilt}");
    assert!(rebuilt.contains("97.1KB"), "{rebuilt}");
    let lost = notice(serde_json::json!({
        "kind":"flatten","reason":"registry_miss","payloadBytes":99_430
    }));
    assert!(lost.contains("Session continuity lost"), "{lost}");
    assert!(lost.contains("registry_miss"), "{lost}");
    let unmarked = notice(serde_json::json!({
        "kind":"flatten","reason":"tainted_compaction","payloadBytes":99_430
    }));
    assert!(unmarked.contains("Session continuity lost"), "{unmarked}");
}
#[test]
fn the_turn_cache_bill_is_appended_when_the_result_reported_it() {
    let message = serde_json::json!({
        "diagnostics":[{
            "type":"claude_sdk_oauth_session_continuity",
            "details":{"kind":"flatten","reason":"registry_miss","payloadBytes":1024,"cacheRead":25_400,"cacheWrite":41_500}
        }]
    });
    let theme = theme();
    let text = stripped(
        &ContinuityNoticeTracker::default()
            .notice_for(&message, &theme)
            .expect("notice"),
    );
    assert!(
        text.contains("cache read 25.4K / write 41.5K tokens"),
        "{text}"
    );
    let plain = serde_json::json!({
        "diagnostics":[{
            "type":"claude_sdk_oauth_session_continuity",
            "details":{"kind":"flatten","reason":"registry_miss","payloadBytes":1024}
        }]
    });
    let text = stripped(
        &ContinuityNoticeTracker::default()
            .notice_for(&plain, &theme)
            .expect("notice"),
    );
    assert!(!text.contains("cache read"), "{text}");
}
fn stripped(colored: &str) -> String {
    let mut out = String::with_capacity(colored.len());
    let mut chars = colored.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for skip in chars.by_ref() {
                if skip == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}
#[test]
fn transformers_preserve_last_success_and_pass_context_in_order() {
    let transform = create_markdown_transform(
        MessageType::AssistantThinking,
        true,
        vec![
            Rc::new(|text, context| {
                assert_eq!(context.message_type, MessageType::AssistantThinking);
                assert!(context.is_streaming);
                assert_eq!(context.available_width, 42);
                Ok(Some(format!("{text} one")))
            }),
            Rc::new(|_, _| Err("extension failed".into())),
            Rc::new(|_, _| Ok(None)),
            Rc::new(|text, _| Ok(Some(format!("{text} two")))),
        ],
    );
    assert_eq!(transform("start", 42), "start one two");
}
#[test]
fn user_and_branch_cards_match_pinned_output_at_multiple_widths() {
    use maho_interactive::components::{
        branch_summary_message::BranchSummaryMessageComponent,
        markdown_transform::get_markdown_theme, user_message::UserMessageComponent,
    };
    for case in fixture()["messages"].as_array().expect("messages") {
        let width = usize::try_from(case["width"].as_u64().expect("width")).expect("width fits");
        let text = case["text"].as_str().unwrap_or_default().to_owned();
        let actual = if case["kind"] == "user" {
            UserMessageComponent::new(text, theme(), get_markdown_theme(&theme()), 1, Vec::new())
                .render(width)
        } else if case["kind"] == "branch" {
            let mut component = BranchSummaryMessageComponent::new(
                text,
                theme(),
                get_markdown_theme(&theme()),
                String::new(),
            );
            component.set_expanded(case["expanded"].as_bool().expect("expanded"));
            component.render(width)
        } else if case["kind"] == "compaction" {
            let mut component = maho_interactive::components::compaction_summary_message::CompactionSummaryMessageComponent::new(case["message"].clone(), theme(), get_markdown_theme(&theme()), String::new());
            component.set_expanded(case["expanded"].as_bool().expect("expanded"));
            component.render(width)
        } else {
            use maho_interactive::components::skill_invocation_message::{
                InvokedSkill, SkillInvocationMessageComponent,
            };
            let skills = case["skills"]
                .as_array()
                .expect("skills")
                .iter()
                .map(|skill| InvokedSkill {
                    name: skill["name"].as_str().expect("name").into(),
                    content: skill["content"].as_str().expect("content").into(),
                })
                .collect();
            let mut component = SkillInvocationMessageComponent::new(
                skills,
                theme(),
                get_markdown_theme(&theme()),
                String::new(),
            );
            component.set_expanded(case["expanded"].as_bool().expect("expanded"));
            component.render(width)
        };
        assert_eq!(
            serde_json::json!(actual),
            case["lines"],
            "{} at {width}",
            case["kind"]
        );
    }
}
