//! Port of senpi `main-screen-kitty-cache` checks (senpi#9404): a main-screen scrollback
//! replay reuses already uploaded Kitty images and retransmits an image the terminal reports as
//! missing (ENOENT).

use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::terminal::{InputHandler, ResizeHandler, Terminal, TerminalError};
use maho_tui::terminal_capabilities::ImageProtocol;
use maho_tui::terminal_image::{
    KittyEncodeOptions, KittyImageMetadata, TerminalCapabilities, encode_kitty,
    register_kitty_image_metadata, with_capabilities,
};
use maho_tui::tui::Component;

struct RecordingTerminal {
    columns: u16,
    rows: u16,
    out: String,
}

impl RecordingTerminal {
    fn new(columns: u16, rows: u16) -> Self {
        Self {
            columns,
            rows,
            out: String::new(),
        }
    }
}

impl Terminal for RecordingTerminal {
    fn start(&mut self, _on_input: InputHandler, _on_resize: ResizeHandler) {}
    fn stop(&mut self) -> Result<(), TerminalError> {
        Ok(())
    }
    fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
    fn write(&mut self, data: &str) {
        self.out.push_str(data);
    }
    fn columns(&self) -> u16 {
        self.columns
    }
    fn rows(&self) -> u16 {
        self.rows
    }
    fn kitty_protocol_active(&self) -> bool {
        true
    }
    fn move_by(&mut self, _lines: i64) {}
    fn hide_cursor(&mut self) {}
    fn show_cursor(&mut self) {}
    fn clear_line(&mut self) {}
    fn clear_from_cursor(&mut self) {}
    fn clear_screen(&mut self) {
        self.write("\x1b[2J\x1b[H");
    }
    fn set_title(&mut self, _title: &str) {}
    fn set_progress(&mut self, _active: bool) {}
}

struct Lines(Rc<RefCell<Vec<String>>>);

impl Component for Lines {
    fn render(&mut self, _width: usize) -> Vec<String> {
        self.0.borrow().clone()
    }
}

fn kitty_line(image_id: u32, columns: u32, rows: u32, data: &str) -> String {
    register_kitty_image_metadata(KittyImageMetadata {
        image_id,
        columns,
        rows,
        width_px: 100,
        height_px: 100,
    });
    encode_kitty(
        data,
        &KittyEncodeOptions {
            columns: Some(columns),
            rows: Some(rows),
            image_id: Some(image_id),
            move_cursor: false,
            virtual_placement: false,
        },
    )
}

fn initial_lines(image: String) -> Vec<String> {
    let mut lines = vec!["top".to_string(), image];
    for index in 2..10 {
        lines.push(format!("line {index}"));
    }
    lines
}

/// Changes a row above the viewport and inserts one there, which replays the scrollback. Appending
/// at the bottom instead takes the scroll-region path (senpi `planViewportInsertScroll`) and leaves
/// the rows above the viewport alone.
fn grow_above_viewport(lines: &RefCell<Vec<String>>) {
    let mut current = lines.borrow_mut();
    current[0] = "top2".to_string();
    current.insert(2, "inserted".to_string());
}

#[test]
fn scrollback_replay_reuses_uploaded_kitty_images_and_recovers_after_enoent() {
    with_capabilities(
        TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            ..Default::default()
        },
        || {
            let image = kitty_line(500, 2, 1, "AAAA");
            let lines = Rc::new(RefCell::new(initial_lines(image)));
            let mut base = maho_tui::tui::TuiBase::new();
            base.set_mux_detector(Box::new(|| false));
            base.add_child(Rc::new(RefCell::new(Lines(Rc::clone(&lines)))));
            base.prepare_start();

            let mut terminal = RecordingTerminal::new(40, 6);
            base.do_render(&mut terminal);
            assert!(
                terminal.out.contains("\x1b_Ga=T"),
                "the first render uploads the image: {:?}",
                terminal.out
            );

            let before = terminal.out.len();
            grow_above_viewport(&lines);
            base.do_render(&mut terminal);
            let replay = &terminal.out[before..];
            assert!(
                replay.contains("\x1b_Ga=d,d=i,i=500,q=2\x1b\\"),
                "the replay deletes only the placement: {replay:?}"
            );
            assert!(
                replay.contains("\x1b_Ga=p,q=1,"),
                "the replay re-places the uploaded image: {replay:?}"
            );
            assert!(
                !replay.contains("\x1b_Ga=T"),
                "the replay does not retransmit an uploaded image: {replay:?}"
            );

            // The terminal lost the upload: the error reply is consumed and triggers a recovery replay.
            assert!(
                base.consume_terminal_protocol_input("\x1b_Gi=500;ENOENT\x1b\\")
                    .is_none(),
                "the kitty error reply is consumed, not delivered as input"
            );
            let before_recovery = terminal.out.len();
            base.do_render(&mut terminal);
            let recovery = &terminal.out[before_recovery..];
            assert!(
                recovery.contains("\x1b_Ga=d,d=I,i=500,q=2\x1b\\"),
                "the recovery deletes the lost image: {recovery:?}"
            );
            assert!(
                recovery.contains("\x1b_Ga=T"),
                "the recovery retransmits the image: {recovery:?}"
            );
        },
    );
}

#[test]
fn scrollback_replay_retransmits_without_reuse_in_tmux_passthrough() {
    with_capabilities(
        TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            tmux_passthrough: true,
            ..Default::default()
        },
        || {
            let image = kitty_line(600, 2, 1, "AAAA");
            let lines = Rc::new(RefCell::new(initial_lines(image)));
            let mut base = maho_tui::tui::TuiBase::new();
            base.set_mux_detector(Box::new(|| false));
            base.add_child(Rc::new(RefCell::new(Lines(Rc::clone(&lines)))));
            base.prepare_start();

            let mut terminal = RecordingTerminal::new(40, 6);
            base.do_render(&mut terminal);
            let before = terminal.out.len();
            grow_above_viewport(&lines);
            base.do_render(&mut terminal);
            let replay = &terminal.out[before..];
            assert!(
                replay.contains("\x1bPtmux;\x1b\x1b_Ga=d,d=I,i=600,q=2\x1b\x1b\\"),
                "tmux passthrough deletes the whole image: {replay:?}"
            );
            assert!(
                replay.contains("\x1b_Ga=T"),
                "tmux passthrough retransmits instead of reusing a placement: {replay:?}"
            );
            assert!(
                !replay.contains("\x1b_Ga=p,q=1,"),
                "tmux passthrough has no placement-only replay: {replay:?}"
            );
        },
    );
}
