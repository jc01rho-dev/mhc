//! A terminal's ephemeral turn heartbeat next to its private control socket.
//!
//! Upstream counterpart: `thread/tui-turn.ts`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::endpoint_registry::control_socket_secret_path;
use super::host_view::ThreadHostSession;
use super::types::GatewayEndpointKind;

// A turn may spend minutes awaiting a tool. Only progress on the TUI's own event loop renews
// this proof: a stopped process (including ^Z) cannot look busy forever.
pub const TUI_TURN_TTL_MS: i64 = 15_000;
pub const TUI_TURN_REFRESH_MS: u64 = 3_000;

const HMAC_BLOCK_SIZE: usize = 64;
const HMAC_IPAD: u8 = 0x36;
const HMAC_OPAD: u8 = 0x5c;
const TURN_SIGNATURE_DOMAIN: &[u8] = b"omo-tui-turn-v1\0";
const TURN_SIGNATURE_LEN: usize = 64;
/// The 64 hex signature characters plus the `\n` that separates them from the payload.
const TURN_FRAMING_LEN: usize = TURN_SIGNATURE_LEN + 1;
const PUBLISH_WARNING: &str = "thread gateway: could not publish the TUI turn heartbeat";
const REMOVE_WARNING: &str = "thread gateway: could not remove the TUI turn heartbeat";

