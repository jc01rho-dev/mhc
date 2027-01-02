//! Ports of senpi terminal.test.ts, terminal-detach.test.ts, terminal-cursor-position.test.ts,
//! terminal-external-stdout-guard.test.ts and terminal-sigwinch.test.ts.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;
use crate::keys::is_kitty_protocol_active;
use crate::pane_text::PaneText;
use crate::process_env::{env_from, with_overrides};
use crate::resize_placement::ScreenPosition;

#[cfg(windows)]
mod console_input_tests {
    use super::{console_record_text, decode_console_units};

    #[test]
    fn preserves_a_surrogate_pair_across_console_reads() {
        let mut pending = None;
        assert_eq!(decode_console_units(vec![0xd83d], &mut pending), None);
        assert_eq!(
            decode_console_units(vec![0xde00], &mut pending),
            Some("😀".as_bytes().to_vec())
        );
        assert_eq!(pending, None);
    }

    #[test]
    fn emits_unpaired_surrogates_when_a_different_character_arrives() {
        let mut pending = None;
        assert_eq!(decode_console_units(vec![0xd83d], &mut pending), None);
        assert_eq!(
            decode_console_units(vec![u16::from(b'x')], &mut pending),
            Some("\u{fffd}x".as_bytes().to_vec())
        );
        assert_eq!(pending, None);
    }

    #[test]
    fn encodes_modified_navigation_keys_as_terminal_sequences() {
        const SHIFT_PRESSED: u32 = 0x0010;
        const LEFT_ALT_PRESSED: u32 = 0x0002;
        const CTRL_PRESSED: u32 = 0x0004;
        const ENHANCED_KEY: u32 = 0x0100;
        let cases = [
            (
                0x25,
                SHIFT_PRESSED | CTRL_PRESSED | ENHANCED_KEY,
                "\x1b[1;6D",
            ),
            (0x21, LEFT_ALT_PRESSED, "\x1b[5;3~"),
            (0x28, 0, "\x1b[B"),
        ];
        for (virtual_key_code, control_state, expected) in cases {
            let units = console_record_text(virtual_key_code, true, 0, control_state);
            assert_eq!(
                String::from_utf16(&units).expect("valid sequence"),
                expected
            );
        }
    }
}

#[derive(Default)]
struct ManualClock(AtomicU64);

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl ManualClock {
    fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

type Writes = Rc<RefCell<Vec<String>>>;
type RawModeBehavior = Box<dyn FnMut(bool) -> Result<(), TerminalError>>;

/// Scripted stdin/stdout: records writes, never touches the real tty.
struct ScriptedIo {
    writes: Writes,
    to_process_stdout: bool,
    size: Option<(u16, u16)>,
    raw_mode: Option<RawModeBehavior>,
}

impl ScriptedIo {
    fn new(writes: &Writes) -> Self {
        Self {
            writes: Rc::clone(writes),
            to_process_stdout: false,
            size: Some((80, 24)),
            raw_mode: None,
        }
    }
}

impl TerminalIo for ScriptedIo {
    fn write(&mut self, data: &str) {
        if self.to_process_stdout {
            process_stdio::stdout_write(data);
        } else {
            self.writes.borrow_mut().push(data.to_string());
        }
    }
    fn is_raw(&self) -> bool {
        false
    }
    fn set_raw_mode(&mut self, raw: bool) -> Result<(), TerminalError> {
        self.raw_mode.as_mut().map_or(Ok(()), |f| f(raw))
    }
    fn size(&self) -> Option<(u16, u16)> {
        self.size
    }
    fn read_input(&mut self, _timeout_ms: u64) -> Result<Option<Vec<u8>>, TerminalError> {
        Ok(None)
    }
    fn refresh_dimensions(&mut self) {}
}

/// Environment every harness starts from (the dev machine may run inside tmux or SSH).
const BASE_ENV: [(&str, Option<&str>); 9] = [
    ("PI_TUI_KEYBOARD_PROTOCOL", None),
    ("TMUX", None),
    ("TMUX_PANE", None),
    ("PI_TUI_WRITE_LOG", None),
    ("PI_TUI_ESC_TIMEOUT", None),
    ("SSH_CONNECTION", None),
    ("SSH_TTY", None),
    ("TERM_PROGRAM", None),
    ("COLUMNS", None),
];

fn with_env<R>(vars: &[(&str, Option<&str>)], f: impl FnOnce() -> R) -> R {
    with_overrides(&BASE_ENV, || with_overrides(vars, f))
}

fn count(writes: &Writes, needle: &str) -> usize {
    writes.borrow().iter().filter(|w| *w == needle).count()
}

fn contains(writes: &Writes, needle: &str) -> bool {
    count(writes, needle) > 0
}

fn index_of(writes: &Writes, needle: &str) -> Option<usize> {
    writes.borrow().iter().position(|w| w == needle)
}

fn terminal_with(
    io: ScriptedIo,
    clock: &Arc<ManualClock>,
    tmux_exec_file: Option<TmuxExecFile>,
) -> ProcessTerminal {
    ProcessTerminal::new(ProcessTerminalOptions {
        io: Some(Box::new(io)),
        clock: Some(Arc::clone(clock) as Arc<dyn Clock>),
        tmux_exec_file,
        ..ProcessTerminalOptions::default()
    })
}

fn tick(terminal: &mut ProcessTerminal, clock: &ManualClock, ms: u64) {
    clock.advance(ms);
    terminal.run_due_timers();
}

fn err(message: &str) -> TerminalError {
    TerminalError::new(message)
}

// ---- terminal.test.ts: resolveBurstWindowMs ----

#[test]
fn uses_pi_tui_burst_window_ms_when_configured_including_0_to_never_hold() {
    assert_eq!(
        resolve_burst_window_ms(&env_from(&[("PI_TUI_BURST_WINDOW_MS", "80")])),
        80.0
    );
    assert_eq!(
        resolve_burst_window_ms(&env_from(&[
            ("PI_TUI_BURST_WINDOW_MS", "80"),
            ("SSH_TTY", "/dev/pts/1")
        ])),
        80.0
    );
    assert_eq!(
        resolve_burst_window_ms(&env_from(&[("PI_TUI_BURST_WINDOW_MS", "0")])),
        0.0
    );
}

#[test]
fn waits_longer_over_ssh_where_paste_chunks_arrive_further_apart() {
    assert!(
        resolve_burst_window_ms(&env_from(&[("SSH_TTY", "/dev/pts/1")]))
            > resolve_burst_window_ms(&env_from(&[]))
    );
    assert_eq!(
        resolve_burst_window_ms(&env_from(&[("SSH_CONNECTION", "1 2 3 4")])),
        resolve_burst_window_ms(&env_from(&[("SSH_TTY", "/dev/pts/1")]))
    );
}

#[test]
fn ignores_invalid_pi_tui_burst_window_ms_values() {
    for value in ["abc", "-5", "Infinity", ""] {
        assert_eq!(
            resolve_burst_window_ms(&env_from(&[("PI_TUI_BURST_WINDOW_MS", value)])),
            resolve_burst_window_ms(&env_from(&[])),
            "{value:?}"
        );
    }
}

// ---- terminal.test.ts: resolveEscapeTimeoutMs ----

#[test]
fn uses_pi_tui_esc_timeout_when_configured() {
    assert_eq!(
        resolve_escape_timeout_ms(&env_from(&[("PI_TUI_ESC_TIMEOUT", "80")]), "darwin"),
        80.0
    );
    assert_eq!(
        resolve_escape_timeout_ms(
            &env_from(&[("PI_TUI_ESC_TIMEOUT", "80"), ("SSH_TTY", "/dev/pts/1")]),
            "darwin"
        ),
        80.0
    );
}

#[test]
fn ignores_invalid_pi_tui_esc_timeout_values() {
    for value in ["abc", "0", "-5", ""] {
        assert_eq!(
            resolve_escape_timeout_ms(&env_from(&[("PI_TUI_ESC_TIMEOUT", value)]), "darwin"),
            50.0,
            "{value:?}"
        );
    }
}

#[test]
fn defaults_to_100ms_over_ssh() {
    assert_eq!(
        resolve_escape_timeout_ms(&env_from(&[("SSH_CONNECTION", "10.0.0.1 22")]), "darwin"),
        100.0
    );
    assert_eq!(
        resolve_escape_timeout_ms(&env_from(&[("SSH_TTY", "/dev/pts/1")]), "darwin"),
        100.0
    );
}

#[test]
fn defaults_to_100ms_on_the_wsl_environment_markers() {
    assert_eq!(
        resolve_escape_timeout_ms(&env_from(&[("WSL_DISTRO_NAME", "Ubuntu")]), "linux"),
        100.0
    );
    assert_eq!(
        resolve_escape_timeout_ms(
            &env_from(&[("WSL_INTEROP", "/run/WSL/123_interop")]),
            "linux"
        ),
        100.0
    );
    assert_eq!(
        resolve_escape_timeout_ms(&env_from(&[("WSLENV", "WT_SESSION")]), "linux"),
        100.0
    );
}

#[test]
fn defaults_to_the_standard_50ms_otherwise() {
    assert_eq!(resolve_escape_timeout_ms(&env_from(&[]), "darwin"), 50.0);
}

#[test]
fn escape_timeout_follows_js_number_coercion() {
    let t = |v: &str| resolve_escape_timeout_ms(&env_from(&[("PI_TUI_ESC_TIMEOUT", v)]), "darwin");
    assert_eq!(t(" 25 "), 25.0);
    assert_eq!(t("0x20"), 32.0);
    assert_eq!(t("1e2"), 100.0);
    assert_eq!(t("12.5"), 12.5);
    assert_eq!(t("Infinity"), 50.0);
    assert_eq!(t("12px"), 50.0);
}

// ---- terminal.test.ts: isWslSession (#3628) ----

mod wsl_session_cases {
    use std::path::{Path, PathBuf};

    use crate::process_env::env_from;
    use crate::wsl_session::is_wsl_session;

    fn fixtures() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let microsoft = dir.path().join("microsoft-version");
        let plain = dir.path().join("plain-linux-version");
        std::fs::write(
            &microsoft,
            "Linux version 5.15.167.4-microsoft-standard-WSL2 (root@x86_64) GNU/Linux\n",
        )
        .expect("write");
        std::fs::write(&plain, "Linux version 6.8.0-45-generic GNU/Linux\n").expect("write");
        (dir, microsoft, plain)
    }

    #[test]
    fn detects_wsl_through_each_env_marker() {
        let missing = Path::new("/nonexistent/proc-version");
        for (key, value) in [
            ("WSL_DISTRO_NAME", "Ubuntu"),
            ("WSL_INTEROP", "/run/WSL/123_interop"),
            ("WSLENV", "WT_SESSION"),
        ] {
            assert!(is_wsl_session(&env_from(&[(key, value)]), "linux", missing));
        }
    }

    #[test]
    fn falls_back_to_the_kernel_version_file_when_the_environment_is_sanitized() {
        let (dir, microsoft, plain) = fixtures();
        assert!(is_wsl_session(&env_from(&[]), "linux", &microsoft));
        assert!(!is_wsl_session(&env_from(&[]), "linux", &plain));
        assert!(!is_wsl_session(
            &env_from(&[]),
            "linux",
            &dir.path().join("missing")
        ));
    }

    #[test]
    fn stays_false_off_linux() {
        let (_dir, microsoft, _plain) = fixtures();
        let env = env_from(&[("WSL_DISTRO_NAME", "Ubuntu")]);
        assert!(!is_wsl_session(&env, "win32", Path::new("/proc/version")));
        assert!(!is_wsl_session(&env, "darwin", &microsoft));
    }
}

