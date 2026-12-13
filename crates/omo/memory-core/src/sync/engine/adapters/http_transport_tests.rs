use std::cell::RefCell;

use super::*;

#[test]
fn digests_round_trip_between_hex_and_base64url() {
    let hex_digest = "00ff10abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123";
    let wire = b64url_of_hex(hex_digest);
    assert_eq!(wire.len(), 43);
    assert_eq!(hex_of_b64url(&wire), hex_digest);
}

#[test]
fn only_advance_and_keyring_frames_with_a_numeric_head_fire() {
    assert_eq!(
        advanced_head("event: x\ndata: {\"type\":\"sync.advanced\",\"head\":{\"seq\":7}}"),
        Some(7)
    );
    assert_eq!(
        advanced_head("data:{\"type\":\"sync.keyring.changed\",\"head\":{\"seq\":9}}"),
        Some(9)
    );
    assert_eq!(
        advanced_head("data: {\"type\":\"other\",\"head\":{\"seq\":1}}"),
        None
    );
    assert_eq!(advanced_head("data: {\"type\":\"sync.advanced\"}"), None);
    assert_eq!(advanced_head(": keepalive"), None);
    assert_eq!(advanced_head("data: not json"), None);
}

#[test]
fn error_message_names_code_and_status() {
    assert_eq!(
        SyncHttpError::new("stale_base", 409, false).to_string(),
        "sync request refused: stale_base (409)"
    );
}

struct Scripted {
    responses: RefCell<Vec<(u16, String)>>,
    seen: RefCell<Vec<(String, String, Option<String>)>>,
}

impl HttpClient for Scripted {
    fn send(&self, request: HttpRequest) -> PortFuture<'_, HttpResponse> {
        Box::pin(async move {
            let auth = request
                .headers
                .iter()
                .find(|(k, _)| k == "authorization")
                .map(|(_, v)| v.clone());
            self.seen
                .borrow_mut()
                .push((request.method.to_string(), request.url, auth));
            let (status, body) = self.responses.borrow_mut().remove(0);
            Ok(HttpResponse {
                status,
                body: body.into_bytes(),
            })
        })
    }

    fn open_stream(&self, _request: HttpRequest) -> PortFuture<'_, StreamResponse> {
        Box::pin(async { Err(EngineError::Other("no stream in this test".into())) })
    }
}

fn transport(responses: Vec<(u16, &str)>) -> (HttpTransport, Rc<Scripted>) {
    let client = Rc::new(Scripted {
        responses: RefCell::new(
            responses
                .into_iter()
                .map(|(s, b)| (s, b.to_string()))
                .collect(),
        ),
        seen: RefCell::new(Vec::new()),
    });
    let transport = create_http_transport(HttpTransportOptions {
        base_url: "https://svc".into(),
        token: Rc::new(|| Box::pin(async { Ok("tok".to_string()) })),
        client: client.clone(),
    });
    (transport, client)
}

fn block_on<T>(
    future: impl std::future::Future<Output = T>,
) -> Result<T, Box<dyn std::error::Error>> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?
        .block_on(future))
}

