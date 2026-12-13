//! Transport over the sync routes (omo-service #463) and the account event stream. Digests travel
//! as 43-char base64url and are handled as hex inside the engine. A pull reads
//! `GET /v1/sync/batches?after=n` (at most 500 rows a page); when the cursor is below the retained
//! history it first reads the snapshot from `GET /v1/sync/state`. Each batch row names its batch id
//! (#463 contract 1.17.0; null on keyring rows); the engine checks it against the sealed header.
//! Refusals arrive as `{ error: { code } }`; `stale_base` is answered with the head read back from
//! the state route.
//!
//! The wire itself sits behind [`HttpClient`] (the upstream `fetch` option): the transport owns the
//! routes, framing and error mapping, and a concrete client is injected by the harness.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::super::error::{EngineError, EngineResult};
use super::super::ports::{
    AppendRequest, AppendResult, EntryKind, PortFuture, PullPage, PulledEntry, SnapshotRef,
    StreamHandlers, Transport, Unsubscribe,
};
use crate::support::sha256::hex;
use crate::sync::contract_version::sync_request_headers;

pub const STREAM_RETRY_MS: u64 = 5_000;
/// Every connect, a resume included, answers within this or fails, so a stalled one is reported
/// down instead of holding the stream forever (#14493 review).
pub const STREAM_CONNECT_MS: u64 = 3_000;
/// A stream that lived this long before the service closed it resumes at once; a shorter one
/// waits `STREAM_RETRY_MS` like any other failure.
pub const STREAM_RESUME_MIN_MS: u64 = 1_000;
/// How long the stream waits after the service's client floor refuses it (HTTP 426) before asking
/// again (#14483): the floor clears on an update, not on a retry, but a floor the service lifts
/// without one brings the stream back.
pub const STREAM_FLOOR_RETRY_MS: u64 = 15 * 60_000;

/// The largest batch a service takes inline in the append (omo-service contract
/// SYNC_INLINE_BATCH_MAX_BYTES, #1315); the state route's `accepts_inline_batches` says whether.
pub const INLINE_BATCH_MAX_BYTES: usize = 262_144;

pub fn b64url_of_hex(hex_text: &str) -> String {
    URL_SAFE_NO_PAD.encode(unhex(hex_text))
}

pub fn hex_of_b64url(b64url: &str) -> String {
    hex(&URL_SAFE_NO_PAD
        .decode(b64url.trim_end_matches('='))
        .unwrap_or_default())
}

fn unhex(text: &str) -> Vec<u8> {
    let digit = |c: u8| (c as char).to_digit(16);
    text.as_bytes()
        .chunks_exact(2)
        .map_while(|pair| Some((digit(pair[0])? * 16 + digit(pair[1])?) as u8))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncHttpError {
    pub code: String,
    pub status: u16,
    pub transient: bool,
}

impl SyncHttpError {
    pub fn new(code: impl Into<String>, status: u16, transient: bool) -> Self {
        Self {
            code: code.into(),
            status,
            transient,
        }
    }
}

impl std::fmt::Display for SyncHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sync request refused: {} ({})", self.code, self.status)
    }
}
impl std::error::Error for SyncHttpError {}

