use std::cell::RefCell;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use maho_tui::terminal::{
    ProcessIo, ProcessTerminal, ProcessTerminalOptions, Terminal, TerminalError, TerminalIo,
};
use maho_tui::write_backpressure::{write_process_stdout, write_terminal_sequence};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

const CHILD_ENV: &str = "MAHO_TUI_PTY_TEST_CHILD";
const FIRST_CHUNK: &[u8] = b"\x1b[200~hello\x1b[20";

struct ObservedIo {
    inner: ProcessIo,
    received: Vec<u8>,
    acknowledged: bool,
}

impl TerminalIo for ObservedIo {
    fn write(&mut self, data: &str) {
        self.inner.write(data);
    }
    fn is_raw(&self) -> bool {
        self.inner.is_raw()
    }
    fn set_raw_mode(&mut self, raw: bool) -> Result<(), TerminalError> {
        self.inner.set_raw_mode(raw)
    }
    fn size(&self) -> Option<(u16, u16)> {
        self.inner.size()
    }
    fn read_input(&mut self, timeout_ms: u64) -> Result<Option<Vec<u8>>, TerminalError> {
        let Some(bytes) = self.inner.read_input(timeout_ms)? else {
            return Err(TerminalError::new("PTY input event timed out"));
        };
        if !self.acknowledged {
            self.received.extend_from_slice(&bytes);
            if self.received.len() >= FIRST_CHUNK.len() {
                assert_eq!(self.received.as_slice(), FIRST_CHUNK);
                self.acknowledged = true;
                println!("PTY_FIRST_READ");
                std::io::stdout().flush().expect("flush read event");
            }
        }
        Ok(Some(bytes))
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        match self.0.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = self.0.kill() {
                    eprintln!("could not stop PTY child: {error}");
                }
                if let Err(error) = self.0.wait() {
                    eprintln!("could not reap PTY child: {error}");
                }
            }
            Err(error) => eprintln!("could not inspect PTY child: {error}"),
        }
    }
}

fn await_marker(receiver: &Receiver<String>, marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut output = String::new();
    loop {
        let line = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| panic!("missing PTY event {marker}: {error}\n{output}"));
        if line.contains(marker) {
            return;
        }
        output.push_str(&line);
        assert!(
            !line.contains("PTY_EOF"),
            "PTY closed before {marker}\n{output}"
        );
    }
}

fn run_child() {
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    let mut terminal = ProcessTerminal::new(ProcessTerminalOptions {
        io: Some(Box::new(ObservedIo {
            inner: ProcessIo,
            received: Vec::new(),
            acknowledged: false,
        })),
        ..ProcessTerminalOptions::default()
    });
    terminal.start(
        Box::new(move |data| sink.borrow_mut().push(data.to_string())),
        Box::new(|| {}),
    );
    println!("PTY_READY");
    std::io::stdout().flush().expect("flush ready event");
    while events.borrow().last().is_none_or(|event| event != "z") {
        terminal.pump(5_000).expect("read PTY input");
    }
    terminal.stop().expect("restore terminal");
    assert_eq!(*events.borrow(), ["\x1b[200~hello\x1b[201~", "z"]);
    println!("PTY_RESULT_OK");
}

#[test]
fn delivers_a_split_paste_and_following_key_through_a_real_pty() {
    if std::env::var_os(CHILD_ENV).is_some() {
        run_child();
        return;
    }

    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
        .expect("open PTY master");
    grantpt(&master).expect("grant PTY slave");
    unlockpt(&master).expect("unlock PTY slave");
    let name = ptsname(&master, Vec::new()).expect("get PTY slave path");
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .open(Path::new(OsStr::from_bytes(name.as_bytes())))
        .expect("open PTY slave");
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().expect("current test executable"))
            .args([
                "--exact",
                "terminal_pty::delivers_a_split_paste_and_following_key_through_a_real_pty",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env("PI_TUI_KEYBOARD_PROTOCOL", "off")
            .env_remove("TMUX")
            .stdin(Stdio::from(slave.try_clone().expect("clone PTY stdin")))
            .stdout(Stdio::from(slave.try_clone().expect("clone PTY stdout")))
            .stderr(Stdio::from(slave.try_clone().expect("clone PTY stderr")))
            .spawn()
            .expect("spawn PTY child"),
    );
    drop(slave);

    let mut master = File::from(master);
    let reader = master.try_clone().expect("clone PTY master");
    let (sender, receiver) = mpsc::channel();
    let reader_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if sender.send(line).is_err() {
                        return;
                    }
                }
                Err(error) if error.raw_os_error() == Some(5) => break,
                Err(error) => {
                    eprintln!("PTY reader failed: {error}");
                    break;
                }
            }
        }
        if sender.send("PTY_EOF".to_string()).is_err() {
            eprintln!("PTY event receiver closed before EOF");
        }
    });

    await_marker(&receiver, "PTY_READY");
    master
        .write_all(FIRST_CHUNK)
        .expect("write first paste chunk");
    await_marker(&receiver, "PTY_FIRST_READ");
    master.write_all(b"1~z").expect("write final paste chunk");
    await_marker(&receiver, "PTY_RESULT_OK");
    await_marker(&receiver, "PTY_EOF");
    assert!(child.0.wait().expect("wait for PTY child").success());
    reader_thread.join().expect("join PTY reader");
}