#[test]
fn pull_reads_state_then_batches_and_slices_to_the_limit() -> Result<(), Box<dyn std::error::Error>>
{
    let digest = b64url_of_hex(&"ab".repeat(32));
    let row = |seq: u64| {
        format!(
            r#"{{"seq":{seq},"kind":"batch","author":{{"kind":"device","id":"d"}},"digest":"{digest}","object_id":"o{seq}","batch_id":"b{seq}"}}"#
        )
    };
    let batches = format!(r#"{{"entries":[{},{},{}]}}"#, row(1), row(2), row(3));
    let (transport, client) = transport(vec![
        (
            200,
            r#"{"head":{"seq":5},"oldest_retained_seq":1,"snapshot":null}"#,
        ),
        (200, &batches),
    ]);
    let page = block_on(transport.pull(0, 2, None))??;
    assert!(page.snapshot.is_none());
    assert_eq!(page.entries.len(), 2);
    assert_eq!(page.entries[0].author, "device:d");
    assert_eq!(page.entries[0].batch_id.as_deref(), Some("b1"));
    assert_eq!(page.entries[0].digest, "ab".repeat(32));
    assert!(page.more);
    assert_eq!(page.head, 5);
    let seen = client.seen.borrow();
    assert_eq!(seen[1].1, "https://svc/v1/sync/batches?after=0");
    assert_eq!(seen[1].2.as_deref(), Some("Bearer tok"));
    Ok(())
}

#[test]
fn pull_below_retained_history_returns_the_snapshot_and_reads_from_it()
-> Result<(), Box<dyn std::error::Error>> {
    let (transport, client) = transport(vec![
        (
            200,
            r#"{"head":{"seq":9},"oldest_retained_seq":8,"snapshot":{"covers_seq":7,"chunk_object_ids":["c1","c2"]}}"#,
        ),
        (200, r#"{"entries":[]}"#),
    ]);
    let page = block_on(transport.pull(2, 100, None))??;
    assert_eq!(
        page.snapshot.map(|s| (s.covers_seq, s.object_ids)),
        Some((7, vec!["c1".to_string(), "c2".to_string()]))
    );
    assert_eq!(
        client.seen.borrow()[1].1,
        "https://svc/v1/sync/batches?after=7"
    );
    assert!(page.more);
    Ok(())
}

#[test]
fn stale_base_answers_the_head_from_state_and_5xx_is_unavailable()
-> Result<(), Box<dyn std::error::Error>> {
    let (transport, _) = transport(vec![
        (409, r#"{"error":{"code":"stale_base"}}"#),
        (
            200,
            r#"{"head":{"seq":12},"oldest_retained_seq":1,"snapshot":null}"#,
        ),
        (503, r#"{"error":{"code":"x"}}"#),
    ]);
    let request = || AppendRequest {
        upload_id: "u".into(),
        digest: "ab".repeat(32),
        base_seq: 1,
        batch_id: "b".into(),
        epoch: 1,
        link: "l".into(),
        record_sig: "s".into(),
        inline: None,
    };
    assert_eq!(
        block_on(transport.append(request()))??,
        AppendResult::StaleBase { head: 12 }
    );
    let failure = block_on(transport.append(request()))?;
    match failure {
        Err(EngineError::Http(e)) => assert_eq!(
            (e.code.as_str(), e.status, e.transient),
            ("unavailable", 503, true)
        ),
        other => return Err(format!("expected an http error, got {:?}", other.map(|_| ())).into()),
    }
    Ok(())
}

/// One recorded request: the path it asked for and the headers it carried.
type SeenRequest = (String, Vec<(String, String)>);

/// Answers every request with 200 and the body that request needs, keeping each request's headers.
struct Recording {
    seen: RefCell<Vec<SeenRequest>>,
}

impl Recording {
    fn record(&self, request: &HttpRequest) -> String {
        let path = request
            .url
            .strip_prefix("https://svc")
            .unwrap_or(&request.url)
            .to_string();
        self.seen
            .borrow_mut()
            .push((path.clone(), request.headers.clone()));
        path
    }
}

impl HttpClient for Recording {
    fn send(&self, request: HttpRequest) -> PortFuture<'_, HttpResponse> {
        let path = self.record(&request);
        let body = if path.starts_with("/v1/sync/state") {
            r#"{"head":{"seq":0},"oldest_retained_seq":1,"snapshot":null}"#
        } else if path.starts_with("/v1/sync/batches?") {
            r#"{"entries":[]}"#
        } else if path == "/v1/sync/uploads" {
            r#"{"upload_id":"u1"}"#
        } else if path == "/v1/sync/batches" {
            r#"{"seq":1}"#
        } else {
            "{}"
        };
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                body: body.as_bytes().to_vec(),
            })
        })
    }

    fn open_stream(&self, request: HttpRequest) -> PortFuture<'_, StreamResponse> {
        self.record(&request);
        Box::pin(async { Err(EngineError::Other("stream closed by the test".into())) })
    }
}