// ---- normalizeNativeShiftEnterInput / normalizeAppleTerminalInput ----

#[test]
fn rewrites_return_to_csi_u_shift_enter_when_native_shift_detection_is_enabled_and_shift_is_pressed()
 {
    assert_eq!(
        normalize_native_shift_enter_input("\r", true, true),
        "\x1b[13;2u"
    );
}

#[test]
fn leaves_return_unchanged_when_native_shift_detection_is_disabled() {
    assert_eq!(normalize_native_shift_enter_input("\r", false, true), "\r");
}

#[test]
fn leaves_return_unchanged_when_shift_is_not_pressed() {
    assert_eq!(normalize_native_shift_enter_input("\r", true, false), "\r");
}

#[test]
fn native_shift_enter_leaves_non_return_input_unchanged() {
    assert_eq!(
        normalize_native_shift_enter_input("\x1b[13;2u", true, true),
        "\x1b[13;2u"
    );
    assert_eq!(normalize_native_shift_enter_input("a", true, true), "a");
    assert_eq!(
        normalize_native_shift_enter_input("\x1b\r", true, true),
        "\x1b\r"
    );
}

#[test]
fn rewrites_apple_terminal_return_to_csi_u_shift_enter_when_shift_is_pressed() {
    assert_eq!(
        normalize_apple_terminal_input("\r", true, true),
        "\x1b[13;2u"
    );
    assert_eq!(
        normalize_apple_terminal_input("\x1b\r", true, true),
        "\x1b[13;2u"
    );
}

#[test]
fn leaves_apple_terminal_return_unchanged_when_shift_is_not_pressed() {
    assert_eq!(normalize_apple_terminal_input("\r", true, false), "\r");
    assert_eq!(
        normalize_apple_terminal_input("\x1b\r", true, false),
        "\x1b\r"
    );
}

#[test]
fn leaves_non_apple_terminal_return_unchanged_when_shift_is_pressed() {
    assert_eq!(normalize_apple_terminal_input("\r", false, true), "\r");
    assert_eq!(
        normalize_apple_terminal_input("\x1b\r", false, true),
        "\x1b\r"
    );
}

#[test]
fn apple_terminal_leaves_non_return_input_unchanged() {
    assert_eq!(
        normalize_apple_terminal_input("\x1b[13;2u", true, true),
        "\x1b[13;2u"
    );
    assert_eq!(normalize_apple_terminal_input("a", true, true), "a");
}

// ---- normalizeWarpWslShiftEnterInput ----

fn warp(
    data: &str,
    pairs: &[(&str, &str)],
    platform: &str,
    socket: Option<&dyn Fn(&str) -> bool>,
) -> String {
    normalize_warp_wsl_shift_enter_input(data, &env_from(pairs), platform, socket)
}

const VALID_WSL: [(&str, &str); 2] = [
    ("WARP_SESSION_ID", "session"),
    ("WSL_INTEROP", "/run/WSL/123_interop"),
];

#[test]
fn does_not_check_the_wsl_socket_when_warp_is_not_detected() {
    let checks = AtomicUsize::new(0);
    let check = |_: &str| {
        checks.fetch_add(1, Ordering::SeqCst);
        true
    };
    assert_eq!(
        warp(
            "\n",
            &[("WSL_INTEROP", "/run/WSL/321_interop")],
            "linux",
            Some(&check)
        ),
        "\n"
    );
    assert_eq!(checks.load(Ordering::SeqCst), 0);
}

#[test]
fn rejects_regular_files_directories_and_symlinks_to_non_sockets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let regular = dir.path().join("regular-file");
    let directory = dir.path().join("directory");
    let symlink = dir.path().join("symlink-to-file");
    std::fs::write(&regular, "not a socket").expect("write");
    std::fs::create_dir(&directory).expect("mkdir");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&regular, &symlink).expect("symlink");
    for entry in [&regular, &directory, &symlink] {
        let entry = entry.to_string_lossy().into_owned();
        let check = |_: &str| default_socket_exists(&entry);
        assert_eq!(
            warp("\n", &VALID_WSL, "linux", Some(&check)),
            "\n",
            "{entry}"
        );
    }
}

#[cfg(unix)]
#[test]
fn accepts_a_symlink_to_a_real_socket() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("interop.sock");
    let alias = dir.path().join("interop-alias");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    std::os::unix::fs::symlink(&socket, &alias).expect("symlink");
    let alias = alias.to_string_lossy().into_owned();
    let check = |_: &str| default_socket_exists(&alias);
    assert_eq!(warp("\n", &VALID_WSL, "linux", Some(&check)), "\x1b[13;2u");
}

#[test]
fn rewrites_warp_on_wsl_lf_as_explicit_shift_enter() {
    let yes = |_: &str| true;
    assert_eq!(
        warp(
            "\n",
            &[
                ("WARP_SESSION_ID", "session"),
                ("WSL_DISTRO_NAME", "Ubuntu"),
                ("WSL_INTEROP", "/run/WSL/1_interop")
            ],
            "linux",
            Some(&yes)
        ),
        "\x1b[13;2u"
    );
    assert_eq!(
        warp(
            "\n",
            &[
                ("WARP_SESSION_ID", "session"),
                ("WSL_INTEROP", "/run/WSL/1_interop")
            ],
            "linux",
            Some(&yes)
        ),
        "\x1b[13;2u"
    );
}

#[test]
fn rejects_spoofed_warp_and_wsl_markers() {
    let yes = |_: &str| true;
    let no = |_: &str| false;
    assert_eq!(
        warp(
            "\n",
            &[("WARP_SESSION_ID", ""), VALID_WSL[1]],
            "linux",
            Some(&yes)
        ),
        "\n"
    );
    assert_eq!(
        warp(
            "\n",
            &[("TERM_PROGRAM", "WarpTerminal"), VALID_WSL[1]],
            "linux",
            Some(&yes)
        ),
        "\n"
    );
    for interop in [
        "/run/WSL/not-a-real-socket",
        "/run/WSL/123",
        "/run/WSL/123_interop-extra",
        "/tmp/123_interop",
    ] {
        assert_eq!(
            warp(
                "\n",
                &[VALID_WSL[0], ("WSL_INTEROP", interop)],
                "linux",
                Some(&yes)
            ),
            "\n",
            "{interop}"
        );
    }
    assert_eq!(warp("\n", &VALID_WSL, "linux", Some(&no)), "\n");
}

#[test]
fn does_not_treat_empty_or_non_linux_wsl_markers_as_a_target_session() {
    let yes = |_: &str| true;
    assert_eq!(
        warp(
            "\n",
            &[("TERM_PROGRAM", "WarpTerminal"), ("WSL_DISTRO_NAME", "")],
            "linux",
            None
        ),
        "\n"
    );
    assert_eq!(
        warp(
            "\n",
            &[
                ("TERM_PROGRAM", "WarpTerminal"),
                ("WSL_INTEROP", "/run/WSL/1_interop")
            ],
            "darwin",
            Some(&yes)
        ),
        "\n"
    );
    assert_eq!(
        warp(
            "\n",
            &[("TERM_PROGRAM", "WarpTerminal"), ("WSL_INTEROP", "spoofed")],
            "linux",
            None
        ),
        "\n"
    );
}

#[test]
fn leaves_other_terminals_remote_or_multiplexed_sessions_and_input_unchanged() {
    assert_eq!(
        warp("\n", &[("WSL_DISTRO_NAME", "Ubuntu")], "linux", None),
        "\n"
    );
    assert_eq!(
        warp("\n", &[("TERM_PROGRAM", "WarpTerminal")], "linux", None),
        "\n"
    );
    let base = [
        ("TERM_PROGRAM", "WarpTerminal"),
        ("WSL_DISTRO_NAME", "Ubuntu"),
    ];
    assert_eq!(warp("\r", &base, node_platform(), None), "\r");
    for key in [
        "TMUX",
        "TMUX_PANE",
        "STY",
        "ZELLIJ",
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
    ] {
        let pairs = [base[0], base[1], (key, "active")];
        assert_eq!(warp("\n", &pairs, node_platform(), None), "\n", "{key}");
    }
}

// ---- Kitty keyboard protocol negotiation ----

struct Negotiation {
    terminal: ProcessTerminal,
    writes: Writes,
    input: Rc<RefCell<Option<String>>>,
    clock: Arc<ManualClock>,
}

impl Negotiation {
    fn new() -> Self {
        let writes: Writes = Rc::default();
        let clock = Arc::new(ManualClock::default());
        let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, None);
        let input: Rc<RefCell<Option<String>>> = Rc::default();
        let sink = Rc::clone(&input);
        terminal.set_input_handler(Box::new(move |data| {
            *sink.borrow_mut() = Some(data.to_string())
        }));
        terminal.query_and_enable_kitty_protocol();
        Self {
            terminal,
            writes,
            input,
            clock,
        }
    }

    fn send<'a>(&mut self, data: impl Into<StdinInput<'a>>) {
        self.terminal.feed(data);
    }

    fn input(&self) -> Option<String> {
        self.input.borrow().clone()
    }

    fn advance(&mut self, ms: u64) {
        tick(&mut self.terminal, &self.clock, ms);
    }

    fn cleanup(&mut self) {
        self.terminal.stop().expect("stop");
        set_kitty_protocol_active(false);
    }
}

#[test]
fn queries_kitty_mode_before_enabling_modify_other_keys_fallback() {
    with_env(&[], || {
        let mut h = Negotiation::new();
        assert_eq!(h.writes.borrow()[0], "\x1b[>7u\x1b[?u\x1b[c");
        assert!(!contains(&h.writes, "\x1b[>4;2m"));
        assert!(!h.terminal.kitty_protocol_active());
        h.cleanup();
    });
}

#[test]
fn activates_kitty_mode_for_non_zero_negotiated_flags() {
    with_env(&[], || {
        let mut h = Negotiation::new();
        h.send("\x1b[?7u");
        assert_eq!(h.input(), None);
        assert!(h.terminal.kitty_protocol_active());
        assert!(is_kitty_protocol_active());
        assert!(!contains(&h.writes, "\x1b[>4;2m"));
        assert!(!contains(&h.writes, "\x1b[>4;0m"));
        h.cleanup();
        assert_eq!(count(&h.writes, "\x1b[<u"), 1);
        assert!(!contains(&h.writes, "\x1b[>4;0m"));
        assert!(!is_kitty_protocol_active());
    });
}

#[test]
fn falls_back_to_modify_other_keys_for_zero_kitty_flags() {
    with_env(&[], || {
        let mut h = Negotiation::new();
        h.send("\x1b[?0u");
        assert_eq!(h.input(), None);
        assert!(!h.terminal.kitty_protocol_active());
        assert_eq!(count(&h.writes, "\x1b[>4;2m"), 1);
        h.cleanup();
        assert_eq!(count(&h.writes, "\x1b[>4;0m"), 1);
    });
}