// ---- senpi#9405/#9545: write backpressure and waiting for the last write over a real PTY ----

const BACKPRESSURE_CHILD_ENV: &str = "MAHO_TUI_PTY_BACKPRESSURE_CHILD";

fn run_backpressure_child(mode: &str) {
    let mut terminal = ProcessTerminal::new(ProcessTerminalOptions::default());
    terminal.start(Box::new(|_| {}), Box::new(|| {}));
    eprintln!("BACKPRESSURE_STARTED");
    let chunk = "x".repeat(64 * 1024);
    for _ in 0..128 {
        terminal.write(&chunk);
        if terminal.is_write_backpressured() {
            break;
        }
    }
    eprintln!(
        "BACKPRESSURE_BLOCKED {}",
        usize::from(terminal.is_write_backpressured())
    );
    if mode == "drain" {
        terminal.write("FINAL_FRAME");
        write_terminal_sequence("RESUME_RECORD");
        terminal.show_cursor();
    }
    terminal.stop().expect("stop terminal");
    eprintln!("BACKPRESSURE_STOPPED");
    let waited = if mode == "drain" {
        terminal.wait_for_last_write(5_000)
    } else {
        terminal.wait_for_last_write(200)
    };
    eprintln!("BACKPRESSURE_WAIT {}", waited);
    if mode != "drain" {
        if mode == "reread" {
            await_writable_stdout();
        }
        // What an exit may still write (resume line, resume record) must return as well.
        terminal.write("RESUME_LINE");
        write_terminal_sequence("RESUME_RECORD");
        eprintln!("BACKPRESSURE_LATE_WRITES_RETURNED");
        // The dropped writes queued nothing and started no writer thread, and the output the wait
        // gave up on never counts as drained.
        let backpressured = terminal.is_write_backpressured();
        let drained = terminal.wait_for_write_drain(5_000);
        eprintln!("BACKPRESSURE_ABANDONED backpressured={backpressured} drained={drained}");
        // Leave as the product does. Returning would make libtest print its result to the full
        // terminal with a blocking write, which waits for a reader that never comes.
        std::process::exit(0);
    }
}

/// Returns once the terminal on stdout has room again.
fn await_writable_stdout() {
    let stdout = std::io::stdout();
    let mut fds = [PollFd::new(&stdout, PollFlags::OUT)];
    let timeout = Timespec {
        tv_sec: 15,
        tv_nsec: 0,
    };
    let ready = poll(&mut fds, Some(&timeout)).expect("poll stdout");
    assert!(
        ready > 0 && fds[0].revents().contains(PollFlags::OUT),
        "the terminal never took output again"
    );
}

fn open_pty_pair() -> (File, File) {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
        .expect("open PTY master");
    grantpt(&master).expect("grant PTY slave");
    unlockpt(&master).expect("unlock PTY slave");
    let name = ptsname(&master, Vec::new()).expect("get PTY slave path");
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .open(Path::new(OsStr::from_bytes(name.as_bytes())))
        .expect("open PTY slave");
    (File::from(master), slave)
}

fn spawn_backpressure_child(mode: &str) -> (ChildGuard, File, Receiver<String>) {
    let (master, slave) = open_pty_pair();
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().expect("current test executable"))
            .args([
                "--exact",
                "terminal_pty::slow_reader_terminal_writes_do_not_block_and_wait_for_last_write_drains_after_stop",
                "--nocapture",
            ])
            .env(BACKPRESSURE_CHILD_ENV, mode)
            .env("PI_TUI_KEYBOARD_PROTOCOL", "off")
            .env_remove("TMUX")
            .stdin(Stdio::from(slave.try_clone().expect("clone PTY stdin")))
            .stdout(Stdio::from(slave.try_clone().expect("clone PTY stdout")))
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn PTY child"),
    );
    drop(slave);
    let stderr = child.0.stderr.take().expect("child stderr");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if sender.send(line).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = sender.send("BACKPRESSURE_STDERR_EOF".to_string());
    });
    (child, master, receiver)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Reads the terminal until its last writer is gone, then delivers everything that arrived.