#[tokio::test]
async fn every_engine_request_declares_the_sync_contract() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::sync::contract_version::misses_sync_contract;
    let client = Rc::new(Recording {
        seen: RefCell::new(Vec::new()),
    });
    let token: TokenSource = Rc::new(|| Box::pin(async { Ok("tok".to_string()) }));
    let transport = create_http_transport(HttpTransportOptions {
        base_url: "https://svc".into(),
        token: token.clone(),
        client: client.clone(),
    });
    transport.pull(0, 10, None).await?;
    transport.download("o1").await?;
    let upload = transport.reserve(3, &"ab".repeat(32)).await?;
    transport.upload(&upload, b"abc").await?;
    transport
        .append(AppendRequest {
            upload_id: upload,
            digest: "ab".repeat(32),
            base_seq: 0,
            batch_id: "b".into(),
            epoch: 1,
            link: "l".into(),
            record_sig: "s".into(),
            inline: None,
        })
        .await?;
    let handlers = StreamHandlers {
        on_advanced: Rc::new(|_| {}),
        on_connected: Rc::new(|_: bool, _: Option<&str>| {}),
    };
    let mut last_event_id = None;
    assert!(matches!(
        stream_once(
            "https://svc",
            &token,
            client.as_ref(),
            &handlers,
            &mut last_event_id,
            &Cell::new(false),
        )
        .await,
        StreamEnd::Down(cause) if cause == "connect failed"
    ));
    let seen = client.seen.borrow();
    let paths: Vec<&str> = seen.iter().map(|(path, _)| path.as_str()).collect();
    for route in [
        "/v1/sync/state",
        "/v1/sync/batches?after=0",
        "/v1/sync/objects/o1",
        "/v1/sync/uploads",
        "/v1/sync/uploads/u1",
        "/v1/sync/batches",
        "/v1/me/events",
    ] {
        assert!(paths.contains(&route), "{route} was not requested");
    }
    for (path, headers) in seen.iter() {
        // The event stream is not floored today, yet it carries the same headers (#13691).
        let floored = if path.starts_with("/v1/sync/") {
            path.clone()
        } else {
            format!("/v1/sync{path}")
        };
        assert!(!misses_sync_contract(&floored, headers), "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn token_and_network_failures_are_typed_without_leaking_detail() {
    struct Offline;
    impl HttpClient for Offline {
        fn send(&self, _: HttpRequest) -> PortFuture<'_, HttpResponse> {
            Box::pin(async { Err(EngineError::Other("raw network secret".into())) })
        }
        fn open_stream(&self, _: HttpRequest) -> PortFuture<'_, StreamResponse> {
            Box::pin(async { Err(EngineError::Other("raw network secret".into())) })
        }
    }
    let auth = create_http_transport(HttpTransportOptions {
        base_url: "https://test.invalid".into(),
        token: Rc::new(|| Box::pin(async { Err(EngineError::Other("raw token secret".into())) })),
        client: Rc::new(Offline),
    });
    assert!(matches!(
        auth.pull(0, 10, None).await,
        Err(EngineError::Auth)
    ));
    let offline = create_http_transport(HttpTransportOptions {
        base_url: "https://test.invalid".into(),
        token: Rc::new(|| Box::pin(async { Ok("token".into()) })),
        client: Rc::new(Offline),
    });
    assert!(matches!(
        offline.pull(0, 10, None).await,
        Err(EngineError::Network)
    ));
}

/// A service that takes inline batches only while `inline` holds, recording every append body it
/// saw as "inline" or "upload_id <id>", and the upload form's two calls.
struct InlineService {
    inline: Cell<bool>,
    posts: RefCell<Vec<String>>,
}