pub struct HttpRequest {
    pub method: &'static str,
    /// Absolute URL.
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// A response body read chunk by chunk (the event stream).
pub trait ByteStream {
    /// The next chunk, or `None` at a clean end of stream.
    fn next_chunk(&mut self) -> PortFuture<'_, Option<Vec<u8>>>;
}

pub struct StreamResponse {
    pub status: u16,
    pub body: Box<dyn ByteStream>,
}

pub trait HttpClient {
    fn send(&self, request: HttpRequest) -> PortFuture<'_, HttpResponse>;
    /// Opens a streaming GET; the response body is read through [`ByteStream`].
    fn open_stream(&self, request: HttpRequest) -> PortFuture<'_, StreamResponse>;
}

pub type TokenSource = Rc<dyn Fn() -> PortFuture<'static, String>>;

#[derive(Clone)]
pub struct HttpTransportOptions {
    pub base_url: String,
    /// The device's bearer token, read per request so a refresh takes effect.
    pub token: TokenSource,
    pub client: Rc<dyn HttpClient>,
}

#[derive(Deserialize)]
struct WireAuthor {
    kind: String,
    id: String,
}

#[derive(Deserialize)]
struct WireRow {
    seq: u64,
    kind: EntryKind,
    author: WireAuthor,
    digest: String,
    object_id: Option<String>,
    #[serde(default)]
    batch_id: Option<String>,
}

#[derive(Deserialize)]
struct WireHead {
    seq: u64,
}

#[derive(Deserialize)]
struct WireSnapshot {
    covers_seq: u64,
    chunk_object_ids: Vec<String>,
}

#[derive(Deserialize)]
struct WireState {
    head: WireHead,
    oldest_retained_seq: u64,
    snapshot: Option<WireSnapshot>,
    #[serde(default)]
    accepts_inline_batches: bool,
}

#[derive(Deserialize)]
struct WireBatches {
    entries: Vec<WireRow>,
}

#[derive(Deserialize)]
struct WireUpload {
    upload_id: String,
}

#[derive(Deserialize)]
struct WireSeq {
    seq: u64,
}

pub struct HttpTransport {
    options: HttpTransportOptions,
    /// The oldest retained seq of the latest state read; with it known, an announced head inside
    /// the retained history is answered by the batches page alone (#14476).
    oldest_retained: Cell<Option<u64>>,
    /// What the service's latest state read said: an append may carry its object inline
    /// (omo-service #1315). A shared cell because a pull or the spawned stream updates it through
    /// `&self`.
    inline_accepted: Rc<Cell<bool>>,
}

pub fn create_http_transport(options: HttpTransportOptions) -> HttpTransport {
    HttpTransport {
        options,
        inline_accepted: Rc::new(Cell::new(false)),
        oldest_retained: Cell::new(None),
    }
}

fn entry_of(row: WireRow) -> PulledEntry {
    PulledEntry {
        seq: row.seq,
        kind: row.kind,
        batch_id: row.batch_id,
        digest: hex_of_b64url(&row.digest),
        object_id: row.object_id.unwrap_or_default(),
        author: format!("{}:{}", row.author.kind, row.author.id),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(body: &[u8]) -> EngineResult<T> {
    Ok(serde_json::from_slice(body)?)
}

impl HttpTransport {
    async fn request(
        &self,
        method: &'static str,
        path: &str,
        body: Option<Vec<u8>>,
        json: bool,
    ) -> EngineResult<HttpResponse> {
        let token = (self.options.token)()
            .await
            .map_err(|_| EngineError::Auth)?;
        let mut headers = sync_request_headers(&token);
        if body.is_some() && json {
            headers.push(("content-type".to_string(), "application/json".to_string()));
        }
        let response = self
            .options
            .client
            .send(HttpRequest {
                method,
                url: format!("{}{path}", self.options.base_url),
                headers,
                body,
            })
            .await
            .map_err(|_| EngineError::Network)?;
        if (200..300).contains(&response.status) {
            return Ok(response);
        }
        let code = serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|v| {
                v.pointer("/error/code")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "unknown".to_string());
        let transient = response.status >= 500;
        Err(SyncHttpError::new(
            if transient {
                "unavailable".to_string()
            } else {
                code
            },
            response.status,
            transient,
        )
        .into())
    }

    async fn read_state(&self) -> EngineResult<WireState> {
        let state: WireState = parse(
            &self
                .request("GET", "/v1/sync/state", None, true)
                .await?
                .body,
        )?;
        self.inline_accepted.set(state.accepts_inline_batches);
        Ok(state)
    }

    async fn batches(&self, from: u64) -> EngineResult<WireBatches> {
        parse(
            &self
                .request("GET", &format!("/v1/sync/batches?after={from}"), None, true)
                .await?
                .body,
        )
    }

    async fn do_pull(
        &self,
        after: u64,
        limit: usize,
        advertised: Option<u64>,
    ) -> EngineResult<PullPage> {
        // An announced head inside the retained history is answered by the batches page alone
        // when its rows start right after the cursor and reach that head: no snapshot is due and
        // the head is known, so the state read is skipped (#14476). Anything else reads the state.
        if let Some(advertised) = advertised
            && advertised > after
            && let Some(oldest) = self.oldest_retained.get()
            && after + 1 >= oldest
        {
            let mut rows: Vec<WireRow> = self.batches(after).await?.entries;
            rows.truncate(limit);
            let last = rows.last().map(|r| r.seq);
            if let (Some(first), Some(last)) = (rows.first().map(|r| r.seq), last)
                && first == after + 1
                && last >= advertised
            {
                return Ok(PullPage {
                    snapshot: None,
                    entries: rows.into_iter().map(entry_of).collect(),
                    head: last,
                    more: false,
                });
            }
        }
        let state = self.read_state().await?;
        self.oldest_retained.set(Some(state.oldest_retained_seq));
        let snapshot = state
            .snapshot
            .filter(|_| after < state.oldest_retained_seq.saturating_sub(1))
            .map(|s| SnapshotRef {
                covers_seq: s.covers_seq,
                object_ids: s.chunk_object_ids,
                digest: None,
            });
        let from = snapshot.as_ref().map_or(after, |s| after.max(s.covers_seq));
        let rows: Vec<WireRow> = self
            .batches(from)
            .await?
            .entries
            .into_iter()
            .take(limit)
            .collect();
        let last = rows.last().map_or(from, |r| r.seq);
        Ok(PullPage {
            snapshot,
            entries: rows.into_iter().map(entry_of).collect(),
            head: state.head.seq.max(last),
            more: last < state.head.seq,
        })
    }

    async fn do_append(&self, req: AppendRequest) -> EngineResult<AppendResult> {
        match self.post_append(&req).await {
            Err(EngineError::Http(error))
                if req.inline.is_some() && error.code == "invalid_request" =>
            {
                // A service that stopped taking inline batches (a rollback) refuses the inline
                // body invalid_request: the same batch goes through the upload form once, and
                // later pushes use it until a state read says otherwise (#14496 review M1). Any
                // other refusal of the upload form stands as before.
                self.inline_accepted.set(false);
                let inline = req.inline.clone().unwrap_or_default();
                let upload_id = self.reserve(inline.len(), &req.digest).await?;
                self.upload(&upload_id, &inline).await?;
                self.post_append(&AppendRequest {
                    upload_id,
                    inline: None,
                    ..req
                })
                .await
            }
            other => other,
        }
    }

    async fn post_append(&self, req: &AppendRequest) -> EngineResult<AppendResult> {
        let mut body = json!({
            "digest": b64url_of_hex(&req.digest),
            "base_seq": req.base_seq,
            "idempotency_key": req.batch_id,
            "epoch": req.epoch,
            "link": req.link,
            "record_sig": req.record_sig,
        });
        match &req.inline {
            Some(inline) => {
                body["inline"] = Value::String(URL_SAFE_NO_PAD.encode(inline));
            }
            None => {
                body["upload_id"] = Value::String(req.upload_id.clone());
            }
        }
        match self
            .request(
                "POST",
                "/v1/sync/batches",
                Some(body.to_string().into_bytes()),
                true,
            )
            .await
        {
            Ok(response) => Ok(AppendResult::Ok {
                seq: parse::<WireSeq>(&response.body)?.seq,
            }),
            Err(EngineError::Http(error)) if error.code == "stale_base" => {
                Ok(AppendResult::StaleBase {
                    head: self.read_state().await?.head.seq,
                })
            }
            Err(error) => Err(error),
        }
    }
}

impl Transport for HttpTransport {
    fn pull(&self, after: u64, limit: usize, advertised: Option<u64>) -> PortFuture<'_, PullPage> {
        Box::pin(self.do_pull(after, limit, advertised))
    }

    fn download<'a>(&'a self, object_id: &'a str) -> PortFuture<'a, Vec<u8>> {
        Box::pin(async move {
            Ok(self
                .request("GET", &format!("/v1/sync/objects/{object_id}"), None, true)
                .await?
                .body)
        })
    }

    fn reserve<'a>(&'a self, size: usize, digest: &'a str) -> PortFuture<'a, String> {
        Box::pin(async move {
            let body = json!({ "kind": "batch", "bytes": size, "sha256": b64url_of_hex(digest) });
            let response = self
                .request(
                    "POST",
                    "/v1/sync/uploads",
                    Some(body.to_string().into_bytes()),
                    true,
                )
                .await?;
            Ok(parse::<WireUpload>(&response.body)?.upload_id)
        })
    }

    fn upload<'a>(&'a self, upload_id: &'a str, bytes: &'a [u8]) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.request(
                "PUT",
                &format!("/v1/sync/uploads/{upload_id}"),
                Some(bytes.to_vec()),
                false,
            )
            .await?;
            Ok(())
        })
    }

    fn append(&self, request: AppendRequest) -> PortFuture<'_, AppendResult> {
        Box::pin(self.do_append(request))
    }

    fn inline_bytes(&self) -> usize {
        if self.inline_accepted.get() {
            INLINE_BATCH_MAX_BYTES
        } else {
            0
        }
    }

    fn subscribe(&self, handlers: StreamHandlers) -> Unsubscribe {
        let base_url = self.options.base_url.clone();
        let token = self.options.token.clone();
        let client = self.options.client.clone();
        let inline_accepted = self.inline_accepted.clone();
        let handle = tokio::task::spawn_local(async move {
            stream_loop(
                &base_url,
                &token,
                client.as_ref(),
                &handlers,
                inline_accepted.as_ref(),
            )
            .await;
        });
        Box::new(move || handle.abort())
    }
}