fn read_terminal(mut master: File) -> Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buffer = [0_u8; 16 * 1024];
        let mut output = Vec::new();
        // The master fails with EIO once the child has closed the slave.
        while let Ok(read) = master.read(&mut buffer) {
            if read == 0 {
                break;
            }
            output.extend_from_slice(&buffer[..read]);
        }
        let _ = sender.send(output);
    });
    receiver
}

#[test]
fn slow_reader_terminal_writes_do_not_block_and_wait_for_last_write_drains_after_stop() {
    if let Some(mode) = std::env::var_os(BACKPRESSURE_CHILD_ENV) {
        run_backpressure_child(&mode.to_string_lossy());
        return;
    }
    let (mut child, master, stderr) = spawn_backpressure_child("drain");
    await_marker(&stderr, "BACKPRESSURE_BLOCKED 1");
    await_marker(&stderr, "BACKPRESSURE_STOPPED");

    // Start reading only after the terminal filled: the queued frame and stop sequences then drain.
    let output = read_terminal(master);
    await_marker(&stderr, "BACKPRESSURE_WAIT true");
    // stderr closes when the child exits, which bounds the wait below.
    await_marker(&stderr, "BACKPRESSURE_STDERR_EOF");
    assert!(child.0.wait().expect("wait for PTY child").success());
    let output = output
        .recv_timeout(Duration::from_secs(15))
        .expect("PTY output after drain");
    assert!(
        contains_bytes(&output, b"FINAL_FRAME"),
        "deferred frame missing from terminal output"
    );
    assert!(
        contains_bytes(&output, b"RESUME_RECORD"),
        "sequence written while backpressured missing from terminal output"
    );
    assert!(
        contains_bytes(&output, b"\x1b[?25h"),
        "cursor restore missing from terminal output"
    );
    assert!(
        contains_bytes(&output, b"\x1b[?2004l"),
        "paste restore missing from terminal output"
    );
}

#[test]
fn exit_wait_for_last_write_returns_false_when_nobody_reads_the_terminal() {
    if std::env::var_os(BACKPRESSURE_CHILD_ENV).is_some() {
        return;
    }
    let (mut child, _master, stderr) = spawn_backpressure_child("noread");
    await_marker(&stderr, "BACKPRESSURE_BLOCKED 1");
    await_marker(&stderr, "BACKPRESSURE_WAIT false");
    await_marker(&stderr, "BACKPRESSURE_LATE_WRITES_RETURNED");
    await_marker(
        &stderr,
        "BACKPRESSURE_ABANDONED backpressured=false drained=false",
    );
    await_marker(&stderr, "BACKPRESSURE_STDERR_EOF");
    assert!(child.0.wait().expect("wait for PTY child").success());
}

/// The wait gave up while its writer thread could still be inside a write, so nothing written later
/// may reach the terminal, not even when somebody reads it again and there is room for it.
#[test]
fn writes_after_an_abandoned_wait_never_reach_a_terminal_that_is_read_again() {
    if std::env::var_os(BACKPRESSURE_CHILD_ENV).is_some() {
        return;
    }
    let (mut child, master, stderr) = spawn_backpressure_child("reread");
    await_marker(&stderr, "BACKPRESSURE_BLOCKED 1");
    await_marker(&stderr, "BACKPRESSURE_WAIT false");
    let output = read_terminal(master);
    await_marker(&stderr, "BACKPRESSURE_LATE_WRITES_RETURNED");
    await_marker(
        &stderr,
        "BACKPRESSURE_ABANDONED backpressured=false drained=false",
    );
    await_marker(&stderr, "BACKPRESSURE_STDERR_EOF");
    assert!(child.0.wait().expect("wait for PTY child").success());
    let output = output
        .recv_timeout(Duration::from_secs(15))
        .expect("PTY output after the child exits");
    assert!(
        contains_bytes(&output, b"xxxx"),
        "the terminal was read again"
    );
    assert!(
        !contains_bytes(&output, b"RESUME_"),
        "a write after the abandoned wait reached the terminal"
    );
}

/// `/dev/null` is a character device too. Only a terminal gets a private writer; any other stdout
/// keeps the ordinary path, with its external-write guard.
#[test]
fn stdout_on_dev_null_gets_no_private_terminal_writer() {
    const NULL_STDOUT_CHILD_ENV: &str = "MAHO_TUI_NULL_STDOUT_CHILD";
    if std::env::var_os(NULL_STDOUT_CHILD_ENV).is_some() {
        eprintln!("PRIVATE_WRITER {}", write_process_stdout("probe").is_some());
        return;
    }
    let output = Command::new(std::env::current_exe().expect("current test executable"))
        .args([
            "--exact",
            "terminal_pty::stdout_on_dev_null_gets_no_private_terminal_writer",
            "--nocapture",
        ])
        .env(NULL_STDOUT_CHILD_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("run the child on /dev/null");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("PRIVATE_WRITER false"), "{stderr}");
}