impl HttpClient for InlineService {
    fn send(&self, request: HttpRequest) -> PortFuture<'_, HttpResponse> {
        Box::pin(async move {
            let path = request
                .url
                .strip_prefix("https://svc")
                .unwrap_or(&request.url);
            let (status, body) = if path == "/v1/sync/state" {
                (
                    200,
                    format!(
                        r#"{{"head":{{"seq":0}},"oldest_retained_seq":1,"snapshot":null{}}}"#,
                        if self.inline.get() {
                            r#","accepts_inline_batches":true"#
                        } else {
                            ""
                        }
                    ),
                )
            } else if path.starts_with("/v1/sync/batches?") {
                // The pull's batch page: nothing past the cursor.
                (200, r#"{"entries":[]}"#.to_string())
            } else if path == "/v1/sync/batches" {
                let body: Value =
                    serde_json::from_slice(request.body.as_deref().unwrap_or_default())
                        .unwrap_or(Value::Null);
                if body.get("inline").is_some() {
                    self.posts.borrow_mut().push("inline".into());
                    if self.inline.get() {
                        (200, r#"{"seq":1}"#.to_string())
                    } else {
                        (400, r#"{"error":{"code":"invalid_request"}}"#.to_string())
                    }
                } else {
                    self.posts.borrow_mut().push(format!(
                        "upload_id {}",
                        body["upload_id"].as_str().unwrap_or("")
                    ));
                    (200, r#"{"seq":1}"#.to_string())
                }
            } else if path == "/v1/sync/uploads" {
                self.posts.borrow_mut().push("reserve".into());
                (200, r#"{"upload_id":"u1"}"#.to_string())
            } else {
                (204, String::new())
            };
            Ok(HttpResponse {
                status,
                body: body.into_bytes(),
            })
        })
    }

    fn open_stream(&self, _request: HttpRequest) -> PortFuture<'_, StreamResponse> {
        Box::pin(async { Err(EngineError::Other("no stream in this test".into())) })
    }
}

fn inline_transport(inline: bool) -> (HttpTransport, Rc<InlineService>) {
    let service = Rc::new(InlineService {
        inline: Cell::new(inline),
        posts: RefCell::new(Vec::new()),
    });
    let transport = create_http_transport(HttpTransportOptions {
        base_url: "https://svc".into(),
        token: Rc::new(|| Box::pin(async { Ok("tok".to_string()) })),
        client: service.clone(),
    });
    (transport, service)
}

fn inline_request() -> AppendRequest {
    AppendRequest {
        upload_id: String::new(),
        digest: "ab".repeat(32),
        base_seq: 0,
        batch_id: "b".into(),
        epoch: 1,
        link: "l".into(),
        record_sig: "s".into(),
        inline: Some(b"sealed".to_vec()),
    }
}

#[tokio::test]
async fn a_service_that_accepts_inline_batches_gets_the_object_in_the_append()
-> Result<(), Box<dyn std::error::Error>> {
    let (transport, service) = inline_transport(true);
    transport.pull(0, 10, None).await?;
    assert_eq!(transport.inline_bytes(), INLINE_BATCH_MAX_BYTES);
    assert_eq!(
        transport.append(inline_request()).await?,
        AppendResult::Ok { seq: 1 }
    );
    assert_eq!(*service.posts.borrow(), vec!["inline".to_string()]);
    Ok(())
}

#[tokio::test]
async fn a_service_that_stops_accepting_inline_batches_gets_the_upload_form_once()
-> Result<(), Box<dyn std::error::Error>> {
    let (transport, service) = inline_transport(true);
    transport.pull(0, 10, None).await?;
    service.inline.set(false);
    assert_eq!(
        transport.append(inline_request()).await?,
        AppendResult::Ok { seq: 1 }
    );
    assert_eq!(
        *service.posts.borrow(),
        vec![
            "inline".to_string(),
            "reserve".to_string(),
            "upload_id u1".to_string()
        ]
    );
    assert_eq!(transport.inline_bytes(), 0, "the refusal is remembered");
    Ok(())
}

/// A stream response whose body answers the given chunks, then ends: the last chunk is `None`,
/// delivered after the connect has been open `lived` on the test's (paused) clock. A script with
/// no chunks left never ends, like a stream the service keeps open.
struct ScriptedStream {
    chunks: RefCell<Vec<Option<Vec<u8>>>>,
    lived: Duration,
}

impl ByteStream for ScriptedStream {
    fn next_chunk(&mut self) -> PortFuture<'_, Option<Vec<u8>>> {
        let empty = self.chunks.borrow().is_empty();
        if empty {
            return Box::pin(std::future::pending::<EngineResult<Option<Vec<u8>>>>());
        }
        let next = self.chunks.borrow_mut().remove(0);
        let lived = self.lived;
        Box::pin(async move {
            if next.is_none() {
                tokio::time::sleep(lived).await;
            }
            Ok(next)
        })
    }
}

/// One connect's script: its HTTP status, how long it stays open, and the body chunks.
type StreamAnswer = (u16, Duration, Vec<Option<Vec<u8>>>);

/// Opens streams from a script: each connect takes the next answer, and every connect's headers
/// are kept so a test can see the resume cursor.
struct StreamService {
    answers: RefCell<Vec<StreamAnswer>>,
    seen: RefCell<Vec<Vec<(String, String)>>>,
}

impl HttpClient for StreamService {
    fn send(&self, _: HttpRequest) -> PortFuture<'_, HttpResponse> {
        Box::pin(async {
            Ok(HttpResponse {
                status: 200,
                body: r#"{"head":{"seq":0},"oldest_retained_seq":1,"snapshot":null}"#
                    .as_bytes()
                    .to_vec(),
            })
        })
    }

    fn open_stream(&self, request: HttpRequest) -> PortFuture<'_, StreamResponse> {
        self.seen.borrow_mut().push(request.headers.clone());
        let (status, lived, chunks) = self.answers.borrow_mut().remove(0);
        Box::pin(async move {
            Ok(StreamResponse {
                status,
                body: Box::new(ScriptedStream {
                    chunks: RefCell::new(chunks),
                    lived,
                }),
            })
        })
    }
}