/// One connect's outcome, as the loop reports and retries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEnd {
    /// The service closed the stream after it delivered a cursor and lived `STREAM_RESUME_MIN_MS`:
    /// its bounded lifetime ended, so it resumes at once with `Last-Event-ID` and the service
    /// replays what landed in between (#14476).
    Resume,
    /// The service's client floor refused this build (HTTP 426): it waits `STREAM_FLOOR_RETRY_MS`
    /// before reconnecting, never the short retry (#14483).
    Floor,
    /// Anything else: a refused, failed or broken stream, or one that ended too early. `cause`
    /// names it for the log.
    Down(String),
}

/// One connect and the frames it read. `last_event_id` carries the resume cursor in and out.
async fn stream_once(
    base_url: &str,
    token: &TokenSource,
    client: &dyn HttpClient,
    handlers: &StreamHandlers,
    last_event_id: &mut Option<String>,
    inline_accepted: &Cell<bool>,
) -> StreamEnd {
    let opened = Instant::now();
    let bearer = match token().await {
        Ok(bearer) => bearer,
        Err(_) => return StreamEnd::Down("auth".to_string()),
    };
    let mut resumable = false;
    let connect = client.open_stream(HttpRequest {
        method: "GET",
        url: format!("{base_url}/v1/me/events"),
        headers: {
            let mut headers = sync_request_headers(&bearer);
            headers.push(("accept".to_string(), "text/event-stream".to_string()));
            if let Some(id) = last_event_id.as_ref() {
                headers.push(("last-event-id".to_string(), id.clone()));
            }
            headers
        },
        body: None,
    });
    let response =
        match tokio::time::timeout(Duration::from_millis(STREAM_CONNECT_MS), connect).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => return StreamEnd::Down("connect failed".to_string()),
            Err(_) => return StreamEnd::Down("connect timed out".to_string()),
        };
    if !(200..300).contains(&response.status) {
        if response.status == 426 {
            return StreamEnd::Floor;
        }
        return StreamEnd::Down(format!("HTTP {}", response.status));
    }
    (handlers.on_connected)(true, None);
    // The announced-head pull skips the state read, so a service that began - or stopped - taking
    // inline batches after this client's last state read is noticed on the next stream connect
    // instead of never (#14476, #14496 review M1). A failed re-read keeps the previous answer; the
    // next connect or full pull reads again.
    if let Ok(state) = read_state(base_url, token, client).await {
        inline_accepted.set(state.accepts_inline_batches);
    }
    let mut body = response.body;
    let mut buffer = String::new();
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let chunk = match body.next_chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => return StreamEnd::Down("stream broke".to_string()),
        };
        pending.extend(chunk);
        // Keep an incomplete trailing UTF-8 sequence for the next chunk.
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(e) => e.valid_up_to(),
        };
        buffer.push_str(&String::from_utf8_lossy(&pending[..valid]));
        pending.drain(..valid);
        while let Some(end) = buffer.find("\n\n") {
            let frame = buffer[..end].to_string();
            buffer.drain(..end + 2);
            if let Some(id) = frame_id(&frame) {
                *last_event_id = Some(id);
                resumable = true;
            }
            if let Some(head) = advanced_head(&frame) {
                (handlers.on_advanced)(head);
            }
        }
    }
    stream_end(resumable, opened.elapsed())
}