#[test]
fn falls_back_to_modify_other_keys_for_device_attributes_without_kitty_flags() {
    with_env(&[], || {
        let mut h = Negotiation::new();
        h.send("\x1b[?62;4;52c");
        assert_eq!(h.input(), None);
        assert!(!h.terminal.kitty_protocol_active());
        assert_eq!(count(&h.writes, "\x1b[>4;2m"), 1);
        h.cleanup();
    });
}

#[test]
fn forwards_device_attributes_replies_that_answer_other_queries() {
    with_env(&[], || {
        let mut h = Negotiation::new();
        h.send("\x1b[?7u");
        h.send("\x1b[?62;4;52c");
        assert_eq!(h.input(), None);

        // The TUI's color query uses DA1 as its own sentinel.
        h.send("\x1b[?62;4;52c");
        assert_eq!(h.input().as_deref(), Some("\x1b[?62;4;52c"));
        h.cleanup();
    });
}

#[test]
fn forwards_normal_input_while_waiting_for_kitty_response() {
    with_env(&[], || {
        let mut h = Negotiation::new();
        h.send("a");
        assert_eq!(h.input().as_deref(), Some("a"));
        assert!(!h.terminal.kitty_protocol_active());
        h.cleanup();
    });
}

#[test]
fn holds_a_newline_that_follows_text_within_the_burst_window_by_default() {
    with_env(&[("PI_TUI_BURST_WINDOW_MS", None)], || {
        let mut h = Negotiation::new();
        h.send("a");
        h.send("b\n");
        assert_eq!(h.input().as_deref(), Some("b"));
        h.cleanup();
    });
}

#[test]
fn forwards_a_newline_that_follows_text_at_once_when_pi_tui_burst_window_ms_is_0() {
    with_env(&[("PI_TUI_BURST_WINDOW_MS", Some("0"))], || {
        let mut h = Negotiation::new();
        h.send("a");
        h.send("b\n");
        assert_eq!(h.input().as_deref(), Some("\n"));
        h.cleanup();
    });
}

#[test]
fn forwards_warp_on_wsl_lf_unchanged_for_non_editor_consumers() {
    with_env(
        &[
            ("TERM_PROGRAM", Some("WarpTerminal")),
            ("WARP_SESSION_ID", None),
            ("WARP_TERMINAL_SESSION_UUID", None),
            ("WSL_DISTRO_NAME", Some("Ubuntu")),
            ("WSL_INTEROP", None),
        ],
        || {
            let mut h = Negotiation::new();
            h.send("\n");
            assert_eq!(h.input().as_deref(), Some("\n"));
            h.send("\r");
            assert_eq!(h.input().as_deref(), Some("\r"));
            h.cleanup();
        },
    );
}

#[test]
fn reassembles_split_multibyte_buffer_chunks_before_forwarding_input() {
    with_env(&[], || {
        let mut h = Negotiation::new();
        h.send(&[0xe4u8, 0xb8][..]);
        assert_eq!(h.input(), None);
        h.send(&[0xadu8][..]);
        assert_eq!(h.input().as_deref(), Some("中"));
        h.cleanup();
    });
}

#[test]
fn tracks_split_kitty_confirmation() {
    with_env(&[], || {
        let mut h = Negotiation::new();
        h.send("\x1b[?7");
        h.advance(10);
        assert_eq!(h.input(), None);
        h.send("u");
        assert!(h.terminal.kitty_protocol_active());
        assert!(!contains(&h.writes, "\x1b[>4;2m"));
        h.cleanup();
    });
}

#[test]
fn replays_buffered_csi_prefix_input_when_it_is_not_a_kitty_response() {
    with_env(&[], || {
        let mut h = Negotiation::new();
        h.send("\x1b[");
        h.advance(50); // StdinBuffer sequence timeout, not the lone-ESC timeout
        assert_eq!(h.input(), None);
        h.advance(150);
        assert_eq!(h.input().as_deref(), Some("\x1b["));
        h.cleanup();
    });
}

#[test]
fn requests_modify_other_keys_immediately_when_running_inside_tmux() {
    with_env(
        &[
            ("TMUX", Some("/tmp/tmux-501/default,123,0")),
            ("TMUX_PANE", Some("%1")),
        ],
        || {
            let mut h = Negotiation::new();
            let modify = index_of(&h.writes, "\x1b[>4;2m").expect("modifyOtherKeys");
            let query = index_of(&h.writes, "\x1b[>7u\x1b[?u\x1b[c").expect("query");
            assert!(modify < query);
            h.send("\x1b[?7u");
            assert!(h.terminal.kitty_protocol_active());
            assert_eq!(count(&h.writes, "\x1b[>4;0m"), 1);
            h.cleanup();
        },
    );
}

#[test]
fn skips_enhanced_keyboard_protocols_when_disabled_while_preserving_input_delivery() {
    with_env(
        &[
            ("PI_TUI_KEYBOARD_PROTOCOL", Some("0")),
            ("TMUX", Some("/tmp/tmux-501/default,123,0")),
        ],
        || {
            let mut h = Negotiation::new();
            assert!(!keyboard_enhancement_enabled());
            assert!(!contains(&h.writes, "\x1b[>7u\x1b[?u\x1b[c"));
            assert!(!contains(&h.writes, "\x1b[>4;2m"));
            h.send("中");
            assert_eq!(h.input().as_deref(), Some("中"));
            h.cleanup();
            assert!(!contains(&h.writes, "\x1b[<u"));
            assert!(!contains(&h.writes, "\x1b[>4;0m"));
        },
    );
}

#[test]
fn keyboard_enhancement_switch_values() {
    for (value, expected) in [
        (None, true),
        (Some("1"), true),
        (Some("OFF"), false),
        (Some("No"), false),
        (Some("false"), false),
    ] {
        with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", value)], || {
            assert_eq!(keyboard_enhancement_enabled(), expected, "{value:?}");
        });
    }
}

// ---- stop ----

fn stop_harness(was_raw: bool, behavior: RawModeBehavior) -> ProcessTerminal {
    let writes: Writes = Rc::default();
    let mut io = ScriptedIo::new(&writes);
    io.raw_mode = Some(behavior);
    let clock = Arc::new(ManualClock::default());
    let mut terminal = terminal_with(io, &clock, None);
    terminal.set_was_raw(was_raw);
    terminal
}

#[test]
fn restores_the_previous_raw_mode_during_stop() {
    let modes = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&modes);
    let mut terminal = stop_harness(
        true,
        Box::new(move |mode| {
            sink.borrow_mut().push(mode);
            Ok(())
        }),
    );
    terminal.stop().expect("stop");
    assert_eq!(*modes.borrow(), vec![true]);
}

fn stop_with_raw_mode_error(error: &TerminalError) -> Result<(), TerminalError> {
    let thrown = error.clone();
    let mut terminal = stop_harness(false, Box::new(move |_| Err(thrown.clone())));
    terminal.stop()
}

#[test]
fn does_not_throw_when_raw_mode_restoration_fails_during_stop() {
    assert_eq!(
        stop_with_raw_mode_error(&err("setRawMode failed with errno: 5").with_errno(5)),
        Ok(())
    );
}

#[test]
fn does_not_throw_when_bun_reports_the_dead_terminal_only_in_the_message() {
    assert_eq!(
        stop_with_raw_mode_error(&err("setRawMode failed with errno: 5")),
        Ok(())
    );
}

#[test]
fn does_not_throw_when_the_message_carries_the_epipe_errno() {
    assert_eq!(
        stop_with_raw_mode_error(&err("setRawMode failed with errno: 32")),
        Ok(())
    );
}

#[test]
fn does_not_throw_when_node_reports_the_dead_terminal_by_error_code() {
    assert_eq!(
        stop_with_raw_mode_error(&err("setRawMode failed").with_code("EIO")),
        Ok(())
    );
}

#[test]
fn does_not_throw_for_the_other_dead_terminal_error_codes() {
    for error in [err("x").with_code("EPIPE"), err("x").with_code("ENOTCONN")] {
        assert_eq!(stop_with_raw_mode_error(&error), Ok(()), "{error:?}");
    }
}

#[test]
fn rethrows_raw_mode_failures_whose_message_carries_no_dead_terminal_errno() {
    let error = err("boom");
    assert_eq!(stop_with_raw_mode_error(&error), Err(error));
}

#[test]
fn rethrows_raw_mode_failures_carrying_a_non_dead_errno_in_the_message() {
    let error = err("setRawMode failed with errno: 22");
    assert_eq!(stop_with_raw_mode_error(&error), Err(error));
}

#[test]
fn rethrows_unexpected_raw_mode_restoration_failures() {
    let error = err("unexpected setRawMode failure").with_code("EINVAL");
    assert_eq!(stop_with_raw_mode_error(&error), Err(error));
}

// ---- leaving the terminal as it was found ----

/// The raw-mode switches go into the same list as the writes, so the order between them shows.
fn terminal_logging_raw_mode(writes: &Writes) -> ProcessTerminal {
    let mut io = ScriptedIo::new(writes);
    let log = Rc::clone(writes);
    io.raw_mode = Some(Box::new(move |raw| {
        log.borrow_mut().push(format!("<raw={raw}>"));
        Ok(())
    }));
    terminal_with(io, &Arc::new(ManualClock::default()), None)
}

/// Starts a terminal, draws `frame`, panics in the owner and returns every write after the frame.
fn writes_after_a_panic(frame: &str) -> String {
    let writes: Writes = Rc::default();
    let mut terminal = terminal_logging_raw_mode(&writes);
    terminal.start(Box::new(|_| {}), Box::new(|| {}));
    terminal.write(frame);
    writes.borrow_mut().clear();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _owned = terminal;
        panic!("render loop failed");
    }));
    assert!(unwound.is_err());
    assert!(!stdin_error_dispatcher_installed_for_tests());
    writes.borrow().concat()
}

#[test]
fn a_panic_in_fullscreen_resets_every_mode_and_leaves_the_alternate_screen() {
    with_env(&[], || {
        assert_eq!(
            writes_after_a_panic("\x1b[?1049h\x1b[?7l\x1b[?1000h\x1b[2J\x1b[H\x1b[?25l"),
            concat!(
                "\x1b[?1006l\x1b[?1004l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2031l",
                "\x1b[?2004l\x1b[<u",
                "\x1b[0m\x1b[?7h\x1b[?2026l\x1b[?1049l\x1b[?25h",
                "<raw=false>",
            )
        );
    });
}

#[test]
fn a_panic_on_the_main_screen_keeps_the_cursor_there_and_drops_the_rest_of_the_frame() {
    with_env(&[("TMUX", Some("/tmp/tmux,1,0"))], || {
        assert_eq!(
            writes_after_a_panic("\x1b[?2026h\x1b[?7lframe\x1b[?7h\x1b[?2026l"),
            concat!(
                "\x1b[?1006l\x1b[?1004l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2031l",
                "\x1b[?2004l\x1b[<u\x1b[>4;0m",
                "\x1b[0m\x1b[?7h\x1b[?2026l\r\n\x1b[J\x1b[?25h",
                "<raw=false>",
            )
        );
    });
}

