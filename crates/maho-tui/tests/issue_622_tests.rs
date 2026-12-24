//! Regression tests for issue #622 (senpi v2026.12.24-2 follow-ups).

use std::collections::BTreeMap;
use std::rc::Rc;

use maho_tui::components::image::{Image, ImageOptions, ImageTheme};
use maho_tui::overlay_images::prepare_overlay_images;
use maho_tui::process_env::with_overrides;
use maho_tui::terminal::{
    ExternalWriteListener, InputHandler, ResizeHandler, Terminal, TerminalError,
};
use maho_tui::terminal_capabilities::ImageProtocol;
use maho_tui::terminal_image::{
    Iterm2Dimension, Iterm2EncodeOptions, KittyEncodeOptions, TerminalCapabilities, encode_iterm2,
    encode_kitty, with_capabilities,
};
use maho_tui::terminal_text::ImageDimensions;
use maho_tui::tmux_reflow::TmuxReflow;
use maho_tui::tui::{CURSOR_MARKER, Component, OverlayBounds, TuiBase, composite_tui_line};
use maho_tui::tui_alt_screen::TuiAltScreen;
use maho_tui::tui_main_screen::{MouseTrackingSupport, TuiMainScreen};

#[derive(Default)]
struct MockTerminal {
    out: String,
    columns: u16,
    rows: u16,
    restored: Vec<(String, String)>,
    reflow: Option<TmuxReflow>,
    observers: Vec<ExternalWriteListener>,
}

impl MockTerminal {
    fn new(columns: u16, rows: u16) -> Self {
        Self {
            out: String::new(),
            columns,
            rows,
            restored: Vec::new(),
            reflow: None,
            observers: Vec::new(),
        }
    }

    fn emit_external_write(&self) {
        for listener in &self.observers {
            listener();
        }
    }
}

impl Terminal for MockTerminal {
    fn start(&mut self, _on_input: InputHandler, _on_resize: ResizeHandler) {}
    fn stop(&mut self) -> Result<(), TerminalError> {
        Ok(())
    }
    fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
    fn restore_on_exit(&mut self, before: &str, after: &str) {
        self.restored.push((before.to_string(), after.to_string()));
    }
    fn query_tmux_reflow(&mut self) -> Option<TmuxReflow> {
        self.reflow.take()
    }
    fn observe_external_writes(
        &mut self,
        listener: ExternalWriteListener,
    ) -> Option<Box<dyn FnOnce()>> {
        self.observers.push(listener);
        Some(Box::new(|| {}))
    }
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
    fn hide_cursor(&mut self) {
        self.write("\x1b[?25l");
    }
    fn show_cursor(&mut self) {
        self.write("\x1b[?25h");
    }
    fn clear_line(&mut self) {}
    fn clear_from_cursor(&mut self) {}
    fn clear_screen(&mut self) {}
    fn set_title(&mut self, _title: &str) {}
    fn set_progress(&mut self, _active: bool) {}
}

struct LinesComponent {
    lines: Rc<std::cell::RefCell<Vec<String>>>,
    captured: Option<Rc<std::cell::RefCell<Vec<String>>>>,
    captures_viewport: bool,
}

impl Component for LinesComponent {
    fn render(&mut self, _width: usize) -> Vec<String> {
        self.lines.borrow().clone()
    }
    fn captures_viewport_input(&self) -> bool {
        self.captures_viewport
    }
    fn handle_input(&mut self, data: &str) {
        if let Some(captured) = &self.captured {
            captured.borrow_mut().push(data.to_string());
        }
    }
    fn has_input_handler(&self) -> bool {
        self.captured.is_some()
    }
}

struct PanickingComponent;

impl Component for PanickingComponent {
    fn render(&mut self, _width: usize) -> Vec<String> {
        panic!("transcript render failed");
    }
}

fn plain_component(
    lines: Rc<std::cell::RefCell<Vec<String>>>,
) -> Rc<std::cell::RefCell<dyn Component>> {
    Rc::new(std::cell::RefCell::new(LinesComponent {
        lines,
        captured: None,
        captures_viewport: false,
    }))
}

fn kitty_caps() -> TerminalCapabilities {
    TerminalCapabilities {
        images: Some(ImageProtocol::Kitty),
        true_color: true,
        hyperlinks: false,
        tmux_passthrough: false,
        kitty_unicode_placeholders: false,
        image_probe: None,
    }
}