/// How a stream that ended is reported: one that delivered a cursor and lived past the floor
/// resumes at once; one that ended sooner is retried after the full wait like any other failure,
/// so an endpoint that keeps ending streams early never spins the loop.
pub fn stream_end(resumable: bool, lived: Duration) -> StreamEnd {
    if resumable && lived >= Duration::from_millis(STREAM_RESUME_MIN_MS) {
        StreamEnd::Resume
    } else if resumable {
        StreamEnd::Down("stream ended early".to_string())
    } else {
        StreamEnd::Down("stream ended before its first event id".to_string())
    }
}

/// The `id:` field of one frame: the service's resume cursor.
pub fn frame_id(frame: &str) -> Option<String> {
    frame
        .lines()
        .filter_map(|line| line.strip_prefix("id:"))
        .next_back()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

async fn stream_loop(
    base_url: &str,
    token: &TokenSource,
    client: &dyn HttpClient,
    handlers: &StreamHandlers,
    inline_accepted: &Cell<bool>,
) {
    let mut last_event_id: Option<String> = None;
    loop {
        // A dropped or refused stream is retried; only an abort of the task ends the loop. A
        // stream the service closed on schedule resumes at once, so a routine reconnect never
        // drops the engine to its poll.
        match stream_once(
            base_url,
            token,
            client,
            handlers,
            &mut last_event_id,
            inline_accepted,
        )
        .await
        {
            StreamEnd::Resume => continue,
            StreamEnd::Floor => {
                (handlers.on_connected)(false, Some("HTTP 426"));
                tokio::time::sleep(Duration::from_millis(STREAM_FLOOR_RETRY_MS)).await;
                continue;
            }
            StreamEnd::Down(cause) => (handlers.on_connected)(false, Some(cause.as_str())),
        }
        tokio::time::sleep(Duration::from_millis(STREAM_RETRY_MS)).await;
    }
}

async fn read_state(
    base_url: &str,
    token: &TokenSource,
    client: &dyn HttpClient,
) -> EngineResult<WireState> {
    let bearer = token().await?;
    let response = client
        .send(HttpRequest {
            method: "GET",
            url: format!("{base_url}/v1/sync/state"),
            headers: sync_request_headers(&bearer),
            body: None,
        })
        .await?;
    if !(200..300).contains(&response.status) {
        return Err(SyncHttpError::new("state", response.status, response.status >= 500).into());
    }
    parse(&response.body)
}

/// The advertised head of a `sync.advanced` / `sync.keyring.changed` frame; `None` for any other
/// frame, an empty frame, or malformed data.
pub fn advanced_head(frame: &str) -> Option<u64> {
    let data = frame
        .split('\n')
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() {
        return None;
    }
    let event: Value = serde_json::from_str(&data).ok()?;
    match event.get("type").and_then(Value::as_str) {
        Some("sync.advanced" | "sync.keyring.changed") => {
            event.pointer("/head/seq").and_then(Value::as_u64)
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "http_transport_tests.rs"]
mod tests;
