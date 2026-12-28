//! senpi#5086: the Anthropic Messages session-affinity header carries `session_affinity_key` when one is
//! set, the session id otherwise, and nothing when caching is off.

use crate::anthropic_common::{final_text_sse, harness_haiku};
use maho_ai::api::anthropic_messages;
use maho_ai::model::ModelCompat;
use maho_ai::types::{CacheRetention, Context, StopReason, StreamOptions};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Runs one request against a local server and returns its (`x-session-affinity`, `x-session-id`) headers.
async fn affinity_headers(
    compat: Value,
    session_affinity_key: Option<&str>,
    cache_retention: CacheRetention,
) -> (Option<String>, Option<String>) {
    let captured = Arc::new(Mutex::new(Vec::<axum::http::HeaderMap>::new()));
    let requests = Arc::clone(&captured);
    let router = axum::Router::new().fallback(axum::routing::post(
        move |headers: axum::http::HeaderMap, _body: axum::body::Bytes| {
            let requests = Arc::clone(&requests);
            async move {
                requests.lock().expect("requests").push(headers);
                ([("content-type", "text/event-stream")], final_text_sse())
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("server");
    });

    let mut model = harness_haiku().clone();
    model.base_url = format!("http://{address}");
    model.compat = Some(ModelCompat(
        compat.as_object().expect("compat object").clone(),
    ));
    let mut options = StreamOptions {
        session_id: Some("raw-session-id".into()),
        session_affinity_key: session_affinity_key.map(str::to_owned),
        cache_retention: Some(cache_retention),
        ..Default::default()
    };
    options.request.api_key = Some("test-key".into());
    options.request.max_retries = Some(0);
    let message = tokio::time::timeout(
        Duration::from_secs(10),
        anthropic_messages::stream(&model, &Context::default(), Some(options)).result(),
    )
    .await
    .expect("stream settles within the bound")
    .expect("stream result");
    server.abort();
    assert_eq!(message.stop_reason, StopReason::Stop);

    let requests = captured.lock().expect("requests");
    assert_eq!(requests.len(), 1);
    let header = |name: &str| {
        requests[0]
            .get(name)
            .map(|value| value.to_str().expect("ascii header").to_owned())
    };
    (header("x-session-affinity"), header("x-session-id"))
}

#[tokio::test]
async fn affinity_header_prefers_the_affinity_key_over_the_session_id() {
    let enabled = json!({ "sendSessionAffinityHeaders": true });
    assert_eq!(
        affinity_headers(enabled.clone(), Some("hashed-key"), CacheRetention::Short).await,
        (Some("hashed-key".into()), None)
    );
    assert_eq!(
        affinity_headers(enabled, None, CacheRetention::Short).await,
        (Some("raw-session-id".into()), None)
    );
}

#[tokio::test]
async fn openrouter_affinity_header_carries_the_affinity_key() {
    let compat = json!({
        "sendSessionAffinityHeaders": true,
        "sessionAffinityFormat": "openrouter"
    });
    assert_eq!(
        affinity_headers(compat, Some("hashed-key"), CacheRetention::Short).await,
        (None, Some("hashed-key".into()))
    );
}

#[tokio::test]
async fn affinity_key_is_not_sent_without_caching_or_without_the_compat_flag() {
    for (enabled, retention) in [(true, CacheRetention::None), (false, CacheRetention::Short)] {
        assert_eq!(
            affinity_headers(
                json!({ "sendSessionAffinityHeaders": enabled }),
                Some("hashed-key"),
                retention
            )
            .await,
            (None, None)
        );
    }
}