fn iterm_caps() -> TerminalCapabilities {
    TerminalCapabilities {
        images: Some(ImageProtocol::Iterm2),
        true_color: true,
        hyperlinks: false,
        tmux_passthrough: false,
        kitty_unicode_placeholders: false,
        image_probe: None,
    }
}

// --- #9173: hardware cursor column stays inside the viewport ---

#[test]
fn hardware_cursor_column_is_clamped_on_the_main_screen() {
    let lines = Rc::new(std::cell::RefCell::new(vec![format!("x{CURSOR_MARKER}")]));
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| false));
    base.set_show_hardware_cursor(true);
    base.add_child(plain_component(lines));
    let mut terminal = MockTerminal::new(1, 2);
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(
        terminal.out.contains("\x1b[1G"),
        "cursor must clamp to the single column: {:?}",
        terminal.out
    );
    assert!(
        !terminal.out.contains("\x1b[2G"),
        "cursor left the viewport: {:?}",
        terminal.out
    );
}

#[test]
fn hardware_cursor_column_is_clamped_on_the_alt_screen() {
    let lines = Rc::new(std::cell::RefCell::new(vec![format!("x{CURSOR_MARKER}")]));
    let mut alt = TuiAltScreen::new();
    alt.base.set_show_hardware_cursor(true);
    alt.set_layout_root(Some(plain_component(lines)));
    let mut terminal = MockTerminal::new(1, 1);
    alt.before_terminal_start(&mut terminal, false, false);
    terminal.out.clear();
    alt.do_render(&mut terminal);
    assert!(
        terminal.out.contains("\x1b[1;1H"),
        "cursor must clamp to column 1: {:?}",
        terminal.out
    );
    assert!(
        !terminal.out.contains("\x1b[1;2H"),
        "alt cursor left the viewport: {:?}",
        terminal.out
    );
}

// --- #9191: append after an external write ---

#[test]
fn render_after_external_write_appends_a_line_instead_of_overwriting() {
    let lines = Rc::new(std::cell::RefCell::new(vec!["hello".to_string()]));
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| false));
    base.add_child(plain_component(lines));
    let mut terminal = MockTerminal::new(40, 5);
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    terminal.out.clear();
    base.do_render_with_external_write(&mut terminal, true);
    assert!(
        terminal.out.contains("\r\n"),
        "append frame must push the old frame down: {:?}",
        terminal.out
    );
    assert!(terminal.out.contains("hello"));
}

#[test]
fn normal_first_render_does_not_append_an_extra_newline() {
    let lines = Rc::new(std::cell::RefCell::new(vec!["hello".to_string()]));
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| false));
    base.add_child(plain_component(lines));
    let mut terminal = MockTerminal::new(40, 5);
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    terminal.out.clear();
    base.do_render_with_external_write(&mut terminal, false);
    assert!(!terminal.out.contains("\r\n"), "{:?}", terminal.out);
}

#[test]
fn external_write_during_mouse_capture_appends_the_next_frame_below_diagnostics() {
    let lines = Rc::new(std::cell::RefCell::new(vec!["hello".to_string()]));
    let mut screen = TuiMainScreen::new();
    screen.base.set_mux_detector(Box::new(|| false));
    screen.base.add_child(plain_component(lines));
    let mut terminal = MockTerminal::new(40, 5);
    screen.base.state.borrow_mut().stopped = false;
    let support = MouseTrackingSupport {
        is_tty: true,
        is_termux: false,
        is_windows_without_wt: false,
    };
    screen.acquire_mouse_capture("test", &support, &mut terminal);
    screen.do_render(&mut terminal);
    assert!(terminal.out.contains("hello"));
    assert!(!screen.base.state.borrow().mouse_external_write_pending);
    terminal.out.clear();
    terminal.emit_external_write();
    screen.do_render(&mut terminal);
    assert!(
        terminal.out.contains("\r\n"),
        "the frame after an external write must append: {:?}",
        terminal.out
    );
    assert!(terminal.out.contains("hello"));
    assert!(!screen.base.state.borrow().mouse_external_write_pending);
}

// --- #9171: synchronous exit restore ---