#[test]
fn a_normal_stop_writes_only_its_own_reset_and_drop_adds_nothing() {
    with_env(&[], || {
        let writes: Writes = Rc::default();
        let mut terminal = terminal_logging_raw_mode(&writes);
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        terminal.write("\x1b[?1049h\x1b[?25l");
        writes.borrow_mut().clear();
        terminal.stop().expect("stop");
        // The renderer leaves the alternate screen after the terminal stopped.
        terminal.write("\x1b[?2026h\x1b[?1049l\x1b[?25h\x1b[?2026l");
        drop(terminal);
        assert_eq!(
            writes.borrow().concat(),
            "\x1b[?2004l\x1b[<u<raw=false>\x1b[?2026h\x1b[?1049l\x1b[?25h\x1b[?2026l"
        );
    });
}

#[test]
fn a_panic_between_stop_and_the_screen_switch_still_leaves_the_alternate_screen() {
    with_env(&[], || {
        let writes: Writes = Rc::default();
        let mut terminal = terminal_logging_raw_mode(&writes);
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        terminal.write("\x1b[?1049h");
        terminal.stop().expect("stop");
        writes.borrow_mut().clear();
        drop(terminal);
        assert!(writes.borrow().concat().contains("\x1b[?1049l\x1b[?25h"));
    });
}

struct RecordingConsole(ConsoleLog);

impl crate::native_platform::NativeClipboard for RecordingConsole {
    fn get_text(&self) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn get_image(&self) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
}

impl NativePlatformHelper for RecordingConsole {
    fn enable_virtual_terminal_input(&self) -> Option<bool> {
        log_console(&self.0, "input on");
        Some(true)
    }
    fn restore_console_input(&self) {
        log_console(&self.0, "input restored");
    }
    fn enable_virtual_terminal_output(&self) -> Option<bool> {
        log_console(&self.0, "output on");
        Some(true)
    }
    fn restore_console_output(&self) {
        log_console(&self.0, "output restored");
    }
}

fn started_terminal_on_console(
    log: &ConsoleLog,
    leave_raw: Result<(), TerminalError>,
) -> ProcessTerminal {
    let mut io = ScriptedIo::new(&Rc::default());
    let raw_log = Arc::clone(log);
    io.raw_mode = Some(Box::new(move |raw| {
        log_console(&raw_log, &format!("raw={raw}"));
        if raw { Ok(()) } else { leave_raw.clone() }
    }));
    let mut terminal = ProcessTerminal::new(ProcessTerminalOptions {
        io: Some(Box::new(io)),
        clock: Some(Arc::new(ManualClock::default())),
        native_platform: Some(Arc::new(RecordingConsole(Arc::clone(log)))),
        ..ProcessTerminalOptions::default()
    });
    terminal.start(Box::new(|_| {}), Box::new(|| {}));
    terminal
}

const CONSOLE_ROUND_TRIP: [&str; 6] = [
    "output on",
    "raw=true",
    "input on",
    "raw=false",
    "input restored",
    "output restored",
];

#[test]
fn the_console_modes_are_restored_once_after_raw_mode_is_off() {
    with_env(&[], || {
        let stopped = ConsoleLog::default();
        let mut terminal = started_terminal_on_console(&stopped, Ok(()));
        terminal.stop().expect("stop");
        drop(terminal);
        assert_eq!(*stopped.lock().expect("console log"), CONSOLE_ROUND_TRIP);

        let abandoned = ConsoleLog::default();
        drop(started_terminal_on_console(&abandoned, Ok(())));
        assert_eq!(*abandoned.lock().expect("console log"), CONSOLE_ROUND_TRIP);
    });
}

#[test]
fn a_failed_raw_mode_switch_does_not_keep_the_other_console_modes() {
    with_env(&[], || {
        let log = ConsoleLog::default();
        let error = err("unexpected setRawMode failure");
        let mut terminal = started_terminal_on_console(&log, Err(error.clone()));
        assert_eq!(terminal.stop(), Err(error));
        assert_eq!(*log.lock().expect("console log"), CONSOLE_ROUND_TRIP);
    });
}

// ---- Windows console records (libuv tty.c) ----

const VK_MENU: u16 = 0x12;
const LEFT_ALT: u32 = 0x0002;
const ENHANCED: u32 = 0x0100;

#[test]
fn a_console_record_carries_text_on_press_and_not_on_release() {
    let a = u16::from(b'a');
    assert_eq!(console_record_text(0x41, true, a, 0), [a]);
    assert!(console_record_text(0x41, false, a, 0).is_empty());
}

#[test]
fn releasing_alt_delivers_the_composed_character() {
    assert_eq!(console_record_text(VK_MENU, false, 0x00e9, 0), [0x00e9]);
    assert!(console_record_text(VK_MENU, false, 0, 0).is_empty());
    assert!(console_record_text(VK_MENU, true, 0, LEFT_ALT).is_empty());
}

#[test]
fn numpad_presses_under_the_left_alt_only_compose_the_code() {
    // VK_NUMPAD2 with Num Lock, VK_DOWN and VK_CLEAR without it.
    for (key, unit) in [(0x62, u16::from(b'2')), (0x28, 0), (0x0c, 0)] {
        assert!(console_record_text(key, true, unit, LEFT_ALT).is_empty());
    }
    assert_eq!(
        console_record_text(0x62, true, u16::from(b'2'), 0),
        [u16::from(b'2')]
    );
    // The dedicated arrow is a shortcut, not part of a code.
    assert_eq!(
        String::from_utf16_lossy(&console_record_text(0x28, true, 0, LEFT_ALT | ENHANCED)),
        "\x1b[1;3B"
    );
}

#[test]
fn a_surrogate_pair_split_over_two_alt_releases_is_joined() {
    let mut pending = None;
    let half = |unit| console_record_text(VK_MENU, false, unit, 0);
    assert_eq!(decode_console_units(half(0xd83d), &mut pending), None);
    assert_eq!(decode_console_units(Vec::new(), &mut pending), None);
    assert_eq!(
        decode_console_units(half(0xde00), &mut pending),
        Some("😀".as_bytes().to_vec())
    );
    assert_eq!(pending, None);
}

// ---- progress, dimensions, title ----

#[test]
fn writes_a_valid_osc_9_4_clear_sequence() {
    let writes: Writes = Rc::default();
    let clock = Arc::new(ManualClock::default());
    let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, None);
    terminal.set_progress(false);
    assert_eq!(*writes.borrow(), vec!["\x1b]9;4;0\x07".to_string()]);
}

#[test]
fn progress_keepalive_repeats_every_second_until_cleared() {
    let writes: Writes = Rc::default();
    let clock = Arc::new(ManualClock::default());
    let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, None);
    terminal.set_progress(true);
    terminal.set_progress(true);
    tick(&mut terminal, &clock, 999);
    assert_eq!(count(&writes, "\x1b]9;4;3\x07"), 2);
    tick(&mut terminal, &clock, 1);
    assert_eq!(count(&writes, "\x1b]9;4;3\x07"), 3);
    terminal.set_progress(false);
    tick(&mut terminal, &clock, 5000);
    assert_eq!(count(&writes, "\x1b]9;4;3\x07"), 3);
}

#[test]
fn the_input_wait_is_cut_short_by_the_next_due_timer() {
    let writes: Writes = Rc::default();
    let clock = Arc::new(ManualClock::default());
    let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, None);
    assert_eq!(terminal.input_wait_ms(250), 250);
    // The progress keepalive is due one second after it starts.
    terminal.set_progress(true);
    assert_eq!(terminal.input_wait_ms(250), 250);
    assert_eq!(terminal.input_wait_ms(5000), 1000);
    clock.advance(900);
    assert_eq!(terminal.input_wait_ms(5000), 100);
    clock.advance(200);
    assert_eq!(terminal.input_wait_ms(5000), 0);
}

#[test]
fn falls_back_to_columns_and_lines_before_default_dimensions() {
    let writes: Writes = Rc::default();
    let clock = Arc::new(ManualClock::default());
    let mut io = ScriptedIo::new(&writes);
    io.size = None;
    let terminal = terminal_with(io, &clock, None);
    with_env(&[("COLUMNS", Some("123")), ("LINES", Some("45"))], || {
        assert_eq!(terminal.columns(), 123);
        assert_eq!(terminal.rows(), 45);
    });
    with_env(&[("COLUMNS", Some("abc")), ("LINES", None)], || {
        assert_eq!(terminal.columns(), 80);
        assert_eq!(terminal.rows(), 24);
    });
}

fn capture_set_title(title: &str) -> Vec<String> {
    let writes: Writes = Rc::default();
    let clock = Arc::new(ManualClock::default());
    terminal_with(ScriptedIo::new(&writes), &clock, None).set_title(title);
    writes.borrow().clone()
}

#[test]
fn strips_control_characters_so_titles_cannot_escape_the_osc_sequence() {
    assert_eq!(
        capture_set_title("evil\x07\x1b[2Jrest\ntitle\u{9c}!"),
        vec!["\x1b]0;evil[2Jresttitle!\x07"]
    );
}

#[test]
fn passes_plain_titles_through_unchanged() {
    assert_eq!(
        capture_set_title("pi - my-project"),
        vec!["\x1b]0;pi - my-project\x07"]
    );
}

#[test]
fn move_by_and_clear_sequences() {
    let writes: Writes = Rc::default();
    let clock = Arc::new(ManualClock::default());
    let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, None);
    terminal.move_by(3);
    terminal.move_by(-2);
    terminal.move_by(0);
    terminal.hide_cursor();
    terminal.show_cursor();
    terminal.clear_line();
    terminal.clear_from_cursor();
    terminal.clear_screen();
    assert_eq!(
        *writes.borrow(),
        [
            "\x1b[3B",
            "\x1b[2A",
            "\x1b[?25l",
            "\x1b[?25h",
            "\x1b[K",
            "\x1b[J",
            "\x1b[2J\x1b[H"
        ]
    );
}

#[test]
fn write_appends_to_the_write_log_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("tui.log");
    let log_str = log.to_string_lossy().into_owned();
    with_env(&[("PI_TUI_WRITE_LOG", Some(&log_str))], || {
        let writes: Writes = Rc::default();
        let clock = Arc::new(ManualClock::default());
        let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, None);
        terminal.write("a");
        terminal.write("b");
    });
    assert_eq!(std::fs::read_to_string(&log).expect("log"), "ab");
    let dir_str = dir.path().to_string_lossy().into_owned();
    let path = with_env(
        &[("PI_TUI_WRITE_LOG", Some(&dir_str))],
        resolve_write_log_path,
    );
    let name = Path::new(&path)
        .file_name()
        .expect("name")
        .to_string_lossy()
        .into_owned();
    let pattern = Regex::new(r"^tui-\d{4}-\d{2}-\d{2}_\d{2}-\d{2}-\d{2}-\d+\.log$").expect("regex");
    assert!(pattern.is_match(&name), "{name}");
}

#[test]
fn parses_negotiation_sequences() {
    use KeyboardProtocolNegotiationSequence::{
        CursorPosition as Cpr, DeviceAttributes, KittyFlags,
    };
    assert_eq!(
        parse_keyboard_protocol_negotiation_sequence("\x1b[?7u"),
        Some(KittyFlags { flags: 7 })
    );
    assert_eq!(
        parse_keyboard_protocol_negotiation_sequence("\x1b[?c"),
        Some(DeviceAttributes)
    );
    assert_eq!(
        parse_keyboard_protocol_negotiation_sequence("\x1b[?3;4R"),
        Some(Cpr(CursorPosition {
            row: 3,
            column: 4,
            page: None
        }))
    );
    assert_eq!(
        parse_keyboard_protocol_negotiation_sequence("\x1b[7u"),
        None
    );
}

