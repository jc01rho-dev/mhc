//! Ports of senpi `test/openai-responses-media.test.ts` (3c46189417): native audio and hosted
//! video on the OpenAI Responses Astra rows, plus the catalog input those tests select on.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures::StreamExt;
use maho_ai::api::openai_responses;
use maho_ai::api::openai_responses_shared::{
    ConvertResponsesMessagesOptions, convert_responses_messages,
};
use maho_ai::types::{
    AssistantMessageEvent, AudioContent, ContentBlock, Context, InputModality, Message, Model,
    ProviderRequestOptions, StopReason, StreamOptions, TextContent, ToolResultMessage, UserContent,
    UserMessage, VideoContent,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

fn builtin(provider: &str, id: &str) -> Model {
    maho_ai::models_generated::get_builtin_model(provider, id)
        .unwrap_or_else(|error| panic!("{provider}/{id}: {error}"))
        .clone()
}

type UploadedFile = (String, Vec<u8>);

#[derive(Clone, Default)]
struct MediaState {
    uploads: Arc<Mutex<Vec<UploadedFile>>>,
    payload: Arc<Mutex<Option<Value>>>,
}

async fn handle_files(
    State(state): State<MediaState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    state
        .uploads
        .lock()
        .expect("uploads lock")
        .push((content_type, body.to_vec()));
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        json!({ "id": "file-test" }).to_string(),
    )
        .into_response()
}

async fn handle_responses(State(state): State<MediaState>, body: Bytes) -> Response {
    let value: Value = serde_json::from_slice(&body).expect("responses json");
    *state.payload.lock().expect("payload lock") = Some(value);
    let done = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_media",
            "status": "completed",
            "output": [],
            "usage": {"input_tokens": 0, "output_tokens": 0, "total_tokens": 0, "input_tokens_details": {"cached_tokens": 0}},
        },
    });
    let sse = format!("data: {done}\n\ndata: [DONE]\n\n");
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        sse,
    )
        .into_response()
}

async fn start(state: MediaState) -> (String, MediaState) {
    let app = Router::new()
        .route("/v1/files", post(handle_files))
        .route("/v1/responses", post(handle_responses))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), state)
}

