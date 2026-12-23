//! Local download fixtures and a bounded child runner for the `install.ps1` contract tests
//! (port of `test/install-fixture-server.ts`, omo#12344). No live network is touched.
//!
//! - `/stall` sends headers plus a 16-byte trickle and then holds the connection open: a transfer
//!   with no progress.
//! - `/slow` drips `SLOW_CHUNK_BYTES` every `SLOW_INTERVAL`: far below broadband speed, but above
//!   any stall threshold, so it is slow yet progressing.
//! - `/r302` and `/r/v/1.0.0/asset` redirect to `/asset`, whose Content-Length is the value a size
//!   lookup must report after following redirects.
//!
//! Every wait is bounded and waits on an exact event: the child's exit (`try_wait` polled to a
//! deadline) and the fixture's own stop flag. No fixed sleep decides a test's outcome.

#![cfg(windows)]

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Bytes the `/slow` endpoint serves in total (1.5 MiB: crosses the 1 MB progress-note threshold).
pub const SLOW_BYTES: usize = 1_572_864;
/// Bytes per drip interval on `/slow`.
pub const SLOW_CHUNK_BYTES: usize = 104_858;
/// Wall time between `/slow` drips: ~1 MB/s, so the transfer outlasts the substituted 1 s idle
/// window while still finishing in about 1.5 s.
pub const SLOW_INTERVAL: Duration = Duration::from_millis(100);
/// The `/asset` Content-Length a size lookup must report behind the redirects.
pub const ASSET_LENGTH: u32 = 123_456;

/// A started fixture server. The listener is nonblocking and the accept loop ends when the fixture
/// is dropped, so no socket or thread outlives its test.
pub struct FixtureServer {
    origin: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FixtureServer {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fixture server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking fixture listener");
        let port = listener.local_addr().expect("fixture address").port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || serve_loop(&listener, &flag));
        FixtureServer {
            origin: format!("http://127.0.0.1:{port}"),
            stop,
            thread: Some(thread),
        }
    }

    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve_loop(listener: &TcpListener, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                // One detached thread per connection: a held-open `/stall` never blocks another.
                std::thread::spawn(move || {
                    let _ = handle_connection(stream);
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn handle_connection(mut stream: TcpStream) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let target = request_target(&mut stream);
    let slow_length = SLOW_BYTES.to_string();
    let asset_length = ASSET_LENGTH.to_string();
    match target.as_str() {
        "/stall" => {
            write_head(&mut stream, 200, "OK", &[("Content-Length", &slow_length)])?;
            stream.write_all(&[b'x'; 16])?;
            stream.flush()?;
            // Hold the connection open with no further progress until the client hangs up.
            let mut sink = [0_u8; 64];
            loop {
                match stream.read(&mut sink) {
                    Ok(0) | Err(_) => return Ok(()),
                    Ok(_) => {}
                }
            }
        }
        "/slow" => {
            write_head(&mut stream, 200, "OK", &[("Content-Length", &slow_length)])?;
            let chunk = vec![b'x'; SLOW_CHUNK_BYTES];
            let mut sent = 0;
            while sent < SLOW_BYTES {
                let take = (SLOW_BYTES - sent).min(chunk.len());
                stream.write_all(&chunk[..take])?;
                stream.flush()?;
                sent += take;
                if sent < SLOW_BYTES {
                    std::thread::sleep(SLOW_INTERVAL);
                }
            }
            Ok(())
        }
        "/r302" | "/r/v/1.0.0/asset" => {
            write_head(&mut stream, 302, "Found", &[("Location", "/asset")])
        }
        "/asset" => write_head(&mut stream, 200, "OK", &[("Content-Length", &asset_length)]),
        _ => write_head(&mut stream, 404, "Not Found", &[("Content-Length", "0")]),
    }
}

fn request_target(stream: &mut TcpStream) -> String {
    // Read the whole request head (the request line plus every header up to the blank line that
    // ends it) before the response is written: closing the socket with unread bytes still in the
    // receive buffer makes Winsock send a RST instead of a FIN, which the client can see as a
    // reset on Windows.
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while stream.read(&mut byte).unwrap_or(0) == 1 {
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let line = text.lines().next().unwrap_or("").trim();
    line.split_whitespace().nth(1).unwrap_or("/").to_string()
}

fn write_head(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

/// One finished (or killed) child run.
pub struct Run {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
    pub timed_out: bool,
}

impl Run {
    /// Everything the child wrote, for an assertion message.
    #[must_use]
    pub fn output(&self) -> String {
        format!("stdout:\n{}\nstderr:\n{}", self.stdout, self.stderr)
    }
}

/// Runs `command` to completion or kills it at `bound`. stdout and stderr go to files, so a child
/// that writes a lot can never block on a full pipe while the parent waits.
pub fn run_bounded(command: &mut Command, bound: Duration, capture: &Path) -> Run {
    let out_path = capture.join("child.stdout");
    let err_path = capture.join("child.stderr");
    let stdout = fs::File::create(&out_path).expect("create stdout file");
    let stderr = fs::File::create(&err_path).expect("create stderr file");
    let started = Instant::now();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("spawn {program}: {error}"));
    let deadline = started + bound;
    let mut timed_out = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                timed_out = true;
                kill_and_reap(&mut child);
                break None;
            }
        }
    };
    Run {
        code,
        stdout: fs::read_to_string(&out_path).unwrap_or_default(),
        stderr: fs::read_to_string(&err_path).unwrap_or_default(),
        elapsed: started.elapsed(),
        timed_out,
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Writes `program` as a UTF-8 (ASCII) `.ps1` under `dir` and returns its path. PowerShell 5.1
/// reads a BOM-less script as ANSI, so harness text must stay ASCII; every caller asserts that.
pub fn write_script(dir: &Path, name: &str, program: &str) -> PathBuf {
    assert!(
        program.is_ascii(),
        "{name} must stay ASCII for Windows PowerShell 5.1"
    );
    let path = dir.join(name);
    fs::write(&path, program).expect("write the harness script");
    path
}

/// The downloader slice upstream reads: `function Invoke-OmoFetch` through `function Resolve-OmoVersion`.
pub fn invoke_omo_fetch_source(script: &str) -> &str {
    let start = script
        .find("function Invoke-OmoFetch")
        .expect("install.ps1 has no Invoke-OmoFetch");
    let end = start
        + script[start..]
            .find("function Resolve-OmoVersion")
            .expect("install.ps1 has no Invoke-OmoFetch / Resolve-OmoVersion boundary");
    &script[start..end]
}

/// The body of `  function <name>(...) { ... }` inside `Install-Omo`, braces matched from the opener
/// so a nested `}` (a `catch { }`, a `foreach`) never ends it early.
pub fn function_source(script: &str, name: &str) -> String {
    let marker = format!("\n  function {name}(");
    let open = script
        .find(&marker)
        .unwrap_or_else(|| panic!("install.ps1 has no {name} function"))
        + 1;
    let body_start = script[open..]
        .find('{')
        .unwrap_or_else(|| panic!("{name} has no body"))
        + open;
    let mut depth = 0_usize;
    for (offset, character) in script[body_start..].char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return script[open..=body_start + offset].to_string();
                }
            }
            _ => {}
        }
    }
    panic!("install.ps1 never closes {name}");
}