fn turn_signature(key: &[u8; 32], payload: &str) -> String {
    let mut inner_pad = [HMAC_IPAD; HMAC_BLOCK_SIZE];
    let mut outer_pad = [HMAC_OPAD; HMAC_BLOCK_SIZE];
    for (index, byte) in key.iter().enumerate() {
        inner_pad[index] ^= *byte;
        outer_pad[index] ^= *byte;
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(TURN_SIGNATURE_DOMAIN);
    inner.update(payload.as_bytes());
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    let digest = outer.finalize();

    let digest_bytes: &[u8] = digest.as_ref();
    let mut hex = String::with_capacity(TURN_SIGNATURE_LEN);
    for &byte in digest_bytes {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// One ephemeral record next to the private, per-incarnation control socket. No transcript or key
/// on disk here.
pub struct TuiTurnSession {
    pub durable_id: String,
    pub session_path: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub cwd: String,
}

#[derive(Serialize)]
struct TuiTurnPayload<'a> {
    pid: u32,
    at: i64,
    #[serde(rename = "sessionId")]
    session_id: &'a str,
    #[serde(rename = "sessionPath")]
    session_path: Option<String>,
    cwd: &'a str,
}

struct PublisherState {
    key: Option<[u8; 32]>,
    published: bool,
    warned: bool,
    generation: u64,
    timer: Option<tokio::task::AbortHandle>,
    /// A renewal is writing or renaming now; a tick during it leaves one renewal due.
    refreshing: bool,
    /// Identifies the renewal that owns `refreshing`, so a guard from an ended task cannot clear a newer one.
    refresh_token: u64,
    /// A renewal is due once the running one ends.
    due: bool,
}

struct PublisherInner {
    socket: String,
    session: TuiTurnSession,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    state: Mutex<PublisherState>,
}

pub struct TuiTurnPublisher {
    inner: Arc<PublisherInner>,
}

fn lock_state(inner: &PublisherInner) -> std::sync::MutexGuard<'_, PublisherState> {
    inner.state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl TuiTurnPublisher {
    pub fn new(
        socket: String,
        session: TuiTurnSession,
        log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        Self {
            inner: Arc::new(PublisherInner {
                socket,
                session,
                log,
                state: Mutex::new(PublisherState {
                    key: None,
                    published: false,
                    warned: false,
                    generation: 0,
                    timer: None,
                    refreshing: false,
                    refresh_token: 0,
                    due: false,
                }),
            }),
        }
    }

    pub fn publish(&self) {
        publish_inner(&self.inner);
    }

    pub fn start(&self) {
        let message = {
            let mut state = lock_state(&self.inner);
            if state.timer.is_some() {
                return;
            }
            // Extension-initiated turns can skip the preflight hook. Only this first write of a turn stays
            // synchronous (#16631): the provider can block the event loop right after this returns.
            let message = publish_locked(&self.inner, &mut state);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let inner = Arc::clone(&self.inner);
                let task = handle.spawn(async move {
                    let period = Duration::from_millis(TUI_TURN_REFRESH_MS);
                    let mut ticker =
                        tokio::time::interval_at(tokio::time::Instant::now() + period, period);
                    loop {
                        ticker.tick().await;
                        let start_refresh = {
                            let mut state = lock_state(&inner);
                            if state.timer.is_none() {
                                break;
                            }
                            if state.refreshing {
                                // A slow disk can hold a write or a rename for seconds: leave one renewal due.
                                state.due = true;
                                false
                            } else {
                                state.refreshing = true;
                                state.refresh_token = state.refresh_token.wrapping_add(1);
                                state.due = true;
                                true
                            }
                        };
                        if start_refresh {
                            let refresh_inner = Arc::clone(&inner);
                            tokio::spawn(async move {
                                refresh_loop(refresh_inner).await;
                            });
                        }
                    }
                });
                state.timer = Some(task.abort_handle());
            }
            message
        };
        if let Some(message) = message {
            (self.inner.log)(message);
        }
    }

    pub fn stop(&self) {
        let failed = {
            let mut state = lock_state(&self.inner);
            abandon_refresh(&self.inner, &mut state);
            if let Some(timer) = state.timer.take() {
                timer.abort();
            }
            if !state.published {
                return;
            }
            state.published = false;
            let path = format!("{}.turn", self.inner.socket);
            let temp = format!("{path}.tmp");
            remove_file_force(&path)
                .and_then(|()| remove_file_force(&temp))
                .is_err()
        };
        if failed {
            (self.inner.log)(REMOVE_WARNING);
        }
    }
}

impl Drop for TuiTurnPublisher {
    fn drop(&mut self) {
        let should_stop = {
            let state = lock_state(&self.inner);
            state.timer.is_some() || state.published
        };
        if should_stop {
            self.stop();
        }
    }
}

#[cfg(test)]
fn publish_for_generation(inner: &PublisherInner, generation: u64) -> bool {
    let (keep_running, message) = {
        let mut state = lock_state(inner);
        if state.timer.is_none() || state.generation != generation {
            (false, None)
        } else {
            (true, publish_locked(inner, &mut state))
        }
    };
    if let Some(message) = message {
        (inner.log)(message);
    }
    keep_running
}

fn publish_inner(inner: &PublisherInner) {
    let message = {
        let mut state = lock_state(inner);
        publish_locked(inner, &mut state)
    };
    if let Some(message) = message {
        (inner.log)(message);
    }
}

/// A newer publish or the end of a turn: a renewal that has not renamed yet then finds no source and cannot bring
/// the old record back (senpi#17854).
fn abandon_refresh(inner: &PublisherInner, state: &mut PublisherState) {
    state.generation = state.generation.wrapping_add(1);
    state.due = false;
    if state.refreshing {
        let refresh_temp = format!("{}.turn.new", inner.socket);
        let _ = remove_file_force(&refresh_temp);
    }
}

fn publish_locked(inner: &PublisherInner, state: &mut PublisherState) -> Option<&'static str> {
    state.published = true;
    abandon_refresh(inner, state);
    match publish_once(inner, state) {
        Some(()) => {
            state.warned = false;
            None
        }
        None => {
            let should_warn = !state.warned;
            state.warned = true;
            should_warn.then_some(PUBLISH_WARNING)
        }
    }
}

fn record_content(inner: &PublisherInner, state: &mut PublisherState) -> Option<String> {
    let key = match state.key {
        Some(key) => key,
        None => {
            let secret = fs::read(control_socket_secret_path(&inner.socket)).ok()?;
            let key: [u8; 32] = secret.try_into().ok()?;
            state.key = Some(key);
            key
        }
    };
    let payload = serde_json::to_string(&TuiTurnPayload {
        pid: std::process::id(),
        at: now_ms(),
        session_id: &inner.session.durable_id,
        session_path: (inner.session.session_path)(),
        cwd: &inner.session.cwd,
    })
    .ok()?;
    let signature = turn_signature(&key, &payload);
    Some(format!("{signature}\n{payload}"))
}

fn publish_once(inner: &PublisherInner, state: &mut PublisherState) -> Option<()> {
    let content = record_content(inner, state)?;
    let path = format!("{}.turn", inner.socket);
    let temp = format!("{path}.tmp");
    write_turn_file(&temp, &path, &content).ok()
}

/// Clears `refreshing` when its renewal ends, including on panic or task cancellation, and never clears a
/// renewal that started after it.
struct RefreshGuard {
    inner: Arc<PublisherInner>,
    token: u64,
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        let mut state = lock_state(&self.inner);
        if state.refresh_token == self.token {
            state.refreshing = false;
        }
    }
}