async fn start_stalled_upload() -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    tokio::task::JoinHandle<()>,
) {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started_tx)));
    let app = Router::new().route(
        "/v1/files",
        post(move || {
            let started = Arc::clone(&started);
            async move {
                let first = futures::stream::once(async move {
                    if let Some(sender) = started.lock().expect("started lock").take() {
                        sender.send(()).expect("body signal receiver");
                    }
                    Ok::<_, std::io::Error>(Bytes::from_static(b"{"))
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from_stream(
                        first.chain(futures::stream::pending()),
                    ))
                    .expect("stream response")
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{addr}/v1"), started_rx, server)
}

fn video_context() -> Context {
    Context {
        messages: vec![Message::User(UserMessage {
            content: UserContent::Blocks(vec![ContentBlock::Video(VideoContent {
                data: "BAUG".into(),
                mime_type: "video/mp4".into(),
            })]),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })],
        ..Default::default()
    }
}

#[tokio::test]
async fn abort_interrupts_a_stalled_upload_response_body() {
    let (base_url, started, server) = start_stalled_upload().await;
    let mut model = builtin("openai", "gpt-6.3-astra");
    model.base_url = base_url;
    let controller = maho_ai::utils::abort::AbortController::new();
    let options = StreamOptions {
        request: ProviderRequestOptions {
            api_key: Some("dummy".into()),
            timeout_ms: Some(30_000),
            signal: Some(controller.signal()),
            ..Default::default()
        },
        ..Default::default()
    };
    let stream = openai_responses::stream(&model, &video_context(), Some(options));
    tokio::time::timeout(Duration::from_secs(10), started)
        .await
        .expect("response body started")
        .expect("body signal");
    controller.abort(None);
    let events = tokio::time::timeout(Duration::from_secs(10), stream.collect())
        .await
        .expect("aborted stream settles")
        .expect("collect stream");
    let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else {
        panic!("expected an aborted error event: {events:?}");
    };
    assert_eq!(error.stop_reason, StopReason::Aborted);
    assert_eq!(error.error_message.as_deref(), Some("Request was aborted"));
    server.abort();
}

#[tokio::test]
async fn timeout_interrupts_a_stalled_upload_response_body() {
    let (base_url, started, server) = start_stalled_upload().await;
    let mut model = builtin("openai", "gpt-6.3-astra");
    model.base_url = base_url;
    let options = StreamOptions {
        request: ProviderRequestOptions {
            api_key: Some("dummy".into()),
            timeout_ms: Some(5_000),
            ..Default::default()
        },
        ..Default::default()
    };
    let stream = openai_responses::stream(&model, &video_context(), Some(options));
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .expect("response body started before request timeout")
        .expect("body signal");
    let events = tokio::time::timeout(Duration::from_secs(10), stream.collect())
        .await
        .expect("timed-out stream settles")
        .expect("collect stream");
    let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else {
        panic!("expected a timeout error event: {events:?}");
    };
    assert_eq!(error.stop_reason, StopReason::Error);
    assert_eq!(error.error_message.as_deref(), Some("Request timed out."));
    server.abort();
}

#[test]
fn openai_gpt_6_3_astra_rows_declare_audio_and_video_input() {
    for id in ["gpt-6.3-astra", "gpt-6.3-astra-fast"] {
        let model = builtin("openai", id);
        for modality in [
            InputModality::Text,
            InputModality::Image,
            InputModality::Audio,
            InputModality::Video,
        ] {
            assert!(model.input.contains(&modality), "{id}: {:?}", model.input);
        }
    }
    for provider in [
        "chatgpt-subscription",
        "github-copilot",
        "azure-openai-responses",
        "cloudflare-ai-gateway",
    ] {
        let model = builtin(provider, "gpt-6.3-astra");
        assert!(
            !model.input.contains(&InputModality::Audio)
                && !model.input.contains(&InputModality::Video),
            "{provider}: {:?}",
            model.input
        );
    }
}

// #8834: the Responses API accepts these parts in user content, not function_call_output.
#[test]
fn counts_video_turns_for_compaction_before_upload_without_leaking_video_bytes() {
    let model = builtin("openai", "gpt-6.3-astra");
    let context = Context {
        messages: vec![Message::User(UserMessage {
            content: UserContent::Blocks(vec![ContentBlock::Video(VideoContent {
                data: "BAUG".into(),
                mime_type: "video/mp4".into(),
            })]),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        })],
        ..Default::default()
    };
    let baseline = convert_responses_messages(
        &model,
        &context,
        &Default::default(),
        &ConvertResponsesMessagesOptions {
            seal_context_provenance: Some(true),
            ..Default::default()
        },
    )
    .expect("convert");
    assert_eq!(
        baseline,
        vec![json!({
            "role": "user",
            "content": [{ "type": "input_text", "text": "(video attachment)" }],
        })]
    );
    let serialized = serde_json::to_string(&baseline).expect("serialize");
    assert!(!serialized.contains("BAUG"));
}

#[tokio::test]
async fn uploads_original_video_and_sends_user_and_tool_result_media_as_native_parts() {
    for role in ["user", "toolResult"] {
        let id = if role == "user" {
            "gpt-6.3-astra"
        } else {
            "gpt-6.3-astra-fast"
        };
        let mut model = builtin("openai", id);
        let (base_url, state) = start(MediaState::default()).await;
        model.base_url = base_url;
        let content = || {
            vec![
                ContentBlock::Text(TextContent {
                    text: "inspect".into(),
                    ..Default::default()
                }),
                ContentBlock::Audio(AudioContent {
                    data: "AQID".into(),
                    mime_type: "audio/wav".into(),
                }),
                ContentBlock::Video(VideoContent {
                    data: "BAUG".into(),
                    mime_type: "video/mp4".into(),
                }),
            ]
        };
        let message = if role == "user" {
            Message::User(UserMessage {
                content: UserContent::Blocks(content()),
                timestamp: 1,
                client_message_id: None,
                client_turn_id: None,
                details: None,
                prompt_cache_breakpoint: None,
            })
        } else {
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "abc".into(),
                tool_name: "read".into(),
                content: content(),
                details: None,
                usage: None,
                nested_calls: None,
                added_tool_names: None,
                is_error: false,
                timestamp: 1,
            })
        };
        let context = Context {
            messages: vec![message],
            ..Default::default()
        };
        let options = StreamOptions {
            request: ProviderRequestOptions {
                api_key: Some("dummy".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let stream = openai_responses::stream(&model, &context, Some(options));
        let events = tokio::time::timeout(Duration::from_secs(30), stream.collect())
            .await
            .unwrap_or_else(|_| panic!("{role}: stream settles within the bound"))
            .unwrap_or_else(|error| panic!("{role}: stream collected: {}", error.message));
        let last = events
            .last()
            .unwrap_or_else(|| panic!("{role}: terminal event"));
        assert!(
            matches!(last, AssistantMessageEvent::Done { .. }),
            "{role}: {last:?}"
        );

        let uploads = state.uploads.lock().expect("uploads lock").clone();
        assert_eq!(uploads.len(), 1, "{role}: one upload");
        let (content_type, body) = &uploads[0];
        assert!(
            content_type.starts_with("multipart/form-data; boundary="),
            "{role}: {content_type}"
        );
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("multipart boundary");
        assert_ne!(boundary, "maho-ai-openai-responses-boundary");
        let body_text = String::from_utf8_lossy(body);
        assert!(body_text.starts_with(&format!("--{boundary}\r\n")));
        assert!(body_text.ends_with(&format!("--{boundary}--\r\n")));
        assert!(
            body_text.contains("name=\"purpose\"\r\n\r\nuser_data\r\n"),
            "{role}: {body_text}"
        );
        assert!(
            body_text.contains("name=\"expires_after[anchor]\"\r\n\r\ncreated_at\r\n"),
            "{role}: {body_text}"
        );
        assert!(
            body_text.contains("name=\"expires_after[seconds]\"\r\n\r\n3600\r\n"),
            "{role}: {body_text}"
        );
        assert!(
            body_text.contains("name=\"file\"; filename=\"video.mp4\""),
            "{role}: {body_text}"
        );
        assert!(
            body_text.contains("Content-Type: video/mp4\r\n"),
            "{role}: {body_text}"
        );
        assert!(
            body.windows(3)
                .any(|window| window.iter().copied().eq([4u8, 5, 6])),
            "{role}: uploaded video bytes"
        );

        let payload = state
            .payload
            .lock()
            .expect("payload lock")
            .clone()
            .unwrap_or_else(|| panic!("{role}: payload captured"));
        let tools = payload["tools"].as_array().expect("tools");
        assert!(
            tools.contains(&json!({ "type": "video_read", "execution": "server" })),
            "{role}: {tools:?}"
        );
        let parts = vec![
            json!({ "type": "input_audio", "audio_url": "data:audio/wav;base64,AQID" }),
            json!({ "type": "input_video_reference", "execution": "server", "file_id": "file-test" }),
        ];
        let input = payload["input"].as_array().expect("input");
        if role == "user" {
            let mut expected = vec![json!({ "type": "input_text", "text": "inspect" })];
            expected.extend(parts);
            assert_eq!(input[0], json!({ "role": "user", "content": expected }));
        } else {
            assert_eq!(
                input[0],
                json!({ "type": "function_call_output", "call_id": "abc", "output": "inspect" })
            );
            assert_eq!(input[1], json!({ "role": "user", "content": parts }));
        }
    }
}