// ---- terminal-detach.test.ts ----

fn eio_string_code() -> TerminalError {
    err("EIO: i/o error, read").with_code("EIO").with_errno(-5)
}

fn eio_numeric_errno() -> TerminalError {
    err("read failed with errno: 5").with_errno(5)
}

fn ebadf() -> TerminalError {
    err("EBADF: bad file descriptor, read").with_code("EBADF")
}

fn started_terminal(clock: &Arc<ManualClock>) -> ProcessTerminal {
    let writes: Writes = Rc::default();
    let mut terminal = terminal_with(ScriptedIo::new(&writes), clock, None);
    terminal.start(Box::new(|_| {}), Box::new(|| {}));
    terminal
}

#[test]
fn restore_on_exit_flushes_protocol_cleanup_before_leaving_and_restores_raw_mode() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let writes: Writes = Rc::default();
        let raw_calls: Rc<RefCell<Vec<bool>>> = Rc::default();
        let raw_calls_for_io = Rc::clone(&raw_calls);
        let mut io = ScriptedIo::new(&writes);
        io.raw_mode = Some(Box::new(move |raw| {
            raw_calls_for_io.borrow_mut().push(raw);
            Ok(())
        }));
        let clock = Arc::new(ManualClock::default());
        let mut terminal = terminal_with(io, &clock, None);
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        writes.borrow_mut().clear();
        raw_calls.borrow_mut().clear();

        terminal.restore_on_exit("\x1b[?2026l\x1b[?7h", "\x1b[?1049l\x1b[?25h");

        assert_eq!(
            writes.borrow().join(""),
            "\x1b[?2026l\x1b[?7h\x1b[?2004l\x1b[?1049l\x1b[?25h"
        );
        assert_eq!(*raw_calls.borrow(), vec![false]);
    });
}

#[test]
fn restore_on_exit_releases_each_mode_once_when_repeated_or_followed_by_stop() {
    // A Kitty reply leaves only the pushed keyboard mode; a bare DA1 reply adds modifyOtherKeys.
    for (reply, released) in [
        ("\x1b[?7u", "\x1b[?2004l\x1b[<u"),
        ("\x1b[?62;4;52c", "\x1b[?2004l\x1b[<u\x1b[>4;0m"),
    ] {
        with_env(&[], || {
            let writes: Writes = Rc::default();
            let raw_calls: Rc<RefCell<Vec<bool>>> = Rc::default();
            let raw_calls_for_io = Rc::clone(&raw_calls);
            let mut io = ScriptedIo::new(&writes);
            io.raw_mode = Some(Box::new(move |raw| {
                raw_calls_for_io.borrow_mut().push(raw);
                Ok(())
            }));
            let clock = Arc::new(ManualClock::default());
            let mut terminal = terminal_with(io, &clock, None);
            terminal.start(Box::new(|_| {}), Box::new(|| {}));
            terminal.feed(reply);
            writes.borrow_mut().clear();
            raw_calls.borrow_mut().clear();

            terminal.restore_on_exit("", "");
            assert_eq!(writes.borrow().join(""), released);
            assert!(!terminal.kitty_protocol_active());
            writes.borrow_mut().clear();

            terminal.restore_on_exit("", "");
            assert!(writes.borrow().is_empty(), "{:?}", writes.borrow());

            // `stop` always turns bracketed paste off; the keyboard modes are already released.
            terminal.stop().expect("stop");
            assert_eq!(writes.borrow().join(""), "\x1b[?2004l");
            assert_eq!(*raw_calls.borrow(), vec![false]);
        });
    }
}

#[test]
fn reads_the_tmux_pane_only_when_tmux_pane_names_one() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let exec: TmuxExecFile = Arc::new(move |file: &str, args: &[String]| {
        assert_eq!(file, "tmux");
        assert!(args.iter().any(|arg| arg == "%3"), "{args:?}");
        counted.fetch_add(1, Ordering::SeqCst);
        Ok("60 2\nfirst\nsecond\n".to_string())
    });
    with_env(&[("TMUX_PANE", Some("%3"))], || {
        let clock = Arc::new(ManualClock::default());
        let writes: Writes = Rc::default();
        let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, Some(Arc::clone(&exec)));
        assert!(terminal.has_pane_reader());
        assert_eq!(
            terminal.read_pane(),
            Some(PaneText {
                columns: 60,
                height: 2,
                rows: vec!["first".to_string(), "second".to_string()],
            })
        );
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for pane in [None, Some("3"), Some("%"), Some("%x")] {
        with_env(&[("TMUX_PANE", pane)], || {
            let clock = Arc::new(ManualClock::default());
            let writes: Writes = Rc::default();
            let mut terminal =
                terminal_with(ScriptedIo::new(&writes), &clock, Some(Arc::clone(&exec)));
            assert!(!terminal.has_pane_reader(), "TMUX_PANE={pane:?}");
            assert_eq!(terminal.read_pane(), None, "TMUX_PANE={pane:?}");
        });
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn resized_cursor_query_before_start_resolves_undefined() {
    let writes: Writes = Rc::default();
    let clock = Arc::new(ManualClock::default());
    let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, None);
    assert_eq!(
        terminal.query_resized_cursor().expect("ticket").result(),
        Some(None)
    );
    assert!(writes.borrow().is_empty());
}

#[test]
fn takes_the_report_before_the_status_after_a_resize() {
    with_env(&[], || {
        let mut s = Scripted::new(None, false, None);
        let query = s.terminal.query_resized_cursor().expect("ticket");
        s.send("\x1b[12;3R");
        s.send("\x1b[0n");
        assert_eq!(
            query.result(),
            Some(Some(ScreenPosition { row: 12, column: 3 }))
        );
        assert!(s.input().is_empty());
        s.send("\x1b[1;2R");
        assert_eq!(s.input(), ["\x1b[1;2R"]);
    });
}

#[test]
fn takes_the_last_report_and_not_shift_f3_after_a_resize() {
    with_env(&[], || {
        let mut s = Scripted::new(None, false, None);
        let query = s.terminal.query_resized_cursor().expect("ticket");
        s.send("\x1b[1;2R");
        s.send("\x1b[12;3R");
        s.send("\x1b[0n");
        assert_eq!(
            query.result(),
            Some(Some(ScreenPosition { row: 12, column: 3 }))
        );
        assert!(s.input().is_empty());
    });
}

#[test]
fn goes_on_asking_after_an_answer_that_never_came_or_came_late() {
    with_env(&[], || {
        let mut s = Scripted::new(None, false, None);
        let lost = s.terminal.query_resized_cursor().expect("ticket");
        s.tick(250);
        assert_eq!(lost.result(), Some(None));

        let alone = s.terminal.query_resized_cursor().expect("ticket");
        s.send("\x1b[7;3R");
        s.send("\x1b[0n");
        s.send("\x1b[1;2R");
        s.tick(250);
        assert_eq!(
            alone.result(),
            Some(Some(ScreenPosition { row: 7, column: 3 }))
        );

        let late = s.terminal.query_resized_cursor().expect("ticket");
        s.tick(250);
        assert_eq!(late.result(), Some(None));
        let next = s.terminal.query_resized_cursor().expect("ticket");
        for report in ["\x1b[5;3R", "\x1b[0n", "\x1b[9;3R", "\x1b[0n"] {
            s.send(report);
        }
        assert_eq!(
            next.result(),
            Some(Some(ScreenPosition { row: 9, column: 3 }))
        );
        assert!(s.input().is_empty());
    });
}

#[test]
fn keeps_shift_f3_a_key_when_a_terminal_never_answers() {
    with_env(&[], || {
        let mut s = Scripted::new(None, false, None);
        let lost = s.terminal.query_resized_cursor().expect("ticket");
        s.tick(250);
        assert_eq!(lost.result(), Some(None));
        s.tick(1_000);
        s.send("\x1b[1;2R");
        assert_eq!(s.input(), ["\x1b[1;2R"]);
    });
}

#[test]
fn gives_each_resized_cursor_question_its_own_answer() {
    with_env(&[], || {
        let mut s = Scripted::new(None, false, None);
        let first = s.terminal.query_resized_cursor().expect("ticket");
        let second = s.terminal.query_resized_cursor().expect("ticket");
        assert_eq!(first.result(), Some(None));
        for report in ["\x1b[4;3R", "\x1b[0n", "\x1b[8;3R", "\x1b[0n"] {
            s.send(report);
        }
        assert_eq!(
            second.result(),
            Some(Some(ScreenPosition { row: 8, column: 3 }))
        );
        assert!(s.input().is_empty());
    });
}

#[test]
fn swallows_a_stdin_eio_reported_with_nodes_string_code_while_running() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let clock = Arc::new(ManualClock::default());
        let mut terminal = started_terminal(&clock);
        assert!(stdin_error_dispatcher_installed_for_tests());
        assert_eq!(stdin_error_subscriber_count_for_tests(), 1);
        assert_eq!(dispatch_stdin_error(eio_string_code()), Ok(()));
        terminal.stop().expect("stop");
    });
}

#[test]
fn swallows_a_stdin_eio_reported_with_buns_numeric_errno() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let clock = Arc::new(ManualClock::default());
        let mut terminal = started_terminal(&clock);
        assert_eq!(dispatch_stdin_error(eio_numeric_errno()), Ok(()));
        terminal.stop().expect("stop");
    });
}

#[test]
fn keeps_the_event_emitter_contract_for_non_eio_stdin_errors() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let clock = Arc::new(ManualClock::default());
        let mut terminal = started_terminal(&clock);
        assert_eq!(dispatch_stdin_error(ebadf()), Err(ebadf()));
        terminal.stop().expect("stop");
    });
}

#[test]
fn keeps_swallowing_a_late_eio_during_the_stop_grace_window() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let clock = Arc::new(ManualClock::default());
        let mut terminal = started_terminal(&clock);
        terminal.stop().expect("stop");
        tick(&mut terminal, &clock, 249);
        assert_eq!(dispatch_stdin_error(eio_string_code()), Ok(()));
    });
}

#[test]
fn removes_the_guard_once_the_stop_grace_window_expires() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let clock = Arc::new(ManualClock::default());
        let mut terminal = started_terminal(&clock);
        terminal.stop().expect("stop");
        tick(&mut terminal, &clock, 250);
        assert_eq!(stdin_error_subscriber_count_for_tests(), 0);
        assert!(!stdin_error_dispatcher_installed_for_tests());
        assert_eq!(
            dispatch_stdin_error(eio_string_code()),
            Err(eio_string_code())
        );
    });
}

#[test]
fn restart_inside_the_grace_window_keeps_one_subscription() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let clock = Arc::new(ManualClock::default());
        let mut terminal = started_terminal(&clock);
        terminal.stop().expect("stop");
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        tick(&mut terminal, &clock, 1000);
        assert_eq!(stdin_error_subscriber_count_for_tests(), 1);
        terminal.stop().expect("stop");
    });
}

// ---- terminal-sigwinch.test.ts ----

#[test]
fn a_hung_up_stdin_is_not_swallowed_as_a_detach_error() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let clock = Arc::new(ManualClock::default());
        let mut terminal = started_terminal(&clock);
        let hangup = TerminalError::hangup();
        assert!(hangup.is_hangup());
        assert!(!eio_string_code().is_hangup());
        // EIO stays swallowed (the pgrp may regain the tty); end-of-file reaches the caller.
        assert_eq!(dispatch_stdin_error(hangup.clone()), Err(hangup));
        terminal.stop().expect("stop");
    });
}