fn stream_transport(answers: Vec<StreamAnswer>) -> (HttpTransport, Rc<StreamService>) {
    let service = Rc::new(StreamService {
        answers: RefCell::new(answers),
        seen: RefCell::new(Vec::new()),
    });
    let transport = create_http_transport(HttpTransportOptions {
        base_url: "https://svc".into(),
        token: Rc::new(|| Box::pin(async { Ok("tok".to_string()) })),
        client: service.clone(),
    });
    (transport, service)
}

fn frame(text: &str) -> Option<Vec<u8>> {
    Some(text.as_bytes().to_vec())
}

/// A refused connect: no body and no time open.
fn refused(status: u16) -> StreamAnswer {
    (status, Duration::ZERO, vec![])
}

/// A connect the service held open past the resume floor before closing it.
fn served(chunks: Vec<Option<Vec<u8>>>) -> StreamAnswer {
    (200, Duration::from_millis(STREAM_RESUME_MIN_MS), chunks)
}

/// A connect that ends at once: too short to resume, whatever it delivered.
fn brief(chunks: Vec<Option<Vec<u8>>>) -> StreamAnswer {
    (200, Duration::ZERO, chunks)
}

/// A connect the service keeps open: it never ends, so the loop makes no further connect.
fn open() -> StreamAnswer {
    (200, Duration::ZERO, vec![])
}

/// A channel of the stream reports, in order, so a test awaits them on the (paused) clock instead
/// of polling.
type Reports = tokio::sync::mpsc::UnboundedSender<(bool, Option<String>)>;

fn reporting() -> (
    Reports,
    tokio::sync::mpsc::UnboundedReceiver<(bool, Option<String>)>,
) {
    tokio::sync::mpsc::unbounded_channel()
}

