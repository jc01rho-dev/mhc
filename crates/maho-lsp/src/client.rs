//! One language server: a local child process or a link through the `mhc-lsp` daemon.
use crate::config::ResolvedServer;
use crate::error::LspError;
use crate::limits;
use crate::rpc::{Connection, RequestError};
use crate::servers::EXT_TO_LANG;
use crate::types::Diagnostic;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};

/// Waits around document sync and initialization (some servers need them before answering).
/// `post_open` and `post_diagnostics` are upper bounds: the wait ends as soon as the server
/// publishes diagnostics for the document.
#[derive(Clone, Copy, Debug)]
pub struct ClientTimings {
    /// After a spawned server's connection closes: for its exit to be observed and then its stderr
    /// to drain, at most (one budget for both).
    pub startup_probe: Duration,
    /// After the first `didOpen` of a document, at most.
    pub post_open: Duration,
    /// Before asking for diagnostics, at most.
    pub post_diagnostics: Duration,
}

impl Default for ClientTimings {
    fn default() -> Self {
        Self {
            startup_probe: Duration::from_millis(100),
            post_open: Duration::from_millis(1000),
            post_diagnostics: Duration::from_millis(500),
        }
    }
}

impl ClientTimings {
    /// No waits (tests, in-process servers). A closed connection still yields once so an exit the
    /// reaper is about to publish is reported.
    pub fn immediate() -> Self {
        Self {
            startup_probe: Duration::ZERO,
            post_open: Duration::ZERO,
            post_diagnostics: Duration::ZERO,
        }
    }
}

/// The language id for a file extension (with dot), `plaintext` when unknown.
pub fn language_id(extension: &str) -> &'static str {
    EXT_TO_LANG
        .iter()
        .find(|(ext, _)| *ext == extension)
        .map(|(_, id)| *id)
        .unwrap_or("plaintext")
}

/// `file://` URI of an absolute path.
pub fn path_to_uri(path: &Path) -> String {
    url::Url::from_file_path(path)
        .map(String::from)
        .unwrap_or_else(|()| format!("file://{}", path.display()))
}

/// Filesystem path of a `file://` URI.
pub fn uri_to_path(uri: &str) -> PathBuf {
    url::Url::parse(uri)
        .ok()
        .and_then(|url| url.to_file_path().ok())
        .unwrap_or_else(|| PathBuf::from(uri.strip_prefix("file://").unwrap_or(uri)))
}

/// Extension with leading dot (`.rs`), or `""`.
pub fn dotted_extension(path: &Path) -> String {
    path.extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default()
}

struct ProcessHandle {
    pid: Option<u32>,
    exit: watch::Receiver<Option<Option<i32>>>,
    /// `true` once everything the process wrote to stderr has been read (or it had no stderr).
    stderr_done: watch::Receiver<bool>,
    kill: mpsc::UnboundedSender<()>,
}