/// A temp dir that holds one test's harness, output files and stub PATH directory.
pub struct Harness {
    root: tempfile::TempDir,
}

impl Harness {
    pub fn new() -> Self {
        Harness {
            root: tempfile::tempdir().expect("harness temp dir"),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// A directory to put first on PATH; empty, so `Get-Command curl.exe` finds nothing and the
    /// `.NET` streaming fallback is the downloader under test.
    pub fn empty_path_dir(&self) -> PathBuf {
        let dir = self.root.path().join("no-curl-on-path");
        fs::create_dir_all(&dir).expect("create the isolated PATH dir");
        dir
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }
}

/// Every PowerShell this host has: `pwsh` (7+) and `powershell.exe` (Windows PowerShell 5.1).
///
/// Upstream skips a shell that is absent. These tests do not skip: a host with no PowerShell at all
/// fails here, because the shipped installer cannot be exercised without one. The caller that needs
/// the 5.1 regression uses [`windows_powershell`] so it can never silently narrow to pwsh alone.
pub fn powershells() -> Vec<&'static str> {
    let found: Vec<&'static str> = ["pwsh", "powershell.exe"]
        .into_iter()
        .filter(|shell| shell_answers(shell))
        .collect();
    assert!(
        !found.is_empty(),
        "no PowerShell on PATH: these tests execute the shipped install.ps1 under pwsh and powershell.exe"
    );
    found
}

/// The downloader harness's shell: upstream drives it under `pwsh` (7+) only. Required, not skipped.
pub fn pwsh() -> &'static str {
    assert!(
        shell_answers("pwsh"),
        "pwsh (PowerShell 7+) is required: the downloader tests execute the shipped Invoke-OmoFetch under it"
    );
    "pwsh"
}

/// Windows PowerShell 5.1, the shell the `--version` exit-code regression is about. Required, not
/// skipped: it ships with every Windows installation, and without it that fix is unverifiable.
pub fn windows_powershell() -> &'static str {
    assert!(
        shell_answers("powershell.exe"),
        "powershell.exe (Windows PowerShell 5.1) is required: it is where the --version exit code was lost"
    );
    "powershell.exe"
}

/// Runs `shell -NoProfile -Command $PSVersionTable.PSVersion.ToString()` to completion within a
/// bound; the exact event is the child's own exit.
fn shell_answers(shell: &str) -> bool {
    let capture = tempfile::tempdir().expect("probe temp dir");
    let mut command = Command::new(shell);
    command.args([
        "-NoProfile",
        "-Command",
        "$PSVersionTable.PSVersion.ToString()",
    ]);
    let run = run_bounded(&mut command, Duration::from_secs(30), capture.path());
    !run.timed_out && run.code == Some(0)
}
