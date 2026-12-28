use super::*;

#[test]
fn sse_frames_support_multiline_data_and_ignore_keepalives_and_done() {
    let event = parse_sse_event(": keepalive\nevent: step.delta\ndata: {\ndata: \"event_type\":\"step.delta\",\ndata: \"index\":2,\ndata: \"delta\":{\"type\":\"text\",\"text\":\"ok\"}}\n")
        .expect("valid SSE JSON")
        .expect("data frame");
    assert_eq!(event["event_type"], "step.delta");
    assert_eq!(event["index"], 2);
    assert_eq!(event["delta"]["text"], "ok");
    assert!(
        parse_sse_event(": keepalive\n")
            .expect("comment frame")
            .is_none()
    );
    assert!(
        parse_sse_event("data: [DONE]\n")
            .expect("done frame")
            .is_none()
    );
}

#[test]
fn step_converter_accumulates_split_nested_arguments_and_settles_open_calls() {
    let model =
        crate::models_generated::get_builtin_model("google", "gemini-2.5-flash").expect("model");
    let mut output = create_output(model);
    let sink = AssistantMessageEventStream::with_capture_blocks(true);
    let fragments = [
        r#"{"path":"src/lib.rs","edits":[{"old":"hel"#,
        r#"lo","new":"bye"}"#,
        r#"],"nested":{"ok":true,"count":2}}"#,
    ];
    {
        let mut converter = StepConverter::new(model, &mut output, &sink);
        converter
            .handle(&serde_json::json!({
                "event_type": "step.start",
                "index": 0,
                "step": {"type": "function_call", "id": "call_1", "name": "edit"}
            }))
            .expect("start");
        for arguments in fragments {
            converter
                .handle(&serde_json::json!({
                    "event_type": "step.delta",
                    "index": 0,
                    "delta": {"type": "arguments_delta", "arguments": arguments}
                }))
                .expect("delta");
        }
        converter
            .handle(&serde_json::json!({"event_type": "step.stop", "index": 0}))
            .expect("stop");
        // A call that never receives `step.stop` keeps its arguments and is settled at turn end.
        converter
            .handle(&serde_json::json!({
                "event_type": "step.start",
                "index": 1,
                "step": {"type": "function_call", "id": "call_2", "name": "search"}
            }))
            .expect("open start");
        for arguments in [r#"{"query":"ru"#, r#"st","filters":{"lang":"en"}}"#] {
            converter
                .handle(&serde_json::json!({
                    "event_type": "step.delta",
                    "index": 1,
                    "delta": {"type": "arguments_delta", "arguments": arguments}
                }))
                .expect("open delta");
        }
        converter.settle_open_tool_calls();
    }
    let events = sink.queue();
    let partial = events
        .iter()
        .filter_map(|event| match event {
            AssistantMessageEvent::ToolcallDelta {
                content_index: 0,
                partial,
                ..
            } => Some(partial),
            _ => None,
        })
        .nth(1)
        .expect("second partial delta");
    let Some(ContentBlock::ToolCall(call)) = partial.content.first() else {
        panic!("expected tool call block in partial");
    };
    assert_eq!(
        call.arguments,
        crate::utils::json_parse::parse_streaming_json(Some(&format!(
            "{}{}",
            fragments[0], fragments[1]
        )))
        .as_object()
        .cloned()
        .unwrap_or_default()
    );
    let Some(ContentBlock::ToolCall(call)) = output.content.first() else {
        panic!("expected first tool call block");
    };
    assert_eq!(
        call.arguments,
        serde_json::json!({
            "path": "src/lib.rs",
            "edits": [{"old": "hello", "new": "bye"}],
            "nested": {"ok": true, "count": 2}
        })
        .as_object()
        .cloned()
        .unwrap_or_default()
    );
    let Some(ContentBlock::ToolCall(call)) = output.content.get(1) else {
        panic!("expected second tool call block");
    };
    assert_eq!(
        call.arguments,
        serde_json::json!({"query": "rust", "filters": {"lang": "en"}})
            .as_object()
            .cloned()
            .unwrap_or_default()
    );
}

async fn tool_events(fragments: &[&str], ending: &[Value]) -> Vec<AssistantMessageEvent> {
    use crate::utils::capture_test_server::{FixtureServer, fixture_context, sse_data};

    let mut frames = vec![json!({
        "event_type": "step.start", "index": 0,
        "step": {"type": "function_call", "id": "call_1", "name": "edit"}
    })];
    frames.extend(fragments.iter().map(|arguments| {
        json!({
            "event_type": "step.delta", "index": 0,
            "delta": {"type": "arguments_delta", "arguments": arguments}
        })
    }));
    frames.extend_from_slice(ending);
    let server = FixtureServer::start("text/event-stream", sse_data(&frames, false)).await;
    let mut model = crate::models_generated::get_builtin_model("google", "gemini-2.5-flash")
        .expect("model")
        .clone();
    model.base_url = server.origin.clone();
    model.headers = Some([("Authorization".into(), "fixture".into())].into());
    let response = stream(&model, &fixture_context(), None);
    tokio::time::timeout(std::time::Duration::from_secs(10), response.collect())
        .await
        .expect("stream timeout")
        .expect("stream events")
}

