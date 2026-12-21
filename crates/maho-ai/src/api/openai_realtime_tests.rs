use super::*;
use futures::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

use crate::utils::abort::AbortController;

const BOUND: Duration = Duration::from_secs(10);

async fn next_json(socket: &mut WebSocketStream<TcpStream>) -> Value {
    loop {
        match socket
            .next()
            .await
            .expect("client frame")
            .expect("valid client frame")
        {
            Message::Text(text) => {
                return serde_json::from_str(text.as_str()).expect("client JSON");
            }
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected client frame {other:?}"),
        }
    }
}

async fn send_json(socket: &mut WebSocketStream<TcpStream>, value: Value) {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .expect("server frame");
}

async fn expect_close(socket: &mut WebSocketStream<TcpStream>) {
    loop {
        match socket.next().await {
            Some(Ok(Message::Close(_))) => return,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("expected the client to close the socket, got {other:?}"),
        }
    }
}

fn options(
    address: std::net::SocketAddr,
    signal: Option<AbortSignal>,
    on_event: RealtimeEventHandler,
) -> RealtimeOptions {
    RealtimeOptions {
        model: "gpt-6.3-astra".into(),
        base_url: format!("http://{address}/prefix/v1/"),
        api_key: Some("fixture".into()),
        headers: None,
        instructions: None,
        voice: None,
        manual_turn: false,
        transcription_model: None,
        signal,
        on_event,
    }
}

#[test]
fn the_socket_url_swaps_the_scheme_and_ends_in_realtime_with_the_model() {
    let url = realtime_url("https://example.org/prefix/v1/", "gpt-6.3-astra").expect("url");
    assert_eq!(
        url.as_str(),
        "wss://example.org/prefix/v1/realtime?model=gpt-6.3-astra"
    );
    let url = realtime_url("http://127.0.0.1:9/v1/responses", "m").expect("url");
    assert_eq!(url.as_str(), "ws://127.0.0.1:9/v1/realtime?model=m");
}

#[test]
fn inputs_and_events_keep_the_typescript_wire_shape() {
    let input: RealtimeInput =
        serde_json::from_value(json!({ "type": "function_output", "callId": "c", "text": "t" }))
            .expect("function output input");
    assert_eq!(
        input,
        RealtimeInput::FunctionOutput {
            call_id: "c".into(),
            text: "t".into()
        }
    );
    let input: RealtimeInput =
        serde_json::from_value(json!({ "type": "commit" })).expect("commit input");
    assert_eq!(input, RealtimeInput::Commit);
    let event = RealtimeEvent::Audio {
        data: "AAA=".into(),
        sample_rate: 16_000,
        channels: 1,
        samples_per_channel: None,
        item_id: Some("i".into()),
    };
    assert_eq!(
        serde_json::to_value(&event).expect("audio event JSON"),
        json!({ "type": "audio", "data": "AAA=", "sampleRate": 16000, "channels": 1, "itemId": "i" })
    );
    let event = RealtimeEvent::Handoff {
        handoff_id: "h".into(),
        item_id: "i".into(),
        text: "help".into(),
    };
    assert_eq!(
        serde_json::to_value(&event).expect("handoff event JSON"),
        json!({ "type": "handoff", "handoffId": "h", "itemId": "i", "text": "help" })
    );
}

// senpi#8834: a successful HTTP upgrade can still be followed by invalid_model.
#[allow(clippy::result_large_err)]
#[tokio::test]
async fn rejects_a_provider_refusal_before_readiness_without_changing_the_model() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let (seen_tx, seen_rx) = oneshot::channel::<(String, Option<String>)>();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = tokio_tungstenite::accept_hdr_async(
            stream,
            move |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
                let authorization = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let _ = seen_tx.send((request.uri().to_string(), authorization));
                Ok(response)
            },
        )
        .await
        .expect("handshake");
        let update = next_json(&mut socket).await;
        send_json(
            &mut socket,
            json!({ "type": "error", "error": { "code": "invalid_model", "message": "unsupported" } }),
        )
        .await;
        expect_close(&mut socket).await;
        update
    });
    let ignore: RealtimeEventHandler = Arc::new(|_| {});
    let refused =
        tokio::time::timeout(BOUND, open_realtime_session(options(address, None, ignore)))
            .await
            .expect("bounded setup");
    let Err(message) = refused else {
        panic!("a refusal before readiness must reject the open");
    };
    assert!(message.contains("invalid_model"), "{message}");
    let (uri, authorization) = seen_rx.await.expect("handshake request");
    assert_eq!(uri, "/prefix/v1/realtime?model=gpt-6.3-astra");
    assert_eq!(authorization.as_deref(), Some("Bearer fixture"));
    let update = tokio::time::timeout(BOUND, server)
        .await
        .expect("bounded server")
        .expect("server task");
    assert_eq!(update["type"], "session.update");
}

