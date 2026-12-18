#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use device_service_core::local_api::access::{
    EntryKind, SOCKET_FILE, UNIX_ENDPOINT, ensure_private_dir, posix_secure_file, write_token,
};
use device_service_core::local_api::chunking::blob_events;
use device_service_core::local_api::framing::encode_line;
use device_service_core::local_api::limits::sha256_hex;
use device_service_core::local_api::proof::{
    client_proof, mint_nonce, proof_matches, server_proof,
};
use device_service_core::local_api::protocol::{
    ClientInfo, Welcome, error_response, event_message, ok_response,
};
use device_service_core::local_api::{ConnectOptions, LocalApiError};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::task::JoinHandle;

#[derive(Clone, Copy)]
pub(crate) enum Prove {
    ThisBootToken,
    StaleToken,
}

pub(crate) fn private_state_dir() -> (tempfile::TempDir, PathBuf, Vec<u8>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("device-service");
    ensure_private_dir(&state_dir).expect("private dir");
    let token = write_token(&state_dir).expect("token");
    (dir, state_dir, token)
}

/// A minimal owner: proves with `prove`, checks the client proof, answers `status.get`, and returns
/// every line the client sent.
pub(crate) fn fake_owner(
    state_dir: &Path,
    token: Vec<u8>,
    prove: Prove,
    service_version: &'static str,
) -> JoinHandle<Vec<Value>> {
    let socket = state_dir.join(SOCKET_FILE);
    let listener = UnixListener::bind(&socket).expect("bind");
    posix_secure_file(&socket, EntryKind::Socket).expect("private socket");
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut seen = Vec::new();
        let mut endpoints = BTreeSet::new();
        let hello_line = lines.next_line().await.expect("read").expect("hello");
        let hello: Value = serde_json::from_str(&hello_line).expect("json");
        seen.push(hello.clone());
        let proving = match prove {
            Prove::ThisBootToken => token.clone(),
            Prove::StaleToken => vec![0x42; 32],
        };
        let client_nonce = hello["client_nonce"].as_str().expect("client nonce");
        let server_nonce = mint_nonce().expect("nonce");
        let welcome = Welcome {
            v: 1,
            service_version: service_version.into(),
            owner: "service".into(),
            server_proof: server_proof(&proving, client_nonce, UNIX_ENDPOINT).expect("proof"),
            server_nonce: server_nonce.clone(),
            capabilities: vec!["sessions".into(), "devices".into()],
            state: json!({ "state": "connected" }),
        };
        let line = encode_line(&welcome.to_message()).expect("line");
        write.write_all(&line).await.expect("write");
        while let Ok(Some(line)) = lines.next_line().await {
            let request: Value = serde_json::from_str(&line).expect("json");
            seen.push(request.clone());
            let id = request["id"].as_str().unwrap_or_default().to_owned();
            let answer = match request["type"].as_str() {
                Some("authenticate") => {
                    let expected =
                        client_proof(&token, &server_nonce, UNIX_ENDPOINT).expect("proof");
                    let offered = request["client_proof"].as_str().unwrap_or_default();
                    if proof_matches(&expected, offered) {
                        ok_response(&id, json!({}))
                    } else {
                        error_response(
                            &id,
                            &LocalApiError::new("client_proof_invalid", "wrong proof"),
                        )
                    }
                }
                Some("status.get") => {
                    let mut status = json!({
                        "state": "connected",
                        "since_ms": 1,
                        "device": null,
                        "origin_configured": true,
                        "enabled": true,
                    });
                    if request["sign_in_reason"] == true {
                        status["detail"] = json!({ "sign_in_reason": "credential_expired" });
                    }
                    ok_response(&id, status)
                }
                Some("endpoints.register") => {
                    endpoints.insert(request["agent_dir"].as_str().expect("agent_dir").to_owned());
                    ok_response(&id, json!({}))
                }
                Some("endpoints.unregister") => {
                    endpoints.remove(request["agent_dir"].as_str().expect("agent_dir"));
                    ok_response(&id, json!({}))
                }
                Some("endpoints.list") if service_version == "0.1.34" => {
                    error_response(&id, &LocalApiError::new("unknown_type", "unknown request"))
                }
                Some("endpoints.list") => ok_response(
                    &id,
                    json!({ "agent_dirs": endpoints.iter().collect::<Vec<_>>() }),
                ),
                Some("machine.batch") if request["device"] == "close" => {
                    let answer = ok_response(&id, json!({ "batch_id": "batch" }));
                    write
                        .write_all(&encode_line(&answer).expect("response"))
                        .await
                        .expect("send response");
                    break;
                }
                Some("machine.batch") => {
                    if request["device"] == "missing" {
                        error_response(&id, &LocalApiError::new("peer_not_found", "no such device"))
                    } else {
                        let op = &request["ops"][0];
                        let response = match request["device"].as_str() {
                            Some("refused") => json!({
                                "state": "refused",
                                "error": { "code": "inbox_unavailable", "message": "no inbox" }
                            }),
                            Some("uncertain") => json!({
                                "state": "timed_out",
                                "error": { "code": "timeout", "message": "late", "uncertain": true }
                            }),
                            _ if request["device"] == "peer"
                                && request["ops"].as_array().is_some_and(|ops| ops.len() == 1)
                                && op["op_id"].as_str().is_some_and(|id| {
                                    device_service_core::local_api::proof::decoded_bytes(
                                        id, 16, "op id",
                                    )
                                    .is_ok()
                                })
                                && op["op"] == "mesh.message"
                                && op["args"]["topic"] == "chat"
                                && op["args"]["body"] == json!({ "text": "hi" }) =>
                            {
                                json!({
                                    "state": "applied",
                                    "response": {
                                        "accepted": true,
                                        "seq": 7,
                                        "inboxPath": "/remote/inbox/chat.jsonl"
                                    }
                                })
                            }
                            _ => json!({
                                "state": "refused",
                                "error": { "code": "invalid_request", "message": "wrong operation" }
                            }),
                        };
                        let event = event_message(
                            "machine.op_result",
                            json!({ "op_id": op["op_id"], "response": response }),
                        );
                        write
                            .write_all(&encode_line(&event).expect("event"))
                            .await
                            .expect("send event");
                        ok_response(&id, json!({ "batch_id": "batch" }))
                    }
                }
                Some("sessions.list") if request["filter"]["device"] == "stall" => {
                    let answer = ok_response(&id, json!({ "query_id": "query-stall" }));
                    let started = event_message("test.listing_started", json!({}));
                    for line in [answer, started] {
                        write
                            .write_all(&encode_line(&line).expect("line"))
                            .await
                            .expect("write");
                    }
                    continue;
                }
                Some("sessions.list") => {
                    let query_id = "query-list";
                    let mut round = json!({ "query_id": query_id, "state": "done", "devices": { "dev-1": "answered" } });
                    if request["unlisted"] == true {
                        round["unlisted"] = json!({ "dev-1": 3 });
                    }
                    let lines = [
                        ok_response(&id, json!({ "query_id": query_id })),
                        event_message(
                            "sessions.listing_begin",
                            json!({ "query_id": query_id, "revision": 1 }),
                        ),
                        event_message(
                            "sessions.listing_end",
                            json!({ "query_id": query_id, "revision": 1, "incomplete": [] }),
                        ),
                        event_message("sessions.round", round),
                    ];
                    for line in lines {
                        write
                            .write_all(&encode_line(&line).expect("line"))
                            .await
                            .expect("write");
                    }
                    continue;
                }
                Some("session.read") if request["attach"] == "stall" => {
                    let answer = ok_response(&id, json!({ "query_id": "query-1" }));
                    let started = event_message("test.read_started", json!({}));
                    write
                        .write_all(&encode_line(&answer).expect("response"))
                        .await
                        .expect("response");
                    write
                        .write_all(&encode_line(&started).expect("event"))
                        .await
                        .expect("event");
                    continue;
                }
                Some("session.read") => {
                    let attach = request["attach"].as_str().expect("attach");
                    let data = serde_json::to_vec(&json!({ "text": "large" })).expect("JSON");
                    let digest = sha256_hex(&data);
                    let reference_digest = if attach == "mismatch" {
                        "wrong"
                    } else {
                        &digest
                    };
                    let page = event_message(
                        "session.read_result",
                        json!({
                            "attach": attach,
                            "query_id": "query-1",
                            "entries": [
                                { "kind": "entry", "entry_id": "one", "entry": { "text": "small" } },
                                { "kind": "entry_ref", "entry_id": "two", "bytes": data.len(), "sha256": reference_digest },
                                { "kind": "entry_ref", "entry_id": "three", "bytes": 9999, "sha256": "unused" }
                            ],
                            "next_before": "older"
                        }),
                    );
                    write
                        .write_all(&encode_line(&page).expect("page"))
                        .await
                        .expect("page");
                    let target = json!({ "of": "entry", "position": { "query_id": "query-1", "entry_id": "two" } });
                    for event in blob_events(attach, "blob-1", &target, &data) {
                        write
                            .write_all(&encode_line(&event).expect("blob"))
                            .await
                            .expect("blob");
                    }
                    let too_large = event_message(
                        "session.blob_abort",
                        json!({
                            "attach": attach,
                            "id": "blob-2",
                            "reason": "too_large",
                            "query_id": "query-1",
                            "entry_id": "three"
                        }),
                    );
                    write
                        .write_all(&encode_line(&too_large).expect("abort"))
                        .await
                        .expect("abort");
                    ok_response(&id, json!({ "query_id": "query-1" }))
                }
                _ => error_response(&id, &LocalApiError::new("unknown_type", "unknown request")),
            };
            let line = encode_line(&answer).expect("line");
            if write.write_all(&line).await.is_err() {
                break;
            }
        }
        seen
    })
}

pub(crate) fn options(state_dir: &Path) -> ConnectOptions {
    ConnectOptions::new(state_dir, ClientInfo::cli("0.0.0"))
}