/// A renewal runs off the event loop, one at a time, with at most one waiting: a slow disk held the terminal for
/// seconds when every tick wrote and renamed synchronously (senpi#17854).
async fn refresh_loop(inner: Arc<PublisherInner>) {
    let token = lock_state(&inner).refresh_token;
    let _guard = RefreshGuard {
        inner: Arc::clone(&inner),
        token,
    };
    loop {
        let (current, record) = {
            let mut state = lock_state(&inner);
            if !state.due || state.timer.is_none() {
                state.due = false;
                return;
            }
            state.due = false;
            let current = state.generation;
            let record = record_content(&inner, &mut state);
            (current, record)
        };
        let path = format!("{}.turn", inner.socket);
        // Not `temp`: an unfinished refresh must not fail the next turn's exclusive create.
        let refresh_temp = format!("{path}.new");
        // A previous process that died mid-refresh left this file behind; this loop is the only writer, so clear
        // it before the exclusive create instead of failing the renewal and warning.
        {
            let temp = refresh_temp.clone();
            let _ = tokio::task::spawn_blocking(move || remove_file_force(&temp)).await;
        }
        let written = match record {
            Some(record) => {
                let temp = refresh_temp.clone();
                tokio::task::spawn_blocking(move || write_exclusive_file(&temp, &record))
                    .await
                    .unwrap_or_else(|_| Err(std::io::Error::other("refresh write task failed")))
            }
            None => Err(std::io::Error::other("refresh record unavailable")),
        };
        if written.is_ok() {
            let still_current = {
                let state = lock_state(&inner);
                state.timer.is_some() && state.generation == current
            };
            if still_current {
                let temp = refresh_temp.clone();
                let destination = path.clone();
                let renamed = tokio::task::spawn_blocking(move || fs::rename(&temp, &destination))
                    .await
                    .unwrap_or_else(|_| Err(std::io::Error::other("refresh rename task failed")));
                let should_warn = {
                    let mut state = lock_state(&inner);
                    if state.generation != current {
                        false
                    } else if renamed.is_ok() {
                        state.warned = false;
                        continue;
                    } else {
                        let should_warn = !state.warned;
                        state.warned = true;
                        should_warn
                    }
                };
                if should_warn {
                    (inner.log)(PUBLISH_WARNING);
                }
                let temp = refresh_temp.clone();
                let _ = tokio::task::spawn_blocking(move || remove_file_force(&temp)).await;
                continue;
            }
        } else {
            let should_warn = {
                let mut state = lock_state(&inner);
                if state.generation == current {
                    let should_warn = !state.warned;
                    state.warned = true;
                    should_warn
                } else {
                    false
                }
            };
            if should_warn {
                (inner.log)(PUBLISH_WARNING);
            }
        }
        let temp = refresh_temp.clone();
        let _ = tokio::task::spawn_blocking(move || remove_file_force(&temp)).await;
    }
}