#[tokio::test]
async fn streams_pcm_both_transcript_directions_and_handoffs_until_abort() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = tokio_tungstenite::accept_async(stream)
            .await
            .expect("handshake");
        let update = next_json(&mut socket).await;
        send_json(&mut socket, json!({ "type": "session.created" })).await;
        send_json(
            &mut socket,
            json!({ "type": "session.updated", "session": { "id": "rt" } }),
        )
        .await;
        let audio = next_json(&mut socket).await;
        for frame in [
            json!({ "type": "conversation.output_audio.delta", "data": "AAA=", "sample_rate": 16000, "channels": 1 }),
            json!({ "type": "response.output_audio.delta", "delta": "AQI=", "item_id": "i" }),
            json!({ "type": "conversation.input_transcript.turn_marked", "transcript": "hello" }),
            json!({ "type": "response.output_audio_transcript.delta", "delta": "hi" }),
            json!({ "type": "conversation.handoff.requested", "handoff_id": "h", "item_id": "i", "input_transcript": "help" }),
        ] {
            send_json(&mut socket, frame).await;
        }
        let handoff = next_json(&mut socket).await;
        expect_close(&mut socket).await;
        (update, audio, handoff)
    });
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let on_event: RealtimeEventHandler = Arc::new(move |event| {
        let _ = events_tx.send(event);
    });
    let controller = AbortController::new();
    let session = tokio::time::timeout(
        BOUND,
        open_realtime_session(options(address, Some(controller.signal()), on_event)),
    )
    .await
    .expect("bounded setup")
    .expect("ready on session.updated");
    session
        .send(RealtimeInput::Audio {
            data: "AAA=".into(),
        })
        .expect("send audio");
    let mut events = Vec::new();
    while !matches!(events.last(), Some(RealtimeEvent::Handoff { .. })) {
        events.push(
            tokio::time::timeout(BOUND, events_rx.recv())
                .await
                .expect("bounded event")
                .expect("event"),
        );
    }
    session
        .send(RealtimeInput::Handoff {
            handoff_id: "h".into(),
            text: "ok".into(),
        })
        .expect("send handoff");
    controller.abort(None);
    assert!(session.send(RealtimeInput::Respond).is_err());
    events.push(
        tokio::time::timeout(BOUND, events_rx.recv())
            .await
            .expect("bounded close")
            .expect("closed event"),
    );
    let (update, audio, handoff) = tokio::time::timeout(BOUND, server)
        .await
        .expect("bounded server")
        .expect("server task");
    assert_eq!(
        update["session"]["audio"]["input"]["format"],
        json!({ "type": "audio/pcm", "rate": 24000 })
    );
    assert_eq!(
        audio,
        json!({ "type": "input_audio_buffer.append", "audio": "AAA=" })
    );
    assert_eq!(
        handoff,
        json!({ "type": "conversation.handoff.append", "handoff_id": "h", "output_text": "ok" })
    );
    assert_eq!(
        events,
        vec![
            RealtimeEvent::Updated {
                session_id: "rt".into()
            },
            RealtimeEvent::Audio {
                data: "AAA=".into(),
                sample_rate: 16_000,
                channels: 1,
                samples_per_channel: None,
                item_id: None,
            },
            RealtimeEvent::Audio {
                data: "AQI=".into(),
                sample_rate: 24_000,
                channels: 1,
                samples_per_channel: None,
                item_id: Some("i".into()),
            },
            RealtimeEvent::InputDone {
                text: "hello".into(),
                item_id: None,
            },
            RealtimeEvent::OutputDelta {
                text: "hi".into(),
                item_id: None,
            },
            RealtimeEvent::Handoff {
                handoff_id: "h".into(),
                item_id: "i".into(),
                text: "help".into(),
            },
            RealtimeEvent::Closed { code: 1000 },
        ]
    );
}

#[tokio::test]
async fn updated_is_delivered_before_open_resolves_so_immediate_close_orders_events() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = tokio_tungstenite::accept_async(stream)
            .await
            .expect("websocket");
        let _ = next_json(&mut socket).await;
        send_json(
            &mut socket,
            json!({ "type": "session.updated", "session": { "id": "rt-order" } }),
        )
        .await;
        expect_close(&mut socket).await;
    });
    let events = Arc::new(Mutex::new(Vec::<RealtimeEvent>::new()));
    let sink = Arc::clone(&events);
    let session = tokio::time::timeout(
        BOUND,
        open_realtime_session(options(
            address,
            None,
            Arc::new(move |event| sink.lock().expect("events").push(event)),
        )),
    )
    .await
    .expect("open within bound")
    .expect("session opens");
    // Closing immediately after open resolves must never overtake the `Updated` event.
    session.close();
    tokio::time::timeout(BOUND, server)
        .await
        .expect("server within bound")
        .expect("server ok");
    let recorded = events.lock().expect("events").clone();
    assert!(
        matches!(recorded.first(), Some(RealtimeEvent::Updated { .. })),
        "{recorded:?}"
    );
    assert!(
        matches!(recorded.last(), Some(RealtimeEvent::Closed { code: 1000 })),
        "{recorded:?}"
    );
}

#[tokio::test]
async fn abort_during_updated_orders_events_and_rejects_open() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = tokio_tungstenite::accept_async(stream)
            .await
            .expect("websocket");
        let _ = next_json(&mut socket).await;
        send_json(
            &mut socket,
            json!({ "type": "session.updated", "session": { "id": "rt-abort-race" } }),
        )
        .await;
        expect_close(&mut socket).await;
    });
    let controller = AbortController::new();
    let abort_on_update = controller.clone();
    let events = Arc::new(Mutex::new(Vec::<RealtimeEvent>::new()));
    let sink = Arc::clone(&events);
    let result = tokio::time::timeout(
        BOUND,
        open_realtime_session(options(
            address,
            Some(controller.signal()),
            Arc::new(move |event| {
                let is_updated = matches!(event, RealtimeEvent::Updated { .. });
                sink.lock().expect("events").push(event);
                if is_updated {
                    abort_on_update.abort(None);
                }
            }),
        )),
    )
    .await
    .expect("open settles within bound");
    assert!(
        result.is_err(),
        "session aborted during Updated must not resolve Ok"
    );
    tokio::time::timeout(BOUND, server)
        .await
        .expect("server within bound")
        .expect("server ok");
    let recorded = events.lock().expect("events").clone();
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert!(
        matches!(recorded[0], RealtimeEvent::Updated { .. }),
        "{recorded:?}"
    );
    assert!(
        matches!(recorded[1], RealtimeEvent::Closed { code: 1000 }),
        "{recorded:?}"
    );
}
