//! senpi#9405/#9545: frames coalesce while the terminal refuses output, a deferred frame still
//! goes out before stop, and `Terminal::wait_for_last_write` delegates to the terminal io.

use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::process_env::with_overrides;
use maho_tui::terminal::{
    InputHandler, ProcessTerminal, ProcessTerminalOptions, ResizeHandler, Terminal, TerminalError,
    TerminalIo,
};
use maho_tui::tui::{Component, TuiBase};

#[derive(Default)]
struct BackpressureTerminal {
    out: String,
    backpressured: bool,
    wait_result: bool,
}

impl Terminal for BackpressureTerminal {
    fn start(&mut self, _on_input: InputHandler, _on_resize: ResizeHandler) {}
    fn stop(&mut self) -> Result<(), TerminalError> {
        Ok(())
    }
    fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
    fn write(&mut self, data: &str) {
        self.out.push_str(data);
    }
    fn columns(&self) -> u16 {
        80
    }
    fn rows(&self) -> u16 {
        24
    }
    fn kitty_protocol_active(&self) -> bool {
        false
    }
    fn move_by(&mut self, _lines: i64) {}
    fn hide_cursor(&mut self) {}
    fn show_cursor(&mut self) {}
    fn clear_line(&mut self) {}
    fn clear_from_cursor(&mut self) {}
    fn clear_screen(&mut self) {}
    fn set_title(&mut self, _title: &str) {}
    fn set_progress(&mut self, _active: bool) {}
    fn is_write_backpressured(&self) -> bool {
        self.backpressured
    }
    fn wait_for_last_write(&mut self, _timeout_ms: u64) -> bool {
        self.wait_result
    }
}

struct Lines(Rc<RefCell<String>>);

impl Component for Lines {
    fn render(&mut self, _width: usize) -> Vec<String> {
        vec![self.0.borrow().clone()]
    }
}

fn render_initial(base: &mut TuiBase, terminal: &mut BackpressureTerminal) {
    base.add_child(Rc::new(RefCell::new(Lines(Rc::new(RefCell::new(
        "first".to_string(),
    ))))));
    base.prepare_start();
    base.after_terminal_start(terminal);
    base.invalidate();
    base.request_render(true, 0);
    assert!(base.take_due_render_for_terminal(0, terminal));
    base.do_render(terminal);
    assert!(terminal.out.contains("first"));
    terminal.out.clear();
}

#[test]
fn due_frames_coalesce_while_write_backpressured() {
    with_overrides(&[("TMUX", None)], || {
        let mut base = TuiBase::new();
        let content = Rc::new(RefCell::new("first".to_string()));
        base.add_child(Rc::new(RefCell::new(Lines(content.clone()))));
        let mut terminal = BackpressureTerminal {
            wait_result: true,
            ..Default::default()
        };
        base.prepare_start();
        base.after_terminal_start(&mut terminal);
        base.invalidate();
        base.request_render(true, 0);
        assert!(base.take_due_render_for_terminal(0, &terminal));
        base.do_render(&mut terminal);
        assert!(terminal.out.contains("first"));
        terminal.out.clear();

        terminal.backpressured = true;
        for index in 1..=5 {
            *content.borrow_mut() = format!("edit-{index}");
            base.invalidate();
            base.request_render(true, index);
            assert!(!base.take_due_render_for_terminal(index, &terminal));
        }
        assert!(terminal.out.is_empty());
        assert!(base.render_requested());

        terminal.backpressured = false;
        assert!(base.take_due_render_for_terminal(10, &terminal));
        base.do_render(&mut terminal);
        assert!(terminal.out.contains("edit-5"));
        assert!(!terminal.out.contains("edit-1"));
        assert!(!base.render_requested());
    });
}

#[test]
fn deferred_frame_is_taken_before_stop() {
    let mut base = TuiBase::new();
    let content = Rc::new(RefCell::new("first".to_string()));
    base.add_child(Rc::new(RefCell::new(Lines(content.clone()))));
    let mut terminal = BackpressureTerminal::default();
    render_initial(&mut base, &mut terminal);

    terminal.backpressured = true;
    *content.borrow_mut() = "deferred".to_string();
    base.invalidate();
    base.request_render(true, 20);
    assert!(!base.take_due_render_for_terminal(20, &terminal));
    assert!(base.render_requested());
    assert!(base.take_deferred_render_for_stop(30));
    base.do_render(&mut terminal);
    assert!(terminal.out.contains("deferred"));
    assert!(!base.render_requested());
    assert!(!base.take_deferred_render_for_stop(31));
}

/// The writer thread empties its queue on its own, so the terminal can be clear again by the time
/// the stop asks. The frame that waited for it is still owed (senpi `cancelWriteDrainWait`).
#[test]
fn deferred_frame_is_still_owed_when_the_terminal_drained_before_the_stop() {
    let mut base = TuiBase::new();
    let mut terminal = BackpressureTerminal::default();
    render_initial(&mut base, &mut terminal);

    terminal.backpressured = true;
    base.request_render(true, 20);
    assert!(!base.take_due_render_for_terminal(20, &terminal));
    terminal.backpressured = false;

    assert!(base.take_deferred_render_for_stop(21));
}

/// senpi drops a frame that is only throttled when it stops; just the one backpressure held back
/// goes out.
#[test]
fn a_throttled_frame_is_not_painted_at_the_stop() {
    let mut base = TuiBase::new();
    let mut terminal = BackpressureTerminal::default();
    render_initial(&mut base, &mut terminal);

    base.request_render(false, 1);
    assert!(!base.take_due_render_for_terminal(1, &terminal));
    assert!(base.render_requested());
    assert!(!base.take_deferred_render_for_stop(1));

    // A frame that waited once and was painted after the drain leaves nothing owed either.
    terminal.backpressured = true;
    assert!(!base.take_due_render_for_terminal(20, &terminal));
    terminal.backpressured = false;
    assert!(base.take_due_render_for_terminal(20, &terminal));
    base.request_render(false, 21);
    assert!(base.render_requested());
    assert!(!base.take_deferred_render_for_stop(21));
}

#[test]
fn terminal_wait_for_last_write_delegates_to_io_with_timeout() {
    struct WaitIo {
        backpressured: bool,
        wait_result: bool,
        waited: Rc<RefCell<Vec<u64>>>,
    }
    impl TerminalIo for WaitIo {
        fn write(&mut self, _data: &str) {}
        fn is_raw(&self) -> bool {
            true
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
        fn is_write_backpressured(&self) -> bool {
            self.backpressured
        }
        fn wait_for_write_drain(&mut self, timeout_ms: u64) -> bool {
            self.waited.borrow_mut().push(timeout_ms);
            self.wait_result
        }
        fn wait_for_last_write(&mut self, timeout_ms: u64) -> bool {
            self.waited.borrow_mut().push(timeout_ms);
            self.wait_result
        }
    }

    let waited = Rc::new(RefCell::new(Vec::new()));
    let mut terminal = ProcessTerminal::new(ProcessTerminalOptions {
        io: Some(Box::new(WaitIo {
            backpressured: true,
            wait_result: false,
            waited: waited.clone(),
        })),
        ..Default::default()
    });
    assert!(terminal.is_write_backpressured());
    assert!(!terminal.wait_for_write_drain(25));
    assert!(!terminal.wait_for_last_write(1_000));
    assert_eq!(*waited.borrow(), vec![25, 1_000]);
}
