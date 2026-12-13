//! Port of senpi `extension/lazy-bridge.ts` (senpi#8110): the codemode bridge HTTP server starts
//! on the first request for its endpoint instead of at session start, so a session whose kernels
//! never call it back over HTTP opens no listening socket.

use crate::bridge::http_server::{BridgeServerHandle, BridgeServerOptions, start_bridge_server};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

pub type BridgeOptionsFactory = Arc<dyn Fn() -> BridgeServerOptions + Send + Sync>;

const DISPOSED: &str = "codemode bridge server is disposed";

pub struct LazyBridge {
    create_options: BridgeOptionsFactory,
    /// Serializes starts so concurrent callers share one server.
    handle: tokio::sync::Mutex<Option<BridgeServerHandle>>,
    /// The running server's `(port, token)`, readable without waiting for a start in flight.
    endpoint: Mutex<Option<(u16, String)>>,
    disposed: AtomicBool,
}

impl LazyBridge {
    pub fn new(create_options: BridgeOptionsFactory) -> Self {
        Self {
            create_options,
            handle: tokio::sync::Mutex::new(None),
            endpoint: Mutex::new(None),
            disposed: AtomicBool::new(false),
        }
    }

    /// The endpoint when the server is running; `None` before the first [`Self::ensure`].
    pub fn current(&self) -> Option<(u16, String)> {
        self.endpoint.lock().expect("bridge endpoint").clone()
    }

    /// Starts the server once and returns its endpoint; refused after [`Self::close`].
    pub async fn ensure(&self) -> Result<(u16, String), String> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(DISPOSED.into());
        }
        let mut handle = self.handle.lock().await;
        if let Some(handle) = handle.as_ref() {
            return Ok((handle.port, handle.token.clone()));
        }
        if self.disposed.load(Ordering::SeqCst) {
            return Err(DISPOSED.into());
        }
        let started = start_bridge_server((self.create_options)())
            .await
            .map_err(|error| error.to_string())?;
        // A close that began while this start ran owns the outcome: the new server never escapes.
        if self.disposed.load(Ordering::SeqCst) {
            started.close().await;
            return Err(DISPOSED.into());
        }
        let endpoint = (started.port, started.token.clone());
        *self.endpoint.lock().expect("bridge endpoint") = Some(endpoint.clone());
        *handle = Some(started);
        Ok(endpoint)
    }

    /// Refuses later starts and closes the server if one runs, after any start in flight settles.
    pub async fn close(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        let handle = self.handle.lock().await.take();
        *self.endpoint.lock().expect("bridge endpoint") = None;
        if let Some(handle) = handle {
            handle.close().await;
        }
    }
}