#[test]
fn does_not_panic_when_kill_returns_eacces_or_eperm_for_self_signal() {
    for kind in [
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::Other,
    ] {
        refresh_terminal_dimensions_with("linux", 42, |_| Err(std::io::Error::from(kind)));
    }
}

#[test]
fn does_not_call_kill_on_win32() {
    let mut called = false;
    refresh_terminal_dimensions_with("win32", 42, |_| {
        called = true;
        Ok(())
    });
    assert!(!called);
}

#[test]
fn signals_this_process_on_posix() {
    let mut target = None;
    refresh_terminal_dimensions_with("linux", 42, |pid| {
        target = Some(pid);
        Ok(())
    });
    assert_eq!(target, Some(42));
}

// ---- terminal-cursor-position.test.ts ----

struct Scripted {
    terminal: ProcessTerminal,
    writes: Writes,
    input: Rc<RefCell<Vec<String>>>,
    clock: Arc<ManualClock>,
    response: Option<&'static str>,
}

impl Scripted {
    fn new(
        response: Option<&'static str>,
        negotiate: bool,
        tmux_exec_file: Option<TmuxExecFile>,
    ) -> Self {
        Self::with_clock(
            response,
            negotiate,
            tmux_exec_file,
            Arc::new(ManualClock::default()),
        )
    }

    fn with_clock(
        response: Option<&'static str>,
        negotiate: bool,
        tmux_exec_file: Option<TmuxExecFile>,
        clock: Arc<ManualClock>,
    ) -> Self {
        let writes: Writes = Rc::default();
        let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, tmux_exec_file);
        let input: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = Rc::clone(&input);
        with_overrides(
            &[(
                "PI_TUI_KEYBOARD_PROTOCOL",
                Some(if negotiate { "1" } else { "0" }),
            )],
            || {
                terminal.start(
                    Box::new(move |data| sink.borrow_mut().push(data.to_string())),
                    Box::new(|| {}),
                );
            },
        );
        Self {
            terminal,
            writes,
            input,
            clock,
            response,
        }
    }

    /// \`queryCursorPosition()\`; a scripted stdout answers each CPR request synchronously.
    fn query(&mut self) -> CursorQueryTicket {
        let before = count(&self.writes, "\x1b[?6n");
        let ticket = self.terminal.query_cursor_position().expect("ticket");
        if let Some(response) = self.response
            && count(&self.writes, "\x1b[?6n") > before
        {
            self.terminal.feed(response);
        }
        ticket
    }

    fn send(&mut self, data: &str) {
        self.terminal.feed(data);
    }

    fn tick(&mut self, ms: u64) {
        tick(&mut self.terminal, &self.clock, ms);
    }

    fn input(&self) -> Vec<String> {
        self.input.borrow().clone()
    }
}

impl Drop for Scripted {
    fn drop(&mut self) {
        let _ = self.terminal.stop();
    }
}

const fn pos(row: u64, column: u64, page: Option<u64>) -> CursorPosition {
    CursorPosition { row, column, page }
}

fn tmux_exec(
    f: impl Fn(&str, &[String]) -> Result<String, String> + Send + Sync + 'static,
) -> Option<TmuxExecFile> {
    Some(Arc::new(f))
}

#[test]
fn uses_two_matching_tmux_readings_separated_by_at_least_10ms() {
    with_env(&[("TMUX_PANE", Some("%42"))], || {
        let clock = Arc::new(ManualClock::default());
        let calls = Arc::new(Mutex::new(Vec::<u64>::new()));
        let (calls_in, clock_in) = (Arc::clone(&calls), Arc::clone(&clock));
        let exec = tmux_exec(move |file, args| {
            assert_eq!(file, "tmux");
            assert_eq!(
                args,
                [
                    "display-message",
                    "-p",
                    "-t",
                    "%42",
                    "#{cursor_y} #{cursor_x}"
                ]
            );
            calls_in.lock().unwrap().push(clock_in.now_ms());
            Ok("11 4\n".to_string())
        });
        let mut s = Scripted::with_clock(None, false, exec, clock);
        let query = s.query();
        assert!(
            s.terminal
                .query_cursor_position()
                .expect("ticket")
                .is_same(&query)
        );
        assert_eq!(calls.lock().unwrap().len(), 1);
        s.tick(9);
        assert_eq!(calls.lock().unwrap().len(), 1);
        s.tick(1);
        assert_eq!(query.result(), Some(Some(pos(12, 5, None))));
        assert_eq!(*calls.lock().unwrap(), vec![0, 10]);
        assert!(contains(&s.writes, "\x1b[?6n"));
    });
}

#[test]
fn fails_closed_for_mismatched_or_malformed_tmux_output() {
    for output in [
        "12 4",
        "bad",
        "-1 4",
        "1.5 4",
        "1 2 3",
        "9007199254740991 0",
    ] {
        with_env(&[("TMUX_PANE", Some("%42"))], || {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&calls);
            let exec = tmux_exec(move |_, _| {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(if n == 1 { "11 4" } else { output }.to_string())
            });
            let mut s = Scripted::new(None, false, exec);
            let query = s.query();
            s.tick(10);
            s.tick(740);
            assert_eq!(query.result(), Some(None), "{output}");
            assert_eq!(calls.load(Ordering::SeqCst), 2, "{output}");
        });
    }
}

#[test]
fn fails_closed_on_tmux_exec_error_without_accepting_private_replies() {
    with_env(&[("TMUX_PANE", Some("%42"))], || {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let exec = tmux_exec(move |_, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            Err("exec failed".to_string())
        });
        let mut s = Scripted::new(None, false, exec);
        let query = s.query();
        s.send("\x1b[?12;5R");
        s.tick(750);
        assert_eq!(query.result(), Some(None));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(s.input().is_empty());
    });
}

#[test]
fn preserves_the_total_timeout_and_restart_only_recovery_for_tmux() {
    with_env(&[("TMUX_PANE", Some("%42"))], || {
        let clock = Arc::new(ManualClock::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let (counter, clock_in) = (Arc::clone(&calls), Arc::clone(&clock));
        let exec = tmux_exec(move |_, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            clock_in.advance(750);
            Ok("11 4".to_string())
        });
        let mut s = Scripted::with_clock(None, false, exec, clock);
        let query = s.query();
        s.tick(750);
        assert_eq!(query.result(), Some(None));
        assert_eq!(s.query().result(), Some(None));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn never_executes_tmux_outside_a_pane_and_retains_private_query_bytes() {
    with_env(&[], || {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let exec = tmux_exec(move |_, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok("11 4".to_string())
        });
        let mut s = Scripted::new(Some("\x1b[?12;5R"), false, exec);
        assert_eq!(process_env::var("TMUX_PANE"), None);
        assert_eq!(s.query().result(), Some(Some(pos(12, 5, None))));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(count(&s.writes, "\x1b[?6n"), 1);
    });
}

#[test]
fn rejects_bare_cpr_shaped_function_keys() {
    assert_eq!(parse_cursor_position_response("\x1b[1;2R"), None);
}

#[test]
fn resolves_synchronous_private_replies() {
    for (reply, expected) in [
        ("\x1b[?12;1R", pos(12, 1, None)),
        ("\x1b[?12;1;1R", pos(12, 1, Some(1))),
    ] {
        with_env(&[], || {
            let mut s = Scripted::new(Some(reply), false, None);
            assert_eq!(s.query().result(), Some(Some(expected)));
            assert!(s.input().is_empty());
            assert_eq!(count(&s.writes, "\x1b[?6n"), 1);
        });
    }
}

#[test]
fn shares_one_pending_query_and_preserves_interleaved_keyboard_input() {
    with_env(&[], || {
        let mut s = Scripted::new(None, false, None);
        let first = s.query();
        assert!(s.query().is_same(&first));
        s.send("a");
        s.send("\x1b[?12;");
        s.send("1;1R");
        assert_eq!(first.result(), Some(Some(pos(12, 1, Some(1)))));
        assert_eq!(s.input(), ["a"]);
        s.send("\x1b[?12;1R");
        assert_eq!(s.input(), ["a"]);
    });
}

#[test]
fn forwards_bare_replies_and_times_out_instead_of_interpreting_function_keys() {
    with_env(&[], || {
        let mut s = Scripted::new(None, false, None);
        let query = s.query();
        s.send("\x1b[12;1R");
        s.tick(750);
        assert_eq!(query.result(), Some(None));
        assert_eq!(s.input(), ["\x1b[12;1R"]);
    });
}

#[test]
fn discards_late_private_replies_after_bounded_timeout() {
    with_env(&[], || {
        let mut s = Scripted::new(None, false, None);
        let query = s.query();
        s.tick(749);
        assert_eq!(query.result(), None);
        s.tick(1);
        assert_eq!(query.result(), Some(None));
        s.send("\x1b[?12;1R");
        assert!(s.input().is_empty());
        assert_eq!(
            s.query().result(),
            Some(None),
            "fail-closed until the next start"
        );
    });
}

#[test]
fn does_not_leak_a_late_fragmented_private_response_tail() {
    with_env(&[], || {
        let mut s = Scripted::new(None, false, None);
        let query = s.query();
        s.send("\x1b[?12;");
        s.tick(50);
        s.tick(150);
        s.tick(550);
        assert_eq!(query.result(), Some(None));
        s.send("1R");
        assert!(s.input().is_empty());
        s.send("a");
        assert_eq!(s.input(), ["a"]);
    });
}

#[test]
fn issues_cpr_only_after_keyboard_negotiation_settles() {
    with_env(&[], || {
        let mut s = Scripted::new(None, true, None);
        let query = s.query();
        assert!(!contains(&s.writes, "\x1b[?6n"));
        s.send("\x1b[?1u");
        assert!(contains(&s.writes, "\x1b[?6n"));
        s.send("\x1b[?12;1R");
        assert_eq!(query.result(), Some(Some(pos(12, 1, None))));
        set_kitty_protocol_active(false);
    });
}

#[test]
fn query_before_start_resolves_undefined() {
    let writes: Writes = Rc::default();
    let clock = Arc::new(ManualClock::default());
    let mut terminal = terminal_with(ScriptedIo::new(&writes), &clock, None);
    assert_eq!(
        terminal.query_cursor_position().expect("ticket").result(),
        Some(None)
    );
    assert!(writes.borrow().is_empty());
}

// ---- terminal-external-stdout-guard.test.ts ----

struct Guard {
    terminal: Option<ProcessTerminal>,
    writes: Arc<Mutex<Vec<String>>>,
    hidden: Arc<Mutex<Vec<String>>>,
    stub: StreamWrite,
    previous: Option<StreamWrite>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

enum GuardHandler {
    Record,
    Throw,
    None,
}

impl Guard {
    fn new(handler: GuardHandler) -> Self {
        let lock = process_stdio::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let hidden = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&writes);
        let stub: StreamWrite = Arc::new(move |t: &str| sink.lock().unwrap().push(t.to_string()));
        let previous = process_stdio::set_stdout_writer(Arc::clone(&stub));
        let hidden_sink = Arc::clone(&hidden);
        let on_external_stdout_write: Option<ExternalStdoutHandler> = match handler {
            GuardHandler::Record => Some(Arc::new(move |t: &str| {
                hidden_sink.lock().unwrap().push(t.to_string());
                Ok(())
            })),
            GuardHandler::Throw => Some(Arc::new(|_: &str| Err("handler exploded".to_string()))),
            GuardHandler::None => None,
        };
        let local: Writes = Rc::default();
        let mut io = ScriptedIo::new(&local);
        io.to_process_stdout = true;
        let terminal = ProcessTerminal::new(ProcessTerminalOptions {
            io: Some(Box::new(io)),
            clock: Some(Arc::new(ManualClock::default())),
            on_external_stdout_write,
            ..ProcessTerminalOptions::default()
        });
        Self {
            terminal: Some(terminal),
            writes,
            hidden,
            stub,
            previous: Some(previous),
            _lock: lock,
        }
    }

    fn term(&mut self) -> &mut ProcessTerminal {
        self.terminal.as_mut().expect("terminal")
    }

    fn start(&mut self) {
        self.term().start(Box::new(|_| {}), Box::new(|| {}));
        self.writes.lock().unwrap().clear();
    }

    fn wrote(&self, needle: &str) -> bool {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .any(|w| w.contains(needle))
    }

    fn hidden(&self) -> Vec<String> {
        self.hidden.lock().unwrap().clone()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(mut terminal) = self.terminal.take() {
            let _ = terminal.stop();
        }
        if let Some(previous) = self.previous.take() {
            process_stdio::set_stdout_writer(previous);
        }
    }
}

#[test]
fn hides_external_stdout_writes_while_started_and_forwards_them_to_the_handler() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::Record);
        g.start();
        process_stdio::stdout_write("external junk\n");
        assert_eq!(g.hidden(), ["external junk\n"]);
        assert!(!g.wrote("external junk"));
    });
}

