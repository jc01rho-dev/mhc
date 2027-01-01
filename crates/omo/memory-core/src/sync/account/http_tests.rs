// Source: packages/memory-core/src/sync/account/testing/chain-wire-server.test-support.ts.
// Source: packages/memory-core/src/sync/genesis/phrase-gate.test.ts.
use std::rc::Rc;

use serde_json::{Value, json};

use super::{
    PhraseKeyBlocker, PhraseKeyBlockerReason, create_account_http, phrase_key_blockers_of,
};
use crate::sync::{
    contract_version::{SYNC_CAPABILITIES, SYNC_CONTRACT_VERSION, sync_request_headers},
    engine::{
        adapters::http_transport::{
            HttpClient, HttpRequest, HttpResponse, HttpTransportOptions, StreamResponse,
        },
        error::EngineError,
        ports::PortFuture,
    },
};

struct FloorService {
    blockers: Option<Value>,
}

impl HttpClient for FloorService {
    fn send(&self, request: HttpRequest) -> PortFuture<'_, HttpResponse> {
        Box::pin(async move {
            let header = |name: &str| {
                request
                    .headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value.as_str())
            };
            let state =
                request.method == "GET" && request.url == "https://test.invalid/v1/sync/state";
            let join = request.method == "POST"
                && request.url == "https://test.invalid/v1/sync/recovery/join"
                && header("content-type") == Some("application/json");
            let accepted = (state || join)
                && header("authorization") == Some("Bearer test-token")
                && header("omo-contract-version") == Some(SYNC_CONTRACT_VERSION)
                && header("omo-sync-capabilities")
                    .unwrap_or("")
                    .split(',')
                    .map(str::trim)
                    .any(|capability| capability == SYNC_CAPABILITIES);
            let (status, body) = if accepted && state {
                let mut body = json!({
                    "head": {"seq": 7, "link": "link", "keyring_link": "keyring"},
                    "current_epoch": 3,
                    "rotation_pending": false,
                    "accepts_phrase_keys": true
                });
                if let Some(blockers) = &self.blockers {
                    body["phrase_key_blockers"] = blockers.clone();
                }
                (200, body)
            } else if accepted {
                (200, json!({"seq": 8}))
            } else {
                (426, json!({"error":{"code":"client_update_required"}}))
            };
            Ok(HttpResponse {
                status,
                body: body.to_string().into_bytes(),
            })
        })
    }

    fn open_stream(&self, _: HttpRequest) -> PortFuture<'_, StreamResponse> {
        Box::pin(async { Err(EngineError::Network) })
    }
}

#[tokio::test]
async fn account_state_passes_the_service_floor_with_all_required_headers()
-> Result<(), Box<dyn std::error::Error>> {
    let service = Rc::new(FloorService { blockers: None });
    for omitted in [
        "authorization",
        "omo-contract-version",
        "omo-sync-capabilities",
    ] {
        let mut headers = sync_request_headers("test-token");
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case(omitted));
        let response = service
            .send(HttpRequest {
                method: "GET",
                url: "https://test.invalid/v1/sync/state".into(),
                headers,
                body: None,
            })
            .await?;
        assert_eq!(response.status, 426, "{omitted}");
    }

    let http = create_account_http(HttpTransportOptions {
        base_url: "https://test.invalid".into(),
        token: Rc::new(|| Box::pin(async { Ok("test-token".into()) })),
        client: service.clone(),
    });
    let state = http.state().await?.ok_or("state was malformed")?;

    assert_eq!(state.head.seq, 7);
    assert_eq!(state.current_epoch, 3);
    assert!(state.accepts_phrase_keys);
    assert!(state.phrase_key_blockers.is_empty());

    let (status, body) = http
        .send("POST", "/v1/sync/recovery/join", Some(json!({})))
        .await?;
    assert_eq!(status, 200);
    assert_eq!(body["seq"], 8);

    let rejected = create_account_http(HttpTransportOptions {
        base_url: "https://test.invalid".into(),
        token: Rc::new(|| Box::pin(async { Ok("wrong-token".into()) })),
        client: service,
    });
    assert!(matches!(
        rejected.state().await,
        Err(EngineError::Account(error))
            if error.status == 426 && error.code == "client_update_required"
    ));
    Ok(())
}