#[test]
fn base_restore_on_exit_releases_tmux_focus_and_shows_the_cursor() {
    with_overrides(&[("TMUX", Some("/tmp/tmux-1/default,1,0"))], || {
        let mut base = TuiBase::new();
        let mut terminal = MockTerminal::new(80, 24);
        base.prepare_start();
        base.after_terminal_start(&mut terminal);
        base.restore_on_exit(&mut terminal);
        assert_eq!(
            terminal.restored,
            vec![(
                "\x1b[?2026l\x1b[?7h\x1b[?1004l".to_string(),
                "\x1b[?25h".to_string()
            )]
        );
    });
}

#[test]
fn alt_screen_restore_on_exit_includes_mouse_disable_and_leave_alt() {
    with_overrides(&[("TMUX", None)], || {
        let mut alt = TuiAltScreen::new();
        let mut terminal = MockTerminal::new(80, 24);
        alt.before_terminal_start(&mut terminal, true, false);
        alt.base.restore_on_exit(&mut terminal);
        assert_eq!(terminal.restored.len(), 1);
        let (before, after) = &terminal.restored[0];
        assert!(before.starts_with("\x1b[?2026l\x1b[?7h"), "{before:?}");
        assert!(before.contains("\x1b[?1000l"), "{before:?}");
        assert_eq!(after, "\x1b[?1049l\x1b[?25h");
    });
}

// --- #9153: transcript panic still leaves the alternate screen ---

#[test]
fn alt_screen_stop_restores_capabilities_and_leaves_on_transcript_panic() {
    with_capabilities(iterm_caps(), || {
        let mut alt = TuiAltScreen::new();
        let mut terminal = MockTerminal::new(40, 5);
        alt.before_terminal_start(&mut terminal, false, false);
        assert_eq!(
            maho_tui::terminal_image::get_capabilities().images,
            None,
            "alt screen disables iTerm2 while active"
        );
        alt.set_layout_root(Some(Rc::new(std::cell::RefCell::new(PanickingComponent))));
        terminal.out.clear();
        alt.after_terminal_stop(&mut terminal, false);
        assert!(
            terminal.out.contains("\x1b[?1049l\x1b[?25h"),
            "minimal exit must still be written: {:?}",
            terminal.out
        );
        assert_eq!(
            maho_tui::terminal_image::get_capabilities().images,
            Some(ImageProtocol::Iterm2)
        );
        assert!(!alt.is_alt_screen_active());
    });
}

// --- #9185: focused component viewport input capture ---

#[test]
fn focused_component_capturing_viewport_input_receives_page_keys() {
    let lines = Rc::new(std::cell::RefCell::new(
        (0..100).map(|index| format!("line {index}")).collect(),
    ));
    let captured = Rc::new(std::cell::RefCell::new(Vec::new()));
    let component: Rc<std::cell::RefCell<dyn Component>> =
        Rc::new(std::cell::RefCell::new(LinesComponent {
            lines: Rc::clone(&lines),
            captured: Some(Rc::clone(&captured)),
            captures_viewport: true,
        }));
    let mut alt = TuiAltScreen::new();
    let focus = Rc::clone(&component);
    alt.set_layout_root(Some(component));
    alt.base.set_focus(Some(focus));
    assert!(!alt.handle_viewport_input("\x1b[5~", false));
    alt.handle_terminal_input("\x1b[5~", false);
    assert_eq!(*captured.borrow(), vec!["\x1b[5~".to_string()]);
}

#[test]
fn plain_components_still_let_the_alt_screen_own_page_keys() {
    let lines = Rc::new(std::cell::RefCell::new(
        (0..100).map(|index| format!("line {index}")).collect(),
    ));
    let mut alt = TuiAltScreen::new();
    alt.set_layout_root(Some(plain_component(lines)));
    assert!(alt.handle_viewport_input("\x1b[5~", false));
}

// --- #7089: stationary kitty placements are painted after covered row text ---