#[test]
fn lets_the_terminals_own_writes_reach_stdout_while_the_guard_is_active() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::Record);
        g.start();
        g.term().write("\x1b[?2026hframe\x1b[?2026l");
        g.term().set_progress(true);
        g.term().set_progress(false);
        g.term().hide_cursor();
        assert!(g.wrote("frame"));
        assert!(g.wrote("\x1b]9;4;3\x07"));
        assert!(g.wrote("\x1b[?25l"));
        assert!(g.hidden().is_empty());
    });
}

#[test]
fn captures_console_log_while_started() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::Record);
        g.start();
        process_stdio::console_log("stray library log");
        assert!(g.hidden().iter().any(|t| t.contains("stray library log")));
        assert!(!g.wrote("stray library log"));
    });
}

#[test]
fn restores_passthrough_after_stop() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::Record);
        g.start();
        g.term().stop().expect("stop");
        g.writes.lock().unwrap().clear();
        process_stdio::stdout_write("after stop\n");
        assert!(g.wrote("after stop"));
        assert!(g.hidden().is_empty());
    });
}

#[test]
fn does_not_patch_stdout_when_no_handler_is_configured() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::None);
        g.start();
        assert!(Arc::ptr_eq(&process_stdio::stdout_writer(), &g.stub));
        assert!(!g.term().is_stdout_guard_installed());
        process_stdio::stdout_write("plain passthrough\n");
        assert!(g.wrote("plain passthrough"));
    });
}

#[test]
fn falls_back_to_raw_stdout_when_the_handler_throws() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::Throw);
        g.start();
        process_stdio::stdout_write("must not vanish\n");
        assert!(g.wrote("must not vanish"));
    });
}

#[test]
fn external_write_observers_see_passthrough_and_stderr_writes() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::None);
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&seen);
        g.start();
        let unsubscribe = g
            .term()
            .observe_external_writes(Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }))
            .expect("observer");
        assert!(g.term().is_stdout_guard_installed());
        process_stdio::stdout_write("x");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert!(g.wrote("x"));
        g.term().hide_cursor();
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "own writes are not external"
        );
        let stderr_sink: StreamWrite = Arc::new(|_: &str| {});
        let previous_stderr = process_stdio::set_stderr_writer(stderr_sink);
        g.term().stop().expect("stop");
        g.start();
        process_stdio::stderr_write("diag");
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        unsubscribe();
        process_stdio::stdout_write("y");
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        g.term().stop().expect("stop");
        process_stdio::set_stderr_writer(previous_stderr);
    });
}

#[test]
fn osc52_clipboard_frames_pass_through_stdout_guard() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::Record);
        g.start();
        for encoded in ["", "YQ==", "YWI=", "YWJj", "aMOpbGxvCuS4lueVjA=="] {
            let frame = format!("\x1b]52;c;{encoded}\x07");
            g.writes.lock().unwrap().clear();
            process_stdio::stdout_write(&frame);
            assert_eq!(g.writes.lock().unwrap().as_slice(), &[frame]);
            assert!(g.hidden().is_empty());
        }
    });
}

#[test]
fn non_clipboard_only_stdout_writes_stay_hidden_under_guard() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::Record);
        g.start();
        let cases = [
            "visible\x1b]52;c;YQ==\x07",
            "\x1b]52;c;YQ==\x07visible",
            "\x1b]52;c;YQ==\x07\n",
            "\x1b]52;c;?\x07",
            "\x1b]52;c;YQ==",
            "\x1b]52;c;not base64\x07",
            "\x1b]52;c;====\x07",
            "\x1b]52;c;YQ===\x07",
            "ordinary external stdout\n",
        ];
        g.writes.lock().unwrap().clear();
        for text in cases {
            process_stdio::stdout_write(text);
        }
        assert!(g.writes.lock().unwrap().is_empty());
        assert_eq!(g.hidden(), cases);
    });
}

#[test]
fn osc52_clipboard_frame_does_not_trigger_external_write_observers() {
    with_env(&[("PI_TUI_KEYBOARD_PROTOCOL", Some("0"))], || {
        let mut g = Guard::new(GuardHandler::None);
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&seen);
        g.start();
        let _unsubscribe = g
            .term()
            .observe_external_writes(Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }))
            .expect("observer");
        let frame = "\x1b]52;c;YQ==\x07";
        process_stdio::stdout_write(frame);
        assert_eq!(seen.load(Ordering::SeqCst), 0);
        assert!(g.wrote(frame));
    });
}

// ---- isWindowsTerminalWslSession (senpi#619) ----

fn wt(pairs: &[(&str, &str)], platform: &str, socket: Option<&dyn Fn(&str) -> bool>) -> bool {
    is_windows_terminal_wsl_session(&env_from(pairs), platform, socket)
}

#[test]
fn windows_terminal_on_wsl_marks_direct_sessions() {
    let yes = |_: &str| true;
    let no = |_: &str| false;
    let base: &[(&str, &str)] = &[
        ("WT_SESSION", "0e7c4f3a-2b1d-4c5e-9f60-1a2b3c4d5e6f"),
        ("WSL_INTEROP", "/run/WSL/123_interop"),
    ];
    assert!(wt(base, "linux", Some(&yes)));
    assert!(!wt(base, "linux", Some(&no)));
    assert!(!wt(
        &[
            ("WT_SESSION", " \t"),
            ("WSL_INTEROP", "/run/WSL/123_interop")
        ],
        "linux",
        Some(&yes)
    ));
    assert!(!wt(
        &[("WT_SESSION", "s"), ("WSL_INTEROP", "")],
        "linux",
        Some(&yes)
    ));
    assert!(!wt(base, "darwin", Some(&yes)));
    assert!(!wt(base, "win32", Some(&yes)));
    for blocked in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "TMUX"] {
        let mut pairs: Vec<(&str, &str)> = base.to_vec();
        pairs.push((blocked, "x"));
        assert!(!wt(&pairs, "linux", Some(&yes)), "{blocked}");
    }
    // No socket stat happens without the WT marker.
    let checks = AtomicUsize::new(0);
    let check = |_: &str| {
        checks.fetch_add(1, Ordering::SeqCst);
        true
    };
    assert!(!wt(
        &[("WSL_INTEROP", "/run/WSL/321_interop")],
        "linux",
        Some(&check)
    ));
    assert_eq!(checks.load(Ordering::SeqCst), 0);
}

#[test]
fn windows_terminal_native_session_marks_direct_windows_sessions() {
    let base: &[(&str, &str)] = &[("WT_SESSION", "0e7c4f3a-2b1d-4c5e-9f60-1a2b3c4d5e6f")];
    assert!(is_windows_terminal_native_session(&env_from(base), "win32"));
    assert!(!is_windows_terminal_native_session(
        &env_from(base),
        "linux"
    ));
    assert!(!is_windows_terminal_native_session(
        &env_from(base),
        "darwin"
    ));
    assert!(!is_windows_terminal_native_session(
        &env_from(&[("WT_SESSION", " \t")]),
        "win32"
    ));
    assert!(!is_windows_terminal_native_session(
        &env_from(&[("WT_SESSION", "")]),
        "win32"
    ));
    assert!(!is_windows_terminal_native_session(&env_from(&[]), "win32"));
    for blocked in [
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
        "TMUX",
        "STY",
        "ZELLIJ",
        "HERDR_PANE_ID",
        "HERDR_ENV",
        "HC_TERMINAL_ID",
    ] {
        let value = if blocked == "HERDR_ENV" { "1" } else { "x" };
        let mut pairs: Vec<(&str, &str)> = base.to_vec();
        pairs.push((blocked, value));
        assert!(
            !is_windows_terminal_native_session(&env_from(&pairs), "win32"),
            "{blocked}"
        );
    }
    // Blank SSH markers do not make the session remote.
    let mut blank_ssh: Vec<(&str, &str)> = base.to_vec();
    blank_ssh.push(("SSH_TTY", "  "));
    assert!(is_windows_terminal_native_session(
        &env_from(&blank_ssh),
        "win32"
    ));
    // Native Windows is not WSL, so the WSL marker does not claim it here.
    let mut wsl: Vec<(&str, &str)> = base.to_vec();
    wsl.push(("WSL_INTEROP", "/run/WSL/1_interop"));
    assert!(is_windows_terminal_native_session(&env_from(&wsl), "win32"));
}

#[cfg(unix)]
#[test]
fn fd_has_input_reports_readable_bytes_and_peer_hangup() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let (mut reader, mut writer) = UnixStream::pair().expect("unix socket pair");
    assert!(!fd_has_input(&reader));

    writer.write_all(b"k").expect("write byte");
    assert!(fd_has_input(&reader));

    let mut buf = [0u8; 1];
    reader.read_exact(&mut buf).expect("read byte");
    assert_eq!(buf, *b"k");
    assert!(!fd_has_input(&reader));

    drop(writer);
    assert!(fd_has_input(&reader));
}

type ConsoleLog = Arc<Mutex<Vec<String>>>;

fn log_console(log: &ConsoleLog, event: &str) {
    log.lock().expect("console log").push(event.to_string());
}

fn take_console_log(log: &ConsoleLog) -> Vec<String> {
    std::mem::take(&mut *log.lock().expect("console log"))
}

/// A console that logs its output mode, in one order with the screen switches of [`ConsoleIo`].
struct LoggingConsole(ConsoleLog);

impl crate::native_platform::NativeClipboard for LoggingConsole {
    fn get_text(&self) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn get_image(&self) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
}

