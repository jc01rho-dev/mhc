//! One spare, already-authenticated engine hop the supervisor keeps for the next public client (senpi
//! `host-spare-hop.ts`, senpi#7055).
//!
//! A client's handshake used to wait for the supervisor to open and authenticate a fresh hop to the engine (two
//! engine loop turns) before its challenge could even be forwarded (a third). On a busy engine each turn can
//! take a second, so the client's 2 s handshake budget expired. With a spare, only the forwarded challenge needs
//! an engine turn.
//!
//! - The engine still authenticates every hop: a spare is opened through the same internal handshake as before.
//! - A spare classifies itself as an observer on the engine with one observing `get_protocol_info`, so it is
//!   never occupancy or an unclassified connection there, and it holds no attachment, seat or session.
//! - Records the engine sends while the spare idles (broadcasts) are discarded, so its client sees only what
//!   arrives after it took the hop, as with a hop opened for it. A spare caught mid-record is discarded instead
//!   of handed out.
//! - A spare goes to exactly one client and is never returned: its client's disconnect closes it.
//! - Exactly one spare exists; the refill runs on the supervisor's timer, off the client's path, and a failing
//!   refill backs off and gives up after a bounded number of attempts, so a dead engine is never retried in a
//!   hot loop.
use crate::host_lifecycle_proxy::BoxedHop;
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

/// The observing probe that classifies a spare as an observer on the engine.
pub const SPARE_PROBE_ID: &str = "internal-spare";
/// Refill delays after consecutive failures, after the first immediate attempt; the refill then gives up.
pub const SPARE_RETRY_DELAYS_MS: [u64; 4] = [250, 500, 1000, 2000];

/// A spare that is ready to hand over: its idle discard is running until told to stop.
struct ReadySpare {
    /// Which spare this is, so a loss reported for it never clears a newer one.
    id: u64,
    /// Set by whichever side reports this spare lost first: a loss counts once.
    lost_counted: Arc<AtomicBool>,
    reader: Arc<tokio::sync::Mutex<Option<tokio::io::ReadHalf<BoxedHop>>>>,
    writer: Arc<tokio::sync::Mutex<Option<tokio::io::WriteHalf<BoxedHop>>>>,
    stop: tokio::sync::watch::Sender<bool>,
    /// The idle discard's result, awaited once by the hand-over.
    idle: tokio::sync::Mutex<Option<tokio::task::JoinHandle<bool>>>,
    idle_abort: tokio::task::AbortHandle,
}

impl ReadySpare {
    /// Hands the hop to its one client: `false` (nothing) when it died or holds a partial record.
    async fn hand_over(&self) -> Option<BoxedHop> {
        let _ = self.stop.send(true);
        let idle = self.idle.lock().await.take()?;
        if !idle.await.ok()? {
            return None;
        }
        let reader = self.reader.lock().await.take()?;
        let writer = self.writer.lock().await.take()?;
        Some(reader.unsplit(writer))
    }

    fn destroy(&self) {
        self.idle_abort.abort();
    }
}

/// The one spare the supervisor keeps ready (senpi `SpareHop`).
pub struct SpareHop {
    open: Arc<dyn Fn() -> BoxFuture<'static, std::io::Result<BoxedHop>> + Send + Sync>,
    state: Mutex<SpareState>,
}

#[derive(Default)]
struct SpareState {
    next_id: u64,
    spare: Option<Arc<ReadySpare>>,
    refilling: Option<tokio::task::AbortHandle>,
    failures: usize,
    disposed: bool,
}

impl SpareHop {
    /// `open` opens one engine hop through the same internal handshake a client hop uses. Refills start at once.
    pub fn new(
        open: impl Fn() -> BoxFuture<'static, std::io::Result<BoxedHop>> + Send + Sync + 'static,
    ) -> Arc<Self> {
        let spare = Arc::new(Self {
            open: Arc::new(open),
            state: Mutex::new(SpareState::default()),
        });
        spare.arm(0);
        spare
    }

    /// The spare, ready or still opening, for one client; `None` sends the client down its own hop as before.
    pub async fn take(self: &Arc<Self>) -> Option<BoxedHop> {
        let spare = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .spare
            .take();
        self.arm(0);
        let spare = spare?;
        match spare.hand_over().await {
            Some(hop) => {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.failures = 0;
                Some(hop)
            }
            None => {
                self.spare_lost(spare.id, &spare.lost_counted);
                None
            }
        }
    }