#[test]
fn blocker_decoder_sanitizes_limits_and_serializes_public_labels() {
    let mut rows = vec![
        Value::Null,
        json!({"label":" \u{200c}\u{200d} "}),
        json!({"label":"\u{001b}\u{202e}\u{200b}"}),
        json!({
            "label":"device\u{200d}name",
            "kind":"cli\u{0007}",
            "platform":"p\u{202e}",
            "lastSyncAt":"\u{200b}",
            "last_sync_at":"fallback",
            "id":"private-id"
        }),
        json!({"label":"second","lastSyncAt":"primary","last_sync_at":"fallback"}),
    ];
    for _ in 0..21 {
        rows.push(json!({"label":"\u{1f4a1}".repeat(121)}));
    }

    let blockers = phrase_key_blockers_of(&Value::Array(rows));

    assert_eq!(blockers.len(), 20);
    assert_eq!(
        blockers[0],
        PhraseKeyBlocker {
            label: "device\u{200d}name".into(),
            kind: "cli".into(),
            platform: "p".into(),
            last_sync_at: "fallback".into(),
            reason: None,
        }
    );
    assert_eq!(blockers[1].last_sync_at, "primary");
    assert_eq!(blockers[2].label.chars().count(), 120);
    let serialized = serde_json::to_value(&blockers[0]).expect("serialize blocker");
    assert_eq!(serialized["lastSyncAt"], "fallback");
    assert!(serialized.get("last_sync_at").is_none());
    assert!(serialized.get("id").is_none());
    assert!(phrase_key_blockers_of(&Value::Null).is_empty());
}

#[tokio::test]
async fn account_state_decodes_the_services_blocker_list() -> Result<(), Box<dyn std::error::Error>>
{
    let service = Rc::new(FloorService {
        blockers: Some(json!([{
            "label": "device\u{202e}",
            "kind": "desktop",
            "platform": "linux",
            "last_sync_at": "recent"
        }])),
    });
    let http = create_account_http(HttpTransportOptions {
        base_url: "https://test.invalid".into(),
        token: Rc::new(|| Box::pin(async { Ok("test-token".into()) })),
        client: service,
    });

    let state = http.state().await?.ok_or("state was malformed")?;

    assert_eq!(
        state.phrase_key_blockers,
        vec![PhraseKeyBlocker {
            label: "device".into(),
            kind: "desktop".into(),
            platform: "linux".into(),
            last_sync_at: "recent".into(),
            reason: None,
        }]
    );
    Ok(())
}

#[test]
fn blocker_decoder_keeps_valid_reasons_and_drops_unknown_ones() {
    let decoded = phrase_key_blockers_of(&json!([
        {
            "label": "A",
            "kind": "cli",
            "platform": "windows",
            "last_sync_at": "2026-11-20T00:00:00.000Z",
            "reason": "never_synced"
        },
        {
            "label": "B",
            "kind": "desktop",
            "platform": "windows",
            "lastSyncAt": "2026-11-20T00:00:00.000Z",
            "reason": "future_reason"
        },
        {
            "label": "C",
            "kind": "desktop",
            "platform": "linux",
            "lastSyncAt": "2026-11-18T00:00:00.000Z",
            "reason": "duplicate_record"
        }
    ]));
    assert_eq!(decoded.len(), 3);
    assert_eq!(decoded[0].reason, Some(PhraseKeyBlockerReason::NeverSynced));
    assert_eq!(decoded[1].reason, None);
    assert_eq!(
        decoded[2].reason,
        Some(PhraseKeyBlockerReason::DuplicateRecord)
    );
}
