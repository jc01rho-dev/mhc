//! Pooled `reqwest::Client` for provider HTTP send paths, one per tokio runtime.
//!
//! PERF-DIVERGENCE(senpi packages/ai/src/api/anthropic.ts): upstream builds a new SDK client per request but Bun fetch shares a keep-alive agent; this port reuses one pooled reqwest client. Requests are identical.
//!
//! The pool is per runtime because a pooled connection's I/O is driven by the runtime that
//! opened it: mhc runs several runtimes in one process (in-process child agents, memory and
//! task hosts), and a connection checked out after its runtime shut down fails the request.
//!
//! Clients come from `maho_support::http`, which trusts the system certificates as well as the
//! bundled roots.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::runtime::{Handle, Id};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

pub use maho_support::http::{client, client_builder, tls_config};

/// `tokio_tungstenite::connect_async` with [`tls_config`], for `wss` providers.
pub async fn connect_websocket<R>(
    request: R,
) -> Result<
    (WebSocketStream<MaybeTlsStream<TcpStream>>, Response),
    tokio_tungstenite::tungstenite::Error,
>
where
    R: IntoClientRequest + Unpin,
{
    let connector = Connector::Rustls(Arc::new(tls_config(&[])));
    tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector)).await
}

/// Bound on remembered runtimes; past it the map is cleared (clients of dropped runtimes are
/// only reclaimed then, and live ones are rebuilt on their next request).
const MAX_RUNTIMES: usize = 64;

/// Connect timeout covering DNS, TCP handshake, proxy CONNECT tunnel, and TLS handshake.
/// 25 s avoids false aborts on slow working links (e.g. 2 s RTT with 5% packet loss and an
/// HTTP proxy) while bounding dead handshakes well below the 60 s / 300 s stream guards.
pub(crate) const PROVIDER_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);

/// Kernel TCP keepalive probes detect silently dropped HTTP/1.1 or post-sleep sockets without
/// disturbing slow reasoning models (the peer OS TCP stack answers probes automatically).
pub(crate) const PROVIDER_TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
pub(crate) const PROVIDER_TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub(crate) const PROVIDER_TCP_KEEPALIVE_RETRIES: u32 = 3;

/// Shared pool, connect-timeout, and keepalive defaults for provider HTTP clients.
pub(crate) fn pool_client_builder() -> reqwest::ClientBuilder {
    client_builder()
        .tcp_nodelay(true)
        .connect_timeout(PROVIDER_CONNECT_TIMEOUT)
        .tcp_keepalive(PROVIDER_TCP_KEEPALIVE_IDLE)
        .tcp_keepalive_interval(PROVIDER_TCP_KEEPALIVE_INTERVAL)
        .tcp_keepalive_retries(PROVIDER_TCP_KEEPALIVE_RETRIES)
        .pool_idle_timeout(Duration::from_secs(90))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
}

fn build() -> reqwest::Client {
    pool_client_builder().build().unwrap_or_else(|_| client())
}

static CLIENTS: LazyLock<Mutex<HashMap<Id, reqwest::Client>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The keep-alive connection pool of the current tokio runtime (clones share the pool).
/// Outside a runtime it returns a fresh client.
pub fn shared_http_client() -> reqwest::Client {
    let Ok(handle) = Handle::try_current() else {
        return build();
    };
    let mut clients = CLIENTS.lock().unwrap_or_else(|error| error.into_inner());
    if clients.len() >= MAX_RUNTIMES && !clients.contains_key(&handle.id()) {
        clients.clear();
    }
    clients.entry(handle.id()).or_insert_with(build).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_client_per_runtime() {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
        };
        let (first, second) = (runtime(), runtime());
        let first_id = first.handle().id();
        let second_id = second.handle().id();
        first.block_on(async { shared_http_client() });
        second.block_on(async { shared_http_client() });
        let clients = CLIENTS.lock().expect("clients");
        assert!(clients.contains_key(&first_id));
        assert!(clients.contains_key(&second_id));
    }

    /// A listener that accepts a connection and never answers the TLS handshake.
    async fn spawn_blackhole_listener() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind blackhole");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    // Hold the socket open silently until the peer closes.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                });
            }
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn connect_timeout_aborts_blackholed_handshake() {
        let (addr, server) = spawn_blackhole_listener().await;
        let url = format!("https://{addr}/v1/messages");

        // The shared defaults carry a bounded connect timeout (well below the stream guards).
        assert_eq!(PROVIDER_CONNECT_TIMEOUT, Duration::from_secs(25));
        assert_eq!(PROVIDER_TCP_KEEPALIVE_IDLE, Duration::from_secs(30));
        assert_eq!(PROVIDER_TCP_KEEPALIVE_INTERVAL, Duration::from_secs(10));
        assert_eq!(PROVIDER_TCP_KEEPALIVE_RETRIES, 3);

        // A configured client aborts at its connect timeout instead of hanging on the handshake.
        let client = pool_client_builder()
            .no_proxy()
            .connect_timeout(Duration::from_millis(120))
            .build()
            .expect("client");
        let error = client
            .post(&url)
            .send()
            .await
            .expect_err("blackholed TLS handshake must time out");
        assert!(error.is_connect(), "expected connect error: {error:?}");
        assert!(error.is_timeout(), "expected timeout error: {error:?}");

        server.abort();
    }

    #[tokio::test]
    async fn post_body_already_sent_is_never_sent_twice() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let received = Arc::new(AtomicUsize::new(0));
        let received_srv = Arc::clone(&received);
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let counter = Arc::clone(&received_srv);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    while let Ok(n) = socket.read(&mut tmp).await {
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(12).any(|w| w == b"UNIQUE_TOKEN") {
                            counter.fetch_add(1, Ordering::SeqCst);
                            // Drop connection after body was received, before sending headers.
                            break;
                        }
                    }
                });
            }
        });

        let client = pool_client_builder().no_proxy().build().expect("client");
        let error = client
            .post(format!("http://{addr}/v1/messages"))
            .body("{\"payload\":\"UNIQUE_TOKEN\"}")
            .send()
            .await
            .expect_err("server closed before headers");

        assert!(
            !error.is_connect(),
            "error after sending body must not look like a connect failure: {error:?}"
        );
        assert_eq!(
            received.load(Ordering::SeqCst),
            1,
            "request body must never be transmitted twice"
        );

        server.abort();
    }
}