impl NativePlatformHelper for LoggingConsole {
    fn enable_virtual_terminal_output(&self) -> Option<bool> {
        log_console(&self.0, "output on");
        Some(true)
    }
    fn restore_console_output(&self) {
        log_console(&self.0, "output restored");
    }
}

struct ConsoleIo(ConsoleLog);

impl TerminalIo for ConsoleIo {
    fn write(&mut self, data: &str) {
        if data.contains("\x1b[?1049h") {
            log_console(&self.0, "screen opened");
        }
        if data.contains("\x1b[?1049l") {
            log_console(&self.0, "screen closed");
        }
    }
    fn is_raw(&self) -> bool {
        false
    }
    fn set_raw_mode(&mut self, _raw: bool) -> Result<(), TerminalError> {
        Ok(())
    }
    fn size(&self) -> Option<(u16, u16)> {
        Some((80, 24))
    }
    fn read_input(&mut self, _timeout_ms: u64) -> Result<Option<Vec<u8>>, TerminalError> {
        Ok(None)
    }
    fn refresh_dimensions(&mut self) {}
}

fn terminal_on_console(log: &ConsoleLog) -> ProcessTerminal {
    ProcessTerminal::new(ProcessTerminalOptions {
        io: Some(Box::new(ConsoleIo(Arc::clone(log)))),
        clock: Some(Arc::new(ManualClock::default())),
        native_platform: Some(Arc::new(LoggingConsole(Arc::clone(log)))),
        ..ProcessTerminalOptions::default()
    })
}

fn start(terminal: &mut ProcessTerminal) {
    terminal.start(Box::new(|_| {}), Box::new(|| {}));
}

/// Without VT output the console prints `?1049h` and `?1049l` instead of obeying them. The renderer sends them
/// before `start` and after `stop`, on exit and at every editor or suspend hand-off.
#[test]
fn the_console_output_is_on_from_before_the_alternate_screen_opens_until_it_is_closed() {
    with_env(&[], || {
        let log = ConsoleLog::default();
        let mut terminal = terminal_on_console(&log);
        for _ in 0..2 {
            terminal.write("\x1b[?1049h\x1b[2J");
            start(&mut terminal);
            terminal.stop().expect("stop");
            terminal.write("\x1b[?1049ldocument");
            assert_eq!(
                take_console_log(&log),
                [
                    "output on",
                    "screen opened",
                    "screen closed",
                    "output restored"
                ]
            );
        }
    });
}

#[test]
fn a_regular_screen_restores_the_console_output_at_stop() {
    with_env(&[], || {
        let log = ConsoleLog::default();
        let mut terminal = terminal_on_console(&log);
        start(&mut terminal);
        terminal.stop().expect("stop");
        assert_eq!(take_console_log(&log), ["output on", "output restored"]);
    });
}

#[test]
fn a_switch_of_the_running_screen_keeps_the_console_output_on() {
    with_env(&[], || {
        let log = ConsoleLog::default();
        let mut terminal = terminal_on_console(&log);
        start(&mut terminal);
        terminal.write("\x1b[?1049h");
        terminal.write("\x1b[?1049l");
        assert_eq!(
            take_console_log(&log),
            ["output on", "screen opened", "screen closed"]
        );
        terminal.stop().expect("stop");
        assert_eq!(take_console_log(&log), ["output restored"]);
    });
}

/// The process ends between `stop` and the renderer's screen switch.
#[test]
fn an_exit_after_stop_closes_the_screen_before_the_console_output_is_restored() {
    with_env(&[], || {
        let log = ConsoleLog::default();
        let mut terminal = terminal_on_console(&log);
        terminal.write("\x1b[?1049h");
        start(&mut terminal);
        terminal.stop().expect("stop");
        assert_eq!(take_console_log(&log), ["output on", "screen opened"]);
        terminal.restore_on_exit("", "\x1b[?1049l\x1b[?25h");
        assert_eq!(take_console_log(&log), ["screen closed", "output restored"]);
    });
}

struct DrainRecordingIo {
    writes: Writes,
    clock: Arc<ManualClock>,
    chunks: std::collections::VecDeque<Option<Vec<u8>>>,
    timeouts: Rc<RefCell<Vec<u64>>>,
}

impl DrainRecordingIo {
    fn new(
        writes: &Writes,
        clock: &Arc<ManualClock>,
        chunks: Vec<Option<Vec<u8>>>,
        timeouts: &Rc<RefCell<Vec<u64>>>,
    ) -> Self {
        Self {
            writes: Rc::clone(writes),
            clock: Arc::clone(clock),
            chunks: chunks.into(),
            timeouts: Rc::clone(timeouts),
        }
    }
}

impl TerminalIo for DrainRecordingIo {
    fn write(&mut self, data: &str) {
        self.writes.borrow_mut().push(data.to_string());
    }
    fn is_raw(&self) -> bool {
        false
    }
    fn set_raw_mode(&mut self, _raw: bool) -> Result<(), TerminalError> {
        Ok(())
    }
    fn size(&self) -> Option<(u16, u16)> {
        Some((80, 24))
    }
    fn read_input(&mut self, timeout_ms: u64) -> Result<Option<Vec<u8>>, TerminalError> {
        self.timeouts.borrow_mut().push(timeout_ms);
        if let Some(chunk) = self.chunks.pop_front() {
            if chunk.is_none() {
                self.clock.advance(timeout_ms);
            }
            return Ok(chunk);
        }
        self.clock.advance(timeout_ms);
        Ok(None)
    }
    fn refresh_dimensions(&mut self) {}
}

#[test]
fn drain_input_skips_idle_wait_when_no_enhanced_keyboard_protocol_active() {
    with_env(&[], || {
        set_kitty_protocol_active(false);
        let writes: Writes = Rc::new(RefCell::new(Vec::new()));
        let clock = Arc::new(ManualClock::default());
        let timeouts = Rc::new(RefCell::new(Vec::new()));
        let mut terminal = ProcessTerminal::new(ProcessTerminalOptions {
            io: Some(Box::new(DrainRecordingIo::new(
                &writes,
                &clock,
                Vec::new(),
                &timeouts,
            ))),
            clock: Some(Arc::clone(&clock) as Arc<dyn Clock>),
            ..ProcessTerminalOptions::default()
        });
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        assert!(!terminal.kitty_protocol_active());
        assert!(!terminal.modify_other_keys_active());

        terminal.drain_input(1000, 50);

        assert_eq!(*timeouts.borrow(), vec![0]);
        assert_eq!(clock.now_ms(), 0);
        assert!(contains(&writes, "\x1b[<u"));
        terminal.stop().expect("stop");
    });
}

#[test]
fn drain_input_drains_all_pending_input_without_leaking_when_no_enhanced_protocol() {
    with_env(&[], || {
        set_kitty_protocol_active(false);
        let writes: Writes = Rc::new(RefCell::new(Vec::new()));
        let clock = Arc::new(ManualClock::default());
        let timeouts = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let seen_clone = Rc::clone(&seen);
        let pending = vec![
            Some(b"echo leaked_one\n".to_vec()),
            Some(vec![b'x'; 4096]),
            Some(b"echo leaked_two\n".to_vec()),
            None,
        ];
        let mut terminal = ProcessTerminal::new(ProcessTerminalOptions {
            io: Some(Box::new(DrainRecordingIo::new(
                &writes, &clock, pending, &timeouts,
            ))),
            clock: Some(Arc::clone(&clock) as Arc<dyn Clock>),
            ..ProcessTerminalOptions::default()
        });
        terminal.start(
            Box::new(move |chunk| seen_clone.borrow_mut().push(chunk.to_string())),
            Box::new(|| {}),
        );

        terminal.drain_input(1000, 50);

        assert_eq!(*timeouts.borrow(), vec![0, 0, 0, 0]);
        assert_eq!(clock.now_ms(), 0);
        assert!(
            seen.borrow().is_empty(),
            "drained input must not reach the input handler"
        );
        terminal.stop().expect("stop");
    });
}

#[test]
fn drain_input_keeps_idle_wait_when_kitty_protocol_active() {
    with_env(&[], || {
        set_kitty_protocol_active(false);
        let writes: Writes = Rc::new(RefCell::new(Vec::new()));
        let clock = Arc::new(ManualClock::default());
        let timeouts = Rc::new(RefCell::new(Vec::new()));
        let mut terminal = ProcessTerminal::new(ProcessTerminalOptions {
            io: Some(Box::new(DrainRecordingIo::new(
                &writes,
                &clock,
                vec![Some(b"\x1b[100;5:3u".to_vec()), None],
                &timeouts,
            ))),
            clock: Some(Arc::clone(&clock) as Arc<dyn Clock>),
            ..ProcessTerminalOptions::default()
        });
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        terminal.feed("\x1b[?7u");
        assert!(terminal.kitty_protocol_active());

        terminal.drain_input(1000, 50);

        assert_eq!(*timeouts.borrow(), vec![50, 50]);
        assert_eq!(clock.now_ms(), 50);
        assert!(!terminal.kitty_protocol_active());
        terminal.stop().expect("stop");
        set_kitty_protocol_active(false);
    });
}

#[test]
fn drain_input_keeps_idle_wait_when_modify_other_keys_active() {
    with_env(&[("TMUX", Some("/tmp/tmux-1000/default,1,0"))], || {
        set_kitty_protocol_active(false);
        let writes: Writes = Rc::new(RefCell::new(Vec::new()));
        let clock = Arc::new(ManualClock::default());
        let timeouts = Rc::new(RefCell::new(Vec::new()));
        let mut terminal = ProcessTerminal::new(ProcessTerminalOptions {
            io: Some(Box::new(DrainRecordingIo::new(
                &writes,
                &clock,
                Vec::new(),
                &timeouts,
            ))),
            clock: Some(Arc::clone(&clock) as Arc<dyn Clock>),
            ..ProcessTerminalOptions::default()
        });
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        assert!(terminal.modify_other_keys_active());

        terminal.drain_input(1000, 50);

        assert_eq!(*timeouts.borrow(), vec![50]);
        assert_eq!(clock.now_ms(), 50);
        assert!(!terminal.modify_other_keys_active());
        terminal.stop().expect("stop");
    });
}

/// The handle of an ended thread stands in for a console whose input nobody reads.
#[cfg(windows)]
#[test]
fn a_console_watch_reports_unread_input_once_per_arm() {
    let console = std::thread::spawn(|| {});
    let (reported, reports) = std::sync::mpsc::channel();
    let watch = ConsoleInputWatch::start(console.into(), move || {
        let _ = reported.send(());
    })
    .expect("watch");
    for _ in 0..2 {
        watch.arm().expect("arm");
        reports
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("report");
    }
    assert!(watch.has_input());
    // Ends the thread, so nothing can be reported any more.
    drop(watch);
    assert_eq!(reports.iter().count(), 0);
}

#[cfg(windows)]
#[test]
fn a_console_watch_ends_while_it_waits_for_input() {
    let (key, pressed) = std::sync::mpsc::channel::<()>();
    let console = std::thread::spawn(move || {
        // Ends when `key` is dropped.
        let _ = pressed.recv();
    });
    let watch = ConsoleInputWatch::start(console.into(), || {}).expect("watch");
    assert!(!watch.has_input());
    watch.arm().expect("arm");
    let (ended, end) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(watch);
        let _ = ended.send(());
    });
    end.recv_timeout(std::time::Duration::from_secs(10))
        .expect("the watch ended without input");
    drop(key);
}
