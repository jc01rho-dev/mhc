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