#[test]
fn stationary_kitty_placement_is_emitted_after_row_text() {
    with_capabilities(kitty_caps(), || {
        let sequence = "\x1b_Ga=p,q=2,C=1,r=2,i=69681\x1b\\";
        let lines = Rc::new(std::cell::RefCell::new(vec![
            "top".to_string(),
            format!("left {sequence}\x1b[31mright\x1b[0m"),
        ]));
        let mut alt = TuiAltScreen::new();
        alt.set_layout_root(Some(plain_component(lines)));
        let mut terminal = MockTerminal::new(40, 2);
        alt.before_terminal_start(&mut terminal, false, false);
        terminal.out.clear();
        alt.do_render(&mut terminal);
        let text_at = terminal
            .out
            .find("right")
            .unwrap_or_else(|| panic!("row text missing: {:?}", terminal.out));
        let placement_at = terminal
            .out
            .find(sequence)
            .unwrap_or_else(|| panic!("placement missing: {:?}", terminal.out));
        assert!(
            placement_at > text_at,
            "placement must follow row text: {:?}",
            terminal.out
        );
        // The row is written without the placement, which is then anchored at its own column.
        assert!(
            terminal.out.contains("\x1b[2;1Hleft \x1b[31mright\x1b[0m"),
            "{:?}",
            terminal.out
        );
        assert!(
            terminal.out.contains(&format!("\x1b[2;6H{sequence}")),
            "{:?}",
            terminal.out
        );
    });
}

#[test]
fn kitty_image_redraws_when_a_covered_row_changes() {
    with_capabilities(kitty_caps(), || {
        let sequence = "\x1b_Ga=T,q=2,C=1,r=2,i=69682;AAAA\x1b\\";
        let lines = Rc::new(std::cell::RefCell::new(vec![
            "top".to_string(),
            sequence.to_string(),
            String::new(),
            "bottom".to_string(),
        ]));
        let mut alt = TuiAltScreen::new();
        alt.set_layout_root(Some(plain_component(Rc::clone(&lines))));
        let mut terminal = MockTerminal::new(40, 4);
        alt.before_terminal_start(&mut terminal, false, false);
        alt.do_render(&mut terminal);
        terminal.out.clear();
        lines.borrow_mut()[2] = "covered row".to_string();
        alt.do_render(&mut terminal);
        assert!(
            terminal.out.contains(sequence),
            "covered row change must repaint the image: {:?}",
            terminal.out
        );
        assert!(terminal.out.contains("covered row"), "{:?}", terminal.out);
    });
}

// --- #9218: overlay-image occlusion and virtual transfer prefix ---

#[test]
fn overlay_image_beside_a_panel_is_removed_and_repainted_after_text() {
    let image = encode_kitty(
        "AAAA",
        &KittyEncodeOptions {
            columns: Some(4),
            rows: Some(1),
            image_id: Some(9),
            move_cursor: false,
            virtual_placement: false,
        },
    );
    let mut lines = vec![
        "top".to_string(),
        format!("ab{image}"),
        "bottom".to_string(),
    ];
    let panels = vec![OverlayBounds {
        row: 1,
        col: 0,
        width: 2,
        height: 1,
    }];
    let mut adjacent = BTreeMap::new();
    prepare_overlay_images(&mut lines, 0, &panels, 0, &mut adjacent);
    assert_eq!(lines[1], "ab");
    assert_eq!(
        adjacent.get(&1).map(String::as_str),
        Some(format!("\x1b[3G{image}").as_str())
    );
}

#[test]
fn overlay_image_covered_by_a_panel_is_stripped_without_repaint() {
    let image = encode_kitty(
        "AAAA",
        &KittyEncodeOptions {
            columns: Some(4),
            rows: Some(1),
            image_id: Some(10),
            move_cursor: false,
            virtual_placement: false,
        },
    );
    let mut lines = vec![
        "top".to_string(),
        format!("ab{image}"),
        "bottom".to_string(),
    ];
    let panels = vec![OverlayBounds {
        row: 1,
        col: 0,
        width: 4,
        height: 1,
    }];
    let mut adjacent = BTreeMap::new();
    prepare_overlay_images(&mut lines, 0, &panels, 0, &mut adjacent);
    assert_eq!(lines[1], "ab");
    assert!(adjacent.is_empty());
}