fn write_turn_file(temp: &str, path: &str, content: &str) -> std::io::Result<()> {
    let result = write_exclusive_file(temp, content).and_then(|()| fs::rename(temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn write_exclusive_file(temp: &str, content: &str) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(temp)?;
    file.write_all(content.as_bytes())?;
    drop(file);
    Ok(())
}

fn remove_file_force(path: &str) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Never infer activity from a PID, a socket file, or a recent transcript write alone.
pub fn read_tui_turn<F>(socket: &str, now_ms: i64, read_key: F) -> Option<ThreadHostSession>
where
    F: FnOnce(&str) -> Option<Vec<u8>>,
{
    read_tui_turn_with_liveness(
        socket,
        now_ms,
        read_key,
        maho_rpc::host_reservations::process_is_live,
    )
}

pub fn read_tui_turn_with_liveness<F, P>(
    socket: &str,
    now_ms: i64,
    read_key: F,
    is_alive: P,
) -> Option<ThreadHostSession>
where
    F: FnOnce(&str) -> Option<Vec<u8>>,
    P: FnOnce(u32) -> bool,
{
    let raw = fs::read_to_string(format!("{socket}.turn")).ok()?;
    let bytes = raw.as_bytes();
    if bytes.len() <= TURN_FRAMING_LEN || bytes[TURN_SIGNATURE_LEN] != b'\n' {
        return None;
    }
    let key = read_key(socket)?;
    let key: [u8; 32] = key.try_into().ok()?;
    let payload = &raw[TURN_FRAMING_LEN..];
    if turn_signature(&key, payload).as_bytes() != &bytes[..TURN_SIGNATURE_LEN] {
        return None;
    }
    let parsed: Value = serde_json::from_str(payload).ok()?;
    let pid = parsed
        .get("pid")
        .and_then(Value::as_i64)
        .filter(|pid| (1..=2_147_483_647).contains(pid))
        .and_then(|pid| u32::try_from(pid).ok())?;
    let at = parsed.get("at").and_then(Value::as_i64)?;
    let session_id = parsed
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?
        .to_owned();
    let session_path = parsed
        .get("sessionPath")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let cwd = parsed.get("cwd").and_then(Value::as_str)?.to_owned();
    if !is_socket(socket) {
        return None;
    }
    let age = now_ms.checked_sub(at)?;
    if !(0..TUI_TURN_TTL_MS).contains(&age) {
        return None;
    }
    if !is_alive(pid) {
        return None;
    }
    Some(ThreadHostSession {
        session_id,
        durable_session_id: None,
        session_path,
        cwd,
        name: None,
        status: None,
        kind: Some("interactive".into()),
        archived: false,
        dormant: false,
        busy_turn: true,
        activity: Some("running".into()),
        error_code: None,
        turn_id: None,
        model: None,
        waiting: None,
        engine_version: None,
        created_at: None,
        updated_at: None,
        endpoint_kind: GatewayEndpointKind::Tui,
        controls: Vec::new(),
        socket: socket.to_owned(),
    })
}

#[cfg(unix)]
fn is_socket(path: &str) -> bool {
    use std::os::unix::fs::FileTypeExt;
    fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

#[cfg(not(unix))]
fn is_socket(_path: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::path::Path;

    use super::*;

    #[cfg(unix)]
    fn key32() -> [u8; 32] {
        [7u8; 32]
    }

    #[cfg(unix)]
    fn secret_key() -> Vec<u8> {
        key32().to_vec()
    }

    #[cfg(unix)]
    fn bind_socket(socket: &str) -> std::os::unix::net::UnixListener {
        std::os::unix::net::UnixListener::bind(socket).expect("bind unix socket")
    }

    #[cfg(unix)]
    fn temp_socket(dir: &tempfile::TempDir) -> String {
        dir.path()
            .join("t-0123456789abcdef.sock")
            .to_string_lossy()
            .into_owned()
    }

    #[cfg(unix)]
    fn write_secret(socket: &str, key: &[u8]) {
        fs::write(control_socket_secret_path(socket), key).expect("write secret");
    }

    #[cfg(unix)]
    fn publisher_with(
        socket: &str,
        session_path: Option<&str>,
        logs: &Arc<Mutex<Vec<String>>>,
    ) -> TuiTurnPublisher {
        let logs = Arc::clone(logs);
        let path = session_path.map(str::to_owned);
        TuiTurnPublisher::new(
            socket.to_owned(),
            TuiTurnSession {
                durable_id: "current".to_owned(),
                session_path: Arc::new(move || path.clone()),
                cwd: "/work".to_owned(),
            },
            Arc::new(move |message| {
                logs.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(message.to_owned());
            }),
        )
    }

    #[cfg(unix)]
    fn log_messages(logs: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        logs.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    #[cfg(unix)]
    fn turn_payload(socket: &str) -> Value {
        let raw = fs::read_to_string(format!("{socket}.turn")).expect("turn file");
        serde_json::from_str(&raw[TURN_FRAMING_LEN..]).expect("payload json")
    }

    #[cfg(unix)]
    fn turn_at(socket: &str) -> i64 {
        turn_payload(socket)
            .get("at")
            .and_then(Value::as_i64)
            .expect("at")
    }

    #[cfg(unix)]
    fn write_signed_turn(socket: &str, key: &[u8; 32], payload: &str) {
        let signature = turn_signature(key, payload);
        fs::write(format!("{socket}.turn"), format!("{signature}\n{payload}")).expect("write turn");
    }

    #[test]
    fn signature_matches_a_known_hmac_sha256_vector() {
        let key: [u8; 32] = std::array::from_fn(|index| index as u8);
        let payload = r#"{"pid":123,"at":1700000000000,"sessionId":"current","sessionPath":"/tmp/turn.jsonl","cwd":"/work"}"#;
        let signature = turn_signature(&key, payload);
        assert_eq!(
            signature,
            "94453710a03f0749d1adb0462cfac63b68b87adf046e69dfd81f1887d7f53589"
        );
        assert_eq!(signature.len(), TURN_SIGNATURE_LEN);
        assert!(
            signature
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        assert_eq!(
            turn_signature(&[0x0b; 32], "hello"),
            "e8d527130d3ed5d130430ba6c1e57490d486abb56a83b94b40290e2c2ef68e10"
        );
    }

    #[cfg(unix)]
    #[test]
    fn publish_writes_a_signed_heartbeat_and_stop_removes_it() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        publisher.publish();

        let turn = format!("{socket}.turn");
        let raw = fs::read_to_string(&turn).expect("turn file");
        assert!(raw.len() > TURN_FRAMING_LEN);
        assert_eq!(raw.as_bytes()[TURN_SIGNATURE_LEN], b'\n');
        assert!(!Path::new(&format!("{turn}.tmp")).exists());
        let metadata = fs::metadata(&turn).expect("turn metadata");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let payload = turn_payload(&socket);
        assert_eq!(
            payload.get("pid").and_then(Value::as_u64),
            Some(u64::from(std::process::id()))
        );
        assert_eq!(
            payload.get("sessionId").and_then(Value::as_str),
            Some("current")
        );
        assert_eq!(
            payload.get("sessionPath").and_then(Value::as_str),
            Some("/sessions/current.jsonl")
        );
        assert_eq!(payload.get("cwd").and_then(Value::as_str), Some("/work"));
        assert!(log_messages(&logs).is_empty());

        let session =
            read_tui_turn(&socket, turn_at(&socket), |_| Some(secret_key())).expect("session");
        assert_eq!(session.session_id, "current");
        assert_eq!(session.durable_session_id, None);
        assert_eq!(
            session.session_path.as_deref(),
            Some("/sessions/current.jsonl")
        );
        assert_eq!(session.cwd, "/work");
        assert_eq!(session.name, None);
        assert_eq!(session.status, None);
        assert_eq!(session.kind.as_deref(), Some("interactive"));
        assert!(!session.archived);
        assert!(!session.dormant);
        assert!(session.busy_turn);
        assert_eq!(session.activity.as_deref(), Some("running"));
        assert_eq!(session.error_code, None);
        assert_eq!(session.turn_id, None);
        assert_eq!(session.model, None);
        assert_eq!(session.waiting, None);
        assert_eq!(session.engine_version, None);
        assert_eq!(session.created_at, None);
        assert_eq!(session.updated_at, None);
        assert_eq!(session.endpoint_kind, GatewayEndpointKind::Tui);
        assert!(session.controls.is_empty());
        assert_eq!(session.socket, socket);
        assert_eq!(session.thread_id(), "current");

        publisher.stop();
        assert!(!Path::new(&turn).exists());
        assert!(!Path::new(&format!("{turn}.tmp")).exists());
        assert!(read_tui_turn(&socket, now_ms(), |_| Some(secret_key())).is_none());
        assert!(log_messages(&logs).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_session_without_a_path_publishes_null_and_reads_back_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, None, &logs);
        publisher.publish();

        let payload = turn_payload(&socket);
        assert!(payload.get("sessionPath").is_some_and(Value::is_null));
        let session =
            read_tui_turn(&socket, turn_at(&socket), |_| Some(secret_key())).expect("session");
        assert_eq!(session.session_path, None);
    }

    #[cfg(unix)]
    #[test]
    fn reader_rejects_a_short_or_wrong_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        publisher.publish();
        let at = turn_at(&socket);

        assert!(read_tui_turn(&socket, at, |_| Some(vec![7u8; 31])).is_none());
        assert!(read_tui_turn(&socket, at, |_| Some(vec![7u8; 33])).is_none());
        assert!(read_tui_turn(&socket, at, |_| Some(vec![8u8; 32])).is_none());
        assert!(read_tui_turn(&socket, at, |_| None).is_none());
        assert!(read_tui_turn(&socket, at, |_| Some(secret_key())).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn publisher_rejects_a_bad_secret_and_keeps_its_first_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);

        write_secret(&socket, &[7u8; 31]);
        publisher.publish();
        assert!(!Path::new(&format!("{socket}.turn")).exists());
        assert_eq!(log_messages(&logs), vec![PUBLISH_WARNING.to_owned()]);

        write_secret(&socket, &secret_key());
        publisher.publish();
        let at = turn_at(&socket);
        assert!(read_tui_turn(&socket, at, |_| Some(secret_key())).is_some());

        write_secret(&socket, &[8u8; 32]);
        publisher.publish();
        let at = turn_at(&socket);
        assert!(read_tui_turn(&socket, at, |_| Some(vec![8u8; 32])).is_none());
        assert!(read_tui_turn(&socket, at, |_| Some(secret_key())).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn reader_rejects_tampered_or_malformed_heartbeats() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        let key = key32();
        let payload = r#"{"pid":1,"at":1000,"sessionId":"current","cwd":"/work"}"#;
        let signature = turn_signature(&key, payload);
        let turn = format!("{socket}.turn");
        let read =
            |now: i64| read_tui_turn_with_liveness(&socket, now, |_| Some(secret_key()), |_| true);

        fs::write(&turn, format!("{signature}\n{payload}")).expect("write turn");
        let session = read(1000).expect("valid session");
        assert_eq!(session.session_id, "current");
        assert_eq!(session.session_path, None);

        let tampered = payload.replace("/work", "/evil");
        fs::write(&turn, format!("{signature}\n{tampered}")).expect("write turn");
        assert!(read(1000).is_none());

        let replacement = if signature.starts_with('0') { "1" } else { "0" };
        let mut bad_signature = signature.clone();
        bad_signature.replace_range(0..1, replacement);
        fs::write(&turn, format!("{bad_signature}\n{payload}")).expect("write turn");
        assert!(read(1000).is_none());

        fs::write(&turn, format!("{signature}x{payload}")).expect("write turn");
        assert!(read(1000).is_none());

        fs::write(&turn, &signature[..10]).expect("write turn");
        assert!(read(1000).is_none());

        fs::write(&turn, [0xffu8; 70]).expect("write turn");
        assert!(read(1000).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn reader_requires_valid_identity_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        let key = key32();
        let invalid = [
            r#"{"pid":0,"at":1000,"sessionId":"current","cwd":"/work"}"#,
            r#"{"pid":-1,"at":1000,"sessionId":"current","cwd":"/work"}"#,
            r#"{"pid":2147483648,"at":1000,"sessionId":"current","cwd":"/work"}"#,
            r#"{"pid":4294967296,"at":1000,"sessionId":"current","cwd":"/work"}"#,
            r#"{"pid":1.5,"at":1000,"sessionId":"current","cwd":"/work"}"#,
            r#"{"pid":1,"at":"1000","sessionId":"current","cwd":"/work"}"#,
            r#"{"pid":1,"at":1000,"sessionId":"","cwd":"/work"}"#,
            r#"{"pid":1,"at":1000,"sessionId":42,"cwd":"/work"}"#,
            r#"{"pid":1,"at":1000,"sessionId":"current"}"#,
            r#"{"pid":1,"at":1000,"sessionId":"current","cwd":null}"#,
            r#"null"#,
            r#"not json"#,
        ];
        for payload in invalid {
            write_signed_turn(&socket, &key, payload);
            assert!(
                read_tui_turn_with_liveness(&socket, 1000, |_| Some(secret_key()), |_| true)
                    .is_none(),
                "payload must be rejected: {payload}"
            );
        }

        write_signed_turn(
            &socket,
            &key,
            &format!(
                r#"{{"pid":{},"at":1000,"sessionId":"current","cwd":"/work"}}"#,
                i32::MAX
            ),
        );
        let session = read_tui_turn_with_liveness(&socket, 1000, |_| Some(secret_key()), |_| true)
            .expect("valid session");
        assert_eq!(session.session_id, "current");
    }

    #[cfg(unix)]
    #[test]
    fn reader_enforces_the_turn_ttl_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        let at = 10_000i64;
        write_signed_turn(
            &socket,
            &key32(),
            &format!(r#"{{"pid":1,"at":{at},"sessionId":"current","cwd":"/work"}}"#),
        );
        let read =
            |now: i64| read_tui_turn_with_liveness(&socket, now, |_| Some(secret_key()), |_| true);

        assert!(read(at).is_some());
        assert!(read(at + TUI_TURN_TTL_MS - 1).is_some());
        assert!(read(at + TUI_TURN_TTL_MS).is_none());
        assert!(read(at - 1).is_none());
        assert!(read(i64::MIN).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn reader_requires_the_control_socket_to_be_a_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        write_secret(&socket, &secret_key());
        write_signed_turn(
            &socket,
            &key32(),
            r#"{"pid":1,"at":1000,"sessionId":"current","cwd":"/work"}"#,
        );
        let read = || read_tui_turn_with_liveness(&socket, 1000, |_| Some(secret_key()), |_| true);

        assert!(read().is_none());

        fs::write(&socket, b"not a socket").expect("regular file");
        assert!(read().is_none());

        fs::remove_file(&socket).expect("remove regular file");
        let _listener = bind_socket(&socket);
        assert!(read().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn reader_rejects_a_dead_or_unconfirmed_pid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        publisher.publish();
        let at = turn_at(&socket);

        assert!(
            read_tui_turn_with_liveness(&socket, at, |_| Some(secret_key()), |_| false).is_none()
        );
        let session = read_tui_turn_with_liveness(
            &socket,
            at,
            |_| Some(secret_key()),
            |pid| pid == std::process::id(),
        )
        .expect("live pid");
        assert_eq!(session.session_id, "current");
        assert!(read_tui_turn(&socket, at, |_| Some(secret_key())).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn publish_warns_once_per_failure_streak() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);

        publisher.publish();
        publisher.publish();
        assert_eq!(log_messages(&logs), vec![PUBLISH_WARNING.to_owned()]);

        write_secret(&socket, &secret_key());
        publisher.publish();
        assert_eq!(log_messages(&logs), vec![PUBLISH_WARNING.to_owned()]);

        let turn = format!("{socket}.turn");
        fs::remove_file(&turn).expect("remove turn");
        fs::create_dir(&turn).expect("directory at turn path");
        publisher.publish();
        publisher.publish();
        assert_eq!(log_messages(&logs).len(), 2);
        assert_eq!(log_messages(&logs)[1], PUBLISH_WARNING);

        fs::remove_dir(&turn).expect("remove directory");
        publisher.publish();
        assert_eq!(log_messages(&logs).len(), 2);
        assert!(Path::new(&turn).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn stop_before_publish_leaves_files_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        let turn = format!("{socket}.turn");
        fs::write(&turn, b"existing").expect("write turn");
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, None, &logs);

        publisher.stop();
        assert!(Path::new(&turn).exists());
        assert!(log_messages(&logs).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn stop_removes_the_heartbeat_and_a_stale_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        publisher.publish();
        let turn = format!("{socket}.turn");
        let temp = format!("{turn}.tmp");
        fs::write(&temp, b"stale").expect("write stale temp");

        publisher.stop();
        assert!(!Path::new(&turn).exists());
        assert!(!Path::new(&temp).exists());
        assert!(log_messages(&logs).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn stop_logs_when_the_heartbeat_cannot_be_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        publisher.publish();
        let turn = format!("{socket}.turn");
        fs::remove_file(&turn).expect("remove turn");
        fs::create_dir(&turn).expect("directory at turn path");

        publisher.stop();
        assert_eq!(log_messages(&logs), vec![REMOVE_WARNING.to_owned()]);
    }

    #[cfg(unix)]
    #[test]
    fn an_unfinished_refresh_file_does_not_block_the_next_turn_and_an_abandoned_one_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        let refresh_temp = format!("{socket}.turn.new");
        fs::write(&refresh_temp, b"partial").expect("write unfinished refresh");
        publisher.publish();
        assert!(Path::new(&format!("{socket}.turn")).is_file());

        fs::write(&refresh_temp, b"partial").expect("write unfinished refresh");
        {
            let mut state = lock_state(&publisher.inner);
            state.refreshing = true;
        }
        publisher.stop();
        assert!(!Path::new(&refresh_temp).exists());
        assert!(log_messages(&logs).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_refresh_rewrites_the_heartbeat_in_the_background() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        publisher.start();
        // Remove what `start()` wrote, so only a real renewal can bring the heartbeat back.
        let turn = format!("{socket}.turn");
        fs::remove_file(&turn).expect("remove first heartbeat");
        {
            let mut state = lock_state(&publisher.inner);
            state.refreshing = true;
            state.due = true;
        }
        refresh_loop(Arc::clone(&publisher.inner)).await;
        let session = read_tui_turn(&socket, now_ms(), |_| Some(secret_key())).expect("heartbeat");
        assert_eq!(session.session_id, "current");
        assert!(log_messages(&logs).is_empty());
        assert!(!Path::new(&format!("{socket}.turn.new")).exists());
        {
            let state = lock_state(&publisher.inner);
            assert!(!state.refreshing);
            assert!(!state.due);
        }
        publisher.stop();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_stale_refresh_generation_does_not_publish_and_clears_its_due_flag() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        publisher.start();
        let turn = format!("{socket}.turn");
        fs::remove_file(&turn).expect("remove first heartbeat");
        let stale = lock_state(&publisher.inner).generation;
        {
            let mut state = lock_state(&publisher.inner);
            state.refreshing = true;
            state.due = true;
            abandon_refresh(&publisher.inner, &mut state);
        }
        assert!(!publish_for_generation(&publisher.inner, stale));
        assert!(!Path::new(&turn).exists());
        refresh_loop(Arc::clone(&publisher.inner)).await;
        assert!(!Path::new(&turn).exists());
        {
            let state = lock_state(&publisher.inner);
            assert!(!state.refreshing);
            assert!(!state.due);
        }
        assert!(log_messages(&logs).is_empty());
        publisher.stop();
    }

    #[cfg(unix)]
    #[test]
    fn start_without_a_runtime_publishes_immediately() {
        assert!(tokio::runtime::Handle::try_current().is_err());
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);

        publisher.start();
        assert!(Path::new(&format!("{socket}.turn")).exists());
        assert!(lock_state(&publisher.inner).timer.is_none());
        assert!(log_messages(&logs).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn start_publishes_immediately_and_keeps_one_timer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);

        publisher.start();
        let turn = format!("{socket}.turn");
        assert!(Path::new(&turn).exists());
        let first_id = {
            let state = lock_state(&publisher.inner);
            format!("{:?}", state.timer.as_ref().expect("timer").id())
        };

        publisher.start();
        let second_id = {
            let state = lock_state(&publisher.inner);
            format!("{:?}", state.timer.as_ref().expect("timer").id())
        };
        assert_eq!(first_id, second_id);

        publisher.stop();
        assert!(lock_state(&publisher.inner).timer.is_none());
        assert!(!Path::new(&turn).exists());
        assert!(log_messages(&logs).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn reader_rejects_a_reaped_child_pid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn dead child");
        let dead_pid = child.id();
        child.wait().expect("wait for dead child");
        write_signed_turn(
            &socket,
            &key32(),
            &format!(r#"{{"pid":{dead_pid},"at":1000,"sessionId":"current","cwd":"/work"}}"#),
        );

        assert!(
            read_tui_turn_with_liveness(&socket, 1000, |_| Some(secret_key()), |_| true).is_some()
        );
        assert!(read_tui_turn(&socket, 1000, |_| Some(secret_key())).is_none());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn stale_timer_generation_cannot_recreate_heartbeat_after_stop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        let turn = format!("{socket}.turn");

        publisher.start();
        let first_gen = lock_state(&publisher.inner).generation;
        assert!(Path::new(&turn).exists());

        publisher.stop();
        assert!(!Path::new(&turn).exists());
        assert!(!publish_for_generation(&publisher.inner, first_gen));
        assert!(!Path::new(&turn).exists());
        assert!(!lock_state(&publisher.inner).published);

        publisher.start();
        let second_gen = lock_state(&publisher.inner).generation;
        assert_ne!(first_gen, second_gen);
        assert!(!publish_for_generation(&publisher.inner, first_gen));
        publisher.stop();
        assert!(log_messages(&logs).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn dropping_started_publisher_aborts_timer_and_removes_heartbeat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        let turn = format!("{socket}.turn");
        let weak = Arc::downgrade(&publisher.inner);

        publisher.start();
        assert!(Path::new(&turn).exists());
        assert_eq!(weak.strong_count(), 2);

        drop(publisher);
        assert!(!Path::new(&turn).exists());
        for _ in 0..8 {
            if weak.strong_count() == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(weak.strong_count(), 0);
        assert!(log_messages(&logs).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn dropping_published_publisher_without_timer_removes_heartbeat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = temp_socket(&dir);
        let _listener = bind_socket(&socket);
        write_secret(&socket, &secret_key());
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let publisher = publisher_with(&socket, Some("/sessions/current.jsonl"), &logs);
        let turn = format!("{socket}.turn");

        publisher.publish();
        assert!(Path::new(&turn).exists());

        drop(publisher);
        assert!(!Path::new(&turn).exists());
        assert!(log_messages(&logs).is_empty());
    }
}