    /// Disposes the spare and any refill in flight (the proxy's close and the supervisor's stop).
    pub fn dispose(&self) {
        let (spare, refilling) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.disposed = true;
            (state.spare.take(), state.refilling.take())
        };
        if let Some(refilling) = refilling {
            refilling.abort();
        }
        if let Some(spare) = spare {
            spare.destroy();
        }
    }

    /// Starts the one refill, after `delay_ms`. The state lock is held across the spawn so the task cannot settle
    /// before its handle is recorded, and `refilling` stays set until the open it runs has settled: one spare, one
    /// refill in flight.
    fn arm(self: &Arc<Self>, delay_ms: u64) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.disposed || state.refilling.is_some() || state.spare.is_some() {
            return;
        }
        let this = self.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            this.refill().await;
        });
        state.refilling = Some(handle.abort_handle());
    }

    async fn refill(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.disposed || state.spare.is_some() {
                state.refilling = None;
                return;
            }
        }
        let opened = self.open_spare().await;
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.refilling = None;
        match opened {
            Some(spare) if state.disposed => {
                drop(state);
                spare.destroy();
            }
            Some(spare) => state.spare = Some(spare),
            None => {
                drop(state);
                self.open_failed();
            }
        }
    }

    /// The next backoff after one more failure; `None` once the refill gives up.
    fn next_delay(state: &mut SpareState) -> Option<u64> {
        let delay = SPARE_RETRY_DELAYS_MS.get(state.failures).copied();
        state.failures += 1;
        delay
    }

    /// A refill's open failed: back off, then give up.
    fn open_failed(self: &Arc<Self>) {
        let delay = Self::next_delay(&mut self.state.lock().unwrap_or_else(|p| p.into_inner()));
        if let Some(delay) = delay {
            self.arm(delay);
        }
    }

    /// The spare `id` died idle or was discarded mid-record: it is removed (and torn down) only when it is still the
    /// spare held, so a newer refill is never cleared, and a loss counts once however many sides report it.
    fn spare_lost(self: &Arc<Self>, id: u64, counted: &AtomicBool) {
        if counted.swap(true, Ordering::SeqCst) {
            return;
        }
        let (stale, delay) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let stale = state.spare.take_if(|spare| spare.id == id);
            (stale, Self::next_delay(&mut state))
        };
        if let Some(stale) = stale {
            stale.destroy();
        }
        if let Some(delay) = delay {
            self.arm(delay);
        }
    }

    async fn open_spare(self: &Arc<Self>) -> Option<Arc<ReadySpare>> {
        let mut hop = (self.open)().await.ok()?;
        let probe = format!(
            "{{\"id\":\"{SPARE_PROBE_ID}\",\"type\":\"get_protocol_info\",\"observe\":true}}\n"
        );
        if hop.write_all(probe.as_bytes()).await.is_err() || hop.flush().await.is_err() {
            return None;
        }
        // Read until the probe's own answer lands, discarding whatever arrived before it.
        let mut lines = tokio::io::BufReader::new(hop);
        loop {
            let mut line = String::new();
            match lines.read_line(&mut line).await {
                Ok(0) | Err(_) => return None,
                Ok(_) => {
                    if line.contains(&format!("\"id\":\"{SPARE_PROBE_ID}\"")) {
                        break;
                    }
                }
            }
        }
        let hop = lines.into_inner();
        let (reader, writer) = tokio::io::split(hop);
        let holder_reader = std::sync::Arc::new(tokio::sync::Mutex::new(Some(reader)));
        let holder_writer = std::sync::Arc::new(tokio::sync::Mutex::new(Some(writer)));
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let pump_reader = holder_reader.clone();
        let owner = self.clone();
        let id = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.next_id += 1;
            state.next_id
        };
        let lost_counted = Arc::new(AtomicBool::new(false));
        let idle_counted = lost_counted.clone();
        let idle = tokio::spawn(async move {
            let mut reader = match pump_reader.lock().await.take() {
                Some(reader) => reader,
                None => return false,
            };
            let mut partial = String::new();
            let mut chunk = [0u8; 8192];
            let clean = loop {
                tokio::select! {
                    _ = stop_rx.changed() => break partial.is_empty(),
                    read = reader.read(&mut chunk) => match read {
                        Ok(0) | Err(_) => break false,
                        Ok(count) => {
                            partial.push_str(&String::from_utf8_lossy(&chunk[..count]));
                            while let Some(newline) = partial.find('\n') {
                                partial.drain(..=newline);
                            }
                        }
                    },
                }
            };
            *pump_reader.lock().await = Some(reader);
            // A spare that died idle (or was caught mid-record) is lost here, exactly as upstream's idle
            // `lostWhileIdle` does; a clean handover stop is not a loss.
            if !clean {
                owner.spare_lost(id, &idle_counted);
            }
            clean
        });
        let idle_abort = idle.abort_handle();
        Some(Arc::new(ReadySpare {
            id,
            lost_counted,
            reader: holder_reader,
            writer: holder_writer,
            stop: stop_tx,
            idle: tokio::sync::Mutex::new(Some(idle)),
            idle_abort,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A stepped engine: answers `get_protocol_info` on one turn per connection, then stays silent. Every answer
    /// names the connection it came on (`"connection": 1` for the first one accepted), so a test can tell which
    /// engine connection a client's hop is. `accepted` counts the connections it took; `answered` counts the
    /// probes it answered.
    #[cfg(unix)]
    fn stepped_engine(
        listener: tokio::net::UnixListener,
    ) -> (
        tokio::task::JoinHandle<()>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let accepted = Arc::new(AtomicUsize::new(0));
        let answered = Arc::new(AtomicUsize::new(0));
        let counted_a = accepted.clone();
        let counted_b = answered.clone();
        let serve = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let connection = counted_a.fetch_add(1, Ordering::SeqCst) + 1;
                let answered = counted_b.clone();
                tokio::spawn(async move {
                    let mut lines = tokio::io::BufReader::new(socket);
                    let mut line = String::new();
                    while lines.read_line(&mut line).await.unwrap_or(0) != 0 {
                        let request: serde_json::Value =
                            serde_json::from_str(&line).unwrap_or_default();
                        let reply = serde_json::json!({
                            "id": request["id"],
                            "type": "response",
                            "command": "get_protocol_info",
                            "success": true,
                            "data": {"capabilities": [], "connection": connection},
                        });
                        answered.fetch_add(1, Ordering::SeqCst);
                        if lines
                            .get_mut()
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }
                        line.clear();
                    }
                });
            }
        });
        (serve, accepted, answered)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_ready_spare_needs_no_engine_accept_and_is_never_handed_to_a_second_client() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let engine_path = temp.path().join("engine.sock");
        let listener = tokio::net::UnixListener::bind(&engine_path).unwrap();
        let (serve, accepted, answered) = stepped_engine(listener);
        let opens = Arc::new(AtomicUsize::new(0));
        let counted = opens.clone();
        let path = engine_path.to_string_lossy().into_owned();
        let spare = SpareHop::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            let path = path.clone();
            Box::pin(async move {
                Ok(Box::new(tokio::net::UnixStream::connect(&path).await?) as BoxedHop)
            })
        });
        // The spare classified itself with one observing probe.
        let bound = std::time::Duration::from_secs(10);
        tokio::time::timeout(bound, async {
            while answered.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the spare probes the engine");
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        // The probe is answered before the spare is stored, so the hand-out waits for it.
        let mut first = tokio::time::timeout(bound, async {
            loop {
                if let Some(hop) = spare.take().await {
                    break hop;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the ready spare");
        first
            .write_all(b"{\"id\":\"x\",\"type\":\"get_protocol_info\",\"observe\":true}\n")
            .await
            .unwrap();
        let mut lines = tokio::io::BufReader::new(first);
        let mut line = String::new();
        tokio::time::timeout(bound, lines.read_line(&mut line))
            .await
            .expect("one engine turn after the spare")
            .unwrap();
        assert!(line.contains("\"id\":\"x\""), "{line}");
        // The client's hop is the engine connection the spare opened beforehand, not one accepted for the client.
        assert!(line.contains("\"connection\":1"), "{line}");

        // The next client takes the refilled spare (a second engine connection), never the same hop.
        let mut second = tokio::time::timeout(bound, async {
            loop {
                if let Some(hop) = spare.take().await {
                    break hop;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the refill is handed out");
        second
            .write_all(b"{\"id\":\"y\",\"type\":\"get_protocol_info\",\"observe\":true}\n")
            .await
            .unwrap();
        let mut lines = tokio::io::BufReader::new(second);
        let mut line = String::new();
        tokio::time::timeout(bound, lines.read_line(&mut line))
            .await
            .expect("the refilled spare answers")
            .unwrap();
        assert!(line.contains("\"id\":\"y\""), "{line}");
        // The refill is the engine's second connection, never the hop the first client already holds.
        assert!(line.contains("\"connection\":2"), "{line}");
        assert!(accepted.load(Ordering::SeqCst) >= 2);
        assert!(opens.load(Ordering::SeqCst) >= 2);
        spare.dispose();
        serve.abort();
    }

    /// 7055-spare-hop.test.ts "backs off a failing refill and gives up after a bounded number of attempts".
    #[tokio::test(start_paused = true)]
    async fn a_failing_refill_backs_off_and_gives_up() {
        let opens = Arc::new(AtomicUsize::new(0));
        let counted = opens.clone();
        let spare = SpareHop::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(std::io::Error::other("refused")) })
        });
        // Initial attempt + the four backoff delays, then no more.
        for delay in [0u64, 250, 500, 1000, 2000] {
            tokio::time::advance(std::time::Duration::from_millis(delay)).await;
            tokio::task::yield_now().await;
        }
        let before = opens.load(Ordering::SeqCst);
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            opens.load(Ordering::SeqCst),
            before,
            "a dead engine is never retried in a hot loop"
        );
        assert!(before >= 5, "initial attempt plus four backoffs: {before}");
        assert!(spare.take().await.is_none());
        spare.dispose();
    }
}