#[test]
fn overlay_image_strips_iterm2_cursor_up_with_a_covering_panel() {
    let image = encode_iterm2(
        "AAAA",
        &Iterm2EncodeOptions {
            width: None,
            height: Some(Iterm2Dimension::Cells(1)),
            name: None,
            preserve_aspect_ratio: true,
            inline: true,
        },
    );
    let mut lines = vec![
        "a".to_string(),
        "b".to_string(),
        "c".to_string(),
        format!("\x1b[2A{image}"),
        "d".to_string(),
    ];
    let panels = vec![OverlayBounds {
        row: 1,
        col: 5,
        width: 5,
        height: 1,
    }];
    let mut adjacent = BTreeMap::new();
    prepare_overlay_images(&mut lines, 0, &panels, 0, &mut adjacent);
    assert_eq!(lines[3], "");
    assert!(adjacent.is_empty());
}

#[test]
fn overlay_keeps_virtual_kitty_upload_once_when_replacing_a_placeholder() {
    let transfer = encode_kitty(
        "AAAA",
        &KittyEncodeOptions {
            columns: Some(2),
            rows: Some(1),
            image_id: Some(12345),
            move_cursor: false,
            virtual_placement: true,
        },
    );
    let placeholder = '\u{10eeee}';
    let base = format!("{transfer}{placeholder}{placeholder}");
    let composited = composite_tui_line(&base, "X", 1, 1, 2);
    assert_ne!(composited, base);
    assert_eq!(
        composited.matches(&transfer).count(),
        1,
        "transfer must be emitted exactly once: {composited:?}"
    );
    assert!(composited.starts_with(&transfer), "{composited:?}");
    assert!(composited.contains('X'), "{composited:?}");
}

// --- #9199: width-change mux repaint uses tmux reflow and absolute home ---

#[test]
fn width_change_mux_repaint_homes_absolutely_and_skips_committed_rows() {
    let lines = Rc::new(std::cell::RefCell::new(vec![
        "first".to_string(),
        "second".to_string(),
        "third".to_string(),
        "fourth".to_string(),
        "editor".to_string(),
    ]));
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| true));
    base.add_child(plain_component(lines));
    let mut terminal = MockTerminal::new(15, 4);
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    base.do_render(&mut terminal);
    terminal.out.clear();
    terminal.columns = 40;
    terminal.reflow = Some(TmuxReflow {
        width: 40,
        height: 4,
        cursor_row: 1,
        rows: vec!["fourth".to_string(), "editor".to_string()],
    });
    base.do_render(&mut terminal);
    let output = terminal.out.clone();
    assert!(
        output.contains("\x1b[H"),
        "width repaint must home absolutely: {output:?}"
    );
    assert!(output.contains("fourth"), "{output:?}");
    assert!(output.contains("editor"), "{output:?}");
    assert!(
        !output.contains("second") && !output.contains("third"),
        "rows above the live start must not be replayed: {output:?}"
    );
}

// --- #9238: image render cache follows scoped capability changes ---

#[test]
fn image_render_cache_does_not_leak_between_terminal_capabilities() {
    let mut image = Image::new(
        "AAAA".to_string(),
        "image/png",
        ImageTheme {
            fallback_color: Rc::new(str::to_string),
        },
        ImageOptions::default(),
        Some(ImageDimensions {
            width_px: 10,
            height_px: 10,
        }),
    );
    let kitty = kitty_caps();
    let no_images = TerminalCapabilities {
        images: None,
        ..kitty
    };
    let kitty_lines = with_capabilities(kitty, || image.render(20));
    assert!(kitty_lines.iter().any(|line| line.contains("\x1b_G")));
    let fallback = with_capabilities(no_images, || image.render(20));
    assert!(fallback.iter().all(|line| !line.contains("\x1b_G")));
    let kitty_again = with_capabilities(kitty, || image.render(20));
    assert!(kitty_again.iter().any(|line| line.contains("\x1b_G")));
}

// --- #9176: encoded printable input excludes functional PUA and controls ---

#[test]
fn editor_accepts_shift_backspace_and_shift_delete_and_ignores_functional_pua() {
    let (mut editor, _host) = crate::common::create_editor(30);
    for ch in "abc".chars() {
        editor.handle_editor_input(&ch.to_string());
    }
    editor.handle_editor_input("\x1b[127;2u");
    assert_eq!(editor.get_text(), "ab");
    editor.handle_editor_input("\x1b[D");
    editor.handle_editor_input("\x1b[3;2~");
    assert_eq!(editor.get_text(), "a");
    // Unmapped Kitty functional-key PUA must not type a character.
    editor.handle_editor_input("\x1b[57344u");
    assert_eq!(editor.get_text(), "a");
}