#[tokio::test(start_paused = true)]
async fn a_refused_stream_is_reported_down_with_its_http_status_and_is_retried() {
    let (transport, service) = stream_transport(vec![refused(429), open()]);
    let (reports, mut seen) = reporting();
    tokio::task::LocalSet::new()
        .run_until(async {
            let unsubscribe = transport.subscribe(StreamHandlers {
                on_advanced: Rc::new(|_| {}),
                on_connected: Rc::new(move |up: bool, cause: Option<&str>| {
                    let _ = reports.send((up, cause.map(str::to_string)));
                }),
            });
            // The refused connect reports down, then the retry connects; the paused clock skips
            // the retry wait.
            assert_eq!(
                seen.recv().await,
                Some((false, Some("HTTP 429".to_string())))
            );
            assert_eq!(seen.recv().await, Some((true, None)));
            unsubscribe();
        })
        .await;
    assert_eq!(service.seen.borrow().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_stream_the_service_closed_on_schedule_resumes_at_once_with_the_last_event_id() {
    let lived = vec![
        frame("id: p1.s1\n"),
        frame("data: {\"type\":\"sync.advanced\",\"head\":{\"seq\":1}}\n\n"),
        None,
    ];
    let (transport, service) = stream_transport(vec![served(lived), open()]);
    let (reports, mut seen) = reporting();
    let heads = Rc::new(RefCell::new(Vec::<u64>::new()));
    let advanced = heads.clone();
    tokio::task::LocalSet::new()
        .run_until(async {
            let unsubscribe = transport.subscribe(StreamHandlers {
                on_advanced: Rc::new(move |head| advanced.borrow_mut().push(head)),
                on_connected: Rc::new(move |up: bool, cause: Option<&str>| {
                    let _ = reports.send((up, cause.map(str::to_string)));
                }),
            });
            // The routine reconnect never tells the engine the stream dropped: the next report is
            // another connect, not a down.
            assert_eq!(seen.recv().await, Some((true, None)));
            assert_eq!(seen.recv().await, Some((true, None)));
            unsubscribe();
        })
        .await;
    assert_eq!(*heads.borrow(), vec![1]);
    let seen = service.seen.borrow();
    assert_eq!(header(&seen[0], "last-event-id"), None);
    assert_eq!(header(&seen[1], "last-event-id"), Some("p1.s1".to_string()));
}

fn header(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

#[test]
fn a_stream_that_lived_past_the_floor_resumes_and_a_short_one_is_reported_down() {
    let floor = std::time::Duration::from_millis(STREAM_RESUME_MIN_MS);
    // Time is the behavior here: the same cursor, told apart only by how long the stream lived.
    assert!(matches!(stream_end(true, floor), StreamEnd::Resume));
    assert!(matches!(
        stream_end(true, floor / 2),
        StreamEnd::Down(cause) if cause == "stream ended early"
    ));
    // A stream that never delivered a cursor is never resumed, however long it lived.
    assert!(matches!(
        stream_end(false, floor * 2),
        StreamEnd::Down(cause) if cause == "stream ended before its first event id"
    ));
}

#[tokio::test(start_paused = true)]
async fn a_floored_stream_waits_the_long_floor_retry_instead_of_the_short_one() {
    let (transport, service) = stream_transport(vec![refused(426), open()]);
    let (reports, mut seen) = reporting();
    tokio::task::LocalSet::new()
        .run_until(async {
            let unsubscribe = transport.subscribe(StreamHandlers {
                on_advanced: Rc::new(|_| {}),
                on_connected: Rc::new(move |up: bool, cause: Option<&str>| {
                    let _ = reports.send((up, cause.map(str::to_string)));
                }),
            });
            assert_eq!(
                seen.recv().await,
                Some((false, Some("HTTP 426".to_string())))
            );
            let down = tokio::time::Instant::now();
            assert_eq!(seen.recv().await, Some((true, None)));
            assert!(
                tokio::time::Instant::now() - down >= Duration::from_millis(STREAM_FLOOR_RETRY_MS)
            );
            unsubscribe();
        })
        .await;
    assert_eq!(service.seen.borrow().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_ends_before_any_cursor_is_reported_down_with_its_reason() {
    let (transport, service) =
        stream_transport(vec![brief(vec![frame("data: {}\n\n"), None]), open()]);
    let (reports, mut seen) = reporting();
    tokio::task::LocalSet::new()
        .run_until(async {
            let unsubscribe = transport.subscribe(StreamHandlers {
                on_advanced: Rc::new(|_| {}),
                on_connected: Rc::new(move |up: bool, cause: Option<&str>| {
                    let _ = reports.send((up, cause.map(str::to_string)));
                }),
            });
            assert_eq!(seen.recv().await, Some((true, None)));
            assert_eq!(
                seen.recv().await,
                Some((
                    false,
                    Some("stream ended before its first event id".to_string())
                ))
            );
            // The retry waits the full STREAM_RETRY_MS before it connects again.
            let down = tokio::time::Instant::now();
            assert_eq!(seen.recv().await, Some((true, None)));
            assert!(tokio::time::Instant::now() - down >= Duration::from_millis(STREAM_RETRY_MS));
            unsubscribe();
        })
        .await;
    assert_eq!(service.seen.borrow().len(), 2);
}

#[test]
fn an_announced_head_inside_retained_history_is_answered_without_a_state_read()
-> Result<(), Box<dyn std::error::Error>> {
    let digest = b64url_of_hex(&"ab".repeat(32));
    let rows = format!(
        r#"{{"entries":[{{"seq":1,"kind":"batch","author":{{"kind":"device","id":"d"}},"digest":"{digest}","object_id":"o1","batch_id":"b1"}},{{"seq":2,"kind":"batch","author":{{"kind":"device","id":"d"}},"digest":"{digest}","object_id":"o2","batch_id":"b2"}}]}}"#
    );
    let (transport, client) = transport(vec![
        (
            200,
            r#"{"head":{"seq":9},"oldest_retained_seq":1,"snapshot":null}"#,
        ),
        (200, r#"{"entries":[]}"#),
        (200, &rows),
    ]);
    // The first pull reads the state and remembers where the retained history starts.
    block_on(transport.pull(0, 10, None))??;
    // An announced head (2) inside it is answered by the batches page alone.
    let page = block_on(transport.pull(0, 10, Some(2)))??;
    assert_eq!(page.entries.len(), 2);
    assert_eq!(page.head, 2);
    assert!(!page.more);
    let seen = client.seen.borrow();
    let paths: Vec<&str> = seen.iter().map(|(_, url, _)| url.as_str()).collect();
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert_eq!(paths[2], "https://svc/v1/sync/batches?after=0");
    Ok(())
}
