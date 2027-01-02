//! senpi `packages/tui/src/clipboard.ts` (`writeClipboardOsc52`): OSC 52 delivery that reaches the
//! controlling terminal even when stdout is redirected, with tmux DCS passthrough.

#[cfg(unix)]
use std::io::Write;

use crate::terminal_image::{encode_base64, wrap_tmux_passthrough};

/// One controlling-tty handle: write the frame, then close it (senpi's `ClipboardTty`).
pub trait ClipboardTty {
    fn write(&mut self, data: &str) -> std::io::Result<()>;
    fn close(&mut self);
}

/// Fallback stdout writer for one delivery (senpi's `write` option).
pub type ClipboardWriteFn<'a> = dyn FnMut(&str) + 'a;

/// Factory for one controlling-tty handle (senpi's `openTty` option).
pub type ClipboardOpenTtyFn<'a> = dyn FnMut() -> std::io::Result<Box<dyn ClipboardTty>> + 'a;

/// Delivery options mirroring senpi's `ClipboardOsc52Options`. The closures may borrow for the
/// duration of one `write_clipboard_osc52` call; they are never stored beyond it.
#[derive(Default)]
pub struct ClipboardOsc52Options<'a> {
    /// Fallback writer for stdout (senpi's `write`); defaults to `process_stdio::stdout_write`.
    pub write: Option<Box<ClipboardWriteFn<'a>>>,
    /// Factory for the controlling-tty handle; defaults to opening `/dev/tty` on non-Windows.
    pub open_tty: Option<Box<ClipboardOpenTtyFn<'a>>>,
    /// Node platform name (`win32` skips the tty entirely); defaults to `native_platform::node_platform`.
    pub platform: Option<String>,
    /// Environment consulted for `TMUX`; defaults to `process_env::var("TMUX")`.
    pub tmux: Option<bool>,
}

#[cfg(unix)]
struct DevTty {
    file: Option<std::fs::File>,
}

#[cfg(unix)]
impl ClipboardTty for DevTty {
    fn write(&mut self, data: &str) -> std::io::Result<()> {
        match &mut self.file {
            Some(file) => file.write_all(data.as_bytes()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "controlling tty already closed",
            )),
        }
    }

    fn close(&mut self) {
        self.file = None;
    }
}

/// Open `/dev/tty` for one OSC 52 delivery (senpi's default `openClipboardTty`).
#[cfg(unix)]
pub fn open_controlling_tty() -> std::io::Result<Box<dyn ClipboardTty>> {
    open_dev_tty()
}

#[cfg(not(unix))]
pub fn open_controlling_tty() -> std::io::Result<Box<dyn ClipboardTty>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no controlling tty",
    ))
}
#[cfg(unix)]
fn open_dev_tty() -> std::io::Result<Box<dyn ClipboardTty>> {
    // std opens with O_CLOEXEC on Unix, so no custom flags are needed.
    let file = std::fs::OpenOptions::new().write(true).open("/dev/tty")?;
    Ok(Box::new(DevTty { file: Some(file) }))
}

/// Deliver one OSC 52 frame: tmux-wrapped when `TMUX` is set, written to `/dev/tty` on non-Windows
/// (opened and closed per call, finally-close), otherwise through the caller's stdout route.
pub fn write_clipboard_osc52(text: &str, options: ClipboardOsc52Options<'_>) {
    let sequence = format!("\x1b]52;c;{}\x07", encode_base64(text.as_bytes()));
    deliver_osc52(&sequence, options);
}