fn only_call(message: &AssistantMessage) -> &ToolCall {
    let [ContentBlock::ToolCall(call)] = message.content.as_slice() else {
        panic!("expected one tool call");
    };
    call
}

#[tokio::test]
async fn excessive_depth_rejects_the_call_with_or_without_step_stop() {
    let raw = format!(
        r#"{{"items":{}0{},"dryRun":true}}"#,
        "[".repeat(160),
        "]".repeat(160)
    );
    let done = json!({"event_type": "interaction.completed", "interaction": {"status": "requires_action"}});
    for ending in [
        vec![done.clone()],
        vec![json!({"event_type": "step.stop", "index": 0}), done],
    ] {
        let events = tool_events(&[&raw], &ending).await;
        let [
            ..,
            AssistantMessageEvent::ToolcallEnd {
                tool_call, partial, ..
            },
            AssistantMessageEvent::Done { message, .. },
        ] = events.as_slice()
        else {
            panic!("expected settled call before done");
        };
        assert!(tool_call.arguments.is_empty());
        assert_eq!(tool_call.incomplete, Some(true));
        assert!(tool_call.error_message.is_some());
        assert_eq!(only_call(partial), tool_call);
        assert_eq!(only_call(message), tool_call);
    }
}

#[test]
fn every_truncated_prefix_settles_like_the_full_parser() {
    let model =
        crate::models_generated::get_builtin_model("google", "gemini-2.5-flash").expect("model");
    let raw = r#"{"n":1E+2,"s":"a\u0041","n":3,"items":[{"ok":false}]}"#;
    for end in 1..=raw.len() {
        let prefix = &raw[..end];
        let expected = crate::utils::json_parse::parse_streaming_json(Some(prefix));
        for explicit_stop in [false, true] {
            let mut output = create_output(model);
            let sink = AssistantMessageEventStream::with_capture_blocks(true);
            let mut converter = StepConverter::new(model, &mut output, &sink);
            converter.start(
                0,
                &json!({"type": "function_call", "id": "call_1", "name": "edit"}),
            );
            converter.delta(0, &json!({"type": "arguments_delta", "arguments": prefix}));
            if explicit_stop {
                converter.stop(0);
            }
            converter.settle_open_tool_calls();
            let events = sink.queue();
            let partial = match events.last() {
                Some(
                    AssistantMessageEvent::ToolcallDelta { partial, .. }
                    | AssistantMessageEvent::ToolcallEnd { partial, .. },
                ) => partial,
                _ => panic!("expected tool update"),
            };
            assert_eq!(
                &only_call(&output).arguments,
                expected.as_object().expect("object"),
                "{prefix}"
            );
            assert_eq!(only_call(partial), only_call(&output), "{prefix}");
        }
    }
}

#[tokio::test]
async fn large_arguments_publish_the_small_last_delta_before_done_error_or_eof() {
    let note = "x".repeat(9_000);
    let first = format!(r#"{{"note":"{note}","#);
    let last = r#""dryRun":true}"#;
    let done = json!({"event_type": "interaction.completed", "interaction": {"status": "requires_action"}});
    for ending in [
        vec![done.clone()],
        vec![json!({"event_type": "step.stop", "index": 0}), done],
        vec![json!({"event_type": "error", "error": {"code": 500, "message": "failed"}})],
        vec![],
    ] {
        let events = tool_events(&[&first, last], &ending).await;
        let mut deltas = events.iter().filter_map(|event| match event {
            AssistantMessageEvent::ToolcallDelta { delta, partial, .. } => {
                Some((delta, only_call(partial)))
            }
            _ => None,
        });
        let (delta, before) = deltas.next().expect("large delta");
        assert_eq!(delta, &first);
        assert_eq!(
            Value::Object(before.arguments.clone()),
            json!({"note": note})
        );
        let (delta, after) = deltas.next().expect("small delta");
        assert_eq!(delta, last);
        assert_eq!(
            Value::Object(after.arguments.clone()),
            json!({"note": note, "dryRun": true})
        );
        assert_eq!(after.incomplete, None);
        assert_eq!(after.error_message, None);
        assert!(deltas.next().is_none());
        let completed = ending
            .last()
            .is_some_and(|event| event["event_type"] == "interaction.completed");
        let terminal = match events.last() {
            Some(AssistantMessageEvent::Done { message, .. }) if completed => message,
            Some(AssistantMessageEvent::Error { error, .. }) if !completed => error,
            _ => panic!("unexpected terminal event"),
        };
        assert_eq!(only_call(terminal), after);
    }
}

#[test]
fn request_is_stateless_and_omits_empty_optional_fields() {
    let model =
        crate::models_generated::get_builtin_model("google", "gemini-2.5-flash").expect("model");
    let context = TranscriptContext {
        messages: vec![Message::User(crate::types::UserMessage {
            content: crate::types::UserContent::Text("hello".into()),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })],
        active_tool_names: None,
    };
    let request = build_request(model, &context, &StreamOptions::default()).expect("request");
    assert_eq!(request["model"], model.id);
    assert_eq!(request["store"], false);
    assert_eq!(request["stream"], true);
    assert_eq!(request["input"][0]["type"], "user_input");
    assert!(request.get("tools").is_none());
    assert!(request.get("generation_config").is_none());
}