impl ProcessHandle {
    fn exit_code(&self) -> Option<Option<i32>> {
        *self.exit.borrow()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct Document {
    version: i64,
    text: String,
    /// The connection's publish sequence number when this text was sent.
    synced_at: u64,
}

/// A started language server.
pub struct LspClient {
    root: PathBuf,
    server: ResolvedServer,
    timings: ClientTimings,
    connection: Mutex<Option<Arc<Connection>>>,
    process: Mutex<Option<ProcessHandle>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    documents: tokio::sync::Mutex<HashMap<String, Document>>,
    pull_errors: Mutex<Vec<String>>,
    /// The server announced a `diagnosticProvider` (pull diagnostics) in `initialize`.
    pull_diagnostics: Mutex<bool>,
    via_daemon: Mutex<bool>,
}

impl LspClient {
    pub fn new(root: PathBuf, server: ResolvedServer, timings: ClientTimings) -> Self {
        Self {
            root,
            server,
            timings,
            connection: Mutex::new(None),
            process: Mutex::new(None),
            stderr: Arc::default(),
            documents: tokio::sync::Mutex::default(),
            pull_errors: Mutex::default(),
            pull_diagnostics: Mutex::new(false),
            via_daemon: Mutex::new(false),
        }
    }

    /// A client over an already connected peer (in-process servers, daemon links).
    pub fn with_connection(
        root: PathBuf,
        server: ResolvedServer,
        timings: ClientTimings,
        connection: Arc<Connection>,
    ) -> Self {
        let client = Self::new(root, server, timings);
        *lock(&client.connection) = Some(connection);
        client
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn server(&self) -> &ResolvedServer {
        &self.server
    }
    pub fn command(&self) -> Vec<String> {
        self.server.command.clone()
    }
    pub fn pid(&self) -> Option<u32> {
        lock(&self.process).as_ref().and_then(|process| process.pid)
    }
    /// Whether this client is linked through the daemon rather than owning its process.
    pub fn via_daemon(&self) -> bool {
        *lock(&self.via_daemon)
    }
    /// `textDocument/diagnostic` failures other than "unsupported".
    pub fn diagnostic_pull_errors(&self) -> Vec<String> {
        lock(&self.pull_errors).clone()
    }

    /// Environment the server is spawned with: ours, the server's overlay, `PATH` extended with
    /// `<root>/node_modules/.bin` when `root` is the trusted project directory.
    pub fn spawn_env(&self) -> Vec<(String, String)> {
        let base = std::env::var("PATH")
            .or_else(|_| std::env::var("Path"))
            .unwrap_or_default();
        let base = self.server.env.get("PATH").cloned().unwrap_or(base);
        let mut parts: Vec<PathBuf> = std::env::split_paths(&base).collect();
        parts.extend(self.server.project_bin_dirs(&self.root));
        let path = std::env::join_paths(parts.iter().filter(|part| !part.as_os_str().is_empty()))
            .map(|joined| joined.to_string_lossy().into_owned())
            .unwrap_or(base);
        let mut env: Vec<(String, String)> = self
            .server
            .env
            .iter()
            .filter(|(key, _)| key.as_str() != "PATH")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        env.push(("PATH".to_owned(), path));
        env
    }

    /// Spawns the server process (when not already connected).
    pub async fn start(&self) -> Result<(), LspError> {
        if lock(&self.connection).is_some() {
            return Ok(());
        }
        let Some((program, args)) = self.server.command.split_first() else {
            return Err(LspError::Spawn(format!(
                "LSP server {} has an empty command",
                self.server.id
            )));
        };
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(&self.root)
            .envs(self.spawn_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            LspError::Spawn(format!(
                "Failed to spawn LSP server {} ({program}): {error}",
                self.server.id
            ))
        })?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (stderr_done_sender, stderr_done) = watch::channel(stderr.is_none());
        if let Some(mut stderr) = stderr {
            let tail = Arc::clone(&self.stderr);
            tokio::spawn(async move {
                let mut chunk = vec![0; 4096];
                while let Ok(count) = stderr.read(&mut chunk).await {
                    if count == 0 {
                        break;
                    }
                    let mut tail = lock(&tail);
                    tail.push_back(String::from_utf8_lossy(&chunk[..count]).into_owned());
                    if tail.len() > 100 {
                        tail.pop_front();
                    }
                }
                let _sent = stderr_done_sender.send(true);
            });
        }
        let pid = child.id();
        let (exit_sender, exit) = watch::channel(None);
        let (kill, mut kill_requests) = mpsc::unbounded_channel::<()>();
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                _ = kill_requests.recv() => {
                    let _signal = child.start_kill();
                    child.wait().await
                }
            };
            let _sent = exit_sender.send(Some(status.ok().and_then(|status| status.code())));
        });
        *lock(&self.process) = Some(ProcessHandle {
            pid,
            exit,
            stderr_done,
            kill,
        });
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            return Err(LspError::Spawn(format!(
                "LSP server {} has no stdio pipes",
                self.server.id
            )));
        };
        *lock(&self.connection) = Some(Connection::start(stdout, stdin));
        Ok(())
    }

    /// Uses a daemon link instead of spawning.
    pub fn attach_daemon_connection(&self, connection: Arc<Connection>) {
        *lock(&self.connection) = Some(connection);
        *lock(&self.via_daemon) = true;
    }

    fn stderr_tail(&self, chunks: usize) -> String {
        let tail = lock(&self.stderr);
        let skip = tail.len().saturating_sub(chunks);
        tail.iter()
            .skip(skip)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn exited_error(&self, code: Option<i32>, stderr_tail: Option<String>) -> LspError {
        LspError::ProcessExited {
            server_id: self.server.id.clone(),
            root: self.root.display().to_string(),
            exit_code: code,
            stderr_tail: stderr_tail.filter(|tail| !tail.is_empty()),
        }
    }

    fn process_exit(&self) -> Option<Option<i32>> {
        lock(&self.process)
            .as_ref()
            .and_then(ProcessHandle::exit_code)
    }

    /// Exit code of the owned process once it has exited, waiting at most `startup_probe` in all:
    /// for the exit, then, in what is left, for its stderr to drain (a child that inherited the
    /// pipe can hold it open past the exit). `None` when there is no owned process or it is still
    /// running.
    async fn observed_exit(&self) -> Option<Option<i32>> {
        let (mut exit, mut stderr_done) = lock(&self.process)
            .as_ref()
            .map(|process| (process.exit.clone(), process.stderr_done.clone()))?;
        let deadline = tokio::time::Instant::now() + self.timings.startup_probe;
        if self.timings.startup_probe.is_zero() {
            tokio::task::yield_now().await;
        }
        let code = tokio::time::timeout_at(deadline, exit.wait_for(Option::is_some))
            .await
            .ok()?
            .ok()
            .map(|code| (*code).flatten())?;
        let _drained = matches!(
            tokio::time::timeout_at(deadline, stderr_done.wait_for(|&done| done)).await,
            Ok(Ok(_))
        );
        Some(code)
    }

    /// A server that died while answering a request: its exit code and its last stderr chunks.
    fn request_exit_error(&self, code: Option<i32>) -> LspError {
        self.exited_error(code, Some(self.stderr_tail(10)))
    }

    /// A server that died while starting: its exit code and the end of everything it printed.
    fn startup_exit_error(&self, code: Option<i32>) -> LspError {
        let tail = self.stderr_tail(usize::MAX);
        let tail = tail
            .chars()
            .rev()
            .take(2000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        self.exited_error(code, Some(tail))
    }

    fn connection(&self) -> Result<Arc<Connection>, LspError> {
        lock(&self.connection)
            .clone()
            .ok_or_else(|| LspError::Other("LSP client not started".to_owned()))
    }

    /// Process (if owned) running and connection open.
    pub fn is_alive(&self) -> bool {
        let connected = lock(&self.connection)
            .as_ref()
            .is_some_and(|connection| !connection.is_closed());
        connected && self.process_exit().is_none()
    }

    /// Sends a request with the server's request timeout.
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, LspError> {
        self.send_request(method, params, Self::request_exit_error)
            .await
    }

    /// [`Self::request`], with `exited` building the error for an owned process that exited (its
    /// exit is observed once per request).
    async fn send_request(
        &self,
        method: &str,
        params: Option<Value>,
        exited: fn(&Self, Option<i32>) -> LspError,
    ) -> Result<Value, LspError> {
        let connection = self.connection()?;
        if self.process_exit().is_some()
            && let Some(code) = self.observed_exit().await
        {
            return Err(exited(self, code));
        }
        let timeout = self
            .server
            .request_timeout
            .unwrap_or(limits::REQUEST_TIMEOUT);
        match connection.request(method, params, timeout).await {
            Ok(value) => Ok(value),
            Err(RequestError::Timeout) => Err(LspError::RequestTimeout {
                method: method.to_owned(),
                stderr_tail: Some(self.stderr_tail(5)).filter(|tail| !tail.is_empty()),
            }),
            Err(RequestError::Rpc(failure)) => Err(LspError::Rpc {
                code: failure.code,
                message: failure.message,
            }),
            Err(RequestError::Closed) => match self.observed_exit().await {
                Some(code) => Err(exited(self, code)),
                None => Err(LspError::ConnectionClosed {
                    server_id: self.server.id.clone(),
                    root: self.root.display().to_string(),
                    message: None,
                }),
            },
        }
    }

    /// Sends a notification; silently dropped when the server is gone.
    pub fn notify(&self, method: &str, params: Option<Value>) {
        if let Ok(connection) = self.connection()
            && self.process_exit().is_none()
        {
            connection.notify(method, params);
        }
    }

    /// `initialize` + `initialized` + the JSON validation settings push.
    pub async fn initialize(&self) -> Result<(), LspError> {
        let root_uri = path_to_uri(&self.root);
        let mut params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "rootPath": self.root.display().to_string(),
            "workspaceFolders": [{"uri": root_uri, "name": "workspace"}],
            "capabilities": {
                "textDocument": {
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "definition": {"linkSupport": true},
                    "references": {},
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                    "publishDiagnostics": {},
                    "rename": {"prepareSupport": true, "prepareSupportDefaultBehavior": 1, "honorsChangeAnnotations": true},
                    "codeAction": {
                        "codeActionLiteralSupport": {"codeActionKind": {"valueSet": [
                            "quickfix", "refactor", "refactor.extract", "refactor.inline", "refactor.rewrite",
                            "source", "source.organizeImports", "source.fixAll"
                        ]}},
                        "isPreferredSupport": true,
                        "disabledSupport": true,
                        "dataSupport": true,
                        "resolveSupport": {"properties": ["edit", "command"]}
                    }
                },
                "workspace": {
                    "symbol": {},
                    "workspaceFolders": true,
                    "configuration": true,
                    "applyEdit": true,
                    "workspaceEdit": {"documentChanges": true}
                }
            },
        });
        if let Some(options) = self.server.initialization.clone() {
            params["initializationOptions"] = options;
        }
        // PERF-DIVERGENCE(pi-lsp-client src/lsp/client.ts): sleeps 100 ms after spawning to see
        // whether the server died and 300 ms after `initialized`; this port sends `initialize` at
        // once, reports a server that dies before answering it from its observed exit, and does
        // not settle (requests after `initialized` are ordered behind it on the same stream).
        let initialized = self
            .send_request("initialize", Some(params), Self::startup_exit_error)
            .await?;
        *lock(&self.pull_diagnostics) = initialized
            .pointer("/capabilities/diagnosticProvider")
            .is_some_and(Value::is_object);
        self.notify("initialized", Some(json!({})));
        self.notify(
            "workspace/didChangeConfiguration",
            Some(json!({"settings": {"json": {"validate": {"enable": true}}}})),
        );
        Ok(())
    }

    /// Opens the document, or syncs its current text when it changed since the last sync.
    pub async fn open_file(&self, path: &Path) -> Result<String, LspError> {
        let (uri, opened) = self.sync_file(path).await?;
        if opened {
            self.await_published(&uri, self.timings.post_open).await;
        }
        Ok(uri)
    }

    /// Sends `didOpen`, or `didChange` + `didSave` when the text changed; `true` when opened.
    async fn sync_file(&self, path: &Path) -> Result<(String, bool), LspError> {
        let path = absolute(path);
        let uri = path_to_uri(&path);
        let text = tokio::fs::read_to_string(&path)
            .await
            .map_err(|error| LspError::Other(format!("{}: {error}", path.display())))?;
        let mut documents = self.documents.lock().await;
        let opened = match documents.get_mut(&uri) {
            None => {
                let synced_at = self.diagnostics_generation();
                self.notify(
                    "textDocument/didOpen",
                    Some(json!({"textDocument": {"uri": uri, "languageId": language_id(&dotted_extension(&path)), "version": 1, "text": text}})),
                );
                documents.insert(
                    uri.clone(),
                    Document {
                        version: 1,
                        text,
                        synced_at,
                    },
                );
                true
            }
            Some(document) if document.text == text => false,
            Some(document) => {
                document.version += 1;
                document.text.clone_from(&text);
                document.synced_at = self.diagnostics_generation();
                let version = document.version;
                self.notify("textDocument/didChange", Some(json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": text}]})));
                self.notify(
                    "textDocument/didSave",
                    Some(json!({"textDocument": {"uri": uri}, "text": text})),
                );
                false
            }
        };
        Ok((uri, opened))
    }

    fn diagnostics_generation(&self) -> u64 {
        lock(&self.connection)
            .as_ref()
            .map_or(0, |connection| connection.diagnostics_generation())
    }

    // PERF-DIVERGENCE(pi-lsp-client src/lsp/client.ts): sleeps a fixed 1000 ms after `didOpen`
    // and 500 ms before reading diagnostics; this port waits for the server's first publish for
    // the document since its last sync and keeps those durations only as upper bounds.
    /// Waits up to `bound` for diagnostics the server publishes for `uri` after its last sync.
    async fn await_published(&self, uri: &str, bound: Duration) {
        if bound.is_zero() {
            return;
        }
        let Some((synced_at, version)) = self
            .documents
            .lock()
            .await
            .get(uri)
            .map(|document| (document.synced_at, document.version))
        else {
            return;
        };
        let Ok(connection) = self.connection() else {
            return;
        };
        connection
            .wait_for_diagnostics(uri, synced_at, version, bound)
            .await;
    }

    async fn position_request(
        &self,
        method: &str,
        path: &Path,
        line: u32,
        character: u32,
        extra: Value,
    ) -> Result<Value, LspError> {
        let uri = self.open_file(path).await?;
        let mut params = json!({"textDocument": {"uri": uri}, "position": {"line": line.saturating_sub(1), "character": character}});
        if let (Some(target), Some(extra)) = (params.as_object_mut(), extra.as_object()) {
            target.extend(extra.clone());
        }
        self.request(method, Some(params)).await
    }

    /// `textDocument/definition` (1-based line, 0-based character).
    pub async fn definition(
        &self,
        path: &Path,
        line: u32,
        character: u32,
    ) -> Result<Value, LspError> {
        self.position_request("textDocument/definition", path, line, character, json!({}))
            .await
    }

    pub async fn references(
        &self,
        path: &Path,
        line: u32,
        character: u32,
        include_declaration: bool,
    ) -> Result<Value, LspError> {
        self.position_request(
            "textDocument/references",
            path,
            line,
            character,
            json!({"context": {"includeDeclaration": include_declaration}}),
        )
        .await
    }

    pub async fn document_symbols(&self, path: &Path) -> Result<Value, LspError> {
        let uri = self.open_file(path).await?;
        self.request(
            "textDocument/documentSymbol",
            Some(json!({"textDocument": {"uri": uri}})),
        )
        .await
    }

    pub async fn workspace_symbols(&self, query: &str) -> Result<Value, LspError> {
        self.request("workspace/symbol", Some(json!({"query": query})))
            .await
    }

    pub async fn prepare_rename(
        &self,
        path: &Path,
        line: u32,
        character: u32,
    ) -> Result<Value, LspError> {
        self.position_request(
            "textDocument/prepareRename",
            path,
            line,
            character,
            json!({}),
        )
        .await
    }

    pub async fn rename(
        &self,
        path: &Path,
        line: u32,
        character: u32,
        new_name: &str,
    ) -> Result<Value, LspError> {
        self.position_request(
            "textDocument/rename",
            path,
            line,
            character,
            json!({"newName": new_name}),
        )
        .await
    }

    /// Pull diagnostics (`textDocument/diagnostic`), falling back to the last published ones.
    /// A server that announced pull diagnostics is asked at once; otherwise the pull waits for the
    /// server's publish (bounded by `post_open` + `post_diagnostics` on first open).
    pub async fn diagnostics(&self, path: &Path) -> Result<Vec<Diagnostic>, LspError> {
        let (uri, opened) = self.sync_file(path).await?;
        let push_bound = if opened {
            self.timings
                .post_open
                .saturating_add(self.timings.post_diagnostics)
        } else {
            self.timings.post_diagnostics
        };
        let pulls = *lock(&self.pull_diagnostics);
        if !pulls {
            self.await_published(&uri, push_bound).await;
        }
        match self
            .request(
                "textDocument/diagnostic",
                Some(json!({"textDocument": {"uri": uri}})),
            )
            .await
        {
            Ok(result) => {
                if let Some(items) = result
                    .get("items")
                    .and_then(|items| serde_json::from_value::<Vec<Diagnostic>>(items.clone()).ok())
                {
                    return Ok(items);
                }
            }
            Err(error) => {
                if error.is_dead_connection() {
                    return Err(error);
                }
                if !is_unsupported_pull(&error) {
                    lock(&self.pull_errors).push(error.to_string());
                }
            }
        }
        if pulls {
            self.await_published(&uri, push_bound).await;
        }
        Ok(self.connection()?.stored_diagnostics(&uri))
    }

    /// `shutdown` + `exit`, then terminate the owned process (SIGKILL after the grace period).
    pub async fn stop(&self) {
        let connection = lock(&self.connection).take();
        if let Some(connection) = connection {
            if !connection.is_closed() && self.process_exit().is_none() {
                let _ignored = connection
                    .request("shutdown", None, Duration::from_secs(2))
                    .await;
                connection.notify("exit", None);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            connection.close();
            connection.clear_diagnostics();
        }
        let process = lock(&self.process).take();
        if let Some(mut process) = process {
            let exited = matches!(
                tokio::time::timeout(
                    limits::STOP_HARD_KILL_TIMEOUT,
                    process.exit.wait_for(Option::is_some)
                )
                .await,
                Ok(Ok(_))
            );
            if !exited {
                let _requested = process.kill.send(());
                let _waited = matches!(
                    tokio::time::timeout(
                        Duration::from_secs(1),
                        process.exit.wait_for(Option::is_some)
                    )
                    .await,
                    Ok(Ok(_))
                );
            }
        }
        self.documents.lock().await.clear();
    }
}

fn is_unsupported_pull(error: &LspError) -> bool {
    if let LspError::Rpc { code: -32601, .. } = error {
        return true;
    }
    let lower = error.to_string().to_lowercase();
    [
        "unsupported",
        "not supported",
        "method not found",
        "unknown request",
        "unhandled method",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Absolute form of `path` against the process cwd.
pub fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wait bound no test reaches: a call that runs into it fails the outer 30 s timeout.
    const UNREACHED: Duration = Duration::from_secs(600);

    fn publish(uri: &Value, version: i64, message: &str) -> Value {
        let range =
            json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}});
        json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "version": version, "diagnostics": [{"range": range, "message": message, "severity": 1}]}})
    }

    fn pull_capable(id: &Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": {"capabilities": {"diagnosticProvider": {"interFileDependencies": false, "workspaceDiagnostics": false}}}})
    }

    /// A language server on an in-memory pipe: `answer` maps every message the client sends to
    /// the frames written back, in order.
    fn fake_server(
        mut answer: impl FnMut(&Value) -> Vec<Value> + Send + 'static,
    ) -> Arc<Connection> {
        use crate::rpc::{read_frame, write_frame};

        let (client_side, server_side) = tokio::io::duplex(1 << 16);
        let (client_read, client_write) = tokio::io::split(client_side);
        let (server_read, mut server_write) = tokio::io::split(server_side);
        tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(server_read);
            while let Ok(Some(body)) = read_frame(&mut reader).await {
                let Ok(message) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                for reply in answer(&message) {
                    if write_frame(&mut server_write, reply.to_string().as_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        });
        Connection::start(client_read, client_write)
    }

    /// A push-only server: `initialize` announces no pull provider, every other request is
    /// unknown, and every `didOpen` is answered by one published error for that document.
    fn push_only(message: &Value) -> Vec<Value> {
        match (message["method"].as_str(), message.get("id")) {
            (Some("initialize"), Some(id)) => {
                vec![json!({"jsonrpc": "2.0", "id": id, "result": {"capabilities": {}}})]
            }
            (Some(_), Some(id)) => {
                vec![
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}),
                ]
            }
            (Some("textDocument/didOpen"), None) => {
                vec![publish(&message["params"]["textDocument"]["uri"], 1, "bad")]
            }
            _ => Vec::new(),
        }
    }

    fn source_file(dir: &Path) -> PathBuf {
        let file = dir.join("a.zig");
        std::fs::write(&file, "x\n").expect("source");
        file
    }

    /// A client whose `post_open` and `post_diagnostics` bounds are never reached.
    async fn initialized_client(dir: &Path, connection: Arc<Connection>) -> LspClient {
        let timings = ClientTimings {
            startup_probe: Duration::ZERO,
            post_open: UNREACHED,
            post_diagnostics: UNREACHED,
        };
        let client = LspClient::with_connection(
            dir.to_path_buf(),
            ResolvedServer::new("fake", &["fake"], &[".zig"]),
            timings,
            connection,
        );
        client.initialize().await.expect("initialize");
        client
    }

    async fn diagnostic_messages(client: &LspClient, file: &Path, call: &str) -> Vec<String> {
        tokio::time::timeout(Duration::from_secs(30), client.diagnostics(file))
            .await
            .unwrap_or_else(|_| panic!("{call}: diagnostics wait for the bounds"))
            .expect("diagnostics")
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect()
    }

    // The fixed waits around `didOpen` and the diagnostics read are only upper bounds: a server
    // that publishes at once is reported at once, on first open and again when unchanged.
    #[tokio::test]
    async fn given_a_server_that_publishes_promptly_when_asking_for_diagnostics_then_the_bounds_are_not_waited()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = source_file(dir.path());
        let client = initialized_client(dir.path(), fake_server(push_only)).await;

        for call in ["first open", "unchanged"] {
            assert_eq!(
                diagnostic_messages(&client, &file, call).await,
                ["bad"],
                "{call}"
            );
        }
    }

    // A server that announced `diagnosticProvider` is pulled at once instead of waiting for a
    // publish that never comes.
    #[tokio::test]
    async fn given_a_pull_server_that_never_publishes_when_asking_for_diagnostics_then_the_pull_answers_at_once()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = source_file(dir.path());
        let server = fake_server(
            |message| match (message["method"].as_str(), message.get("id")) {
                (Some("initialize"), Some(id)) => vec![pull_capable(id)],
                (Some("textDocument/diagnostic"), Some(id)) => {
                    let range = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}});
                    vec![
                        json!({"jsonrpc": "2.0", "id": id, "result": {"kind": "full", "items": [{"range": range, "message": "pulled", "severity": 1}]}}),
                    ]
                }
                _ => push_only(message)
                    .into_iter()
                    .filter(|reply| reply.get("id").is_some())
                    .collect(),
            },
        );
        let client = initialized_client(dir.path(), server).await;

        assert_eq!(
            diagnostic_messages(&client, &file, "pull").await,
            ["pulled"]
        );
    }

    // When the announced pull fails, the published diagnostics are still read once they arrive.
    #[tokio::test]
    async fn given_a_pull_server_whose_pull_fails_when_asking_for_diagnostics_then_the_publish_is_read()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = source_file(dir.path());
        let server = fake_server(
            |message| match (message["method"].as_str(), message.get("id")) {
                (Some("initialize"), Some(id)) => vec![pull_capable(id)],
                (Some("textDocument/diagnostic"), Some(id)) => {
                    vec![
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "internal error"}}),
                    ]
                }
                _ => push_only(message),
            },
        );
        let client = initialized_client(dir.path(), server).await;

        assert_eq!(
            diagnostic_messages(&client, &file, "pull fallback").await,
            ["bad"]
        );
    }

    // After an edit the wait is for the new document version: a late publish for the old version
    // keeps it parked, and the publish for the new version ends it without the bound.
    #[tokio::test]
    async fn given_an_edited_file_when_a_stale_version_is_published_first_then_only_the_new_version_ends_the_wait()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = source_file(dir.path());
        let (stale_read, stale_seen) = tokio::sync::oneshot::channel::<()>();
        let mut stale_read = Some(stale_read);
        let mut edited_uri = Value::Null;
        let server = fake_server(move |message| {
            match (message["method"].as_str(), message.get("id")) {
                (Some("textDocument/didChange"), None) => {
                    edited_uri = message["params"]["textDocument"]["uri"].clone();
                    // The client answers this request only after it has read the stale publish.
                    vec![
                        publish(&edited_uri, 1, "stale"),
                        json!({"jsonrpc": "2.0", "id": "after-stale", "method": "workspace/configuration", "params": {"items": []}}),
                    ]
                }
                (None, Some(id)) if id.as_str() == Some("after-stale") => {
                    if let Some(stale_read) = stale_read.take() {
                        stale_read
                            .send(())
                            .expect("the test waits for the stale publish");
                    }
                    Vec::new()
                }
                (Some("test/publishFresh"), None) => vec![publish(&edited_uri, 2, "fresh")],
                _ => push_only(message),
            }
        });
        let client = initialized_client(dir.path(), Arc::clone(&server)).await;
        assert_eq!(
            diagnostic_messages(&client, &file, "first open").await,
            ["bad"]
        );

        std::fs::write(&file, "y\n").expect("edit");
        let mut edited = std::pin::pin!(client.diagnostics(&file));
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                biased;
                _ = &mut edited => panic!("the stale version 1 publish ended the wait"),
                seen = stale_seen => seen.expect("the stale publish reaches the client"),
            }
        })
        .await
        .expect("the server publishes the stale version");
        assert!(server.notify("test/publishFresh", None));
        let diagnostics = tokio::time::timeout(Duration::from_secs(30), edited)
            .await
            .expect("the version 2 publish ends the wait without the bound")
            .expect("diagnostics");
        let messages: Vec<String> = diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect();
        assert_eq!(messages, ["fresh"]);
    }

    fn spawn_path(server: ResolvedServer, root: &Path) -> Vec<PathBuf> {
        let client = LspClient::new(root.to_path_buf(), server, ClientTimings::immediate());
        client
            .spawn_env()
            .into_iter()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| std::env::split_paths(&value).collect())
            .unwrap_or_default()
    }

    // RevSecurity #3: only the trusted project folder's own `node_modules/.bin` joins the PATH.
    #[test]
    fn given_project_trust_when_spawning_then_only_the_project_folder_bin_is_on_path() {
        let project = Path::new("/work/app");
        let mut server = ResolvedServer::new("zls", &["zls"], &[".zig"]);
        let bin = project.join("node_modules").join(".bin");
        assert!(!spawn_path(server.clone(), project).contains(&bin));
        server.trusted_project = Some(project.to_path_buf());
        assert!(spawn_path(server.clone(), project).contains(&bin));
        let nested = project.join("sub");
        assert!(!spawn_path(server, &nested).contains(&nested.join("node_modules").join(".bin")));
    }
}
