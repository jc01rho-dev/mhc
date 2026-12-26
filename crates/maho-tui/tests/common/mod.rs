#![allow(dead_code)]
//! Shared helpers for the todo 8 editor tests (senpi `test/test-themes.ts` + `VirtualTerminal`).

use std::cell::Cell;
use std::rc::Rc;

use maho_tui::components::editor::{Editor, EditorOptions, EditorTheme};
use maho_tui::components::select_list::SelectListTheme;

/// Host seam replacing senpi's `TUI` for editor tests: fixed terminal rows, render counter.
pub struct TestHost {
    pub rows: usize,
    renders: Cell<usize>,
}

impl TestHost {
    pub fn new(rows: usize) -> Rc<Self> {
        Rc::new(Self {
            rows,
            renders: Cell::new(0),
        })
    }

    pub fn render_count(&self) -> usize {
        self.renders.get()
    }
}

impl maho_tui::components::editor::EditorTuiHost for TestHost {
    fn request_render(&self) {
        self.renders.set(self.renders.get() + 1);
    }

    fn terminal_rows(&self) -> usize {
        self.rows
    }
}

fn identity(text: &str) -> String {
    text.to_string()
}

/// senpi `defaultSelectListTheme` with styling stripped so assertions can match plain text.
pub fn plain_select_list_theme() -> SelectListTheme {
    SelectListTheme {
        selected_prefix: Rc::new(identity),
        selected_text: Rc::new(identity),
        description: Rc::new(identity),
        scroll_info: Rc::new(identity),
        no_match: Rc::new(identity),
        render_row: None,
    }
}

pub fn plain_editor_theme() -> EditorTheme {
    EditorTheme {
        keyword_highlight: None,
        border_color: Rc::new(identity),
        mention: None,
        select_list: plain_select_list_theme(),
    }
}

pub fn create_editor(rows: usize) -> (Editor, Rc<TestHost>) {
    create_editor_with_theme(plain_editor_theme(), rows)
}

pub fn create_editor_with_theme(theme: EditorTheme, rows: usize) -> (Editor, Rc<TestHost>) {
    let host = TestHost::new(rows);
    let editor = Editor::new(host.clone(), theme, EditorOptions::default());
    (editor, host)
}

/// senpi `Array.from({ length: lines }, (_, i) => `${prefix}-${i + 1}`).join("\n")`.
pub fn large_paste(prefix: &str, lines: usize) -> String {
    (1..=lines)
        .map(|index| format!("{prefix}-{index}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// senpi `editor.handleInput(`\x1b[200~${content}\x1b[201~`)`; returns the raw marker text.
pub fn paste(editor: &mut Editor, content: &str) -> String {
    editor.handle_editor_input(&format!("\x1b[200~{content}\x1b[201~"));
    editor.get_text()
}

/// Serializes tests that swap the process-global keybindings (senpi's `setKeybindings`), so one
/// test's custom bindings or restore never lands inside another's.
pub fn global_keybindings_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records every write, shared by the scrollback-hold and regression-3669 test modules.
/// Scrollback replays are read from `TuiBase::scrollback_replays`, which is the same on every
/// platform (win32 intentionally never emits `ESC[3J`).
#[derive(Default)]
pub struct CountingTerminal {
    pub columns: u16,
    pub rows: u16,
    pub out: String,
}

impl CountingTerminal {
    pub fn new(columns: u16, rows: u16) -> Self {
        Self {
            columns,
            rows,
            out: String::new(),
        }
    }
}

impl maho_tui::terminal::Terminal for CountingTerminal {
    fn start(
        &mut self,
        _on_input: maho_tui::terminal::InputHandler,
        _on_resize: maho_tui::terminal::ResizeHandler,
    ) {
    }
    fn stop(&mut self) -> Result<(), maho_tui::terminal::TerminalError> {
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