/// [`write_clipboard_osc52`] for a sequence that is already built.
pub fn deliver_osc52(sequence: &str, mut options: ClipboardOsc52Options<'_>) {
    let in_tmux = options
        .tmux
        .unwrap_or_else(|| crate::process_env::var("TMUX").is_some_and(|v| !v.is_empty()));
    let output = if in_tmux {
        wrap_tmux_passthrough(sequence)
    } else {
        sequence.to_owned()
    };
    let platform = options
        .platform
        .take()
        .unwrap_or_else(|| crate::native_platform::node_platform().to_string());
    if platform != "win32" {
        let opened = match options.open_tty.as_mut() {
            Some(open_tty) => open_tty(),
            None => open_controlling_tty(),
        };
        if let Ok(mut tty) = opened {
            let written = tty.write(&output);
            tty.close();
            if written.is_ok() {
                return;
            }
        }
    }
    match options.write.as_mut() {
        Some(write) => write(&output),
        None => crate::process_stdio::stdout_write(&output),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct RecordingTty {
        writes: Rc<RefCell<Vec<String>>>,
        closed: Rc<RefCell<u32>>,
        fail_write: bool,
    }

    impl ClipboardTty for RecordingTty {
        fn write(&mut self, data: &str) -> std::io::Result<()> {
            if self.fail_write {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "tty disconnected",
                ));
            }
            self.writes.borrow_mut().push(data.to_string());
            Ok(())
        }

        fn close(&mut self) {
            *self.closed.borrow_mut() += 1;
        }
    }

    fn recording_tty(
        writes: Rc<RefCell<Vec<String>>>,
        closed: Rc<RefCell<u32>>,
        fail_write: bool,
    ) -> Box<ClipboardOpenTtyFn<'static>> {
        Box::new(move || {
            Ok(Box::new(RecordingTty {
                writes: Rc::clone(&writes),
                closed: Rc::clone(&closed),
                fail_write,
            }) as Box<dyn ClipboardTty>)
        })
    }

    #[test]
    fn writes_plain_or_tmux_frame_to_tty_and_closes_once() {
        for tmux in [false, true] {
            let writes = Rc::new(RefCell::new(Vec::new()));
            let closed = Rc::new(RefCell::new(0));
            let stdout = Rc::new(RefCell::new(Vec::new()));
            let sink = Rc::clone(&stdout);
            let mut options = ClipboardOsc52Options {
                platform: Some("linux".to_string()),
                tmux: Some(tmux),
                write: Some(Box::new(move |data: &str| {
                    sink.borrow_mut().push(data.to_string())
                })),
                open_tty: Some(recording_tty(Rc::clone(&writes), Rc::clone(&closed), false)),
            };
            write_clipboard_osc52("hello", std::mem::take(&mut options));
            let expected = if tmux {
                "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\"
            } else {
                "\x1b]52;c;aGVsbG8=\x07"
            };
            assert_eq!(*writes.borrow(), [expected]);
            assert!(stdout.borrow().is_empty());
            assert_eq!(*closed.borrow(), 1);
        }
    }

    #[test]
    fn falls_back_to_stdout_when_tty_unavailable() {
        for tmux in [false, true] {
            let stdout = Rc::new(RefCell::new(Vec::new()));
            let sink = Rc::clone(&stdout);
            write_clipboard_osc52(
                "hello",
                ClipboardOsc52Options {
                    platform: Some("linux".to_string()),
                    tmux: Some(tmux),
                    write: Some(Box::new(move |data: &str| {
                        sink.borrow_mut().push(data.to_string())
                    })),
                    open_tty: Some(Box::new(|| {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "no controlling tty",
                        ))
                    })),
                },
            );
            let expected = if tmux {
                "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\"
            } else {
                "\x1b]52;c;aGVsbG8=\x07"
            };
            assert_eq!(*stdout.borrow(), [expected]);
        }
    }

    #[test]
    fn closes_tty_after_failed_write_before_falling_back() {
        let writes = Rc::new(RefCell::new(Vec::new()));
        let closed = Rc::new(RefCell::new(0));
        let stdout = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&stdout);
        write_clipboard_osc52(
            "hello",
            ClipboardOsc52Options {
                platform: Some("linux".to_string()),
                tmux: Some(false),
                write: Some(Box::new(move |data: &str| {
                    sink.borrow_mut().push(data.to_string())
                })),
                open_tty: Some(recording_tty(writes, Rc::clone(&closed), true)),
            },
        );
        assert_eq!(*closed.borrow(), 1);
        assert_eq!(*stdout.borrow(), ["\x1b]52;c;aGVsbG8=\x07"]);
    }

    #[test]
    fn uses_stdout_on_windows_without_opening_tty() {
        let stdout = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&stdout);
        write_clipboard_osc52(
            "hello",
            ClipboardOsc52Options {
                platform: Some("win32".to_string()),
                tmux: Some(false),
                write: Some(Box::new(move |data: &str| {
                    sink.borrow_mut().push(data.to_string())
                })),
                open_tty: Some(Box::new(|| panic!("Windows must not open /dev/tty"))),
            },
        );
        assert_eq!(*stdout.borrow(), ["\x1b]52;c;aGVsbG8=\x07"]);
    }
}
