//! Port of senpi `packages/tui/src/tui.ts`.
//!
//! senpi resolves `queryTerminalBackgroundColor`/`queryTerminalColorScheme` with a JS
//! `Promise` and schedules frames with `process.nextTick`/`setTimeout` on Node's event loop.
//! This crate has no event loop: `ProcessTerminal` (see `terminal.rs`, todo 6) exposes the
//! same asynchrony as a poll-driven [`crate::terminal::CursorQueryTicket`] plus an explicit
//! [`crate::stdin_buffer::Clock`], so the pending-query state below is polled from
//! [`TuiBase::poll`] (called once per driver loop iteration) instead of attached to promise
//! callbacks. Render scheduling collapses to the same call: [`TuiBase::request_render`] marks
//! a frame due at `now + min_render_interval_ms`, and [`TuiBase::poll`] renders once that
//! deadline has passed, mirroring `process.nextTick` (immediate) and the 16ms `setTimeout`
//! throttle faithfully without an event loop to hook into.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::image_stub::{
    delete_kitty_image, extract_kitty_image_ids, extract_kitty_image_rows, get_capabilities,
    is_image_line,
};
use crate::pane_text::{FrameMark, PaneText, mark_frame, place_after_pane_text};
use crate::program_status::{ProgramStatus, ProgramStatusState, encode_program_status};
use crate::resize_placement::{
    PaintedFrame, ScreenPosition, place_after_resize, without_trailing_blanks,
};
use crate::terminal::{ResizedCursorTicket, Terminal};
use crate::terminal_colors::{
    TerminalColorScheme, is_terminal_color_da1, parse_osc_color_response,
    parse_terminal_color_scheme_report,
};
use crate::utils::{
    extract_segments, normalize_terminal_output, slice_by_column, slice_with_width, visible_width,
};
use crate::viewport_shift::{inserted_above_viewport, moved_above_viewport};

const MAX_RENDER_WRITE_CHARS: usize = 1024 * 1024;
const VIEWPORT_RENDER_OVERSCAN: usize = 16;
const MAX_SCROLL_DIFF_ROWS: usize = 4;
const SEGMENT_RESET: &str = "\x1b[0m\x1b]8;;\x07";

/// Whether `text` holds only printable characters and complete SGR sequences: no other escape, no
/// C1 control.
fn is_sgr_only(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        // senpi tests UTF-16 code units for C1 controls (U+0080..=U+009F). In UTF-8 those are
        // `C2 80..=C2 9F`; a bare `80..=9F` byte is a continuation byte of ordinary text.
        if byte == 0xc2
            && bytes
                .get(index + 1)
                .is_some_and(|next| (0x80..=0x9f).contains(next))
        {
            return false;
        }
        if byte != 0x1b {
            index += 1;
            continue;
        }
        if bytes.get(index + 1) != Some(&b'[') {
            return false;
        }
        let mut end = index + 2;
        while end < bytes.len() && (0x30..=0x3b).contains(&bytes[end]) {
            end += 1;
        }
        if bytes.get(end) != Some(&b'm') {
            return false;
        }
        index = end + 1;
    }
    true
}

/// senpi `rowFromDefaultState`: a row as written from the default terminal state. The segment
/// reset that ends a normalized row is dropped where it cannot change that state.
pub fn row_from_default_state(line: &str) -> String {
    let Some(body) = line.strip_suffix(SEGMENT_RESET) else {
        return line.to_string();
    };
    if !is_sgr_only(body) {
        return line.to_string();
    }
    if !body.contains("\x1b") || body.ends_with("\x1b[0m") || body.ends_with("\x1b[m") {
        return body.to_string();
    }
    format!("{body}\x1b[0m")
}

/// senpi `leavesDefaultState`: whether the terminal is in the default state after `line` is written.
pub fn leaves_default_state(line: &str, started_in_default_state: bool) -> bool {
    line.ends_with(SEGMENT_RESET)
        || (started_in_default_state && !line.contains('\x1b') && is_sgr_only(line))
}

/// Byte estimate for one committed frame line, matching senpi's `8 + line.length * 2` (UTF-16).
pub fn frame_line_bytes(line: &str) -> usize {
    8 + line.encode_utf16().count() * 2
}
/// Stands in for an image row in `TuiBaseState::previous_raw_lines`: the payload itself is kept
/// only once, in `previous_lines`, so a multi-megabyte base64 escape sequence is not copied a
/// second time just to answer "did this row change?".
const IMAGE_RAW_MARKER: &str = "\0image";
const FRAME_BEGIN: &str = "\x1b[?2026h\x1b[?7l";
pub(crate) const FRAME_END: &str = "\x1b[?7h\x1b[?2026l";
/// Zero-width APC marker: components emit this at the cursor position when focused.
pub const CURSOR_MARKER: &str = "\x1b_pi:c\x07";
const FAKE_CURSOR_START: &str = "\x1b[7m";
const FAKE_CURSOR_END: &str = "\x1b[27m";
const FAKE_CURSOR_RESET: &str = "\x1b[0m";
const ENABLE_TERMINAL_COLOR_SCHEME_NOTIFICATIONS: &str = "\x1b[?2031h";
pub(crate) const DISABLE_TERMINAL_COLOR_SCHEME_NOTIFICATIONS: &str = "\x1b[?2031l";
const QUERY_CELL_SIZE: &str = "\x1b[16t";
const QUERY_TERMINAL_COLOR_SCHEME: &str = "\x1b[?996n";

/// senpi checks `process.env.TMUX` (any non-empty value) before toggling tmux focus reporting.
fn in_tmux() -> bool {
    crate::process_env::var("TMUX").is_some_and(|value| !value.is_empty())
}

/// senpi's `isTermuxSession`: `Boolean(process.env.TERMUX_VERSION)`.
fn is_termux_session() -> bool {
    crate::process_env::var("TERMUX_VERSION").is_some_and(|value| !value.is_empty())
}

/// senpi's `CSI 6 ; height ; width t` cell-size reply (`/^\x1b\[6;(\d+);(\d+)t$/`), as
/// `(height_px, width_px)`.
fn parse_cell_size_response(data: &str) -> Option<(u32, u32)> {
    let body = data.strip_prefix("\x1b[6;")?.strip_suffix('t')?;
    let (height, width) = body.split_once(';')?;
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(height) || !digits(width) {
        return None;
    }
    Some((
        height.parse().unwrap_or(u32::MAX),
        width.parse().unwrap_or(u32::MAX),
    ))
}

/// Resolution of a terminal protocol query (senpi's `queryTerminalBackgroundColor` /
/// `queryTerminalColorScheme` promises). `result()` is `None` while pending and `Some(value)`
/// once the reply arrives or the query times out (then `value` is `None`); the driver loop
/// advances timeouts through [`TuiBase::poll_terminal_queries`].
#[derive(Clone)]
pub struct TerminalQueryTicket<T>(Rc<RefCell<Option<T>>>);

impl<T: Clone> TerminalQueryTicket<T> {
    fn pending() -> Self {
        Self(Rc::new(RefCell::new(None)))
    }

    pub fn result(&self) -> Option<T> {
        self.0.borrow().clone()
    }

    fn settle(&self, value: T) {
        let mut slot = self.0.borrow_mut();
        if slot.is_none() {
            *slot = Some(value);
        }
    }
}

struct PendingTerminalQuery<T> {
    ticket: TerminalQueryTicket<T>,
    deadline_ms: u64,
}

pub type TerminalColorSchemeListener = Box<dyn FnMut(TerminalColorScheme)>;

fn write_bounded(terminal: &mut dyn Terminal, data: &str) {
    let bytes = data.as_bytes();
    let mut offset = 0;
    while offset < bytes.len() {
        let mut end = (offset + MAX_RENDER_WRITE_CHARS).min(bytes.len());
        while end < bytes.len() && !data.is_char_boundary(end) {
            end -= 1;
        }
        if end <= offset {
            end = (offset + 1).min(bytes.len());
            while end < bytes.len() && !data.is_char_boundary(end) {
                end += 1;
            }
        }
        terminal.write(&data[offset..end]);
        offset = end;
    }
}

/// Normalized cell-based mouse event. Coordinates are zero-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMouseEventType {
    Press,
    Release,
    Move,
    Drag,
    Click,
    Wheel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMouseButton {
    Left,
    Middle,
    Right,
    None,
}

#[derive(Debug, Clone, Copy)]
pub struct TuiMouseEvent {
    pub event_type: TuiMouseEventType,
    pub button: TuiMouseButton,
    /// Coordinates local to the receiving component.
    pub x: i64,
    pub y: i64,
    /// Absolute terminal coordinates.
    pub screen_x: i64,
    pub screen_y: i64,
    /// Current component bounds.
    pub width: usize,
    pub height: usize,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    /// Logical lines. Negative values scroll up.
    pub wheel_delta: Option<i64>,
    /// Consecutive click count when `event_type` is `Click`.
    pub click_count: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TuiMouseEventResult {
    /// Stop propagation and suppress renderer-level fallback behavior.
    pub handled: bool,
    /// Route subsequent drag/release events to this component. Implies handled.
    pub capture: bool,
    /// Give keyboard focus to this component. Implies handled.
    pub focus: bool,
    /// Explicit render request/suppression. `None` uses the event-type default.
    pub render: Option<bool>,
}

/// Internal target metadata used by containers and alternate-screen dispatch.
#[derive(Clone)]
pub struct TuiMouseDispatchTarget {
    pub component: Rc<RefCell<dyn Component>>,
    pub origin_x: i64,
    pub origin_y: i64,
    pub width: usize,
    pub height: usize,
}

/// Result of dispatching to a concrete component.
#[derive(Clone)]
pub struct TuiMouseDispatchResult {
    pub result: TuiMouseEventResult,
    pub target: TuiMouseDispatchTarget,
    /// Keyboard focus target, which may be a delegating parent container.
    pub focus_target: Option<Rc<RefCell<dyn Component>>>,
}

/// Dispatch an event to a component and retain the exact target and coordinate transform.
/// Containers use this when forwarding events to nested children.
pub fn dispatch_mouse_event(
    component: &Rc<RefCell<dyn Component>>,
    event: &TuiMouseEvent,
) -> Option<TuiMouseDispatchResult> {
    let result = component.borrow_mut().handle_mouse(event)?;
    if !result.handled && !result.capture && !result.focus {
        return None;
    }
    let focus_target = if result.focus {
        Some(Rc::clone(component))
    } else {
        None
    };
    Some(TuiMouseDispatchResult {
        result,
        focus_target,
        target: TuiMouseDispatchTarget {
            component: Rc::clone(component),
            origin_x: event.screen_x - event.x,
            origin_y: event.screen_y - event.y,
            width: event.width,
            height: event.height,
        },
    })
}

/// Recreate local coordinates for a previously dispatched mouse target.
pub fn retarget_mouse_event(
    event: &TuiMouseEvent,
    target: &TuiMouseDispatchTarget,
) -> TuiMouseEvent {
    TuiMouseEvent {
        x: event.screen_x - target.origin_x,
        y: event.screen_y - target.origin_y,
        width: target.width,
        height: target.height,
        ..*event
    }
}

/// Component interface - all components must implement this.
pub trait Component {
    /// Render the component to lines for the given viewport width.
    fn render(&mut self, width: usize) -> Vec<String>;

    /// Render a frame with optional settled-row metadata belonging to these exact lines.
    fn render_frame(&mut self, width: usize) -> RenderedFrame {
        RenderedFrame::new(self.render(width))
    }

    /// Handler for keyboard input when the component has focus.
    fn handle_input(&mut self, _data: &str) {}

    /// `true` when this component defines [`Component::handle_input`] (senpi checks
    /// `typeof component.handleInput === "function"`; Rust has no such reflection, so
    /// implementors override this alongside `handle_input`).
    fn has_input_handler(&self) -> bool {
        false
    }

    /// Normalized mouse handler.
    fn handle_mouse(&mut self, _event: &TuiMouseEvent) -> Option<TuiMouseEventResult> {
        None
    }

    /// If true, the component receives key release events (Kitty protocol).
    fn wants_key_release(&self) -> bool {
        false
    }

    /// While focused, receive viewport navigation keys (including prompt jumps) instead of
    /// scrolling the transcript.
    fn captures_viewport_input(&self) -> bool {
        false
    }

    /// `true` while the component holds time-driven state that must repaint every frame
    /// (an in-flight load, a spinner). A static component returns `false` so the host can idle
    /// between input instead of rebuilding the frame at the render cadence.
    fn is_animating(&self) -> bool {
        false
    }

    /// Invalidate any cached rendering state.
    fn invalidate(&mut self) {}

    fn dispose(&mut self) {}

    /// `Some(focused)` when the component implements [`Focusable`] (senpi's `"focused" in
    /// component` duck-typed check).
    fn focusable_get(&self) -> Option<bool> {
        None
    }

    fn focusable_set(&mut self, _focused: bool) {}

    /// Downcast support for `instanceof Container` checks.
    fn as_container(&self) -> Option<&Container> {
        None
    }

    fn as_container_mut(&mut self) -> Option<&mut Container> {
        None
    }

    /// Downcast support for a renderer that updates the component it returned last (senpi's
    /// `lastComponent instanceof X`).
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }

    /// Downcast support for senpi's `component[LAYOUT_NODE]()` duck-typed check
    /// ([`crate::layout_node::LayoutComponent`]).
    fn as_layout_component(&self) -> Option<&dyn crate::layout_node::LayoutComponent> {
        None
    }

    /// senpi's `layout.test.ts` "paints only clipped rows from very large scroll content"
    /// relies on JavaScript's sparse arrays: a component reports a billion rows while
    /// materializing four. `Vec<String>` cannot be sparse, so a component whose content is
    /// virtual declares its row count here and answers rows through
    /// [`Component::render_virtual_row`]; the layout engine then never calls
    /// [`Component::render`] for it and reads only the rows it paints.
    fn virtual_line_count(&self, _width: usize) -> Option<usize> {
        None
    }

    /// Row `index` of a component that declared [`Component::virtual_line_count`].
    fn render_virtual_row(&mut self, _width: usize, _index: usize) -> String {
        String::new()
    }

    /// senpi `component.constructor.name`: the implementing type's name, used by render
    /// containment to label a component whose render panicked.
    fn component_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
}

/// senpi `DIAGNOSTIC_LOG_MODE`: diagnostic logs hold rendered conversation text, so they are
/// private to the owner.
#[cfg(unix)]
const DIAGNOSTIC_LOG_MODE: u32 = 0o600;

/// senpi `renderErrorLoggedClasses`: component names whose render error was already logged.
static RENDER_ERROR_LOGGED_CLASSES: std::sync::Mutex<Option<HashSet<String>>> =
    std::sync::Mutex::new(None);

/// senpi `renderErrorLogDirectory`: render containment logs from module scope because
/// `Container` has no TUI instance, so the host-resolved log directory is published here.
static RENDER_ERROR_LOG_DIRECTORY: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

thread_local! {
    /// senpi `renderErrorLogWrites` and `renderDiagnosticLineScans`. Per thread: a `TuiBase`
    /// holds `Rc`s, so every render (and its containment) runs on the thread that owns it.
    static RENDER_ERROR_LOG_WRITES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static RENDER_DIAGNOSTIC_LINE_SCANS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// senpi `__renderErrorLogStats`: render-error log writes on this thread, only under
/// `PI_TUI_TEST_SEAMS=1`.
pub fn render_error_log_writes_for_test() -> Option<u64> {
    (crate::process_env::var("PI_TUI_TEST_SEAMS").as_deref() == Some("1"))
        .then(|| RENDER_ERROR_LOG_WRITES.with(std::cell::Cell::get))
}

/// senpi `__renderDiagnosticStats`: lines scanned into over-wide crash dumps on this thread,
/// only under `PI_TUI_TEST_SEAMS=1`.
pub fn render_diagnostic_lines_scanned_for_test() -> Option<u64> {
    (crate::process_env::var("PI_TUI_TEST_SEAMS").as_deref() == Some("1"))
        .then(|| RENDER_DIAGNOSTIC_LINE_SCANS.with(std::cell::Cell::get))
}

/// senpi `defaultDiagnosticLogDirectory`: `~/.senpi/agent`. `os.homedir()` honors `HOME`, read
/// through [`crate::process_env`] so tests can redirect it per thread.
fn default_diagnostic_log_directory() -> std::path::PathBuf {
    crate::process_env::home_dir()
        .map(|home| home.join(".senpi").join("agent"))
        .unwrap_or_else(|| std::path::PathBuf::from(".senpi/agent"))
}

/// senpi `new Date().toISOString()`.
fn diagnostic_timestamp() -> String {
    format!("{:.3}", jiff::Timestamp::now())
}

/// senpi `componentRenderErrorName`: the type name without its module path or generics.
fn component_render_error_name(component: &Rc<RefCell<dyn Component>>) -> String {
    let Ok(component) = component.try_borrow() else {
        return "AnonymousComponent".to_owned();
    };
    let full = component.component_name();
    let base = full.split('<').next().unwrap_or(full);
    match base.rsplit("::").next() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => "AnonymousComponent".to_owned(),
    }
}

/// senpi `logRenderErrorOnce`: append one `render error` line per component name to
/// `<logDir>/senpi-debug.log`.
fn log_render_error_once(
    component: &Rc<RefCell<dyn Component>>,
    error: &(dyn std::any::Any + Send),
) {
    let component_name = component_render_error_name(component);
    {
        let mut logged = RENDER_ERROR_LOGGED_CLASSES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !logged
            .get_or_insert_with(HashSet::new)
            .insert(component_name.clone())
        {
            return;
        }
    }
    RENDER_ERROR_LOG_WRITES.with(|writes| writes.set(writes.get() + 1));
    let error_text = error
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| error.downcast_ref::<String>().cloned())
        .map_or_else(|| "panic".to_owned(), |message| format!("panic: {message}"));
    let log_directory = RENDER_ERROR_LOG_DIRECTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_else(default_diagnostic_log_directory);
    let log_path = log_directory.join("senpi-debug.log");
    let msg = format!(
        "[{}] render error: {component_name}: {error_text}\n",
        diagnostic_timestamp()
    );
    append_render_error_log_best_effort(&log_path, &msg);
}

/// `fs.appendFileSync`/`fs.writeFileSync` with `{ mode: DIAGNOSTIC_LOG_MODE }`.
fn open_diagnostic_log(log_path: &std::path::Path, append: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true);
    if append {
        options.append(true);
    } else {
        options.write(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(DIAGNOSTIC_LOG_MODE);
    }
    options.open(log_path)
}

/// senpi `appendRenderErrorLogBestEffort`.
fn append_render_error_log_best_effort(log_path: &std::path::Path, msg: &str) {
    use std::io::Write;
    if let Some(parent) = log_path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    if let Ok(mut file) = open_diagnostic_log(log_path, true)
        && file.write_all(msg.as_bytes()).is_ok()
    {
        chmod_diagnostic_log_best_effort(log_path);
    }
}

/// senpi `writeRenderDiagnosticBestEffort`.
fn write_render_diagnostic_best_effort(log_path: &std::path::Path, data: &str) -> bool {
    use std::io::Write;
    if let Some(parent) = log_path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let written =
        open_diagnostic_log(log_path, false).and_then(|mut file| file.write_all(data.as_bytes()));
    if written.is_err() {
        return false;
    }
    chmod_diagnostic_log_best_effort(log_path);
    true
}

/// senpi `formatOverWideRenderDiagnostic`.
fn format_over_wide_render_diagnostic(
    lines: &[String],
    terminal_width: usize,
    line_index: usize,
    line_width: usize,
) -> String {
    RENDER_DIAGNOSTIC_LINE_SCANS.with(|scans| scans.set(scans.get() + lines.len() as u64));
    let mut parts = vec![
        format!("Crash at {}", diagnostic_timestamp()),
        format!("Terminal width: {terminal_width}"),
        format!("Line {line_index} visible width: {line_width}"),
        String::new(),
        "=== All rendered lines ===".to_owned(),
    ];
    parts.extend(
        lines
            .iter()
            .enumerate()
            .map(|(index, line)| format!("[{index}] (w={}) {line}", visible_width(line))),
    );
    parts.push(String::new());
    parts.join("\n")
}

/// senpi `chmodDiagnosticLogBestEffort`: tighten a pre-existing file the open mode did not touch.
fn chmod_diagnostic_log_best_effort(log_path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            log_path,
            std::fs::Permissions::from_mode(DIAGNOSTIC_LOG_MODE),
        );
    }
    #[cfg(not(unix))]
    let _ = log_path;
}

/// The renderer locals senpi's `PI_TUI_DEBUG` dump reports for one differential frame.
struct TuiDebugFrame {
    first_changed: usize,
    viewport_top: usize,
    height: usize,
    line_diff: i64,
    hardware_cursor_row: usize,
    render_end: usize,
    final_cursor_row: usize,
    cursor_pos: Option<(usize, usize)>,
}

/// Interface for components that can receive focus and display a hardware cursor.
pub trait Focusable {
    fn focused(&self) -> bool;
    fn set_focused(&mut self, value: bool);
}

pub fn is_focusable(component: &Rc<RefCell<dyn Component>>) -> bool {
    component.borrow().focusable_get().is_some()
}

/// Only a component that can receive keys may own keyboard focus.
pub fn can_receive_keys(component: &Rc<RefCell<dyn Component>>) -> bool {
    component.borrow().has_input_handler()
}

pub type MouseLayoutCache = (usize, Vec<(Rc<RefCell<dyn Component>>, usize)>);

/// Container - a component that contains other components.
pub struct Container {
    pub children: Vec<Rc<RefCell<dyn Component>>>,
    disposed: bool,
    mouse_layout: Option<MouseLayoutCache>,
}

impl Default for Container {
    fn default() -> Self {
        Self::new()
    }
}

impl Container {
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
            disposed: false,
            mouse_layout: None,
        }
    }

    /// Same recursive dispatch as [`Component::handle_mouse`], but also returns the full
    /// [`TuiMouseDispatchResult`] (with the matched child's retarget handle) instead of just
    /// the [`TuiMouseEventResult`]. Used where the caller is not itself wrapped as
    /// `Rc<RefCell<dyn Component>>` and so cannot go through the top-level
    /// [`dispatch_mouse_event`] (senpi's `TuiBase extends Container`, where `this` is always
    /// such a handle; this crate's `TuiBase` holds its `Container` unwrapped).
    pub fn dispatch_mouse_with_target(
        &mut self,
        event: &TuiMouseEvent,
    ) -> Option<TuiMouseDispatchResult> {
        if event.y < 0 || event.y >= event.height as i64 {
            return None;
        }
        let mouse_children = match &self.mouse_layout {
            Some((w, children)) if *w == event.width => children.clone(),
            _ => self
                .children
                .iter()
                .map(|c| {
                    let height = c.borrow_mut().render(event.width).len();
                    (Rc::clone(c), height)
                })
                .collect(),
        };
        let mut child_y: i64 = 0;
        for (child, child_height) in mouse_children {
            let child_height = child_height as i64;
            if event.y >= child_y && event.y < child_y + child_height {
                let sub_event = TuiMouseEvent {
                    y: event.y - child_y,
                    height: child_height as usize,
                    ..*event
                };
                return dispatch_mouse_event(&child, &sub_event);
            }
            child_y += child_height;
        }
        None
    }

    pub fn add_child(&mut self, component: Rc<RefCell<dyn Component>>) {
        self.children.push(component);
    }

    pub fn remove_child(&mut self, component: &Rc<RefCell<dyn Component>>) {
        if let Some(index) = self
            .children
            .iter()
            .position(|child| Rc::ptr_eq(child, component))
        {
            let removed = self.children.remove(index);
            removed.borrow_mut().dispose();
        }
    }

    pub fn detach_child(&mut self, component: &Rc<RefCell<dyn Component>>) {
        if let Some(index) = self
            .children
            .iter()
            .position(|child| Rc::ptr_eq(child, component))
        {
            self.children.remove(index);
        }
    }

    pub fn clear(&mut self) {
        for child in self.children.drain(..) {
            child.borrow_mut().dispose();
        }
    }

    pub fn detach_all(&mut self) {
        self.children.clear();
    }

    /// Rows the first `count` children took in the last render.
    pub fn rendered_rows_before(&self, count: usize) -> usize {
        self.mouse_layout.as_ref().map_or(0, |(_, children)| {
            children.iter().take(count).map(|(_, height)| height).sum()
        })
    }
}

impl Component for Container {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.render_frame(width).into_lines()
    }

    fn render_frame(&mut self, width: usize) -> RenderedFrame {
        let mut frame = RenderedFrame::new(Vec::new());
        let mut mouse_children = Vec::with_capacity(self.children.len());
        for child in &self.children {
            let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                child.borrow_mut().render_frame(width)
            }));
            let child_frame = match rendered {
                Ok(child_frame) => child_frame,
                Err(error) => {
                    log_render_error_once(child, error.as_ref());
                    let component_name = component_render_error_name(child);
                    // Focus ownership stays unchanged; render containment must not steal or clear focus implicitly.
                    RenderedFrame::new(vec![format!("[render error: {component_name}]")])
                }
            };
            mouse_children.push((Rc::clone(child), child_frame.lines.len()));
            frame.append_child(child_frame, child);
        }
        self.mouse_layout = Some((width, mouse_children));
        frame
    }

    fn handle_input(&mut self, _data: &str) {}

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseEventResult> {
        if event.y < 0 || event.y >= event.height as i64 {
            return None;
        }
        let mouse_children = match &self.mouse_layout {
            Some((w, children)) if *w == event.width => children.clone(),
            _ => self
                .children
                .iter()
                .map(|c| {
                    let height = c.borrow_mut().render(event.width).len();
                    (Rc::clone(c), height)
                })
                .collect(),
        };
        let mut child_y: i64 = 0;
        for (child, child_height) in mouse_children {
            let child_height = child_height as i64;
            if event.y >= child_y && event.y < child_y + child_height {
                let sub_event = TuiMouseEvent {
                    y: event.y - child_y,
                    height: child_height as usize,
                    ..*event
                };
                let result = dispatch_mouse_event(&child, &sub_event)?;
                return Some(result.result);
            }
            child_y += child_height;
        }
        None
    }

    fn invalidate(&mut self) {
        for child in &self.children {
            child.borrow_mut().invalidate();
        }
    }

    fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        for child in &self.children {
            child.borrow_mut().dispose();
        }
    }

    fn as_container(&self) -> Option<&Container> {
        Some(self)
    }

    fn as_container_mut(&mut self) -> Option<&mut Container> {
        Some(self)
    }
}

/// Composite overlay content into a terminal line at a fixed column.
pub fn composite_tui_line(
    base_line: &str,
    overlay_line: &str,
    start_col: usize,
    overlay_width: usize,
    total_width: usize,
) -> String {
    composite_line_at(
        base_line,
        overlay_line,
        start_col,
        overlay_width,
        total_width,
    )
}

fn composite_line_at(
    base_line: &str,
    overlay_line: &str,
    start_col: usize,
    overlay_width: usize,
    total_width: usize,
) -> String {
    if is_image_line(base_line) && visible_width(base_line) == 0 {
        return base_line.to_string();
    }
    // Virtual placements need one upload even when the overlay replaces the first placeholder.
    // `U=1` still names that upload once an earlier overlay has replaced every placeholder of this
    // row, while the rows below keep drawing from it.
    let transfer = crate::terminal_image::get_kitty_transmission(base_line).filter(|transfer| {
        base_line.contains('\u{10eeee}')
            || transfer.controls.split(',').any(|control| control == "U=1")
    });
    let protocol_prefix = transfer
        .as_ref()
        .map_or("", |transfer| &base_line[transfer.start..transfer.end]);
    let text = transfer.as_ref().map(|transfer| {
        format!(
            "{}{}",
            &base_line[..transfer.start],
            &base_line[transfer.end..]
        )
    });

    let after_start = start_col + overlay_width;
    let base = extract_segments(
        text.as_deref().unwrap_or(base_line),
        start_col,
        after_start,
        total_width.saturating_sub(after_start),
        true,
    );
    let (overlay_text, overlay_actual_width) =
        slice_with_width(overlay_line, 0, overlay_width, true);

    let before_pad = start_col.saturating_sub(base.before_width);
    let overlay_pad = overlay_width.saturating_sub(overlay_actual_width);
    let actual_before_width = start_col.max(base.before_width);
    let actual_overlay_width = overlay_width.max(overlay_actual_width);
    let after_target = total_width.saturating_sub(actual_before_width + actual_overlay_width);
    let after_pad = after_target.saturating_sub(base.after_width);

    let result = format!(
        "{}{}{}{}{}{}{}{}",
        base.before,
        " ".repeat(before_pad),
        SEGMENT_RESET,
        overlay_text,
        " ".repeat(overlay_pad),
        SEGMENT_RESET,
        base.after,
        " ".repeat(after_pad),
    );

    let composited = if visible_width(&result) <= total_width {
        result
    } else {
        slice_by_column(&result, 0, total_width, true)
    };
    format!("{protocol_prefix}{composited}")
}

pub type TuiMode = &'static str;

#[derive(Debug, Clone, Copy, Default)]
pub struct TuiStopOptions {
    /// Leave renderer output in place for another TUI taking over the same terminal.
    pub preserve_screen: bool,
}

/// Anchor position for overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayAnchor {
    Center,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    TopCenter,
    BottomCenter,
    LeftCenter,
    RightCenter,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OverlayMargin {
    pub top: Option<i64>,
    pub right: Option<i64>,
    pub bottom: Option<i64>,
    pub left: Option<i64>,
}

/// Value that can be absolute (columns/rows) or a percentage of the reference size.
#[derive(Debug, Clone, Copy)]
pub enum SizeValue {
    Absolute(i64),
    Percent(f64),
}

fn parse_size_value(value: Option<SizeValue>, reference_size: i64) -> Option<i64> {
    match value? {
        SizeValue::Absolute(v) => Some(v),
        SizeValue::Percent(p) => Some(((reference_size as f64 * p) / 100.0).floor() as i64),
    }
}

/// Options for overlay positioning and sizing.
#[derive(Clone, Default)]
pub struct OverlayOptions {
    pub width: Option<SizeValue>,
    pub min_width: Option<i64>,
    pub max_height: Option<SizeValue>,
    pub anchor: Option<OverlayAnchor>,
    pub offset_x: Option<i64>,
    pub offset_y: Option<i64>,
    pub row: Option<SizeValue>,
    pub col: Option<SizeValue>,
    pub margin: Option<OverlayMargin>,
    /// If true, don't capture keyboard focus when shown.
    pub non_capturing: bool,
    /// Overlay is only rendered when this returns true, given current terminal dimensions.
    pub visible: Option<Rc<dyn Fn(u16, u16) -> bool>>,
}

/// Options for [`OverlayHandle::unfocus`].
pub struct OverlayUnfocusOptions {
    pub target: Option<Rc<RefCell<dyn Component>>>,
}

/// Last rendered terminal-relative overlay rectangle.
#[derive(Debug, Clone, Copy)]
pub struct OverlayBounds {
    pub row: i64,
    pub col: i64,
    pub width: usize,
    pub height: usize,
}

struct OverlayStackEntry {
    component: Rc<RefCell<dyn Component>>,
    options: Option<OverlayOptions>,
    pre_focus: Option<Rc<RefCell<dyn Component>>>,
    hidden: bool,
    focus_order: u64,
    bounds: Option<OverlayBounds>,
}

struct RenderedOverlayLayout {
    entry_component: Rc<RefCell<dyn Component>>,
    row: i64,
    col: i64,
    width: usize,
    height: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverlayFocusRestorePolicy {
    Clear,
    Preserve,
}

/// Handle returned by [`TuiBase::show_overlay`] for controlling the overlay.
pub struct OverlayHandle {
    tui: Rc<RefCell<TuiBaseState>>,
    component: Rc<RefCell<dyn Component>>,
}

fn ptr_eq_opt(a: &Option<Rc<RefCell<dyn Component>>>, b: &Rc<RefCell<dyn Component>>) -> bool {
    a.as_ref().is_some_and(|a| Rc::ptr_eq(a, b))
}

impl OverlayHandle {
    /// Permanently remove the overlay (cannot be shown again).
    pub fn hide(&self) {
        TuiBaseState::hide_overlay_component(&self.tui, &self.component);
    }

    pub fn set_hidden(&self, hidden: bool) {
        TuiBaseState::set_overlay_hidden(&self.tui, &self.component, hidden);
    }

    pub fn is_hidden(&self) -> bool {
        TuiBaseState::overlay_hidden(&self.tui, &self.component)
    }

    pub fn focus(&self) {
        TuiBaseState::focus_overlay(&self.tui, &self.component);
    }

    pub fn unfocus(&self, options: Option<OverlayUnfocusOptions>) {
        TuiBaseState::unfocus_overlay(&self.tui, &self.component, options);
    }

    pub fn is_focused(&self) -> bool {
        self.tui
            .borrow()
            .focused_component
            .as_ref()
            .is_some_and(|f| Rc::ptr_eq(f, &self.component))
    }

    pub fn get_bounds(&self) -> Option<OverlayBounds> {
        TuiBaseState::overlay_bounds(&self.tui, &self.component)
    }
}

struct ViewportInsertScrollPlan {
    viewport_top: usize,
    region_bottom: usize,
    inserted_rows: Vec<String>,
    mutated_rows: Vec<(usize, String)>,
}

pub(crate) struct NormalizedLinesResult {
    pub(crate) lines: Vec<String>,
    first_raw_changed: Option<usize>,
    compare_end_exclusive: usize,
    bounded: bool,
}

/// The `Symbol.for("@earendil-works/pi-tui/viewport")` marker becomes a trait; renderers that
/// implement [`ViewportTui`] additionally expose `set_layout_root`.
pub trait ViewportTui {
    fn set_layout_root(&mut self, component: Option<Rc<RefCell<dyn Component>>>);
}

/// Shared render/overlay/focus/mouse state behind every [`TuiBase`] renderer (senpi's fields
/// live directly on the `TuiBase` class; here they are split into a `Rc<RefCell<_>>` so
/// [`OverlayHandle`] closures - which in JS just close over `this` - can reach the same state).
pub struct TuiBaseState {
    /// The committed frame. Private so every change goes through a method that keeps the per-row
    /// caches below and `lines_generation` in step.
    previous_lines: Vec<String>,
    previous_lines_bytes: usize,
    previous_raw_lines: Vec<String>,
    normalize_memo: std::collections::HashMap<String, String>,
    pub previous_kitty_image_ids: HashSet<u32>,
    previous_image_rows: Vec<usize>,
    previous_kitty_rows: Vec<(usize, Vec<u32>)>,
    lines_generation: u64,
    pub previous_width: i64,
    pub previous_height: i64,
    focused_component: Option<Rc<RefCell<dyn Component>>>,
    render_requested: bool,
    render_due_at_ms: Option<u64>,
    last_render_at_ms: u64,
    min_render_interval_ms: u64,
    input_render_pending: bool,
    /// senpi `cancelWriteDrainWait !== undefined` (senpi#9405): write backpressure held the
    /// requested frame back. It belongs to the frame, so it stays set when the terminal drains
    /// before anything looks again.
    render_awaits_write_drain: bool,
    pub cursor_row: usize,
    pub hardware_cursor_row: usize,
    show_hardware_cursor: bool,
    clear_on_shrink: bool,
    pub max_lines_rendered: usize,
    pub previous_viewport_top: usize,
    full_redraw_count: u64,
    mux_viewport_repaint_count: u64,
    scrollback_replay_count: u64,
    reset_render_state_pending: bool,
    over_wide_crash_dump_written: bool,
    pub stopped: bool,
    last_cursor_visibility: Option<bool>,
    /// senpi `#paintedLines`: `previous_lines` is the frame this TUI painted, not one restored
    /// from another renderer.
    pub(crate) previous_lines_painted: bool,
    /// `previous_lines` was committed while overlays were composited into it, so its rows above
    /// the dock may differ from what the root renders.
    previous_lines_overlaid: bool,
    /// senpi `#hardwareCursorCol`: the column the cursor sequence last moved the terminal cursor
    /// to; `None` once anything else may have moved it.
    hardware_cursor_col: Option<usize>,
    /// senpi `#title`: the window title this TUI last wrote while started; `None` before that and after a
    /// stop, when another program may set one.
    title: Option<String>,
    /// senpi `#pendingTitle`: the window title the next render writes (see [`TuiBase::set_title`]).
    pending_title: Option<String>,
    focus_order_counter: u64,
    overlay_stack: Vec<OverlayStackEntry>,
    rendered_overlay_layouts: Vec<RenderedOverlayLayout>,
    overlay_focus_restore: OverlayFocusRestore,
    pub placement_epoch: u64,
    mouse_leases: std::collections::HashMap<u64, String>,
    next_mouse_lease_token: u64,
    mouse_blockers: HashSet<MouseBlocker>,
    pub anchor: MouseAnchor,
    mouse_committed_line_count: usize,
    mouse_anchor_pending: bool,
    pub mouse_external_write_pending: bool,
    pending_cursor_query: Option<(crate::terminal::CursorQueryTicket, MouseAnchorQueryContext)>,
    /// senpi `#holdScrollbackReplay` (#2836): while set, an above-viewport change repaints only the viewport.
    hold_scrollback_replay: bool,
    /// senpi `#releaseHoldOnInput`: drop the hold at the next key press.
    release_hold_on_input: bool,
    /// senpi `#scrollbackStale`: a held frame left rows above the viewport stale.
    scrollback_stale: ScrollbackStale,
    /// Settled-row metadata belonging to the previous rendered frame.
    held_stable_rows: Vec<HeldStableRows>,
    /// senpi `#scrollbackCatchUpPending`: the next render performs one catch-up replay.
    scrollback_catchup_pending: bool,
    /// senpi `mainScreenKittyCache` (senpi#9404): uploaded Kitty images reusable on replay.
    main_screen_kitty_cache: crate::main_screen_kitty_cache::MainScreenKittyCache,
}

/// senpi `setScrollbackReplayHold(true | false | "until-input")` (#2836).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbackReplayHold {
    Off,
    On,
    UntilInput,
}

/// senpi `#scrollbackStale`: `None` when no held rows are stale, `Live` when only rows below the
/// last published settled range changed, `Settled` when settled rows (or all rows, when nothing was
/// published) changed. (#2836, e07bfbad0e)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbackStale {
    None,
    Live,
    Settled,
}

/// Where a viewport repaint starts (senpi `renderMuxViewportRepaint`'s `home`).
#[derive(Clone, Copy)]
enum RepaintHome {
    /// Relative to the row the last frame left the cursor on.
    Relative,
    /// The top of the screen: a pane that re-wrapped its rows for a new width moved the cursor off
    /// the row the last frame left it on.
    Absolute,
}

#[derive(Clone)]
struct HeldStableRows {
    component_start: usize,
    stable_start: usize,
    stable_end: usize,
    component_end: usize,
    component: Option<Weak<RefCell<dyn Component>>>,
}

/// A component's rendered lines and the settled rows published for those lines.
/// Moving or discarding this value moves or discards its metadata as well.
#[derive(Clone)]
pub struct RenderedFrame {
    lines: Vec<String>,
    stable_rows: Vec<HeldStableRows>,
}

impl RenderedFrame {
    pub fn new(lines: Vec<String>) -> Self {
        Self {
            lines,
            stable_rows: Vec::new(),
        }
    }

    pub fn into_lines(self) -> Vec<String> {
        self.lines
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// Append a child frame, retaining its row offsets and component identity.
    pub fn append_child(&mut self, mut child_frame: Self, child: &Rc<RefCell<dyn Component>>) {
        for rows in &mut child_frame.stable_rows {
            if rows.component.is_none() {
                rows.component = Some(Rc::downgrade(child));
            }
        }
        self.append(child_frame);
    }

    /// Append the frame of a part this component owns: its settled rows keep their offsets and
    /// take the identity of the component that renders the whole frame.
    pub fn append(&mut self, mut part: Self) {
        let offset = self.lines.len();
        for rows in &mut part.stable_rows {
            rows.component_start += offset;
            rows.stable_start += offset;
            rows.stable_end += offset;
            rows.component_end += offset;
        }
        self.lines.extend(part.lines);
        self.stable_rows.extend(part.stable_rows);
    }

    /// State that rows `[start, end)` are settled: they change only when the user changes them.
    pub fn publish_settled_rows(&mut self, start: usize, end: usize) {
        if start < end && end <= self.lines.len() {
            self.stable_rows.push(HeldStableRows {
                component_start: 0,
                stable_start: start,
                stable_end: end,
                component_end: self.lines.len(),
                component: None,
            });
        }
    }

    /// Replace the rows from `start` on, keeping the settled rows of parts that end above them.
    pub fn replace_rows_from(&mut self, start: usize, rows: Vec<String>) {
        self.lines.truncate(start);
        self.stable_rows.retain(|held| held.component_end <= start);
        self.lines.extend(rows);
    }

    pub(crate) fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        if len < self.lines.len() {
            self.lines.truncate(len);
            self.stable_rows.clear();
        }
    }

    pub(crate) fn append_empty_lines(&mut self, count: usize) {
        self.lines
            .resize_with(self.lines.len() + count, String::new);
    }

    pub(crate) fn append_column(&mut self) {
        for line in &mut self.lines {
            line.push(' ');
        }
    }
}

/// Publish settled rows together with the exact output that contains them. Invalid ranges or
/// mismatched lines are treated as unpublished, so the renderer falls back to a safe replay.
pub fn publish_stable_rows(output: Vec<String>, stable: &[String], start: usize) -> RenderedFrame {
    let mut frame = RenderedFrame::new(output);
    if !stable.is_empty()
        && let Some(end) = start.checked_add(stable.len())
        && frame.lines.get(start..end) == Some(stable)
    {
        frame.publish_settled_rows(start, end);
    }
    frame
}

/// Commit metadata only after the corresponding frame has finished rendering normally.
struct RenderedFrameGuard {
    state: Rc<RefCell<TuiBaseState>>,
    stable_rows: Vec<HeldStableRows>,
}

impl Drop for RenderedFrameGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let mut state = self.state.borrow_mut();
            if !state.stopped {
                state.held_stable_rows = std::mem::take(&mut self.stable_rows);
            }
        }
    }
}

fn held_change_is_live(
    previous: &[HeldStableRows],
    current: &[HeldStableRows],
    first_changed: usize,
    previous_lines: &[String],
    current_lines: &[String],
    previous_viewport_top: usize,
    height: usize,
) -> bool {
    let current_viewport_top = if current_lines.len() < previous_lines.len() {
        current_lines.len().saturating_sub(height)
    } else if current_lines.len() > previous_lines.len() {
        previous_viewport_top
            .saturating_add(current_lines.len() - previous_lines.len())
            .min(current_lines.len().saturating_sub(height))
    } else {
        previous_viewport_top
    };
    previous.iter().any(|old| {
        let Some(component) = old.component.as_ref() else {
            return false;
        };
        let same_component = |rows: &&HeldStableRows| {
            rows.component
                .as_ref()
                .is_some_and(|candidate| Weak::ptr_eq(component, candidate))
        };
        if previous.iter().filter(same_component).count() != 1 {
            return false;
        }
        let mut matching = current.iter().filter(same_component);
        let Some(next) = matching.next() else {
            return false;
        };
        let previous_tail =
            previous_lines.get(old.component_end..previous_viewport_top.max(old.component_end));
        let current_tail =
            current_lines.get(next.component_end..current_viewport_top.max(next.component_end));
        matching.next().is_none()
            && old.component_start == next.component_start
            && first_changed >= old.stable_end
            && first_changed < old.component_end.max(next.component_end)
            && matches!((previous_tail, current_tail), (Some(old), Some(next)) if old == next)
    })
}

/// Input that the terminal sends on its own rather than the user typing: mouse reports,
/// OSC/DCS/APC replies, DEC private reports (`ESC[?...`) and window/cell-size reports
/// (`ESC[...t`). OSC/DCS/APC need a body after the introducer, so a legacy Alt+] /
/// Alt+Shift+P / Alt+_ key press is still a key. senpi `isTerminalReport` (#2836 review).
fn is_terminal_report(data: &str) -> bool {
    if data.starts_with("\x1b[<") || data.starts_with("\x1b[M") || data.starts_with("\x1b[?") {
        return true;
    }
    if data.chars().count() > 2
        && (data.starts_with("\x1b]") || data.starts_with("\x1bP") || data.starts_with("\x1b_"))
    {
        return true;
    }
    let Some(rest) = data.strip_prefix("\x1b[") else {
        return false;
    };
    // Window/cell-size reports (`ESC[<n>;<n>t`) and cursor position reports
    // (`ESC[<row>;<col>R`, optionally paged `ESC[<row>;<col>;<page>R`).
    (rest.ends_with('t') || rest.ends_with('R'))
        && rest[..rest.len() - 1]
            .split(';')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Result a [`TuiInputListener`] returns to consume input or rewrite it before it reaches the
/// focused component (senpi's `{ consume?: boolean; data?: string } | void`).
#[derive(Debug, Clone, Default)]
pub struct TuiInputListenerResult {
    pub consume: bool,
    pub data: Option<String>,
}

pub type TuiInputListener = Box<dyn FnMut(&str) -> Option<TuiInputListenerResult>>;

/// One of the three reasons mouse tracking is force-disabled regardless of lease count
/// (senpi's `mouseBlockers` string-literal set).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseBlocker {
    Suspended,
    ExternalEditor,
    ShuttingDown,
}

/// CPR-calibrated mapping from absolute screen rows to committed-frame line indices (senpi's
/// `anchor` field). `kind: Unknown` means [`TuiBase::resolve_frame_line`] cannot answer until
/// the next successful calibration; `epoch`/`rows`/`columns` detect staleness from a resize or
/// placement change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MouseAnchorKind {
    Unknown,
    Cleared,
    Viewport,
    Cpr,
}

#[derive(Debug, Clone, Copy)]
pub struct MouseAnchor {
    pub kind: MouseAnchorKind,
    pub frame_top_screen_row: Option<i64>,
    pub epoch: u64,
    pub rows: u16,
    pub columns: u16,
}

impl Default for MouseAnchor {
    fn default() -> Self {
        Self {
            kind: MouseAnchorKind::Unknown,
            frame_top_screen_row: None,
            epoch: 0,
            rows: 0,
            columns: 0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MouseAnchorQueryContext {
    epoch: u64,
    rows: u16,
    columns: u16,
    hardware_cursor_row: usize,
    line_count: usize,
}

enum OverlayFocusResume {
    RestoreOverlay,
    FocusTarget(Option<Rc<RefCell<dyn Component>>>),
}

enum OverlayFocusRestore {
    Inactive,
    Eligible {
        overlay_component: Rc<RefCell<dyn Component>>,
    },
    Blocked {
        overlay_component: Rc<RefCell<dyn Component>>,
        blocked_by: Rc<RefCell<dyn Component>>,
        resume: OverlayFocusResume,
    },
}

impl Default for TuiBaseState {
    fn default() -> Self {
        Self {
            previous_lines: Vec::new(),
            previous_lines_bytes: 0,
            previous_raw_lines: Vec::new(),
            normalize_memo: std::collections::HashMap::new(),
            previous_kitty_image_ids: HashSet::new(),
            previous_image_rows: Vec::new(),
            previous_kitty_rows: Vec::new(),
            lines_generation: 0,
            previous_width: 0,
            previous_height: 0,
            focused_component: None,
            render_requested: false,
            render_due_at_ms: None,
            last_render_at_ms: 0,
            min_render_interval_ms: 16,
            input_render_pending: false,
            render_awaits_write_drain: false,
            cursor_row: 0,
            hardware_cursor_row: 0,
            show_hardware_cursor: crate::process_env::var("PI_HARDWARE_CURSOR").as_deref()
                == Some("1"),
            clear_on_shrink: crate::process_env::var("PI_CLEAR_ON_SHRINK").as_deref() == Some("1"),
            max_lines_rendered: 0,
            previous_viewport_top: 0,
            full_redraw_count: 0,
            mux_viewport_repaint_count: 0,
            scrollback_replay_count: 0,
            reset_render_state_pending: false,
            over_wide_crash_dump_written: false,
            stopped: false,
            last_cursor_visibility: None,
            previous_lines_painted: false,
            previous_lines_overlaid: false,
            hardware_cursor_col: None,
            title: None,
            pending_title: None,
            focus_order_counter: 0,
            overlay_stack: Vec::new(),
            rendered_overlay_layouts: Vec::new(),
            overlay_focus_restore: OverlayFocusRestore::Inactive,
            placement_epoch: 0,
            mouse_leases: std::collections::HashMap::new(),
            next_mouse_lease_token: 0,
            mouse_blockers: HashSet::new(),
            anchor: MouseAnchor::default(),
            mouse_committed_line_count: 0,
            mouse_anchor_pending: false,
            mouse_external_write_pending: false,
            pending_cursor_query: None,
            hold_scrollback_replay: false,
            release_hold_on_input: false,
            scrollback_stale: ScrollbackStale::None,
            held_stable_rows: Vec::new(),
            scrollback_catchup_pending: false,
            main_screen_kitty_cache: crate::main_screen_kitty_cache::MainScreenKittyCache::default(
            ),
        }
    }
}

impl TuiBaseState {
    /// The rows of the committed frame.
    pub fn previous_lines(&self) -> &[String] {
        &self.previous_lines
    }

    /// Replaces the whole committed frame.
    pub fn replace_previous_lines(&mut self, lines: Vec<String>) {
        self.previous_lines = lines;
        self.previous_lines_bytes = 0;
        self.index_rows_from(0);
    }

    /// Replaces one committed row in place. Panics if `row` is out of range.
    pub fn replace_previous_line(&mut self, row: usize, line: String) {
        self.release_line_bytes_from(row);
        self.previous_lines[row] = line;
        self.index_rows_from(row);
    }

    /// Drops the committed frame.
    pub fn clear_previous_lines(&mut self) {
        self.previous_lines.clear();
        self.previous_lines_bytes = 0;
        self.index_rows_from(0);
    }

    /// Takes rows `prefix..` out of the byte total before they are replaced.
    fn release_line_bytes_from(&mut self, prefix: usize) {
        let tail_bytes: usize = self.previous_lines[prefix..]
            .iter()
            .map(|line| frame_line_bytes(line))
            .sum();
        self.previous_lines_bytes = self.previous_lines_bytes.saturating_sub(tail_bytes);
    }

    /// Re-indexes rows `prefix..` of `previous_lines` after the cached rows before `prefix` were
    /// kept; `previous_lines_bytes` must already exclude the replaced tail.
    fn index_rows_from(&mut self, prefix: usize) {
        self.previous_image_rows.retain(|&row| row < prefix);
        self.previous_kitty_rows.retain(|(row, _)| *row < prefix);
        for (offset, line) in self.previous_lines[prefix..].iter().enumerate() {
            let row = prefix + offset;
            self.previous_lines_bytes += frame_line_bytes(line);
            if is_image_line(line) {
                self.previous_image_rows.push(row);
            }
            let ids = extract_kitty_image_ids(line);
            if !ids.is_empty() {
                self.previous_kitty_rows.push((row, ids));
            }
        }
        self.lines_generation = self.lines_generation.wrapping_add(1);
    }

    fn has_any_image_line(&self) -> bool {
        !self.previous_image_rows.is_empty()
    }

    fn is_overlay_visible(entry: &OverlayStackEntry, columns: u16, rows: u16) -> bool {
        if entry.hidden {
            return false;
        }
        match entry.options.as_ref().and_then(|o| o.visible.as_ref()) {
            Some(visible) => visible(columns, rows),
            None => true,
        }
    }

    fn topmost_visible_overlay_index(&self, columns: u16, rows: u16) -> Option<usize> {
        let mut topmost: Option<(usize, u64)> = None;
        for (index, overlay) in self.overlay_stack.iter().enumerate() {
            if overlay.options.as_ref().is_some_and(|o| o.non_capturing) {
                continue;
            }
            if !Self::is_overlay_visible(overlay, columns, rows) {
                continue;
            }
            if topmost.is_none_or(|(_, order)| overlay.focus_order > order) {
                topmost = Some((index, overlay.focus_order));
            }
        }
        topmost.map(|(index, _)| index)
    }

    fn clear_overlay_focus_restore_for(&mut self, component: &Rc<RefCell<dyn Component>>) {
        let clear = match &self.overlay_focus_restore {
            OverlayFocusRestore::Eligible { overlay_component }
            | OverlayFocusRestore::Blocked {
                overlay_component, ..
            } => Rc::ptr_eq(overlay_component, component),
            OverlayFocusRestore::Inactive => false,
        };
        if clear {
            self.overlay_focus_restore = OverlayFocusRestore::Inactive;
        }
    }

    fn retarget_overlay_pre_focus(
        &mut self,
        removed: &Rc<RefCell<dyn Component>>,
        removed_pre_focus: Option<Rc<RefCell<dyn Component>>>,
    ) {
        for overlay in &mut self.overlay_stack {
            if ptr_eq_opt(&overlay.pre_focus, removed) {
                overlay.pre_focus = removed_pre_focus.clone();
            }
        }
    }

    fn set_focus_component(&mut self, component: Option<Rc<RefCell<dyn Component>>>) {
        if let Some(previous) = &self.focused_component
            && previous.borrow().focusable_get().is_some()
        {
            previous.borrow_mut().focusable_set(false);
        }
        self.focused_component = component.clone();
        if let Some(next) = &component
            && next.borrow().focusable_get().is_some()
        {
            next.borrow_mut().focusable_set(true);
        }
    }

    fn hide_overlay_component(this: &Rc<RefCell<Self>>, component: &Rc<RefCell<dyn Component>>) {
        let mut state = this.borrow_mut();
        let Some(index) = state
            .overlay_stack
            .iter()
            .position(|entry| Rc::ptr_eq(&entry.component, component))
        else {
            return;
        };
        state.clear_overlay_focus_restore_for(component);
        let entry = state.overlay_stack.remove(index);
        state.retarget_overlay_pre_focus(component, entry.pre_focus.clone());
        let was_focused = state
            .focused_component
            .as_ref()
            .is_some_and(|f| Rc::ptr_eq(f, component));
        if was_focused {
            let fallback = state
                .topmost_visible_overlay_index(0, 0)
                .map(|i| Rc::clone(&state.overlay_stack[i].component))
                .or_else(|| entry.pre_focus.clone());
            state.set_focus_component(fallback);
        }
        state.render_requested = true;
        state.render_due_at_ms = Some(0);
    }

    fn set_overlay_hidden(
        this: &Rc<RefCell<Self>>,
        component: &Rc<RefCell<dyn Component>>,
        hidden: bool,
    ) {
        let mut state = this.borrow_mut();
        let Some(index) = state
            .overlay_stack
            .iter()
            .position(|entry| Rc::ptr_eq(&entry.component, component))
        else {
            return;
        };
        if state.overlay_stack[index].hidden == hidden {
            return;
        }
        state.overlay_stack[index].hidden = hidden;
        if hidden {
            state.clear_overlay_focus_restore_for(component);
            let was_focused = state
                .focused_component
                .as_ref()
                .is_some_and(|f| Rc::ptr_eq(f, component));
            if was_focused {
                let pre_focus = state.overlay_stack[index].pre_focus.clone();
                let fallback = state
                    .topmost_visible_overlay_index(0, 0)
                    .map(|i| Rc::clone(&state.overlay_stack[i].component))
                    .or(pre_focus);
                state.set_focus_component(fallback);
            }
        } else {
            let non_capturing = state.overlay_stack[index]
                .options
                .as_ref()
                .is_some_and(|o| o.non_capturing);
            if !non_capturing && TuiBaseState::is_overlay_visible(&state.overlay_stack[index], 0, 0)
            {
                state.focus_order_counter += 1;
                state.overlay_stack[index].focus_order = state.focus_order_counter;
                state.set_focus_component(Some(Rc::clone(component)));
                state.overlay_focus_restore = OverlayFocusRestore::Eligible {
                    overlay_component: Rc::clone(component),
                };
            }
        }
        state.render_requested = true;
        state.render_due_at_ms = Some(0);
    }

    fn overlay_hidden(this: &Rc<RefCell<Self>>, component: &Rc<RefCell<dyn Component>>) -> bool {
        this.borrow()
            .overlay_stack
            .iter()
            .find(|entry| Rc::ptr_eq(&entry.component, component))
            .is_some_and(|entry| entry.hidden)
    }

    fn focus_overlay(this: &Rc<RefCell<Self>>, component: &Rc<RefCell<dyn Component>>) {
        let mut state = this.borrow_mut();
        let Some(index) = state
            .overlay_stack
            .iter()
            .position(|entry| Rc::ptr_eq(&entry.component, component))
        else {
            return;
        };
        if !TuiBaseState::is_overlay_visible(&state.overlay_stack[index], 0, 0) {
            return;
        }
        state.focus_order_counter += 1;
        state.overlay_stack[index].focus_order = state.focus_order_counter;
        state.set_focus_component(Some(Rc::clone(component)));
        state.overlay_focus_restore = OverlayFocusRestore::Eligible {
            overlay_component: Rc::clone(component),
        };
        state.render_requested = true;
        state.render_due_at_ms = Some(0);
    }

    fn unfocus_overlay(
        this: &Rc<RefCell<Self>>,
        component: &Rc<RefCell<dyn Component>>,
        options: Option<OverlayUnfocusOptions>,
    ) {
        let mut state = this.borrow_mut();
        let Some(index) = state
            .overlay_stack
            .iter()
            .position(|entry| Rc::ptr_eq(&entry.component, component))
        else {
            return;
        };
        let is_focused = state
            .focused_component
            .as_ref()
            .is_some_and(|f| Rc::ptr_eq(f, component));
        let has_pending_restore = matches!(
            &state.overlay_focus_restore,
            OverlayFocusRestore::Eligible { overlay_component }
            | OverlayFocusRestore::Blocked { overlay_component, .. }
                if Rc::ptr_eq(overlay_component, &state.overlay_stack[index].component)
        );
        if !is_focused && !has_pending_restore {
            return;
        }

        let blocked_on_this_entry_focused_on_blocker = match &state.overlay_focus_restore {
            OverlayFocusRestore::Blocked {
                overlay_component,
                blocked_by,
                ..
            } => {
                Rc::ptr_eq(overlay_component, &state.overlay_stack[index].component)
                    && ptr_eq_opt(&state.focused_component, blocked_by)
            }
            _ => false,
        };
        if blocked_on_this_entry_focused_on_blocker {
            if let OverlayFocusRestore::Blocked { blocked_by, .. } = std::mem::replace(
                &mut state.overlay_focus_restore,
                OverlayFocusRestore::Inactive,
            ) && let Some(options) = options
            {
                state.overlay_focus_restore = OverlayFocusRestore::Blocked {
                    overlay_component: Rc::clone(&state.overlay_stack[index].component),
                    blocked_by,
                    resume: OverlayFocusResume::FocusTarget(options.target),
                };
            }
            state.render_requested = true;
            state.render_due_at_ms = Some(0);
            return;
        }

        state.clear_overlay_focus_restore_for(component);
        if is_focused || options.is_some() {
            let pre_focus = state.overlay_stack[index].pre_focus.clone();
            let topmost = state.topmost_visible_overlay_index(0, 0);
            let fallback_target = match topmost {
                Some(i) if !Rc::ptr_eq(&state.overlay_stack[i].component, component) => {
                    Some(Rc::clone(&state.overlay_stack[i].component))
                }
                _ => pre_focus,
            };
            let target = if options.is_some() {
                options.and_then(|o| o.target)
            } else {
                fallback_target
            };
            state.set_focus_component(target);
        }
        state.render_requested = true;
        state.render_due_at_ms = Some(0);
    }

    fn overlay_bounds(
        this: &Rc<RefCell<Self>>,
        component: &Rc<RefCell<dyn Component>>,
    ) -> Option<OverlayBounds> {
        this.borrow()
            .overlay_stack
            .iter()
            .find(|entry| Rc::ptr_eq(&entry.component, component))
            .and_then(|entry| entry.bounds)
    }
}

/// Base renderer shared by [`crate::tui_main_screen::TuiMainScreen`] and
/// [`crate::tui_alt_screen::TuiAltScreen`]. Owns the [`Container`] children (via
/// [`TuiBase::container`]), differential render loop, overlay stack, and keyboard focus.
#[derive(Debug, Clone)]
pub(crate) struct ExitScreen {
    pub mouse: String,
    pub leave: String,
}

pub struct TuiBase {
    container: Container,
    pub state: Rc<RefCell<TuiBaseState>>,
    pub on_debug: Option<Box<dyn FnMut()>>,
    input_listeners: Vec<(u64, TuiInputListener)>,
    next_input_listener_id: u64,
    /// Overrides [`TuiBase`]'s mounted-roots concept (senpi's `getMountedRoots` protected
    /// override); `None` uses `self.container.children`. [`crate::tui_alt_screen::TuiAltScreen`]
    /// sets this to its single layout root once one is assigned - there is no virtual dispatch
    /// from `TuiBase` back onto a subclass override in this port.
    mounted_roots_override: Option<Vec<Rc<RefCell<dyn Component>>>>,
    /// senpi's `mode !== "fullscreen"` guard: main-screen renderers consume tmux focus events to
    /// refresh capabilities; the alt screen owns focus reports itself and clears this.
    pub(crate) consume_tmux_focus_events: bool,
    terminal_color_scheme_notifications_enabled: bool,
    terminal_color_scheme_listeners: Vec<(u64, TerminalColorSchemeListener)>,
    next_terminal_color_scheme_listener_id: u64,
    pending_terminal_colors_queries: Vec<PendingTerminalColorsQuery>,
    pending_terminal_color_scheme_queries: Vec<PendingTerminalQuery<Option<TerminalColorScheme>>>,
    /// senpi's `pendingKittyGraphicsProbe`: the in-flight probe's image id and timeout start.
    pending_kitty_graphics_probe: Option<PendingKittyGraphicsProbe>,
    /// Set when a successful probe needs the cell-size query written; flushed by the next render
    /// because input handling has no terminal handle.
    cell_size_query_pending: bool,
    /// senpi's `#muxDetector` (`TuiConstructorOptions.muxDetector`, default
    /// [`crate::mux::is_multiplexer_session`]).
    mux_detector: Box<dyn Fn() -> bool>,
    /// senpi `logDirectory`: directory for debug/crash logs (`PI_DEBUG_REDRAW`, render errors),
    /// defaulting to `~/.senpi/agent`.
    log_directory: std::path::PathBuf,
    staged_raw_tail: Option<(usize, Vec<String>)>,
    program_status: Option<ProgramStatusRecord>,
    focus_reporting: bool,
    /// Main-screen renderers own the terminal's Kitty history while started, so image
    /// components render virtual placeholders there and direct placements everywhere else.
    pub(crate) regular_mode: bool,
    release_regular_images: Option<crate::terminal_image::RegularImagesGuard>,
    /// senpi `#resized`: what a multiplexer answered for the resize being painted.
    resized: Option<ResizedPane>,
    /// senpi `#resizedPending`: the in-flight resize query, polled on the next render.
    resized_pending: Option<PendingResizedRender>,
    /// senpi `#frameMarks`: marks of the last frames, kept where the pane can be read.
    frame_marks: Vec<FrameMark>,
    /// senpi `#muxLeft`: rows left to the multiplexer that a pane pulling them back can show again.
    mux_left: MuxLeft,
    mux_live_start: usize,
    pub(crate) exit_screen: Option<ExitScreen>,
    mouse_write_unsubscribe: Option<Box<dyn FnOnce()>>,
    mouse_external_write_signal: Option<Arc<AtomicBool>>,
}

/// What a multiplexer answers after a resize.
#[derive(Default)]
struct ResizedPane {
    cursor: Option<ScreenPosition>,
    text: Option<PaneText>,
}

/// One resize query in flight; polled by [`TuiBase::advance_resized_render`].
struct PendingResizedRender {
    columns: u16,
    rows: u16,
    attempt: usize,
    ticket: Option<ResizedCursorTicket>,
    next_attempt_at_ms: u64,
}

#[derive(Clone, Copy, Default)]
struct MuxLeft {
    width: usize,
    count: usize,
}

const PANE_SIZE_WAIT_MS: u64 = 40;
const PANE_SIZE_ATTEMPTS: usize = 8;

struct PendingKittyGraphicsProbe {
    image_id: u32,
    started: std::time::Instant,
}

/// senpi `#programStatus`: the OSC 7501 report last written while a status is active; `None`
/// once cleared. Only the sanitized sequence and whether a new prompt clears it (`working` /
/// `blocked`) are kept.
struct ProgramStatusRecord {
    sequence: String,
    transient: bool,
}

const OSC133_PROMPT_START: &str = "\x1b]133;A";

/// senpi's `/\x1b\]133;A(?:\x07|\x1b\\)/`: a written frame starts a prompt on any row.
fn has_osc133_prompt_start(buffer: &str) -> bool {
    let mut rest = buffer;
    while let Some(index) = rest.find(OSC133_PROMPT_START) {
        let tail = &rest[index + OSC133_PROMPT_START.len()..];
        if tail.starts_with('\x07') || tail.starts_with("\x1b\\") {
            return true;
        }
        rest = tail;
    }
    false
}

/// senpi's `onLateReply`: receives the replies when the query completes after its timeout.
pub type TerminalColorsLateReply = Box<dyn FnMut(crate::terminal_colors::TerminalColors)>;

struct PendingTerminalColorsQuery {
    ticket: TerminalQueryTicket<crate::terminal_colors::TerminalColors>,
    deadline_ms: u64,
    colors: crate::terminal_colors::TerminalColors,
    replied: std::collections::HashSet<String>,
    /// Set once the timeout settled the ticket; later replies go to `on_late_reply`.
    timed_out: bool,
    /// Unset once the query completed; later replies are ignored until DA1.
    completed: bool,
    on_late_reply: Option<TerminalColorsLateReply>,
}

impl PendingTerminalColorsQuery {
    /// senpi's `terminalColorQueryResult`: the palette is only kept when all 16 replied.
    fn result(&self) -> crate::terminal_colors::TerminalColors {
        let mut colors = self.colors.clone();
        if colors.palette.iter().any(Option::is_none) {
            colors.palette = Vec::new();
        }
        colors
    }

    /// senpi's `completeTerminalColorQuery`.
    fn complete(&mut self) {
        if self.completed {
            return;
        }
        self.completed = true;
        let result = self.result();
        if self.timed_out {
            if let Some(late) = self.on_late_reply.as_mut() {
                late(result);
            }
        } else {
            self.ticket.settle(result);
        }
    }
}

impl TuiBase {
    /// Replace the held frame and update its byte total; when `unchanged_prefix` is positive and
    /// re-summing the changed tails touches fewer lines than a full scan, adjust the held total.
    pub(crate) fn set_previous_lines(
        state: &mut TuiBaseState,
        lines: Vec<String>,
        unchanged_prefix: usize,
    ) {
        let prev_len = state.previous_lines.len();
        let prefix = unchanged_prefix.min(prev_len).min(lines.len());
        if prefix == 0 {
            state.previous_lines_bytes = 0;
        } else {
            state.release_line_bytes_from(prefix);
        }
        state.previous_lines = lines;
        state.index_rows_from(prefix);
        state.previous_lines_painted = true;
        state.previous_lines_overlaid = !state.overlay_stack.is_empty();
    }

    pub fn previous_lines_bytes(&self) -> usize {
        self.state.borrow().previous_lines_bytes
    }

    /// UTF-16 byte estimate of the committed frame (see `frame_line_bytes`), kept incrementally.
    pub fn previous_lines_utf16_bytes(&self) -> usize {
        self.previous_lines_bytes()
    }

    /// Advances whenever the committed frame's lines change.
    pub fn lines_generation(&self) -> u64 {
        self.state.borrow().lines_generation
    }

    /// Announces that the root's next render equals the committed frame's first `prefix_len`
    /// rows followed by `tail_raw`, so the next regular-mode frame can diff only that tail
    /// instead of re-rendering and rescanning the whole history.
    pub fn stage_raw_tail_update(&mut self, prefix_len: usize, tail_raw: Vec<String>) {
        self.staged_raw_tail = Some((prefix_len, tail_raw));
    }

    pub fn clear_staged_raw_tail(&mut self) {
        self.staged_raw_tail = None;
    }

    pub fn new() -> Self {
        Self {
            container: Container::new(),
            state: Rc::new(RefCell::new(TuiBaseState::default())),
            on_debug: None,
            input_listeners: Vec::new(),
            next_input_listener_id: 0,
            mounted_roots_override: None,
            consume_tmux_focus_events: true,
            terminal_color_scheme_notifications_enabled: false,
            terminal_color_scheme_listeners: Vec::new(),
            next_terminal_color_scheme_listener_id: 0,
            pending_terminal_colors_queries: Vec::new(),
            pending_terminal_color_scheme_queries: Vec::new(),
            pending_kitty_graphics_probe: None,
            cell_size_query_pending: false,
            mux_detector: Box::new(crate::mux::is_multiplexer_session),
            log_directory: default_diagnostic_log_directory(),
            staged_raw_tail: None,
            program_status: None,
            focus_reporting: false,
            regular_mode: false,
            release_regular_images: None,
            resized: None,
            resized_pending: None,
            frame_marks: Vec::new(),
            mux_left: MuxLeft::default(),
            mux_live_start: 0,
            exit_screen: None,
            mouse_write_unsubscribe: None,
            mouse_external_write_signal: None,
        }
    }

    /// senpi's `logDirectory` constructor argument: the host-resolved log directory, also
    /// published for module-scope render containment (`renderErrorLogDirectory`).
    pub fn set_log_directory(&mut self, log_directory: std::path::PathBuf) {
        *RENDER_ERROR_LOG_DIRECTORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(log_directory.clone());
        self.log_directory = log_directory;
    }

    /// senpi `doRender`'s `logRedraw` (`PI_DEBUG_REDRAW=1`): append each full-render reason to
    /// `<logDirectory>/pi-debug.log`.
    fn log_redraw(&self, reason: &str, new_lines_len: usize, height: usize) {
        if crate::process_env::var("PI_DEBUG_REDRAW").as_deref() != Some("1") {
            return;
        }
        let previous_lines_len = self.state.borrow().previous_lines.len();
        let log_path = self.log_directory.join("pi-debug.log");
        let msg = format!(
            "[{}] fullRender: {reason} (prev={previous_lines_len}, new={new_lines_len}, height={height})\n",
            diagnostic_timestamp(),
        );
        append_render_error_log_best_effort(&log_path, &msg);
    }

    /// senpi's `muxDetector` constructor option: overrides multiplexer detection for the
    /// scrollback-preserving render policy.
    pub fn set_mux_detector(&mut self, detector: Box<dyn Fn() -> bool>) {
        self.mux_detector = detector;
    }

    /// senpi `setProgramStatus`: write an OSC 7501 state change immediately and retain only the
    /// sanitized report, so a transcript frame or a renderer switch can restore it without
    /// publishing an unchanged status twice.
    pub fn set_program_status(
        &mut self,
        status: Option<&ProgramStatus>,
        app: Option<&str>,
        terminal: &mut dyn Terminal,
    ) {
        if status.is_none() && self.program_status.is_none() {
            return;
        }
        let sequence = encode_program_status(status, app);
        if self
            .program_status
            .as_ref()
            .is_some_and(|record| record.sequence == sequence)
        {
            return;
        }
        terminal.write(&sequence);
        self.program_status = status.map(|status| ProgramStatusRecord {
            sequence,
            transient: matches!(
                status.state,
                ProgramStatusState::Working | ProgramStatusState::Blocked
            ),
        });
    }

    /// A renderer switch in the same session keeps the terminal's status without publishing it
    /// again (senpi `nextUi.takeProgramStatusFrom(previousUi)`).
    pub fn take_program_status_from(&mut self, previous: &mut TuiBase) {
        if std::ptr::eq(self, previous) {
            return;
        }
        self.program_status = previous.program_status.take();
    }

    /// senpi `frameReports`: OSC 133 A clears working and blocked, so a frame that writes a
    /// prompt start restores the transient status once after the last row.
    pub(crate) fn frame_reports(&self, buffer: &str) -> String {
        match &self.program_status {
            Some(record) if record.transient && has_osc133_prompt_start(buffer) => {
                record.sequence.clone()
            }
            _ => String::new(),
        }
    }

    /// The renderer-state half of senpi's `start()` that precedes `beforeTerminalStart`.
    pub fn prepare_start(&mut self) {
        let mut state = self.state.borrow_mut();
        state.stopped = false;
        state.render_requested = false;
        state.input_render_pending = false;
        state.render_awaits_write_drain = false;
        state.last_cursor_visibility = None;
        state.hardware_cursor_col = None;
    }

    /// The output half of senpi's `start()` that follows `terminal.start(...)`: tmux focus
    /// reporting, hidden cursor, color-scheme notifications, the cell-size query, and a render.
    pub fn after_terminal_start(&mut self, terminal: &mut dyn Terminal) {
        if in_tmux() {
            terminal.write(crate::tmux_focus::ENABLE_FOCUS_REPORTING);
            self.focus_reporting = true;
        }
        self.set_cursor_visibility(false, terminal);
        if self.terminal_color_scheme_notifications_enabled {
            terminal.write(ENABLE_TERMINAL_COLOR_SCHEME_NOTIFICATIONS);
        }
        if self.regular_mode {
            self.release_regular_images
                .get_or_insert_with(crate::terminal_image::activate_regular_images);
        }
        self.query_cell_size(terminal);
        self.probe_kitty_graphics(terminal);
        self.request_render(false, 0);
    }

    /// senpi's `probeKittyGraphics`: terminals whose environment says nothing about image
    /// support are asked directly; the answer or a timeout latches the result.
    fn probe_kitty_graphics(&mut self, terminal: &mut dyn Terminal) {
        if self.pending_kitty_graphics_probe.is_some() {
            return;
        }
        if crate::terminal_image::get_capabilities().image_probe
            != Some(crate::terminal_capabilities::ImageProbe::Kitty)
        {
            return;
        }
        let image_id = crate::terminal_image::allocate_image_id();
        self.pending_kitty_graphics_probe = Some(PendingKittyGraphicsProbe {
            image_id,
            started: std::time::Instant::now(),
        });
        terminal.write(&crate::kitty_graphics_probe::build_kitty_graphics_query(
            image_id,
        ));
    }

    /// senpi's `consumeKittyGraphicsProbeResponse`.
    fn consume_kitty_graphics_probe_response(&mut self, data: &str) -> bool {
        let Some(probe) = &self.pending_kitty_graphics_probe else {
            return false;
        };
        let Some(outcome) =
            crate::kitty_graphics_probe::parse_kitty_graphics_probe_response(data, probe.image_id)
        else {
            return false;
        };
        self.resolve_kitty_graphics_probe(
            outcome == crate::kitty_graphics_probe::KittyGraphicsProbeOutcome::Ok,
        );
        true
    }

    /// senpi's `resolveKittyGraphicsProbe`.
    fn resolve_kitty_graphics_probe(&mut self, supported: bool) {
        if self.pending_kitty_graphics_probe.take().is_none() {
            return;
        }
        crate::terminal_image::set_probed_image_protocol(
            supported.then_some(crate::terminal_capabilities::ImageProtocol::Kitty),
        );
        if self.state.borrow().stopped {
            return;
        }
        if supported {
            self.cell_size_query_pending = true;
        }
        self.invalidate();
        self.request_render(false, 0);
    }

    /// senpi's `#setCursorVisibility`.
    fn set_cursor_visibility(&mut self, visible: bool, terminal: &mut dyn Terminal) {
        {
            let mut state = self.state.borrow_mut();
            if state.last_cursor_visibility == Some(visible) {
                return;
            }
            state.last_cursor_visibility = Some(visible);
        }
        if visible {
            terminal.show_cursor();
        } else {
            terminal.hide_cursor();
        }
    }

    /// senpi's `queryCellSize`: only terminals with an image protocol need the pixel cell size.
    fn query_cell_size(&mut self, terminal: &mut dyn Terminal) {
        if crate::terminal_image::get_capabilities().images.is_none() {
            return;
        }
        terminal.write(QUERY_CELL_SIZE);
    }

    /// senpi `setTitle`: sets the terminal window title. A started TUI writes it with the render this requests:
    /// inside that frame's synchronized update, or alone when the render writes no frame. A title replaced before
    /// that render is never written, and one equal to the title the terminal already shows is not written again. A
    /// stopped TUI writes at once.
    pub fn set_title(&mut self, terminal: &mut dyn Terminal, title: &str, now_ms: u64) {
        if self.state.borrow().stopped {
            terminal.set_title(title);
            return;
        }
        let changed = {
            let mut state = self.state.borrow_mut();
            let changed = state.title.as_deref() != Some(title);
            state.pending_title = changed.then(|| title.to_owned());
            changed
        };
        if changed {
            self.request_render(false, now_ms);
        }
    }

    /// senpi `takePendingTitle`: the pending title as OSC 0 for the frame being written, counted as written from
    /// here on; "" when none is pending.
    pub(crate) fn take_pending_title(&mut self) -> String {
        let mut state = self.state.borrow_mut();
        let Some(title) = state.pending_title.take() else {
            return String::new();
        };
        let sequence = crate::terminal::terminal_title_sequence(&title);
        state.title = Some(title);
        sequence
    }

    /// senpi `#writePendingTitle`: writes a pending title on its own, after a render that wrote no frame to carry it
    /// and at `stop`.
    pub(crate) fn write_pending_title(&mut self, terminal: &mut dyn Terminal) {
        let title = {
            let mut state = self.state.borrow_mut();
            let Some(title) = state.pending_title.take() else {
                return;
            };
            state.title = Some(title.clone());
            title
        };
        terminal.set_title(&title);
    }

    /// The title step of senpi's `stop()`: no frame follows to carry a pending title, so it goes out first, where an
    /// immediate write would have been. Once stopped, another program may set the title, so the next one is written
    /// even if it repeats the last.
    pub fn settle_title_for_stop(&mut self, terminal: &mut dyn Terminal) {
        self.write_pending_title(terminal);
        self.state.borrow_mut().title = None;
    }

    /// The part of senpi's `stop()` that precedes `beforeTerminalStop`.
    pub fn begin_stop(&mut self, terminal: &mut dyn Terminal) {
        self.release_regular_images = None;
        self.settle_title_for_stop(terminal);
        {
            let mut state = self.state.borrow_mut();
            state.stopped = true;
            state.held_stable_rows.clear();
            state.render_requested = false;
            state.input_render_pending = false;
            state.render_awaits_write_drain = false;
            state.render_due_at_ms = None;
        }
        // Clears the probe timer without resolving the latch.
        self.pending_kitty_graphics_probe = None;
        self.cell_size_query_pending = false;
        if self.terminal_color_scheme_notifications_enabled {
            terminal.write(DISABLE_TERMINAL_COLOR_SCHEME_NOTIFICATIONS);
        }
    }

    /// The part of senpi's `stop()` between `beforeTerminalStop` and `terminal.stop()`: drop
    /// mouse leases, move the cursor below the last frame (unless another renderer keeps the
    /// screen), show the cursor, and disable tmux focus reporting.
    pub fn finish_stop_output(&mut self, terminal: &mut dyn Terminal, preserve_screen: bool) {
        self.reset_mouse_capture_state();
        let (line_count, hardware_cursor_row, cursor_hidden) = {
            let state = self.state.borrow();
            (
                state.previous_lines.len(),
                state.hardware_cursor_row,
                state.last_cursor_visibility == Some(false),
            )
        };
        if !preserve_screen && line_count > 0 {
            if cursor_hidden {
                terminal.write(" ");
            }
            let line_diff = line_count as i64 - hardware_cursor_row as i64;
            if line_diff > 0 {
                terminal.write(&format!("\x1b[{line_diff}B"));
            } else if line_diff < 0 {
                terminal.write(&format!("\x1b[{}A", -line_diff));
            }
            terminal.write("\r\n");
        }
        self.state.borrow_mut().last_cursor_visibility = None;
        self.set_cursor_visibility(true, terminal);
        if self.focus_reporting {
            terminal.write(crate::tmux_focus::DISABLE_FOCUS_REPORTING);
            self.focus_reporting = false;
        }
    }

    /// senpi's synchronous process-exit handler: release active terminal modes and leave the
    /// fullscreen screen behind without replaying the transcript.
    pub fn restore_on_exit(&mut self, terminal: &mut dyn Terminal) {
        let screen = self.exit_screen.clone();
        let (owns_frame, stopped) = {
            let state = self.state.borrow();
            (
                screen.is_some() || state.last_cursor_visibility.is_some(),
                state.stopped,
            )
        };
        let mut before = if owns_frame {
            "\x1b[?2026l\x1b[?7h".to_string()
        } else {
            String::new()
        };
        if let Some(screen) = &screen {
            before.push_str(&screen.mouse);
        } else if self.regular_mode && self.mouse_capture_enabled() {
            before.push_str("\x1b[?1000l\x1b[?1006l");
        }
        let screen_has_mouse = screen
            .as_ref()
            .is_some_and(|screen| !screen.mouse.is_empty());
        if self.focus_reporting && !screen_has_mouse {
            before.push_str(crate::tmux_focus::DISABLE_FOCUS_REPORTING);
        }
        if self.terminal_color_scheme_notifications_enabled && !stopped {
            before.push_str("\x1b[?2031l");
        }
        let after = if owns_frame {
            format!(
                "{}\x1b[?25h",
                screen.as_ref().map_or("", |screen| screen.leave.as_str())
            )
        } else {
            String::new()
        };
        terminal.restore_on_exit(&before, &after);
    }

    /// senpi's `resetMouseCaptureState`.
    fn reset_mouse_capture_state(&mut self) {
        if let Some(unsubscribe) = self.mouse_write_unsubscribe.take() {
            unsubscribe();
        }
        self.mouse_external_write_signal = None;
        let mut state = self.state.borrow_mut();
        state.mouse_leases.clear();
        state.mouse_blockers.clear();
        state.placement_epoch += 1;
    }

    /// senpi's `acquireMouseCapture` external-write subscription: any write that bypasses the
    /// frame displaces the tracked rows, so the next main-screen frame appends below it.
    fn subscribe_mouse_external_writes(&mut self, terminal: &mut dyn Terminal) {
        if self.mouse_write_unsubscribe.is_some() {
            return;
        }
        let signal = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&signal);
        if let Some(unsubscribe) = terminal.observe_external_writes(Arc::new(move || {
            flag.store(true, Ordering::SeqCst);
        })) {
            self.mouse_write_unsubscribe = Some(unsubscribe);
            self.mouse_external_write_signal = Some(signal);
        }
    }

    /// Moves an observed external write from the terminal listener into renderer state. The
    /// listener runs on the terminal's thread, so `TuiBase` cannot be captured by it directly.
    pub(crate) fn sync_mouse_external_write(&mut self) {
        let Some(signal) = &self.mouse_external_write_signal else {
            return;
        };
        if !signal.swap(false, Ordering::SeqCst) {
            return;
        }
        let mut state = self.state.borrow_mut();
        state.placement_epoch += 1;
        state.mouse_external_write_pending = true;
    }

    /// senpi's `onTerminalColorSchemeChange`; returns the id for
    /// [`TuiBase::remove_terminal_color_scheme_listener`].
    pub fn on_terminal_color_scheme_change(
        &mut self,
        listener: TerminalColorSchemeListener,
    ) -> u64 {
        let id = self.next_terminal_color_scheme_listener_id;
        self.next_terminal_color_scheme_listener_id += 1;
        self.terminal_color_scheme_listeners.push((id, listener));
        id
    }

    pub fn remove_terminal_color_scheme_listener(&mut self, id: u64) {
        self.terminal_color_scheme_listeners
            .retain(|(listener_id, _)| *listener_id != id);
    }

    /// senpi's `setTerminalColorSchemeNotifications` (`CSI ? 2031 h/l`).
    pub fn set_terminal_color_scheme_notifications(
        &mut self,
        enabled: bool,
        terminal: &mut dyn Terminal,
    ) {
        if self.terminal_color_scheme_notifications_enabled == enabled {
            return;
        }
        self.terminal_color_scheme_notifications_enabled = enabled;
        if !self.state.borrow().stopped {
            terminal.write(if enabled {
                ENABLE_TERMINAL_COLOR_SCHEME_NOTIFICATIONS
            } else {
                DISABLE_TERMINAL_COLOR_SCHEME_NOTIFICATIONS
            });
        }
    }

    /// senpi's `queryTerminalColors`: OSC 10, OSC 11 and OSC 4 (0-15) plus a DA1 sentinel in one
    /// write. The ticket settles on DA1 or once every color replied, or with the replies so far once
    /// `now_ms + timeout_ms` passes in [`TuiBase::poll_terminal_queries`]. `palette` is empty unless
    /// all 16 colors replied.
    pub fn query_terminal_colors(
        &mut self,
        terminal: &mut dyn Terminal,
        timeout_ms: u64,
        now_ms: u64,
    ) -> TerminalQueryTicket<crate::terminal_colors::TerminalColors> {
        self.query_terminal_colors_with_late_reply(terminal, timeout_ms, now_ms, None)
    }

    /// [`TuiBase::query_terminal_colors`] with senpi's `onLateReply`.
    pub fn query_terminal_colors_with_late_reply(
        &mut self,
        terminal: &mut dyn Terminal,
        timeout_ms: u64,
        now_ms: u64,
        on_late_reply: Option<TerminalColorsLateReply>,
    ) -> TerminalQueryTicket<crate::terminal_colors::TerminalColors> {
        let ticket = TerminalQueryTicket::pending();
        self.pending_terminal_colors_queries
            .push(PendingTerminalColorsQuery {
                ticket: ticket.clone(),
                deadline_ms: now_ms.saturating_add(timeout_ms),
                colors: crate::terminal_colors::TerminalColors {
                    palette: vec![None; 16],
                    ..Default::default()
                },
                replied: HashSet::new(),
                timed_out: false,
                completed: false,
                on_late_reply,
            });
        let mut query = String::from("\x1b]10;?\x07\x1b]11;?\x07");
        for index in 0..16 {
            query.push_str(&format!("\x1b]4;{index};?\x07"));
        }
        query.push_str("\x1b[c");
        terminal.write(&query);
        ticket
    }

    pub fn terminal_colors_snapshot(&self) -> Option<crate::terminal_colors::TerminalColors> {
        self.pending_terminal_colors_queries
            .first()
            .map(|query| query.colors.clone())
    }

    /// senpi's `queryTerminalColorScheme` (DSR 996): settles with the next color-scheme report,
    /// or `None` on timeout.
    pub fn query_terminal_color_scheme(
        &mut self,
        terminal: &mut dyn Terminal,
        timeout_ms: u64,
        now_ms: u64,
    ) -> TerminalQueryTicket<Option<TerminalColorScheme>> {
        let ticket = TerminalQueryTicket::pending();
        self.pending_terminal_color_scheme_queries
            .push(PendingTerminalQuery {
                ticket: ticket.clone(),
                deadline_ms: now_ms.saturating_add(timeout_ms),
            });
        terminal.write(QUERY_TERMINAL_COLOR_SCHEME);
        ticket
    }

    /// Settles every terminal query whose timeout has passed (senpi's per-query `setTimeout`);
    /// call once per driver loop iteration.
    pub fn poll_terminal_queries(&mut self, now_ms: u64) {
        if self
            .pending_kitty_graphics_probe
            .as_ref()
            .is_some_and(|probe| {
                probe.started.elapsed()
                    >= std::time::Duration::from_millis(
                        crate::kitty_graphics_probe::KITTY_GRAPHICS_PROBE_TIMEOUT_MS,
                    )
            })
        {
            self.resolve_kitty_graphics_probe(false);
        }
        // A timed-out query resolves with the replies so far and stays queued so its late
        // replies are consumed (and reported) until its DA1 arrives.
        for query in &mut self.pending_terminal_colors_queries {
            if !query.timed_out && !query.completed && query.deadline_ms <= now_ms {
                query.timed_out = true;
                query.ticket.settle(query.result());
            }
        }
        self.pending_terminal_color_scheme_queries.retain(|query| {
            if query.deadline_ms <= now_ms {
                query.ticket.settle(None);
                return false;
            }
            true
        });
    }

    /// Consumes the next matching OSC color response or DA1 terminator.
    fn consume_terminal_color_response(&mut self, data: &str) -> bool {
        let Some(query) = self.pending_terminal_colors_queries.first_mut() else {
            return false;
        };
        if is_terminal_color_da1(data) {
            let mut query = self.pending_terminal_colors_queries.remove(0);
            query.complete();
            return true;
        }
        let Some(response) = parse_osc_color_response(data) else {
            return false;
        };
        let (key, slot) = match response.target {
            crate::terminal_colors::OscColorTarget::Foreground => ("foreground".to_string(), 0),
            crate::terminal_colors::OscColorTarget::Background => ("background".to_string(), 1),
            crate::terminal_colors::OscColorTarget::Palette(index) if index < 16 => {
                (index.to_string(), usize::from(index) + 2)
            }
            crate::terminal_colors::OscColorTarget::Palette(_) => return true,
        };
        if query.completed || !query.replied.insert(key) {
            return true;
        }
        match slot {
            0 => query.colors.foreground = response.rgb,
            1 => query.colors.background = response.rgb,
            _ => query.colors.palette[slot - 2] = response.rgb,
        }
        if query.replied.len() == 18 {
            query.complete();
        }
        true
    }

    /// senpi's `consumeTerminalColorSchemeReport`.
    fn consume_terminal_color_scheme_report(&mut self, data: &str) -> bool {
        let Some(scheme) = parse_terminal_color_scheme_report(data) else {
            return false;
        };
        for query in self.pending_terminal_color_scheme_queries.drain(..) {
            query.ticket.settle(Some(scheme));
        }
        for (_, listener) in &mut self.terminal_color_scheme_listeners {
            listener(scheme);
        }
        true
    }

    /// senpi's `consumeCellSizeResponse`.
    fn consume_cell_size_response(&mut self, data: &str) -> bool {
        let Some((height_px, width_px)) = parse_cell_size_response(data) else {
            return false;
        };
        if height_px == 0 || width_px == 0 {
            return true;
        }
        crate::terminal_image::set_cell_dimensions(crate::terminal_capabilities::CellDimensions {
            width_px,
            height_px,
        });
        self.invalidate();
        self.request_render(false, 0);
        true
    }

    /// Renders the mounted roots (senpi's `TuiBase.render`); the alt screen needs it for its
    /// `afterTerminalStop` hand-back to the main screen.
    pub(crate) fn render_mounted(&mut self, width: usize) -> Vec<String> {
        match self.mounted_roots_override.clone() {
            Some(roots) => {
                let mut lines = Vec::new();
                for root in roots {
                    lines.extend(root.borrow_mut().render(width));
                }
                lines
            }
            None => self.container.render(width),
        }
    }

    /// Sets the mounted-roots override (senpi's `getMountedRoots` protected override).
    pub fn set_mounted_roots_override(&mut self, roots: Option<Vec<Rc<RefCell<dyn Component>>>>) {
        self.mounted_roots_override = roots;
    }

    fn mounted_roots(&self) -> Vec<Rc<RefCell<dyn Component>>> {
        self.mounted_roots_override
            .clone()
            .unwrap_or_else(|| self.container.children.clone())
    }

    /// Registers a listener invoked with every input chunk before it reaches the focused
    /// component; returns the id to pass to [`TuiBase::remove_input_listener`].
    pub fn add_input_listener(&mut self, listener: TuiInputListener) -> u64 {
        let id = self.next_input_listener_id;
        self.next_input_listener_id += 1;
        self.input_listeners.push((id, listener));
        id
    }

    pub fn remove_input_listener(&mut self, id: u64) {
        self.input_listeners
            .retain(|(listener_id, _)| *listener_id != id);
    }

    pub fn children(&self) -> &[Rc<RefCell<dyn Component>>] {
        &self.container.children
    }

    pub fn add_child(&mut self, component: Rc<RefCell<dyn Component>>) {
        self.container.add_child(component);
    }

    pub fn remove_child(&mut self, component: &Rc<RefCell<dyn Component>>) {
        self.container.remove_child(component);
    }

    pub fn detach_child(&mut self, component: &Rc<RefCell<dyn Component>>) {
        self.container.detach_child(component);
    }

    pub fn clear(&mut self) {
        self.container.clear();
    }

    pub fn get_focused_component(&self) -> Option<Rc<RefCell<dyn Component>>> {
        self.state.borrow().focused_component.clone()
    }

    pub fn set_focus(&mut self, component: Option<Rc<RefCell<dyn Component>>>) {
        self.set_focus_internal(component, OverlayFocusRestorePolicy::Clear);
    }

    fn set_focus_internal(
        &mut self,
        component: Option<Rc<RefCell<dyn Component>>>,
        overlay_focus_restore: OverlayFocusRestorePolicy,
    ) {
        let mut state = self.state.borrow_mut();
        let previous_focus = state.focused_component.clone();
        let mut next_focus = component;

        let previous_focused_overlay_index = previous_focus.as_ref().and_then(|previous| {
            state.overlay_stack.iter().position(|entry| {
                Rc::ptr_eq(&entry.component, previous)
                    && TuiBaseState::is_overlay_visible(entry, 0, 0)
            })
        });
        let next_focus_is_overlay = next_focus.as_ref().is_some_and(|next| {
            state
                .overlay_stack
                .iter()
                .any(|entry| Rc::ptr_eq(&entry.component, next))
        });

        if let Some(next) = next_focus.clone() {
            if !next_focus_is_overlay {
                let blocked_match = matches!(
                    &state.overlay_focus_restore,
                    OverlayFocusRestore::Blocked { blocked_by, .. }
                        if ptr_eq_opt(&previous_focus, blocked_by)
                );
                if blocked_match {
                    if let OverlayFocusRestore::Blocked {
                        overlay_component,
                        blocked_by,
                        resume,
                    } = std::mem::replace(
                        &mut state.overlay_focus_restore,
                        OverlayFocusRestore::Inactive,
                    ) {
                        let mounted = self.is_component_mounted_locked(&state, &blocked_by);
                        let resume_is_target = matches!(resume, OverlayFocusResume::FocusTarget(_));
                        if resume_is_target || !mounted {
                            next_focus = match resume {
                                OverlayFocusResume::RestoreOverlay => Some(overlay_component),
                                OverlayFocusResume::FocusTarget(target) => target,
                            };
                        } else {
                            state.overlay_focus_restore = OverlayFocusRestore::Blocked {
                                overlay_component,
                                blocked_by: next,
                                resume,
                            };
                        }
                    }
                } else if let Some(overlay_index) = previous_focused_overlay_index {
                    let is_current_restore_target = matches!(
                        &state.overlay_focus_restore,
                        OverlayFocusRestore::Eligible { overlay_component }
                        | OverlayFocusRestore::Blocked { overlay_component, .. }
                            if Rc::ptr_eq(overlay_component, &state.overlay_stack[overlay_index].component)
                    ) && !matches!(
                        &state.overlay_focus_restore,
                        OverlayFocusRestore::Inactive
                    );
                    let is_ancestor =
                        self.is_overlay_focus_ancestor_locked(&state, overlay_index, &next);
                    if is_current_restore_target && !is_ancestor {
                        state.overlay_focus_restore = OverlayFocusRestore::Blocked {
                            overlay_component: Rc::clone(
                                &state.overlay_stack[overlay_index].component,
                            ),
                            blocked_by: next,
                            resume: OverlayFocusResume::RestoreOverlay,
                        };
                    }
                }
            }
        } else {
            let blocked_match = matches!(
                &state.overlay_focus_restore,
                OverlayFocusRestore::Blocked { blocked_by, .. }
                    if ptr_eq_opt(&previous_focus, blocked_by)
            );
            if blocked_match {
                if let OverlayFocusRestore::Blocked {
                    overlay_component,
                    resume,
                    ..
                } = std::mem::replace(
                    &mut state.overlay_focus_restore,
                    OverlayFocusRestore::Inactive,
                ) {
                    next_focus = match resume {
                        OverlayFocusResume::RestoreOverlay => Some(overlay_component),
                        OverlayFocusResume::FocusTarget(target) => target,
                    };
                }
            } else if overlay_focus_restore == OverlayFocusRestorePolicy::Clear {
                state.overlay_focus_restore = OverlayFocusRestore::Inactive;
            }
        }

        state.set_focus_component(next_focus.clone());

        if let Some(next) = &next_focus
            && let Some(index) = state.overlay_stack.iter().position(|entry| {
                Rc::ptr_eq(&entry.component, next) && TuiBaseState::is_overlay_visible(entry, 0, 0)
            })
        {
            state.overlay_focus_restore = OverlayFocusRestore::Eligible {
                overlay_component: Rc::clone(&state.overlay_stack[index].component),
            };
        }
    }

    fn is_component_mounted_locked(
        &self,
        _state: &TuiBaseState,
        component: &Rc<RefCell<dyn Component>>,
    ) -> bool {
        self.mounted_roots()
            .iter()
            .any(|child| Self::contains_component(child, component))
    }

    fn contains_component(
        root: &Rc<RefCell<dyn Component>>,
        target: &Rc<RefCell<dyn Component>>,
    ) -> bool {
        if Rc::ptr_eq(root, target) {
            return true;
        }
        let root_ref = root.borrow();
        match root_ref.as_container() {
            Some(container) => container
                .children
                .iter()
                .any(|child| Self::contains_component(child, target)),
            None => false,
        }
    }

    /// Dispatch to the base container's children directly (senpi's `dispatchMouseEvent(this,
    /// event)` - `TuiBase extends Container` so `this` is itself the dispatched-to
    /// `Component`; here the base [`Container`] is unwrapped, so this returns the matched
    /// child's own [`TuiMouseDispatchResult`] via [`Container::dispatch_mouse_with_target`]
    /// instead of a handle to the base itself).
    pub fn dispatch_self_mouse_event(
        &mut self,
        event: &TuiMouseEvent,
    ) -> Option<TuiMouseDispatchResult> {
        self.container.dispatch_mouse_with_target(event)
    }

    /// Mounted roots plus every currently-rendered overlay's component (senpi's
    /// `getMouseLayoutRoots`): the set mouse dispatch and focus-target resolution walk.
    pub fn get_mouse_layout_roots(&self) -> Vec<Rc<RefCell<dyn Component>>> {
        let mut roots: Vec<Rc<RefCell<dyn Component>>> = self.mounted_roots();
        for layout in &self.state.borrow().rendered_overlay_layouts {
            roots.push(Rc::clone(&layout.entry_component));
        }
        roots
    }

    /// Keyboard focus owner for a clicked component: the overlay that owns it, else the
    /// component itself when it can receive keys, else the nearest surrounding component that
    /// can. `None` when nothing in that chain can - a mouse-only control that owned focus would
    /// swallow every later keystroke.
    pub fn resolve_mouse_focus_target(
        &self,
        component: &Rc<RefCell<dyn Component>>,
    ) -> Option<Rc<RefCell<dyn Component>>> {
        let state = self.state.borrow();
        for overlay in state.overlay_stack.iter().rev() {
            if TuiBaseState::is_overlay_visible(overlay, 0, 0)
                && Self::contains_component(&overlay.component, component)
            {
                return Some(Rc::clone(&overlay.component));
            }
        }
        drop(state);
        if can_receive_keys(component) {
            return Some(Rc::clone(component));
        }
        self.find_key_focus_owner(component)
    }

    /// Deepest mounted ancestor of `target` that can receive keys, excluding `target` itself.
    fn find_key_focus_owner(
        &self,
        target: &Rc<RefCell<dyn Component>>,
    ) -> Option<Rc<RefCell<dyn Component>>> {
        fn walk(
            node: &Rc<RefCell<dyn Component>>,
            target: &Rc<RefCell<dyn Component>>,
            path: &mut Vec<Rc<RefCell<dyn Component>>>,
        ) -> bool {
            path.push(Rc::clone(node));
            if Rc::ptr_eq(node, target) {
                return true;
            }
            let children = node.borrow().as_container().map(|c| c.children.clone());
            if let Some(children) = children {
                for child in &children {
                    if walk(child, target, path) {
                        return true;
                    }
                }
            }
            path.pop();
            false
        }

        for root in self.get_mouse_layout_roots() {
            let mut path = Vec::new();
            if !walk(&root, target, &mut path) {
                continue;
            }
            for candidate in path.iter().rev().skip(1) {
                if can_receive_keys(candidate) {
                    return Some(Rc::clone(candidate));
                }
            }
            return None;
        }
        None
    }

    /// Host-owned intent to enable mouse tracking; a replacement renderer starts with no
    /// leases. Returns `(lease_token, should_apply_tracking)`: the caller applies tracking
    /// itself (senpi dispatches through the `applyMouseTracking` virtual override, which this
    /// port cannot express as a plain callback without borrowing `self` twice - see
    /// `TuiMainScreen::acquire_mouse_capture`) using [`TuiBase::mouse_capture_enabled`], then
    /// calls [`TuiBase::calibrate_mouse_anchor`].
    pub fn acquire_mouse_capture(
        &mut self,
        reason: impl Into<String>,
        terminal: &mut dyn Terminal,
    ) -> (u64, bool) {
        let (token, first) = {
            let mut state = self.state.borrow_mut();
            let token = state.next_mouse_lease_token;
            state.next_mouse_lease_token += 1;
            state.mouse_leases.insert(token, reason.into());
            let first = state.mouse_leases.len() == 1;
            (token, first)
        };
        if first {
            self.subscribe_mouse_external_writes(terminal);
        }
        (token, first)
    }

    /// Returns whether the caller should now disable tracking (the lease pool became empty).
    pub fn release_mouse_capture(&mut self, token: u64) -> bool {
        let mut state = self.state.borrow_mut();
        let removed = state.mouse_leases.remove(&token).is_some();
        removed && state.mouse_leases.is_empty()
    }

    pub fn mouse_capture_enabled(&self) -> bool {
        let state = self.state.borrow();
        !state.mouse_leases.is_empty() && state.mouse_blockers.is_empty()
    }

    /// Returns whether tracking state actually changed (the caller re-applies tracking using
    /// [`TuiBase::mouse_capture_enabled`] when it did).
    pub fn set_mouse_blocker(&mut self, name: MouseBlocker, on: bool) -> bool {
        let mut state = self.state.borrow_mut();
        let had = state.mouse_blockers.contains(&name);
        if had == on {
            return false;
        }
        if on {
            state.mouse_blockers.insert(name);
        } else {
            state.mouse_blockers.remove(&name);
        }
        state.placement_epoch += 1;
        true
    }

    /// Called after a full (non-differential) render publishes new geometry (senpi's
    /// `noteFullRender`).
    pub fn note_full_render(&mut self, clear: bool, terminal: &mut dyn Terminal) {
        {
            let mut state = self.state.borrow_mut();
            state.placement_epoch += 1;
            let epoch = state.placement_epoch;
            state.anchor = MouseAnchor {
                kind: if clear {
                    MouseAnchorKind::Cleared
                } else {
                    MouseAnchorKind::Unknown
                },
                frame_top_screen_row: if clear { Some(0) } else { None },
                epoch,
                rows: terminal.rows(),
                columns: terminal.columns(),
            };
            state.mouse_committed_line_count = state.previous_lines.len();
        }
        self.note_committed_mouse_frame(terminal);
        self.calibrate_mouse_anchor(terminal);
    }

    /// Called only after the renderer has published its geometry and bytes (senpi's
    /// `noteCommittedMouseFrame`).
    pub fn note_committed_mouse_frame(&mut self, terminal: &mut dyn Terminal) {
        let mut state = self.state.borrow_mut();
        if state.mouse_committed_line_count != state.previous_lines.len() {
            state.placement_epoch += 1;
        }
        state.mouse_committed_line_count = state.previous_lines.len();
        if state.has_any_image_line() {
            state.placement_epoch += 1;
            state.anchor.kind = MouseAnchorKind::Unknown;
            return;
        }
        let rows = terminal.rows();
        let columns = terminal.columns();
        if state.previous_lines.len() >= rows as usize {
            let epoch = state.placement_epoch;
            state.anchor = MouseAnchor {
                kind: MouseAnchorKind::Viewport,
                frame_top_screen_row: None,
                epoch,
                rows,
                columns,
            };
        } else if state.anchor.epoch != state.placement_epoch
            || state.anchor.rows != rows
            || state.anchor.columns != columns
        {
            let epoch = state.placement_epoch;
            state.anchor = MouseAnchor {
                kind: MouseAnchorKind::Unknown,
                frame_top_screen_row: None,
                epoch,
                rows,
                columns,
            };
        }
    }

    /// Never block a frame on terminal protocol negotiation or a missing reply (senpi's
    /// `calibrateMouseAnchor`). Issues a [`crate::terminal::CursorQueryTicket`] and polls it
    /// from [`TuiBase::poll_mouse_anchor_query`] on the next tick instead of awaiting a promise.
    pub fn calibrate_mouse_anchor(&mut self, terminal: &mut dyn Terminal) {
        self.sync_mouse_external_write();
        let has_image_line = self.state.borrow().has_any_image_line();
        let ticket_context = {
            let state = self.state.borrow();
            if !self.mouse_capture_enabled()
                || state.stopped
                || state.mouse_anchor_pending
                || state.mouse_external_write_pending
                || state.previous_lines.is_empty()
                || has_image_line
            {
                return;
            }
            if state.anchor.kind != MouseAnchorKind::Unknown
                && state.anchor.epoch == state.placement_epoch
                && state.anchor.rows == terminal.rows()
                && state.anchor.columns == terminal.columns()
            {
                return;
            }
            MouseAnchorQueryContext {
                epoch: state.placement_epoch,
                rows: terminal.rows(),
                columns: terminal.columns(),
                hardware_cursor_row: state.hardware_cursor_row,
                line_count: state.previous_lines.len(),
            }
        };
        let Some(ticket) = terminal.query_cursor_position() else {
            return;
        };
        let mut state = self.state.borrow_mut();
        state.mouse_anchor_pending = true;
        state.pending_cursor_query = Some((ticket, ticket_context));
    }

    /// Polls the in-flight [`crate::terminal::CursorQueryTicket`] from
    /// [`TuiBase::calibrate_mouse_anchor`]; call once per driver loop iteration.
    pub fn poll_mouse_anchor_query(&mut self) {
        let settled = {
            let state = self.state.borrow();
            state
                .pending_cursor_query
                .as_ref()
                .and_then(|(ticket, ctx)| ticket.result().map(|position| (position, *ctx)))
        };
        let Some((position, ctx)) = settled else {
            return;
        };
        let mut state = self.state.borrow_mut();
        state.mouse_anchor_pending = false;
        state.pending_cursor_query = None;
        let Some(position) = position else {
            return;
        };
        let stale = state.stopped
            || state.mouse_leases.is_empty()
            || !state.mouse_blockers.is_empty()
            || ctx.epoch != state.placement_epoch
            || ctx.hardware_cursor_row != state.hardware_cursor_row
            || ctx.line_count != state.previous_lines.len();
        if stale {
            return;
        }
        let top = position.row as i64 - 1 - ctx.hardware_cursor_row as i64;
        let line_count = ctx.line_count as i64;
        if top < 0
            || top + line_count > ctx.rows as i64
            || position.column < 1
            || position.column as i64 > ctx.columns as i64 + 1
            || position.page.is_some_and(|page| page != 1)
        {
            return;
        }
        state.anchor = MouseAnchor {
            kind: MouseAnchorKind::Cpr,
            frame_top_screen_row: Some(top),
            epoch: ctx.epoch,
            rows: ctx.rows,
            columns: ctx.columns,
        };
    }

    /// Input rows are one-based; the returned committed frame line is zero-based (senpi's
    /// `resolveFrameLine`).
    pub fn resolve_frame_line(&self, screen_row: i64, terminal: &dyn Terminal) -> Option<usize> {
        let state = self.state.borrow();
        let anchor = state.anchor;
        if anchor.kind == MouseAnchorKind::Unknown
            || anchor.epoch != state.placement_epoch
            || anchor.rows != terminal.rows()
            || anchor.columns != terminal.columns()
            || screen_row < 1
            || screen_row > anchor.rows as i64
        {
            return None;
        }
        let line = if anchor.kind == MouseAnchorKind::Viewport {
            state.previous_viewport_top as i64 + screen_row - 1
        } else {
            screen_row - 1 - anchor.frame_top_screen_row.unwrap_or(0)
        };
        if line >= 0
            && (line as usize) >= self.mux_live_start
            && (line as usize) < state.previous_lines.len()
        {
            Some(line as usize)
        } else {
            None
        }
    }

    fn is_overlay_focus_ancestor_locked(
        &self,
        state: &TuiBaseState,
        overlay_index: usize,
        component: &Rc<RefCell<dyn Component>>,
    ) -> bool {
        let mut visited: Vec<*const RefCell<dyn Component>> = Vec::new();
        let mut current = state.overlay_stack[overlay_index].pre_focus.clone();
        while let Some(node) = current {
            let ptr = Rc::as_ptr(&node);
            if visited.contains(&ptr) {
                break;
            }
            visited.push(ptr);
            if Rc::ptr_eq(&node, component) {
                return true;
            }
            current = state
                .overlay_stack
                .iter()
                .find(|overlay| Rc::ptr_eq(&overlay.component, &node))
                .and_then(|overlay| overlay.pre_focus.clone());
        }
        false
    }

    /// Show an overlay component with configurable positioning and sizing. Returns a handle to
    /// control the overlay's visibility.
    pub fn show_overlay(
        &mut self,
        component: Rc<RefCell<dyn Component>>,
        options: Option<OverlayOptions>,
    ) -> OverlayHandle {
        let non_capturing = options.as_ref().is_some_and(|o| o.non_capturing);
        {
            let mut state = self.state.borrow_mut();
            state.focus_order_counter += 1;
            let entry = OverlayStackEntry {
                component: Rc::clone(&component),
                options,
                pre_focus: state.focused_component.clone(),
                hidden: false,
                focus_order: state.focus_order_counter,
                bounds: None,
            };
            let visible = TuiBaseState::is_overlay_visible(&entry, 0, 0);
            state.overlay_stack.push(entry);
            drop(state);
            if !non_capturing && visible {
                self.set_focus(Some(Rc::clone(&component)));
            }
        }
        let mut state = self.state.borrow_mut();
        state.render_requested = true;
        state.render_due_at_ms = Some(0);
        drop(state);
        OverlayHandle {
            tui: Rc::clone(&self.state),
            component,
        }
    }

    /// Hide the topmost overlay and restore previous focus.
    pub fn hide_overlay(&mut self) {
        let component = {
            let state = self.state.borrow();
            state.overlay_stack.last().map(|e| Rc::clone(&e.component))
        };
        if let Some(component) = component {
            TuiBaseState::hide_overlay_component(&self.state, &component);
        }
    }

    /// `true` when there are any visible overlays.
    pub fn has_overlay(&self) -> bool {
        let state = self.state.borrow();
        state
            .overlay_stack
            .iter()
            .any(|entry| TuiBaseState::is_overlay_visible(entry, 0, 0))
    }

    /// `true` when keyboard focus sits on a visible overlay (senpi's protected `isOverlayFocused`).
    pub fn is_overlay_focused(&self) -> bool {
        let state = self.state.borrow();
        state.focused_component.as_ref().is_some_and(|focused| {
            state.overlay_stack.iter().any(|entry| {
                Rc::ptr_eq(&entry.component, focused)
                    && TuiBaseState::is_overlay_visible(entry, 0, 0)
            })
        })
    }

    pub fn invalidate(&mut self) {
        self.staged_raw_tail = None;
        for root in self.mounted_roots() {
            root.borrow_mut().invalidate();
        }
        let state = self.state.borrow();
        for overlay in &state.overlay_stack {
            overlay.component.borrow_mut().invalidate();
        }
    }

    /// Request a render. `force` mirrors senpi's forced `renderNow`/`requestRender(true)` path
    /// (immediate, next poll tick); otherwise the request is throttled to
    /// `min_render_interval_ms` after the last render, mirroring the 16ms `setTimeout` cap.
    pub fn request_render(&mut self, force: bool, now_ms: u64) {
        self.request_render_from(force, "unknown", now_ms);
    }

    /// senpi's `requestRender(force, source)`. An `"input"`/`"editor.input"` source is
    /// expedited: the frame is due immediately instead of after the throttle interval, so
    /// keystrokes echo without waiting for the next throttled frame.
    pub fn request_render_from(&mut self, force: bool, source: &str, now_ms: u64) {
        if force {
            self.reset_forced_render_state();
        }
        let mut state = self.state.borrow_mut();
        if force {
            state.input_render_pending = false;
            state.render_requested = true;
            state.render_due_at_ms = Some(now_ms);
            return;
        }
        if source == "input" || source == "editor.input" {
            if !state.input_render_pending {
                state.input_render_pending = true;
                state.render_requested = true;
                state.render_due_at_ms = Some(now_ms);
            }
            return;
        }
        if state.render_requested {
            return;
        }
        state.render_requested = true;
        let elapsed = now_ms.saturating_sub(state.last_render_at_ms);
        let delay = state.min_render_interval_ms.saturating_sub(elapsed);
        state.render_due_at_ms = Some(now_ms + delay);
    }

    /// senpi's `setMaxRenderFps`: cap the render scheduler at `fps` frames per second, clamped
    /// to 30-120fps (120fps yields an 8ms minimum interval). Never calling this keeps the
    /// historic 16ms (~60fps) throttle.
    pub fn set_max_render_fps(&mut self, fps: f64) {
        let clamped = fps.round().clamp(30.0, 120.0);
        self.state.borrow_mut().min_render_interval_ms = (1000.0 / clamped).floor() as u64;
    }

    /// `true` once [`TuiBase::request_render`] has a due frame at or before `now_ms`; the
    /// caller's poll loop then calls [`TuiBase::render_now`].
    pub fn render_due(&self, now_ms: u64) -> bool {
        let state = self.state.borrow();
        state.render_requested && state.render_due_at_ms.is_some_and(|due| due <= now_ms)
    }

    /// Milliseconds until the requested frame is due (0 once it is), or `None` with no frame
    /// requested. senpi's throttled `scheduleRender` is a timer that wakes its event loop; a host
    /// that waits for input bounds the wait by this so a throttled frame is not left for the wait.
    pub fn render_wait_ms(&self, now_ms: u64) -> Option<u64> {
        let state = self.state.borrow();
        if !state.render_requested {
            return None;
        }
        state.render_due_at_ms.map(|due| due.saturating_sub(now_ms))
    }

    /// senpi's `scheduleRender`/`commitExpeditedRender` timer callback: when a frame is due at
    /// `now_ms`, clear the request and record `now_ms` as the last render so the next
    /// non-input request is throttled to `min_render_interval_ms`. Returns whether the caller
    /// should render now.
    pub fn take_due_render(&mut self, now_ms: u64) -> bool {
        if !self.render_due(now_ms) {
            return false;
        }
        let mut state = self.state.borrow_mut();
        state.render_requested = false;
        state.input_render_pending = false;
        state.render_awaits_write_drain = false;
        state.render_due_at_ms = None;
        state.last_render_at_ms = now_ms;
        true
    }

    /// Whether a frame is requested and still waiting to be painted.
    pub fn render_requested(&self) -> bool {
        self.state.borrow().render_requested
    }

    /// senpi#9405: while the terminal refuses output, a due frame is coalesced with every later
    /// request instead of piling frames up in the terminal queue. The request stays pending and
    /// the next call after the drain paints only the latest frame.
    pub fn take_due_render_for_terminal(&mut self, now_ms: u64, terminal: &dyn Terminal) -> bool {
        if terminal.is_write_backpressured() {
            let mut state = self.state.borrow_mut();
            state.render_awaits_write_drain = state.render_requested;
            return false;
        }
        self.take_due_render(now_ms)
    }

    /// senpi `stop()`'s `hadDeferredBackpressuredFrame` (senpi#9405): a frame backpressure held
    /// back still goes out before the screen is torn down, whether or not the terminal has
    /// drained since; the stop sequences then queue behind it. A frame that is only throttled is
    /// dropped, as in senpi.
    pub fn take_deferred_render_for_stop(&mut self, now_ms: u64) -> bool {
        {
            let mut state = self.state.borrow_mut();
            if !(state.render_requested && state.render_awaits_write_drain) {
                return false;
            }
            state.render_due_at_ms = Some(now_ms);
        }
        self.take_due_render(now_ms)
    }

    /// The current throttle interval (16ms unless [`TuiBase::set_max_render_fps`] changed it).
    pub fn min_render_interval_ms(&self) -> u64 {
        self.state.borrow().min_render_interval_ms
    }

    pub fn get_show_hardware_cursor(&self) -> bool {
        self.state.borrow().show_hardware_cursor
    }

    pub fn set_show_hardware_cursor(&mut self, enabled: bool) {
        let changed = {
            let mut state = self.state.borrow_mut();
            if state.show_hardware_cursor == enabled {
                false
            } else {
                state.show_hardware_cursor = enabled;
                true
            }
        };
        if changed {
            self.request_render(false, 0);
        }
    }

    pub fn get_clear_on_shrink(&self) -> bool {
        self.state.borrow().clear_on_shrink
    }

    pub fn set_clear_on_shrink(&mut self, enabled: bool) {
        self.state.borrow_mut().clear_on_shrink = enabled;
    }

    pub fn full_redraws(&self) -> u64 {
        self.state.borrow().full_redraw_count
    }

    pub fn mux_viewport_repaints(&self) -> u64 {
        self.state.borrow().mux_viewport_repaint_count
    }

    pub fn scrollback_replays(&self) -> u64 {
        self.state.borrow().scrollback_replay_count
    }

    /// Takes the pending renderer `resetRenderState()` request left by
    /// [`TuiBase::reset_forced_render_state`].
    pub fn take_reset_render_state_pending(&mut self) -> bool {
        std::mem::take(&mut self.state.borrow_mut().reset_render_state_pending)
    }

    /// Reset renderer-side state for the next `start()`; mirrors senpi's `stop()` clearing the
    /// diff cache so a stopped-then-restarted (or handed-off) renderer starts clean.
    pub fn reset_for_stop(&mut self) {
        self.resized_pending = None;
        self.frame_marks.clear();
        self.leave_no_rows();
        self.staged_raw_tail = None;
        let mut state = self.state.borrow_mut();
        // The hold itself belongs to the turn; a stop()/start() handover for an external editor
        // or a suspend mid-turn must not drop it (#2836 review).
        state.scrollback_stale = ScrollbackStale::None;
        state.held_stable_rows.clear();
        state.scrollback_catchup_pending = false;
        state.clear_previous_lines();
        state.previous_raw_lines.clear();
        state.previous_kitty_image_ids.clear();
        state.main_screen_kitty_cache.clear();
        state.previous_width = 0;
        state.previous_height = 0;
        state.cursor_row = 0;
        state.hardware_cursor_row = 0;
        state.hardware_cursor_col = None;
        state.max_lines_rendered = 0;
        state.previous_viewport_top = 0;
        state.last_cursor_visibility = None;
        state.render_requested = false;
        state.input_render_pending = false;
        state.render_awaits_write_drain = false;
    }

    /// While a reply streams, a frame that changes rows above the viewport would replay the whole
    /// scrollback (`ESC[3J` and a full rewrite), which throws a user who scrolled up back to the top
    /// (#2836). With the hold on, such a frame repaints only the viewport and leaves the off-screen
    /// rows stale. The terminal cannot report its scroll position in main-screen mode, so the
    /// catch-up replay waits for a moment the user is surely at the bottom: their next keypress, or
    /// an explicit [`TuiBase::catch_up_scrollback`] call (interactive mode deliberately does not
    /// catch up at `AgentStart`).
    ///
    /// senpi `setScrollbackReplayHold(hold: boolean | "until-input")`.
    pub fn set_scrollback_replay_hold(&mut self, hold: ScrollbackReplayHold) {
        let mut state = self.state.borrow_mut();
        state.hold_scrollback_replay = hold != ScrollbackReplayHold::Off;
        state.release_hold_on_input = hold == ScrollbackReplayHold::UntilInput;
    }

    /// Replays the scrollback once if a held frame left rows above the viewport stale.
    /// senpi `catchUpScrollback()`.
    pub fn catch_up_scrollback(&mut self) {
        let pending = {
            let mut state = self.state.borrow_mut();
            if state.scrollback_stale == ScrollbackStale::None {
                false
            } else {
                state.scrollback_stale = ScrollbackStale::None;
                state.scrollback_catchup_pending = true;
                true
            }
        };
        if pending {
            self.request_render(false, 0);
        }
    }

    /// senpi `handleTerminalInput`'s catch-up trigger: a key press means the user is at the bottom
    /// again. Terminal reports (mouse/wheel, OSC/DCS replies, DEC private reports, window and
    /// cell-size reports) are not the user and must not trigger it.
    fn note_input_for_scrollback_hold(&mut self, data: &str) {
        if is_terminal_report(data) {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            if state.release_hold_on_input {
                state.release_hold_on_input = false;
                state.hold_scrollback_replay = false;
            }
        }
        // Rows still streaming change again with the next frame: replaying the whole scrollback for them on every key
        // typed during a turn was doriterm#3866's replay storm. The first key after the turn catches up everything.
        let (hold, stale) = {
            let state = self.state.borrow();
            (state.hold_scrollback_replay, state.scrollback_stale)
        };
        if !hold || stale == ScrollbackStale::Settled {
            self.catch_up_scrollback();
        }
    }

    /// Force the next render to repaint from a clean slate (senpi's `resetForcedRenderState`).
    /// senpi's first step, the renderer's `resetRenderState()` override, is deferred through
    /// `reset_render_state_pending`: there is no virtual dispatch from `TuiBase` back onto
    /// [`crate::tui_alt_screen::TuiAltScreen`], which consumes the flag before its next frame.
    pub fn reset_forced_render_state(&mut self) {
        self.resized_pending = None;
        self.frame_marks.clear();
        self.leave_no_rows();
        self.staged_raw_tail = None;
        let mut state = self.state.borrow_mut();
        if state.scrollback_catchup_pending {
            // The pending catch-up is dropped, but its rows are still stale (#2836).
            state.scrollback_stale = ScrollbackStale::Settled;
        }
        state.scrollback_catchup_pending = false;
        state.main_screen_kitty_cache.clear();
        state.held_stable_rows.clear();
        state.reset_render_state_pending = true;
        state.clear_previous_lines();
        state.previous_raw_lines.clear();
        state.previous_width = -1;
        state.previous_height = -1;
        state.cursor_row = 0;
        state.hardware_cursor_row = 0;
        state.hardware_cursor_col = None;
        state.max_lines_rendered = 0;
        state.previous_viewport_top = 0;
    }

    /// The terminal-protocol head of senpi's `handleTerminalInput`: tmux focus events (main
    /// screen only) refresh capabilities and repaint, and OSC 11 background replies,
    /// color-scheme reports and cell-size replies are consumed. Returns the input left for the
    /// renderer and focused component, or `None` when the chunk was fully consumed.
    pub fn consume_terminal_protocol_input(&mut self, data: &str) -> Option<String> {
        let mut data = data.to_string();
        if self.consume_tmux_focus_events {
            let focus = crate::tmux_focus::consume_tmux_focus_event(&data);
            if focus.event.is_some() {
                crate::terminal_image::reset_capabilities_cache();
                self.state.borrow_mut().main_screen_kitty_cache.clear();
                self.invalidate();
                self.request_render(true, 0);
                if focus.data.is_empty() {
                    return None;
                }
                data = focus.data;
            }
        }
        if self.consume_terminal_color_response(&data) {
            return None;
        }
        if self.consume_terminal_color_scheme_report(&data) {
            return None;
        }
        if self.consume_kitty_graphics_probe_response(&data) {
            return None;
        }
        let kitty_error = self
            .state
            .borrow_mut()
            .main_screen_kitty_cache
            .consume_error_response(&data);
        if kitty_error.consumed {
            let stopped = self.state.borrow().stopped;
            if kitty_error.needs_recovery && !stopped {
                self.state.borrow_mut().scrollback_catchup_pending = true;
                self.request_render(false, 0);
            }
            return None;
        }
        self.note_input_for_scrollback_hold(&data);
        if self.consume_cell_size_response(&data) {
            return None;
        }
        Some(data)
    }

    /// The focus half of senpi's `handleTerminalInput` that runs before input is delivered:
    /// redirect focus away from a hidden overlay, and restore focus to an eligible overlay.
    /// Hosts that deliver input to their own root (instead of through
    /// [`TuiBase::handle_terminal_input`]) call this first, then check the focused component.
    pub fn apply_input_focus_rules(&mut self) {
        {
            let state = self.state.borrow_mut();
            let focused_overlay_visible = state
                .focused_component
                .as_ref()
                .and_then(|focused| {
                    state
                        .overlay_stack
                        .iter()
                        .find(|entry| Rc::ptr_eq(&entry.component, focused))
                })
                .map(|entry| TuiBaseState::is_overlay_visible(entry, 0, 0));
            if focused_overlay_visible == Some(false) {
                let fallback = state
                    .topmost_visible_overlay_index(0, 0)
                    .map(|i| Rc::clone(&state.overlay_stack[i].component));
                drop(state);
                if let Some(fallback) = fallback {
                    self.set_focus(Some(fallback));
                } else {
                    let pre_focus =
                        self.state
                            .borrow()
                            .focused_component
                            .as_ref()
                            .and_then(|focused| {
                                self.state
                                    .borrow()
                                    .overlay_stack
                                    .iter()
                                    .find(|entry| Rc::ptr_eq(&entry.component, focused))
                                    .and_then(|entry| entry.pre_focus.clone())
                            });
                    self.set_focus_internal(pre_focus, OverlayFocusRestorePolicy::Preserve);
                }
            }
        }

        {
            let focus_is_overlay = {
                let state = self.state.borrow();
                state.focused_component.as_ref().is_some_and(|focused| {
                    state
                        .overlay_stack
                        .iter()
                        .any(|entry| Rc::ptr_eq(&entry.component, focused))
                })
            };
            if !focus_is_overlay {
                let action = {
                    let state = self.state.borrow();
                    let is_overlay_visible = |component: &Rc<RefCell<dyn Component>>| {
                        state.overlay_stack.iter().any(|entry| {
                            Rc::ptr_eq(&entry.component, component)
                                && TuiBaseState::is_overlay_visible(entry, 0, 0)
                        })
                    };
                    match &state.overlay_focus_restore {
                        OverlayFocusRestore::Eligible { overlay_component }
                            if is_overlay_visible(overlay_component) =>
                        {
                            Some(Some(Rc::clone(overlay_component)))
                        }
                        OverlayFocusRestore::Blocked {
                            blocked_by,
                            resume,
                            overlay_component,
                        } if is_overlay_visible(overlay_component)
                            && !ptr_eq_opt(&state.focused_component, blocked_by) =>
                        {
                            match resume {
                                OverlayFocusResume::RestoreOverlay => {
                                    Some(Some(Rc::clone(overlay_component)))
                                }
                                OverlayFocusResume::FocusTarget(target) => Some(target.clone()),
                            }
                        }
                        _ => None,
                    }
                };
                if let Some(target) = action {
                    if matches!(
                        self.state.borrow().overlay_focus_restore,
                        OverlayFocusRestore::Blocked { .. }
                    ) {
                        self.state.borrow_mut().overlay_focus_restore =
                            OverlayFocusRestore::Inactive;
                    }
                    self.set_focus(target);
                }
            }
        }
    }

    /// Route input to the focused component, applying the same global handling order as
    /// senpi's `handleTerminalInput` (terminal-protocol replies, debug key, overlay-visibility
    /// redirect, focus-restore, then the focused component).
    pub fn handle_terminal_input(&mut self, data: &str, is_key_release: bool) {
        let Some(data) = self.consume_terminal_protocol_input(data) else {
            return;
        };
        let data = data.as_str();
        if crate::keys::matches_key(data, "shift+ctrl+d")
            && let Some(on_debug) = &mut self.on_debug
        {
            on_debug();
            return;
        }

        self.apply_input_focus_rules();

        let mut owned_data = data.to_string();
        if !self.input_listeners.is_empty() {
            let mut current = owned_data.clone();
            let mut consumed = false;
            for (_, listener) in &mut self.input_listeners {
                if let Some(result) = listener(&current) {
                    if result.consume {
                        consumed = true;
                        break;
                    }
                    if let Some(new_data) = result.data {
                        current = new_data;
                    }
                }
            }
            if consumed || current.is_empty() {
                return;
            }
            owned_data = current;
        }
        let data = owned_data.as_str();

        let focused = self.state.borrow().focused_component.clone();
        if let Some(focused) = focused {
            let wants_release = focused.borrow().wants_key_release();
            if is_key_release && !wants_release {
                return;
            }
            focused.borrow_mut().handle_input(data);
            self.request_render_from(false, "input", 0);
        }
    }

    fn resolve_anchor_row(
        anchor: OverlayAnchor,
        height: i64,
        avail_height: i64,
        margin_top: i64,
    ) -> i64 {
        use OverlayAnchor::*;
        match anchor {
            TopLeft | TopCenter | TopRight => margin_top,
            BottomLeft | BottomCenter | BottomRight => margin_top + avail_height - height,
            LeftCenter | Center | RightCenter => margin_top + (avail_height - height) / 2,
        }
    }

    fn resolve_anchor_col(
        anchor: OverlayAnchor,
        width: i64,
        avail_width: i64,
        margin_left: i64,
    ) -> i64 {
        use OverlayAnchor::*;
        match anchor {
            TopLeft | LeftCenter | BottomLeft => margin_left,
            TopRight | RightCenter | BottomRight => margin_left + avail_width - width,
            TopCenter | Center | BottomCenter => margin_left + (avail_width - width) / 2,
        }
    }

    fn resolve_overlay_layout(
        options: Option<&OverlayOptions>,
        overlay_height: i64,
        term_width: i64,
        term_height: i64,
    ) -> (i64, i64, i64, Option<i64>) {
        let margin = options.and_then(|o| o.margin).unwrap_or_default();
        let margin_top = margin.top.unwrap_or(0).max(0);
        let margin_right = margin.right.unwrap_or(0).max(0);
        let margin_bottom = margin.bottom.unwrap_or(0).max(0);
        let margin_left = margin.left.unwrap_or(0).max(0);

        let avail_width = (term_width - margin_left - margin_right).max(1);
        let avail_height = (term_height - margin_top - margin_bottom).max(1);

        let mut width = options
            .and_then(|o| parse_size_value(o.width, term_width))
            .unwrap_or_else(|| 80i64.min(avail_width));
        if let Some(min_width) = options.and_then(|o| o.min_width) {
            width = width.max(min_width);
        }
        width = width.max(1).min(avail_width);

        let mut max_height = options.and_then(|o| parse_size_value(o.max_height, term_height));
        if let Some(mh) = max_height {
            max_height = Some(mh.max(1).min(avail_height));
        }

        let effective_height = max_height.map_or(overlay_height, |mh| overlay_height.min(mh));

        let anchor = options
            .and_then(|o| o.anchor)
            .unwrap_or(OverlayAnchor::Center);
        let mut row = match options.and_then(|o| o.row) {
            Some(value) => match value {
                SizeValue::Percent(percent) => {
                    let max_row = (avail_height - effective_height).max(0);
                    margin_top + ((max_row as f64) * (percent / 100.0)).floor() as i64
                }
                SizeValue::Absolute(v) => v,
            },
            None => Self::resolve_anchor_row(anchor, effective_height, avail_height, margin_top),
        };
        let mut col = match options.and_then(|o| o.col) {
            Some(value) => match value {
                SizeValue::Percent(percent) => {
                    let max_col = (avail_width - width).max(0);
                    margin_left + ((max_col as f64) * (percent / 100.0)).floor() as i64
                }
                SizeValue::Absolute(v) => v,
            },
            None => Self::resolve_anchor_col(anchor, width, avail_width, margin_left),
        };

        if let Some(offset_y) = options.and_then(|o| o.offset_y) {
            row += offset_y;
        }
        if let Some(offset_x) = options.and_then(|o| o.offset_x) {
            col += offset_x;
        }

        row = row
            .max(margin_top)
            .min(term_height - margin_bottom - effective_height);
        col = col.max(margin_left).min(term_width - margin_right - width);

        (width, row, col, max_height)
    }

    /// Composite all overlays into content lines (sorted by focus order, higher = on top).
    pub(crate) fn composite_overlays(
        &mut self,
        lines: Vec<String>,
        term_width: u16,
        term_height: u16,
    ) -> Vec<String> {
        let has_overlays = !self.state.borrow().overlay_stack.is_empty();
        if !has_overlays {
            self.state.borrow_mut().rendered_overlay_layouts.clear();
            return lines;
        }
        let mut result = lines;

        let mut visible_entries: Vec<usize> = {
            let mut state = self.state.borrow_mut();
            for entry in &mut state.overlay_stack {
                entry.bounds = None;
            }
            let mut indices: Vec<usize> = (0..state.overlay_stack.len())
                .filter(|&i| {
                    TuiBaseState::is_overlay_visible(
                        &state.overlay_stack[i],
                        term_width,
                        term_height,
                    )
                })
                .collect();
            indices.sort_by_key(|&i| state.overlay_stack[i].focus_order);
            indices
        };

        struct Rendered {
            component: Rc<RefCell<dyn Component>>,
            overlay_lines: Vec<String>,
            row: i64,
            col: i64,
            width: usize,
        }
        let mut rendered: Vec<Rendered> = Vec::new();
        let mut min_lines_needed = result.len() as i64;

        for &index in &visible_entries {
            let (component, options) = {
                let state = self.state.borrow();
                (
                    Rc::clone(&state.overlay_stack[index].component),
                    state.overlay_stack[index].options.clone(),
                )
            };
            let (width, _, _, max_height) = Self::resolve_overlay_layout(
                options.as_ref(),
                0,
                term_width as i64,
                term_height as i64,
            );
            let mut overlay_lines = component.borrow_mut().render(width.max(1) as usize);
            if let Some(max_height) = max_height {
                let max_height = max_height.max(0) as usize;
                if overlay_lines.len() > max_height {
                    overlay_lines.truncate(max_height);
                }
            }
            let (width, row, col, _) = Self::resolve_overlay_layout(
                options.as_ref(),
                overlay_lines.len() as i64,
                term_width as i64,
                term_height as i64,
            );
            {
                let mut state = self.state.borrow_mut();
                state.overlay_stack[index].bounds = Some(OverlayBounds {
                    row,
                    col,
                    width: width.max(0) as usize,
                    height: overlay_lines.len(),
                });
            }
            min_lines_needed = min_lines_needed.max(row + overlay_lines.len() as i64);
            rendered.push(Rendered {
                component,
                overlay_lines,
                row,
                col,
                width: width.max(0) as usize,
            });
        }
        visible_entries.clear();

        {
            let mut state = self.state.borrow_mut();
            state.rendered_overlay_layouts = rendered
                .iter()
                .map(|r| RenderedOverlayLayout {
                    entry_component: Rc::clone(&r.component),
                    row: r.row,
                    col: r.col,
                    width: r.width,
                    height: r.overlay_lines.len(),
                })
                .collect();
        }

        let working_height = (result.len() as i64)
            .max(term_height as i64)
            .max(min_lines_needed) as usize;
        while result.len() < working_height {
            result.push(String::new());
        }
        let viewport_start = working_height.saturating_sub(term_height as usize) as i64;
        let overlay_bounds: Vec<OverlayBounds> = rendered
            .iter()
            .map(|r| OverlayBounds {
                row: r.row,
                col: r.col,
                width: r.width,
                height: r.overlay_lines.len(),
            })
            .collect();
        let mut adjacent_images = std::collections::BTreeMap::new();

        for (layer, r) in rendered.iter().enumerate() {
            crate::overlay_images::prepare_overlay_images(
                &mut result,
                viewport_start.max(0) as usize,
                &overlay_bounds,
                layer,
                &mut adjacent_images,
            );
            for (i, overlay_line) in r.overlay_lines.iter().enumerate() {
                let idx = viewport_start + r.row + i as i64;
                if idx >= 0 && (idx as usize) < result.len() {
                    let truncated = if visible_width(overlay_line) > r.width {
                        slice_by_column(overlay_line, 0, r.width, true)
                    } else {
                        overlay_line.clone()
                    };
                    result[idx as usize] = composite_line_at(
                        &result[idx as usize],
                        &truncated,
                        r.col.max(0) as usize,
                        r.width,
                        term_width as usize,
                    );
                }
            }
        }
        for (index, command) in adjacent_images {
            if let Some(line) = result.get_mut(index) {
                line.push_str(&command);
            }
        }

        result
    }

    /// Find and extract the cursor position from rendered lines, stripping the marker.
    pub(crate) fn extract_cursor_position(
        &self,
        lines: &mut [String],
        height: usize,
    ) -> Option<(usize, usize)> {
        let viewport_top = lines.len().saturating_sub(height);
        for row in (viewport_top..lines.len()).rev() {
            let line = &lines[row];
            if let Some(marker_index) = line.find(CURSOR_MARKER) {
                let before_marker = &line[..marker_index];
                let col = visible_width(before_marker);
                let mut after_marker = line[marker_index + CURSOR_MARKER.len()..].to_string();
                let show_hardware_cursor = self.state.borrow().show_hardware_cursor;
                if show_hardware_cursor && after_marker.starts_with(FAKE_CURSOR_START) {
                    let fake_cursor_end = after_marker[FAKE_CURSOR_START.len()..]
                        .find(FAKE_CURSOR_END)
                        .map(|i| i + FAKE_CURSOR_START.len());
                    let fake_cursor_reset = after_marker[FAKE_CURSOR_START.len()..]
                        .find(FAKE_CURSOR_RESET)
                        .map(|i| i + FAKE_CURSOR_START.len());
                    match (fake_cursor_reset, fake_cursor_end) {
                        (Some(reset), end) if end.is_none_or(|end| reset < end) => {
                            after_marker = after_marker[FAKE_CURSOR_START.len()..].to_string();
                        }
                        (_, Some(end)) => {
                            after_marker = format!(
                                "{}{}",
                                &after_marker[FAKE_CURSOR_START.len()..end],
                                &after_marker[end + FAKE_CURSOR_END.len()..]
                            );
                        }
                        _ => {}
                    }
                }
                let before_owned = before_marker.to_string();
                lines[row] = format!("{before_owned}{after_marker}");
                return Some((row, col));
            }
        }
        None
    }

    /// Whether the normalized form of `line` differs from the row itself: a TAB, a Thai/Lao AM
    /// vowel, or a cursor marker that must never reach the terminal. Rows answered `false` need no
    /// memo: their normalized form is just `line` + `SEGMENT_RESET`.
    fn needs_terminal_normalization(line: &str) -> bool {
        line.contains(['\t', '\u{0e33}', '\u{0eb3}']) || line.contains(CURSOR_MARKER)
    }

    /// A row as the terminal should see it: cursor extraction consumed only the winning marker, so
    /// any other marker still in a row (scrollback included) is removed here before normalization.
    fn normalize_text_row(line: &str) -> String {
        let text = if line.contains(CURSOR_MARKER) {
            line.replace(CURSOR_MARKER, "")
        } else {
            line.to_owned()
        };
        format!("{}{}", normalize_terminal_output(&text), SEGMENT_RESET)
    }

    /// senpi `normalizeRow`: the main screen keeps its rows in the terminal's history, where a
    /// resize wraps them again, so invisible trailing blanks are dropped before normalization.
    fn normalize_row(line: &str, regular: bool) -> String {
        if regular {
            Self::normalize_text_row(&without_trailing_blanks(line))
        } else {
            Self::normalize_text_row(line)
        }
    }

    /// Whether [`Self::normalize_row`] can differ from the row itself.
    fn needs_row_normalization(line: &str, regular: bool) -> bool {
        Self::needs_terminal_normalization(line)
            || (regular && (line.ends_with(' ') || line.ends_with('m')))
    }

    fn normalize_line(state: &mut TuiBaseState, line: &str, regular: bool) -> (String, bool) {
        if is_image_line(line) {
            return (line.to_string(), false);
        }
        if !Self::needs_row_normalization(line, regular) {
            return (format!("{line}{SEGMENT_RESET}"), true);
        }
        if let Some(cached) = state.normalize_memo.get(line) {
            return (cached.clone(), false);
        }
        let normalized = Self::normalize_row(line, regular);
        state
            .normalize_memo
            .insert(line.to_string(), normalized.clone());
        (normalized, true)
    }

    pub(crate) fn apply_line_reset_result(
        state: &mut TuiBaseState,
        lines: &[String],
        regular: bool,
    ) -> NormalizedLinesResult {
        let mut previous_memo = std::mem::take(&mut state.normalize_memo);
        let mut next_memo = std::collections::HashMap::new();
        let mut normalized_lines = Vec::with_capacity(lines.len());
        for line in lines {
            if is_image_line(line) {
                normalized_lines.push(line.clone());
                continue;
            }
            if !Self::needs_row_normalization(line, regular) {
                normalized_lines.push(format!("{line}{SEGMENT_RESET}"));
                continue;
            }
            let normalized = next_memo
                .get(line)
                .cloned()
                .or_else(|| previous_memo.remove(line))
                .unwrap_or_else(|| Self::normalize_row(line, regular));
            next_memo.insert(line.clone(), normalized.clone());
            normalized_lines.push(normalized);
        }
        state.normalize_memo = next_memo;
        NormalizedLinesResult {
            compare_end_exclusive: normalized_lines.len(),
            lines: normalized_lines,
            first_raw_changed: None,
            bounded: false,
        }
    }

    /// The raw row kept for change detection, with image payloads left out: an image row becomes
    /// [`IMAGE_RAW_MARKER`], and `raw_line_matches` compares it through `previous_lines`.
    fn stored_raw_line(line: String) -> String {
        if is_image_line(&line) {
            IMAGE_RAW_MARKER.to_owned()
        } else {
            line
        }
    }

    /// Store the raw frame for change detection while keeping image payloads out of it: an image
    /// row becomes [`IMAGE_RAW_MARKER`], and `raw_line_matches` compares it through
    /// `previous_lines`.
    fn store_previous_raw_lines(state: &mut TuiBaseState, raw_lines: Vec<String>) {
        state.previous_raw_lines = raw_lines.into_iter().map(Self::stored_raw_line).collect();
    }

    /// Whether `raw` equals the previously stored raw row at `index`, resolving an image row's
    /// marker through `previous_lines` (whose image entry is the raw row plus an optional trailing
    /// [`SEGMENT_RESET`]).
    fn raw_line_matches(state: &TuiBaseState, index: usize, raw: &str) -> bool {
        let stored = match state.previous_raw_lines.get(index) {
            Some(stored) => stored.as_str(),
            None => return false,
        };
        if stored != IMAGE_RAW_MARKER {
            return stored == raw;
        }
        state.previous_lines.get(index).is_some_and(|normalized| {
            normalized
                .strip_suffix(SEGMENT_RESET)
                .unwrap_or(normalized.as_str())
                == raw
        })
    }

    fn apply_viewport_line_resets(
        state: &mut TuiBaseState,
        raw_lines: &[String],
        viewport_top: usize,
        height: usize,
        stable_dimensions: bool,
        regular: bool,
    ) -> NormalizedLinesResult {
        if !crate::mux::viewport_render_enabled()
            || !stable_dimensions
            || state.previous_lines.is_empty()
            || state.previous_raw_lines.len() != state.previous_lines.len()
        {
            return Self::apply_line_reset_result(state, raw_lines, regular);
        }
        if state.previous_raw_lines.len() != raw_lines.len() {
            return Self::apply_resized_line_resets(state, raw_lines, regular);
        }

        let window_start = viewport_top.saturating_sub(VIEWPORT_RENDER_OVERSCAN);
        let window_end = (viewport_top + height + VIEWPORT_RENDER_OVERSCAN).min(raw_lines.len());
        let mut first_raw_changed: Option<usize> = None;
        for (i, raw_line) in raw_lines.iter().enumerate() {
            if Self::raw_line_matches(state, i, raw_line) {
                continue;
            }
            if first_raw_changed.is_none() {
                first_raw_changed = Some(i);
            }
            if i < window_start || i >= window_end {
                return Self::apply_line_reset_result(state, raw_lines, regular);
            }
        }

        // Nothing changed: `do_render` takes the no-change path without needing the lines.
        if first_raw_changed.is_none() {
            return NormalizedLinesResult {
                lines: Vec::new(),
                first_raw_changed,
                compare_end_exclusive: window_end,
                bounded: true,
            };
        }

        let mut lines = state.previous_lines.clone();
        for i in window_start..window_end {
            if Self::raw_line_matches(state, i, &raw_lines[i]) {
                continue;
            }
            // The memo is keyed by the raw row, so the replaced raw row is what must be evicted
            // (image rows never enter the memo: `normalize_line` returns early for them).
            state.normalize_memo.remove(raw_lines[i].as_str());
            let (normalized, _) = Self::normalize_line(state, &raw_lines[i], regular);
            lines[i] = normalized;
        }

        NormalizedLinesResult {
            lines,
            first_raw_changed,
            compare_end_exclusive: window_end,
            bounded: true,
        }
    }

    /// Port of senpi `applyResizedLineResets` (#2836/#3669): a frame whose line count changed
    /// keeps every leading line that is unchanged since the last frame. Normalization is a pure
    /// function of the raw line, so the previous normalized prefix is reused and only the changed
    /// tail is normalized; the diff then starts where the raw lines first differ, which is what
    /// lets `firstChanged < prevViewportTop` fire for growing content above the viewport.
    fn apply_resized_line_resets(
        state: &mut TuiBaseState,
        raw_lines: &[String],
        regular: bool,
    ) -> NormalizedLinesResult {
        let shared_length = raw_lines.len().min(state.previous_raw_lines.len());
        let mut first_raw_changed = 0usize;
        while first_raw_changed < shared_length
            && Self::raw_line_matches(state, first_raw_changed, &raw_lines[first_raw_changed])
        {
            first_raw_changed += 1;
        }
        let mut lines: Vec<String> = state.previous_lines[..first_raw_changed].to_vec();
        for raw in &raw_lines[first_raw_changed..] {
            if is_image_line(raw) {
                lines.push(raw.clone());
                continue;
            }
            let normalized = if !Self::needs_row_normalization(raw, regular) {
                format!("{raw}{SEGMENT_RESET}")
            } else {
                match state.normalize_memo.get(raw.as_str()) {
                    Some(existing) => existing.clone(),
                    None => {
                        let normalized = Self::normalize_row(raw, regular);
                        state.normalize_memo.insert(raw.clone(), normalized.clone());
                        normalized
                    }
                }
            };
            lines.push(normalized);
        }
        NormalizedLinesResult {
            compare_end_exclusive: raw_lines.len().max(state.previous_lines.len()),
            lines,
            first_raw_changed: Some(first_raw_changed),
            bounded: true,
        }
    }

    fn collect_kitty_image_ids(lines: &[String]) -> HashSet<u32> {
        let mut ids = HashSet::new();
        for line in lines {
            for id in extract_kitty_image_ids(line) {
                ids.insert(id);
            }
        }
        ids
    }

    fn delete_kitty_images_in_state(
        state: &mut TuiBaseState,
        ids: impl IntoIterator<Item = u32>,
    ) -> String {
        let ids: Vec<u32> = ids.into_iter().collect();
        state
            .main_screen_kitty_cache
            .forget_ids(ids.iter().copied());
        let mut buffer = String::new();
        for id in ids {
            buffer.push_str(&delete_kitty_image(id));
        }
        buffer
    }

    fn get_kitty_image_reserved_rows(lines: &[String], index: usize, max_index: usize) -> usize {
        let rows = extract_kitty_image_rows(&lines[index]);
        if rows <= 1 {
            return 1;
        }
        let max_rows = rows.min(max_index + 1 - index).min(lines.len() - index);
        let mut reserved_rows = 1;
        while reserved_rows < max_rows {
            let line = lines
                .get(index + reserved_rows)
                .map(String::as_str)
                .unwrap_or("");
            if is_image_line(line) || visible_width(line) > 0 {
                break;
            }
            reserved_rows += 1;
        }
        reserved_rows
    }

    /// senpi `#render`: one render, the frame, then a pending window title the frame did not carry.
    pub fn do_render(&mut self, terminal: &mut dyn Terminal) {
        self.do_render_with_external_write(terminal, false);
    }

    /// `doRender(appendAfterExternalWrite)`: after an external write the fresh frame appends below
    /// the diagnostics instead of overwriting a displaced old frame.
    pub fn do_render_with_external_write(
        &mut self,
        terminal: &mut dyn Terminal,
        append_after_external_write: bool,
    ) {
        if self.resized_pending.is_some() {
            self.advance_resized_render(terminal, append_after_external_write);
            return;
        }
        let columns = terminal.columns();
        let rows = terminal.rows();
        let should_query_resize = {
            let state = self.state.borrow();
            self.regular_mode
                && state.previous_width > 0
                && (state.previous_width != columns as i64 || state.previous_height != rows as i64)
                && !state.previous_lines.is_empty()
                && self.should_preserve_mux_scrollback()
                && !state.has_any_image_line()
        };
        if should_query_resize && let Some(ticket) = terminal.query_resized_cursor() {
            self.resized_pending = Some(PendingResizedRender {
                columns,
                rows,
                attempt: 0,
                ticket: Some(ticket),
                next_attempt_at_ms: 0,
            });
            self.advance_resized_render(terminal, append_after_external_write);
            return;
        }
        self.paint(terminal, append_after_external_write);
    }

    /// Polls the resize query and paints once the multiplexer answered (or did not answer in
    /// time). senpi's `#findResized` was awaited in `#render`; this port keeps it poll-driven.
    fn advance_resized_render(
        &mut self,
        terminal: &mut dyn Terminal,
        append_after_external_write: bool,
    ) {
        loop {
            let (columns, rows, attempt, next_attempt_at_ms, ticket) = {
                let Some(pending) = self.resized_pending.as_ref() else {
                    return;
                };
                (
                    pending.columns,
                    pending.rows,
                    pending.attempt,
                    pending.next_attempt_at_ms,
                    pending.ticket.clone(),
                )
            };
            let now = self.state.borrow().last_render_at_ms;
            let Some(ticket) = ticket else {
                if now < next_attempt_at_ms {
                    self.arm_render_poll_at(next_attempt_at_ms);
                    return;
                }
                let Some(ticket) = terminal.query_resized_cursor() else {
                    self.finish_resized_render(
                        ResizedPane::default(),
                        terminal,
                        append_after_external_write,
                    );
                    return;
                };
                if let Some(pending) = self.resized_pending.as_mut() {
                    pending.ticket = Some(ticket);
                }
                continue;
            };
            let Some(cursor) = ticket.result() else {
                self.arm_render_poll(now);
                return;
            };
            let text = if cursor.is_some() {
                terminal.read_pane()
            } else {
                None
            };
            let pane_matches = text.as_ref().is_none_or(|text| {
                text.columns == columns as usize && text.height == rows as usize
            });
            let stopped = self.state.borrow().stopped;
            let changed = terminal.columns() != columns || terminal.rows() != rows;
            if stopped {
                self.resized_pending = None;
                return;
            }
            let resolved = if pane_matches {
                Some(ResizedPane { cursor, text })
            } else if changed || attempt >= PANE_SIZE_ATTEMPTS {
                Some(ResizedPane::default())
            } else {
                None
            };
            if let Some(resized) = resolved {
                if changed {
                    self.resized_pending = None;
                    self.arm_render_poll(now);
                    return;
                }
                self.finish_resized_render(resized, terminal, append_after_external_write);
                return;
            }
            let wait_until = now.saturating_add(PANE_SIZE_WAIT_MS);
            if let Some(pending) = self.resized_pending.as_mut() {
                pending.attempt = attempt + 1;
                pending.ticket = None;
                pending.next_attempt_at_ms = wait_until;
            }
            self.arm_render_poll_at(wait_until);
            return;
        }
    }

    fn finish_resized_render(
        &mut self,
        resized: ResizedPane,
        terminal: &mut dyn Terminal,
        append_after_external_write: bool,
    ) {
        self.resized_pending = None;
        self.resized = Some(resized);
        self.paint(terminal, append_after_external_write);
        self.resized = None;
    }

    /// Keeps a deferred render due after `now` or at `due`, so the driver polls again.
    fn arm_render_poll(&mut self, now: u64) {
        let due = now.saturating_add(self.state.borrow().min_render_interval_ms.max(1));
        self.arm_render_poll_at(due);
    }

    fn arm_render_poll_at(&mut self, due: u64) {
        let mut state = self.state.borrow_mut();
        state.render_requested = true;
        state.render_due_at_ms = Some(due);
        state.render_awaits_write_drain = false;
    }

    /// Paints a frame and notes where it is, in case the pane is resized meanwhile.
    fn paint(&mut self, terminal: &mut dyn Terminal, append_after_external_write: bool) {
        let before = self.state.borrow().lines_generation;
        self.render_frame(terminal, append_after_external_write);
        self.write_pending_title(terminal);
        if !terminal.has_pane_reader() || !self.regular_mode {
            return;
        }
        let state = self.state.borrow();
        if state.lines_generation == before {
            return;
        }
        let marks = std::mem::take(&mut self.frame_marks);
        self.frame_marks = mark_frame(
            marks,
            &state.previous_lines,
            state.previous_viewport_top,
            state.last_render_at_ms,
        );
    }

    /// The rows on the screen and in the history as they were written last.
    fn painted_frame(&self) -> PaintedFrame {
        let state = self.state.borrow();
        let cursor_line = state
            .previous_lines
            .get(state.hardware_cursor_row)
            .map(String::as_str)
            .unwrap_or("");
        let previous_width = state.previous_width.max(0) as usize;
        PaintedFrame {
            rows: state.previous_lines.clone(),
            cursor_row: state.hardware_cursor_row,
            cursor_column: state
                .hardware_cursor_col
                .unwrap_or_else(|| visible_width(cursor_line).min(previous_width)),
            floor: self.mux_live_start.min(state.hardware_cursor_row),
        }
    }

    fn leave_no_rows(&mut self) {
        self.mux_live_start = 0;
        self.mux_left = MuxLeft::default();
    }

    /// senpi `renderAfterMuxResize`: paints the frame after a multiplexer resized the pane, from
    /// where the terminal says the last one is.
    #[allow(clippy::too_many_arguments)]
    fn render_after_mux_resize(
        &mut self,
        terminal: &mut dyn Terminal,
        painted: &PaintedFrame,
        new_lines: &[String],
        raw_lines: &[String],
        cursor_pos: Option<(usize, usize)>,
        width: usize,
        height: usize,
    ) -> bool {
        let (cursor, text) = match &self.resized {
            Some(resized) => (resized.cursor, resized.text.as_ref()),
            None => (None, None),
        };
        let floor = painted.floor;
        let mut place = match (text, self.frame_marks.first()) {
            (Some(text), Some(mark)) => place_after_pane_text(text, mark, new_lines),
            _ => None,
        };
        if place.is_some() {
            self.mux_left = MuxLeft::default();
        } else {
            place = cursor
                .and_then(|cursor| place_after_resize(painted, cursor, width, height, new_lines));
        }
        let Some(place) = place else {
            return false;
        };
        let mut next = place.next;
        let mut screen_row = place.screen_row;
        let previous_width = self.state.borrow().previous_width.max(0) as usize;
        if place.left > floor {
            let joins = self.mux_left.width == previous_width;
            self.mux_left = MuxLeft {
                width: previous_width,
                count: place.left - floor + if joins { self.mux_left.count } else { 0 },
            };
        }
        if self.mux_left.width == width {
            let back = self.mux_left.count.min(screen_row).min(next);
            next -= back;
            screen_row -= back;
            self.mux_left.count -= back;
        }
        let end = (next as isize - screen_row as isize + height as isize)
            .max(new_lines.len() as isize) as usize;
        let slice_end = end.min(new_lines.len());
        if new_lines
            .get(next..slice_end)
            .is_some_and(|rows| rows.iter().any(|line| is_image_line(line)))
        {
            return false;
        }
        let mut buffer = format!("{FRAME_BEGIN}\x1b[{};1H", screen_row + 1);
        for i in next..end {
            if i > next {
                buffer += "\r\n";
            }
            buffer += &format!("\r\x1b[2K{SEGMENT_RESET}");
            buffer += new_lines.get(i).map(String::as_str).unwrap_or("");
        }
        let free = end.saturating_sub(new_lines.len().max(next + 1));
        if free > 0 {
            buffer += &format!("\x1b[{free}A");
        }
        let last_row = end.saturating_sub(1).saturating_sub(free);
        buffer = self.finish_frame(buffer, cursor_pos, new_lines.len(), last_row, width);
        write_bounded(terminal, &buffer);
        self.mux_live_start = next;
        self.note_mux_repaint(
            new_lines.to_vec(),
            raw_lines.to_vec(),
            end.saturating_sub(height),
            width,
            height,
        );
        true
    }

    fn note_mux_repaint(
        &mut self,
        new_lines: Vec<String>,
        raw_lines: Vec<String>,
        viewport_top: usize,
        width: usize,
        height: usize,
    ) {
        let kitty_image_ids = Self::collect_kitty_image_ids(&new_lines);
        let mut state = self.state.borrow_mut();
        state.mux_viewport_repaint_count += 1;
        state.cursor_row = new_lines.len().saturating_sub(1);
        state.max_lines_rendered = new_lines.len();
        state.previous_viewport_top = viewport_top;
        Self::set_previous_lines(&mut state, new_lines, 0);
        Self::store_previous_raw_lines(&mut state, raw_lines);
        state.previous_kitty_image_ids = kitty_image_ids;
        state.previous_width = width as i64;
        state.previous_height = height as i64;
        state.placement_epoch += 1;
    }

    /// Apply the differential rendering algorithm and write the resulting frame(s) to
    /// `terminal`. Called by [`crate::tui_main_screen::TuiMainScreen::do_render`] and
    /// [`crate::tui_alt_screen::TuiAltScreen::do_render`] once per due frame.
    #[allow(clippy::too_many_lines)]
    fn render_frame(&mut self, terminal: &mut dyn Terminal, append_after_external_write: bool) {
        if self.state.borrow().stopped {
            return;
        }
        if std::mem::take(&mut self.cell_size_query_pending) {
            self.query_cell_size(terminal);
        }
        let width = terminal.columns() as usize;
        let height = terminal.rows() as usize;

        let (previous_width, previous_height, previous_viewport_top, previous_height_i) = {
            let state = self.state.borrow();
            (
                state.previous_width,
                state.previous_height,
                state.previous_viewport_top,
                state.previous_height,
            )
        };
        let width_changed = previous_width != 0 && previous_width != width as i64;
        let height_changed = previous_height != 0 && previous_height != height as i64;
        // Taken before the resize below forgets the column.
        let painted = self
            .resized
            .as_ref()
            .is_some_and(|resized| resized.cursor.is_some())
            .then(|| self.painted_frame());
        if width_changed || height_changed {
            let mut state = self.state.borrow_mut();
            state.placement_epoch += 1;
            // A resize can move the terminal cursor (reflow, clamping), so the next cursor
            // sequence states the column again.
            state.hardware_cursor_col = None;
        }
        let previous_buffer_length = if previous_height_i > 0 {
            previous_viewport_top + previous_height as usize
        } else {
            height
        };
        let mut prev_viewport_top = if height_changed {
            previous_buffer_length.saturating_sub(height)
        } else {
            previous_viewport_top
        };
        let mut viewport_top = prev_viewport_top;
        let mut hardware_cursor_row = self.state.borrow().hardware_cursor_row;

        if let Some((doc_len, mut tail_raw)) = self.staged_raw_tail.take()
            && !width_changed
            && !height_changed
            && self.try_render_staged_tail(
                terminal,
                doc_len,
                &mut tail_raw,
                width,
                height,
                prev_viewport_top,
                viewport_top,
                hardware_cursor_row,
            )
        {
            return;
        }

        let RenderedFrame {
            lines: mut new_lines,
            mut stable_rows,
        } = self.container.render_frame(width);
        if !self.state.borrow().overlay_stack.is_empty() {
            stable_rows.clear();
            new_lines = self.composite_overlays(new_lines, terminal.columns(), terminal.rows());
        }
        let cursor_pos = self.extract_cursor_position(&mut new_lines, height);
        if let Some((row, _)) = cursor_pos {
            stable_rows.retain(|rows| row < rows.stable_start || row >= rows.stable_end);
        }
        let rendered_frame = RenderedFrameGuard {
            state: Rc::clone(&self.state),
            stable_rows,
        };
        let raw_lines = std::mem::take(&mut new_lines);

        let preserve_mux_scrollback = self.should_preserve_mux_scrollback();
        let regular = self.regular_mode;
        let mut normalized = {
            let mut state = self.state.borrow_mut();
            Self::apply_viewport_line_resets(
                &mut state,
                &raw_lines,
                prev_viewport_top,
                height,
                !width_changed && !height_changed,
                regular,
            )
        };
        if append_after_external_write {
            // The fresh frame supersedes the displaced one. Replaying it would erase the diagnostic.
            self.state.borrow_mut().scrollback_catchup_pending = false;
            self.state.borrow_mut().scrollback_stale = ScrollbackStale::None;
            normalized.bounded = false;
        }
        // A pending catch-up replay precedes every other path (senpi #2836): a key press with
        // no content change must still replay the stale rows exactly once.
        {
            let catchup_pending =
                std::mem::take(&mut self.state.borrow_mut().scrollback_catchup_pending);
            if catchup_pending {
                if !preserve_mux_scrollback && !width_changed && !height_changed {
                    let replay_lines = if normalized.lines.is_empty() {
                        self.state.borrow().previous_lines.clone()
                    } else {
                        std::mem::take(&mut normalized.lines)
                    };
                    self.render_scrollback_replay(
                        terminal,
                        replay_lines,
                        raw_lines,
                        cursor_pos,
                        width,
                        height,
                        prev_viewport_top,
                        hardware_cursor_row,
                    );
                    return;
                }
                // A resize frame takes its own path below; if that path does not rewrite the
                // scrollback, the rows are still stale and the next key press catches up.
                if !preserve_mux_scrollback {
                    self.state.borrow_mut().scrollback_stale = ScrollbackStale::Settled;
                }
            }
        }
        if normalized.bounded && normalized.first_raw_changed.is_none() {
            // Bounded and unchanged: the normalized frame equals `previous_lines`. Only the
            // clear-on-shrink redraw needs the lines; otherwise this is the no-change path below.
            let clear_on_shrink_needed = {
                let state = self.state.borrow();
                state.clear_on_shrink
                    && raw_lines.len() < state.max_lines_rendered
                    && state.overlay_stack.is_empty()
            };
            if !clear_on_shrink_needed {
                self.position_hardware_cursor(terminal, cursor_pos, raw_lines.len());
                let mut state = self.state.borrow_mut();
                state.previous_viewport_top = prev_viewport_top;
                state.previous_height = height as i64;
                return;
            }
            normalized.lines = self.state.borrow().previous_lines.clone();
        }
        new_lines = std::mem::take(&mut normalized.lines);

        let previous_lines_len = self.state.borrow().previous_lines.len();

        // An empty frame still commits its size. Only an unpainted screen has zero dimensions:
        // start, stop, and the forced repaint reset clear the painted lines and the size together,
        // and the forced one marks the size -1 so the width-change branch repaints it.
        if previous_width == 0 && previous_height == 0 {
            self.log_redraw("first render", new_lines.len(), height);
            self.full_render(
                terminal,
                new_lines,
                raw_lines,
                cursor_pos,
                width,
                height,
                false,
                false,
                append_after_external_write,
            );
            return;
        }

        if let Some(painted) = painted
            && self.render_after_mux_resize(
                terminal, &painted, &new_lines, &raw_lines, cursor_pos, width, height,
            )
        {
            self.log_redraw(
                &format!("multiplexer pane resized ({width}x{height})"),
                new_lines.len(),
                height,
            );
            return;
        }

        let preserve_scrollback_on_resize = crate::mux::should_preserve_scrollback_on_resize(
            preserve_mux_scrollback,
            crate::native_platform::node_platform(),
        );

        if width_changed {
            self.log_redraw(
                &format!("terminal width changed ({previous_width} -> {width})"),
                new_lines.len(),
                height,
            );
            // In a multiplexer (or native Windows Terminal, senpi#9402) only the re-wrapped viewport
            // is repainted: re-emitting every line scrolls a copy of the whole transcript into the
            // pane's history on each width change (senpi#1704). The pane re-wrapped the screen
            // itself, so the repaint homes there.
            if preserve_scrollback_on_resize && previous_width > 0 {
                if let Err((new_lines, raw_lines)) = self.render_mux_viewport_repaint(
                    terminal,
                    new_lines,
                    raw_lines,
                    cursor_pos,
                    width,
                    height,
                    None,
                    RepaintHome::Absolute,
                    None,
                ) {
                    self.full_render(
                        terminal,
                        new_lines,
                        raw_lines,
                        cursor_pos,
                        width,
                        height,
                        true,
                        !preserve_mux_scrollback,
                        false,
                    );
                }
                return;
            }
            self.full_render(
                terminal,
                new_lines,
                raw_lines,
                cursor_pos,
                width,
                height,
                true,
                !preserve_mux_scrollback,
                false,
            );
            return;
        }

        // Height changes normally need a full re-render to keep the visible viewport aligned,
        // but Termux changes height when the software keyboard shows or hides; there a full
        // redraw would replay the entire history on every toggle, so fall through to the diff.
        if height_changed && !is_termux_session() {
            self.log_redraw(
                &format!("terminal height changed ({previous_height} -> {height})"),
                new_lines.len(),
                height,
            );
            if preserve_scrollback_on_resize {
                let viewport_top = new_lines.len().saturating_sub(height);
                // A smaller terminal cuts the rows under the cursor first and scrolls only as far as
                // the cursor needs, so the repaint starts at the row the terminal's own top is now:
                // the rows above it are written on their way up (senpi#9898). A taller window is
                // painted as before. `previous_viewport_top` and `hardware_cursor_row` index the
                // previous width's rows, so they map onto `new_lines` only while the width is
                // unchanged; the width-change path above has already returned (senpi#9898).
                let first_row = if width as i64 == previous_width
                    && (height as i64) < previous_height
                {
                    Some(viewport_top.min(
                        previous_viewport_top.max((hardware_cursor_row + 1).saturating_sub(height)),
                    ))
                } else {
                    None
                };
                if let Err((new_lines, raw_lines)) = self.render_mux_viewport_repaint(
                    terminal,
                    new_lines,
                    raw_lines,
                    cursor_pos,
                    width,
                    height,
                    Some(viewport_top),
                    RepaintHome::Relative,
                    first_row,
                ) {
                    self.full_render(
                        terminal, new_lines, raw_lines, cursor_pos, width, height, true, false,
                        false,
                    );
                }
            } else {
                self.full_render(
                    terminal, new_lines, raw_lines, cursor_pos, width, height, true, true, false,
                );
            }
            return;
        }

        let clear_on_shrink_needed = {
            let state = self.state.borrow();
            state.clear_on_shrink
                && new_lines.len() < state.max_lines_rendered
                && state.overlay_stack.is_empty()
        };
        if clear_on_shrink_needed {
            let max_lines_rendered = self.state.borrow().max_lines_rendered;
            self.log_redraw(
                &format!("clearOnShrink (maxLinesRendered={max_lines_rendered})"),
                new_lines.len(),
                height,
            );
            self.full_render(
                terminal,
                new_lines,
                raw_lines,
                cursor_pos,
                width,
                height,
                true,
                !preserve_mux_scrollback,
                false,
            );
            return;
        }

        let max_lines = new_lines.len().max(previous_lines_len);
        let diff_scan_start = if normalized.bounded {
            normalized.first_raw_changed.unwrap_or(0)
        } else {
            0
        };
        let diff_scan_end_exclusive = if normalized.bounded {
            normalized.compare_end_exclusive
        } else {
            max_lines
        };
        let mut first_changed: Option<usize> = None;
        let mut last_changed = 0usize;
        {
            let state = self.state.borrow();
            for i in diff_scan_start..diff_scan_end_exclusive {
                let old_line = state
                    .previous_lines
                    .get(i)
                    .map(String::as_str)
                    .unwrap_or("");
                let new_line = new_lines.get(i).map(String::as_str).unwrap_or("");
                if old_line != new_line {
                    if first_changed.is_none() {
                        first_changed = Some(i);
                    }
                    last_changed = i;
                }
            }
        }
        let appended_lines = new_lines.len() > previous_lines_len;
        let line_count_delta = new_lines.len() as i64 - previous_lines_len as i64;
        if appended_lines {
            if first_changed.is_none() {
                first_changed = Some(previous_lines_len);
            }
            last_changed = new_lines.len().saturating_sub(1);
        }

        let needs_kitty_expansion = first_changed.is_some_and(|fc| {
            let state = self.state.borrow();
            !state.previous_kitty_image_ids.is_empty() || {
                let end = last_changed.min(new_lines.len().saturating_sub(1));
                (fc..=end).any(|i| {
                    let line = new_lines.get(i).map(String::as_str).unwrap_or("");
                    is_image_line(line) || !extract_kitty_image_ids(line).is_empty()
                })
            }
        });
        if needs_kitty_expansion && let Some(fc) = first_changed {
            let (expanded_first, expanded_last) =
                self.expand_changed_range_for_kitty_images(fc, last_changed, &new_lines);
            first_changed = Some(expanded_first);
            last_changed = expanded_last;
        }

        let Some(first_changed) = first_changed else {
            self.position_hardware_cursor(terminal, cursor_pos, new_lines.len());
            let mut state = self.state.borrow_mut();
            state.previous_viewport_top = prev_viewport_top;
            state.previous_height = height as i64;
            return;
        };

        if first_changed < self.mux_live_start {
            self.mux_live_start = first_changed;
        }
        // Lines before this index match the held frame; the viewport branch below may move first_changed.
        let unchanged_prefix = match normalized.first_raw_changed {
            Some(raw) if normalized.bounded => first_changed.min(raw),
            _ => first_changed,
        };
        let append_start =
            appended_lines && first_changed == previous_lines_len && first_changed > 0;
        // What a held repaint of this frame leaves stale above the viewport. The visible-row diff below moves
        // `first_changed`, so the classification reads the first row that really changed.
        let held_stale = {
            let state = self.state.borrow();
            if state.hold_scrollback_replay
                && !preserve_mux_scrollback
                && first_changed < prev_viewport_top
                && held_change_is_live(
                    &state.held_stable_rows,
                    &rendered_frame.stable_rows,
                    first_changed,
                    &state.previous_raw_lines,
                    &raw_lines,
                    prev_viewport_top,
                    height,
                )
            {
                ScrollbackStale::Live
            } else {
                ScrollbackStale::Settled
            }
        };
        let insert_scroll_plan = self.create_viewport_insert_scroll_plan(
            &new_lines,
            prev_viewport_top,
            height,
            line_count_delta,
            first_changed,
        );
        if let Some(plan) = insert_scroll_plan {
            self.render_viewport_insert_scroll(
                terminal, plan, new_lines, raw_lines, cursor_pos, width, height,
            );
            return;
        }

        // All changes are in deleted lines: nothing to render, just clear.
        if first_changed >= new_lines.len() {
            self.render_trailing_deletion(
                terminal,
                new_lines,
                raw_lines,
                cursor_pos,
                first_changed,
                last_changed,
                width,
                height,
                prev_viewport_top,
                hardware_cursor_row,
                preserve_mux_scrollback,
            );
            return;
        }

        let mut first_changed = first_changed;
        if first_changed < prev_viewport_top {
            if new_lines.len() < previous_lines_len {
                viewport_top = new_lines.len().saturating_sub(height);
            }
            if new_lines.len() > previous_lines_len {
                let max_viewport_top = new_lines.len().saturating_sub(height);
                viewport_top = max_viewport_top
                    .min((prev_viewport_top as i64 + line_count_delta).max(0) as usize);
            }

            let mut first_visible_changed: Option<usize> = None;
            let mut last_visible_changed = 0usize;
            {
                let state = self.state.borrow();
                for row in 0..height {
                    let previous_line = state
                        .previous_lines
                        .get(prev_viewport_top + row)
                        .map(String::as_str)
                        .unwrap_or("");
                    let next_line = new_lines
                        .get(viewport_top + row)
                        .map(String::as_str)
                        .unwrap_or("");
                    if previous_line != next_line {
                        if first_visible_changed.is_none() {
                            first_visible_changed = Some(row);
                        }
                        last_visible_changed = row;
                    }
                }
            }

            let Some(first_visible_changed) = first_visible_changed else {
                if line_count_delta != 0 {
                    if preserve_mux_scrollback {
                        // Above-viewport scrollback may stay stale in mux panes; only the visible viewport is repainted.
                        if let Err((new_lines, raw_lines)) = self.render_mux_viewport_repaint(
                            terminal,
                            new_lines,
                            raw_lines,
                            cursor_pos,
                            width,
                            height,
                            Some(viewport_top),
                            RepaintHome::Relative,
                            None,
                        ) {
                            self.full_render(
                                terminal, new_lines, raw_lines, cursor_pos, width, height, true,
                                false, false,
                            );
                        }
                    } else if self.state.borrow().hold_scrollback_replay {
                        match self.render_held_repaint(
                            terminal,
                            &new_lines,
                            raw_lines,
                            cursor_pos,
                            width,
                            height,
                            prev_viewport_top,
                            hardware_cursor_row,
                            first_changed,
                            held_stale,
                        ) {
                            Ok(()) => {
                                // Held: rows above the old viewport stay stale until the catch-up replay.
                            }
                            Err((new_lines, raw_lines)) => {
                                self.render_scrollback_replay(
                                    terminal,
                                    new_lines,
                                    raw_lines,
                                    cursor_pos,
                                    width,
                                    height,
                                    prev_viewport_top,
                                    hardware_cursor_row,
                                );
                            }
                        }
                    } else {
                        self.render_scrollback_replay(
                            terminal,
                            new_lines,
                            raw_lines,
                            cursor_pos,
                            width,
                            height,
                            prev_viewport_top,
                            hardware_cursor_row,
                        );
                    }
                    return;
                }
                let mut state = self.state.borrow_mut();
                state.cursor_row = new_lines.len().saturating_sub(1);
                state.max_lines_rendered = state.max_lines_rendered.max(new_lines.len());
                Self::set_previous_lines(&mut state, new_lines, 0);
                Self::store_previous_raw_lines(&mut state, raw_lines);
                state.previous_width = width as i64;
                state.previous_height = height as i64;
                state.previous_viewport_top = viewport_top;
                return;
            };

            if viewport_top != prev_viewport_top {
                if line_count_delta != 0 {
                    if preserve_mux_scrollback {
                        if let Err((new_lines, raw_lines)) = self.render_mux_viewport_repaint(
                            terminal,
                            new_lines,
                            raw_lines,
                            cursor_pos,
                            width,
                            height,
                            Some(viewport_top),
                            RepaintHome::Relative,
                            None,
                        ) {
                            self.full_render(
                                terminal, new_lines, raw_lines, cursor_pos, width, height, true,
                                false, false,
                            );
                        }
                    } else if self.state.borrow().hold_scrollback_replay {
                        match self.render_held_repaint(
                            terminal,
                            &new_lines,
                            raw_lines,
                            cursor_pos,
                            width,
                            height,
                            prev_viewport_top,
                            hardware_cursor_row,
                            first_changed,
                            held_stale,
                        ) {
                            Ok(()) => {
                                // Held: rows above the old viewport stay stale until the catch-up replay.
                            }
                            Err((new_lines, raw_lines)) => {
                                self.render_scrollback_replay(
                                    terminal,
                                    new_lines,
                                    raw_lines,
                                    cursor_pos,
                                    width,
                                    height,
                                    prev_viewport_top,
                                    hardware_cursor_row,
                                );
                            }
                        }
                    } else {
                        self.render_scrollback_replay(
                            terminal,
                            new_lines,
                            raw_lines,
                            cursor_pos,
                            width,
                            height,
                            prev_viewport_top,
                            hardware_cursor_row,
                        );
                    }
                    return;
                }
                self.render_viewport_shift(
                    terminal,
                    new_lines,
                    raw_lines,
                    cursor_pos,
                    width,
                    height,
                    prev_viewport_top,
                    viewport_top,
                    hardware_cursor_row,
                );
                return;
            }

            first_changed = viewport_top + first_visible_changed;
            last_changed =
                (viewport_top + last_visible_changed).min(new_lines.len().saturating_sub(1));

            // Held: a visible-row diff would overwrite rows that moved up across the viewport
            // top (senpi#3669). Compute the decision and end the state borrow before the call.
            let held_moved_above = {
                let state = self.state.borrow();
                state.hold_scrollback_replay
                    && !preserve_mux_scrollback
                    && moved_above_viewport(
                        &state.previous_lines,
                        &new_lines,
                        prev_viewport_top,
                        height,
                    ) > 0
            };
            if held_moved_above {
                match self.render_held_repaint(
                    terminal,
                    &new_lines,
                    raw_lines,
                    cursor_pos,
                    width,
                    height,
                    prev_viewport_top,
                    hardware_cursor_row,
                    first_changed,
                    held_stale,
                ) {
                    Ok(()) => return,
                    Err((returned_new, returned_raw)) => {
                        // Image row involved: continue to the visible-row diff below with the
                        // restored frame under fresh shadow bindings.
                        let new_lines = returned_new;
                        let raw_lines = returned_raw;
                        self.render_changed_range(
                            terminal,
                            new_lines,
                            raw_lines,
                            cursor_pos,
                            width,
                            height,
                            first_changed,
                            last_changed,
                            append_start,
                            &mut prev_viewport_top,
                            &mut viewport_top,
                            &mut hardware_cursor_row,
                            needs_kitty_expansion,
                            unchanged_prefix,
                        );
                        return;
                    }
                }
            }
        }

        self.render_changed_range(
            terminal,
            new_lines,
            raw_lines,
            cursor_pos,
            width,
            height,
            first_changed,
            last_changed,
            append_start,
            &mut prev_viewport_top,
            &mut viewport_top,
            &mut hardware_cursor_row,
            needs_kitty_expansion,
            unchanged_prefix,
        );
    }

    fn expand_changed_range_for_kitty_images(
        &self,
        first_changed: usize,
        last_changed: usize,
        new_lines: &[String],
    ) -> (usize, usize) {
        let mut expanded_first = first_changed;
        let mut expanded_last = last_changed;
        let mut expand_for = |lines: &[String]| {
            for i in 0..lines.len() {
                if extract_kitty_image_ids(&lines[i]).is_empty() {
                    continue;
                }
                let block_end =
                    i + Self::get_kitty_image_reserved_rows(lines, i, lines.len() - 1) - 1;
                if i >= first_changed || (i <= last_changed && block_end >= first_changed) {
                    expanded_first = expanded_first.min(i);
                    expanded_last = expanded_last.max(block_end);
                }
            }
        };
        expand_for(&self.state.borrow().previous_lines);
        expand_for(new_lines);
        (expanded_first, expanded_last)
    }

    fn delete_changed_kitty_images(&mut self, first_changed: usize, last_changed: usize) -> String {
        let mut ids = HashSet::new();
        {
            let state = self.state.borrow();
            if last_changed < first_changed {
                return String::new();
            }
            let max_line = last_changed.min(state.previous_lines.len().saturating_sub(1));
            for i in first_changed..=max_line {
                if let Some(line) = state.previous_lines.get(i) {
                    for id in extract_kitty_image_ids(line) {
                        ids.insert(id);
                    }
                }
            }
        }
        let mut state = self.state.borrow_mut();
        Self::delete_kitty_images_in_state(&mut state, ids)
    }

    fn get_viewport_rows(lines: &[String], viewport_top: usize, height: usize) -> Vec<String> {
        (0..height)
            .map(|row| lines.get(viewport_top + row).cloned().unwrap_or_default())
            .collect()
    }

    /// senpi's `shouldPreserveMuxScrollback`.
    fn should_preserve_mux_scrollback(&self) -> bool {
        (self.mux_detector)() && !crate::mux::use_legacy_mux_render()
    }

    fn create_viewport_insert_scroll_plan(
        &self,
        new_lines: &[String],
        prev_viewport_top: usize,
        height: usize,
        line_count_delta: i64,
        first_changed: usize,
    ) -> Option<ViewportInsertScrollPlan> {
        if line_count_delta <= 0
            || line_count_delta >= height as i64
            || !self.state.borrow().overlay_stack.is_empty()
        {
            return None;
        }
        let line_count_delta = line_count_delta as usize;
        let max_viewport_top = new_lines.len().saturating_sub(height);
        let viewport_top = max_viewport_top.min(prev_viewport_top + line_count_delta);
        if viewport_top <= prev_viewport_top {
            return None;
        }

        let previous_visible = {
            let state = self.state.borrow();
            Self::get_viewport_rows(&state.previous_lines, prev_viewport_top, height)
        };
        let next_visible = Self::get_viewport_rows(new_lines, viewport_top, height);
        if previous_visible.iter().any(|l| is_image_line(l))
            || next_visible.iter().any(|l| is_image_line(l))
        {
            return None;
        }

        let scrolled_out = viewport_top - prev_viewport_top;
        for (row, previous) in previous_visible.iter().take(scrolled_out).enumerate() {
            if Some(previous) != new_lines.get(prev_viewport_top + row) {
                return None;
            }
        }
        {
            let state = self.state.borrow();
            if crate::viewport_shift::shifted_block_check(
                &state.previous_lines,
                new_lines,
                prev_viewport_top,
                first_changed,
                scrolled_out,
            )(scrolled_out)
            {
                return None;
            }
        }

        let mut stable_suffix_rows = 0usize;
        while stable_suffix_rows < height
            && previous_visible[height - stable_suffix_rows - 1]
                == next_visible[height - stable_suffix_rows - 1]
        {
            stable_suffix_rows += 1;
        }

        let region_height = height - stable_suffix_rows;
        if region_height == 0 || region_height < line_count_delta {
            return None;
        }

        let mut mutated_rows = Vec::new();
        for row in 0..region_height.saturating_sub(line_count_delta) {
            if previous_visible[row + line_count_delta] != next_visible[row] {
                mutated_rows.push((row, next_visible[row].clone()));
                if mutated_rows.len() > MAX_SCROLL_DIFF_ROWS {
                    return None;
                }
            }
        }

        Some(ViewportInsertScrollPlan {
            viewport_top,
            region_bottom: region_height - 1,
            inserted_rows: next_visible[region_height - line_count_delta..region_height].to_vec(),
            mutated_rows,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_viewport_insert_scroll(
        &mut self,
        terminal: &mut dyn Terminal,
        plan: ViewportInsertScrollPlan,
        new_lines: Vec<String>,
        raw_lines: Vec<String>,
        cursor_pos: Option<(usize, usize)>,
        width: usize,
        height: usize,
    ) {
        let _ = height;
        let mut buffer = FRAME_BEGIN.to_string();
        let region_top = 0;
        let region_bottom = plan.region_bottom;
        buffer += &format!("\x1b[{};{}r", region_top + 1, region_bottom + 1);
        buffer += &format!("\x1b[{};1H", region_bottom + 1);
        buffer += &"\n".repeat(plan.inserted_rows.len());
        buffer += "\x1b[r";

        let first_inserted_screen_row = region_bottom + 1 - plan.inserted_rows.len();
        let mut final_painted_screen_row = first_inserted_screen_row + plan.inserted_rows.len() - 1;
        // The segment reset after a row clear is only needed while the terminal state is not known
        // to be the default.
        let mut default_state = false;
        for (index, row) in plan.inserted_rows.iter().enumerate() {
            let screen_row = first_inserted_screen_row + index;
            let reset = if default_state { "" } else { SEGMENT_RESET };
            buffer += &format!("\x1b[{};1H\x1b[2K{reset}", screen_row + 1);
            buffer += &row_from_default_state(row);
            default_state = leaves_default_state(row, true);
        }
        for (screen_row, content) in &plan.mutated_rows {
            let reset = if default_state { "" } else { SEGMENT_RESET };
            buffer += &format!("\x1b[{};1H\x1b[2K{reset}", screen_row + 1);
            buffer += &row_from_default_state(content);
            default_state = leaves_default_state(content, true);
            final_painted_screen_row = *screen_row;
        }

        let final_cursor_row = plan.viewport_top + final_painted_screen_row;
        buffer = self.finish_frame(buffer, cursor_pos, new_lines.len(), final_cursor_row, width);
        write_bounded(terminal, &buffer);

        let kitty_image_ids = Self::collect_kitty_image_ids(&new_lines);
        let mut state = self.state.borrow_mut();
        state.cursor_row = new_lines.len().saturating_sub(1);
        state.max_lines_rendered = state.max_lines_rendered.max(new_lines.len());
        state.previous_viewport_top = plan.viewport_top;
        Self::set_previous_lines(&mut state, new_lines, 0);
        Self::store_previous_raw_lines(&mut state, raw_lines);
        state.previous_kitty_image_ids = kitty_image_ids;
        state.previous_width = width as i64;
        state.previous_height = height as i64;
        state.placement_epoch += 1;
    }

    #[allow(clippy::too_many_arguments)]
    fn render_scrollback_replay(
        &mut self,
        terminal: &mut dyn Terminal,
        new_lines: Vec<String>,
        raw_lines: Vec<String>,
        cursor_pos: Option<(usize, usize)>,
        width: usize,
        height: usize,
        prev_viewport_top: usize,
        hardware_cursor_row: usize,
    ) {
        {
            let mut state = self.state.borrow_mut();
            state.scrollback_stale = ScrollbackStale::None;
            state.scrollback_replay_count += 1;
        }
        let mut buffer = FRAME_BEGIN.to_string();
        let previous_kitty_ids = self.state.borrow().previous_kitty_image_ids.clone();
        let kitty_replay = self
            .state
            .borrow_mut()
            .main_screen_kitty_cache
            .prepare_scrollback_replay(
                &new_lines,
                &previous_kitty_ids,
                crate::main_screen_kitty_cache::MainScreenKittyCache::allow_placement_reuse(),
            );
        buffer += &kitty_replay.deletion_sequence;
        if !self.should_preserve_mux_scrollback()
            && crate::native_platform::node_platform() != "win32"
        {
            buffer += "\x1b[3J";
        }

        let current_screen_row = hardware_cursor_row
            .saturating_sub(prev_viewport_top)
            .min(height.saturating_sub(1));
        if current_screen_row > 0 {
            buffer += &format!("\x1b[{current_screen_row}A");
        }

        let buffer_length = height.max(kitty_replay.lines.len());
        for row in 0..buffer_length {
            if row > 0 {
                buffer += "\r\n";
            }
            buffer += &format!("\r\x1b[2K{SEGMENT_RESET}");
            buffer += kitty_replay
                .lines
                .get(row)
                .map(String::as_str)
                .unwrap_or("");
        }

        buffer = self.finish_frame(
            buffer,
            cursor_pos,
            new_lines.len(),
            buffer_length.saturating_sub(1),
            width,
        );
        write_bounded(terminal, &buffer);

        let kitty_image_ids = Self::collect_kitty_image_ids(&new_lines);
        let mut state = self.state.borrow_mut();
        state.cursor_row = new_lines.len().saturating_sub(1);
        state.max_lines_rendered = new_lines.len();
        state.previous_viewport_top = buffer_length.saturating_sub(height);
        Self::set_previous_lines(&mut state, new_lines, 0);
        Self::store_previous_raw_lines(&mut state, raw_lines);
        state.previous_kitty_image_ids = kitty_image_ids;
        state.previous_width = width as i64;
        state.previous_height = height as i64;
        state.placement_epoch += 1;
    }

    /// senpi `renderHeldRepaint` (#2836): rows above the old viewport stay as the terminal shows
    /// them (possibly stale), and the frame is rewritten from the old viewport top down, or from
    /// where the old viewport's rows moved to when rows were inserted above it (senpi#3649), so
    /// rows already in the scrollback are not written into it again. When the old viewport's rows
    /// may have moved up across its top (senpi#3669), the rewrite starts that many rows higher,
    /// so no row that was on screen is overwritten without reaching the scrollback. Rows the
    /// document grew by scroll naturally into scrollback in their current form, so nothing is
    /// lost there and nothing is cleared, and a reader who scrolled up keeps their place.
    /// Returns `Err((new_lines, raw_lines))` without writing when an image row is involved,
    /// so the caller replays as before.
    ///
    /// `stale` is what the rows left above the viewport count as: `Live` when only rows below the
    /// settled rows the held frame published changed, `Settled` otherwise. Only a repaint that
    /// really leaves rows stale marks them, and a `Settled` mark is never downgraded by a later live
    /// repaint (doriterm#3866, senpi e07bfbad0e).
    #[allow(clippy::too_many_arguments)]
    fn render_held_repaint(
        &mut self,
        terminal: &mut dyn Terminal,
        new_lines: &[String],
        raw_lines: Vec<String>,
        cursor_pos: Option<(usize, usize)>,
        width: usize,
        height: usize,
        prev_viewport_top: usize,
        hardware_cursor_row: usize,
        first_changed: usize,
        stale: ScrollbackStale,
    ) -> Result<(), (Vec<String>, Vec<String>)> {
        let (shift, moved_up) = {
            let state = self.state.borrow();
            let shift = inserted_above_viewport(
                &state.previous_lines,
                new_lines,
                prev_viewport_top,
                height,
                new_lines.len() as isize - state.previous_lines.len() as isize,
                first_changed,
            );
            let moved_up = if shift > 0 {
                0
            } else {
                moved_above_viewport(&state.previous_lines, new_lines, prev_viewport_top, height)
            };
            (shift, moved_up)
        };
        let start = (prev_viewport_top + shift)
            .saturating_sub(moved_up)
            .min(new_lines.len().saturating_sub(height));
        let row_count = height.max(new_lines.len().saturating_sub(start));
        let rows: Vec<String> = (0..row_count)
            .map(|index| new_lines.get(start + index).cloned().unwrap_or_default())
            .collect();
        let previous_visible = {
            let state = self.state.borrow();
            Self::get_viewport_rows(&state.previous_lines, prev_viewport_top, height)
        };
        if rows.iter().any(|line| is_image_line(line))
            || previous_visible.iter().any(|line| is_image_line(line))
        {
            return Err((new_lines.to_vec(), raw_lines));
        }

        let mut buffer = FRAME_BEGIN.to_string();
        let current_screen_row = hardware_cursor_row
            .saturating_sub(prev_viewport_top)
            .min(height.saturating_sub(1));
        if current_screen_row > 0 {
            buffer += &format!("\x1b[{current_screen_row}A");
        }
        for (index, row) in rows.iter().enumerate() {
            if index > 0 {
                buffer += "\r\n";
            }
            buffer += &format!("\r\x1b[2K{SEGMENT_RESET}");
            buffer += row;
        }
        let last_row = start + rows.len().saturating_sub(1);
        buffer = self.finish_frame(buffer, cursor_pos, new_lines.len(), last_row, width);
        write_bounded(terminal, &buffer);

        let kitty_image_ids = Self::collect_kitty_image_ids(new_lines);
        let mut state = self.state.borrow_mut();
        // Without published settled rows every change counts as settled, as before they were published.
        if state.scrollback_stale != ScrollbackStale::Settled {
            state.scrollback_stale = stale;
        }
        state.cursor_row = new_lines.len().saturating_sub(1);
        state.max_lines_rendered = new_lines.len();
        state.previous_viewport_top = (last_row + 1).saturating_sub(height);
        Self::set_previous_lines(&mut state, new_lines.to_vec(), 0);
        Self::store_previous_raw_lines(&mut state, raw_lines);
        state.previous_kitty_image_ids = kitty_image_ids;
        state.previous_width = width as i64;
        state.previous_height = height as i64;
        state.placement_epoch += 1;
        Ok(())
    }

    /// senpi's `renderMuxViewportRepaint`: repaint only the visible rows (no `2J`/`3J`) so a
    /// multiplexer pane keeps its scrollback. `viewport_top` defaults to the bottom of
    /// `new_lines`. Returns the lines back as `Err` without writing when a visible row is an
    /// image line, so the caller can fall back to a full render.
    #[allow(clippy::too_many_arguments)]
    fn render_mux_viewport_repaint(
        &mut self,
        terminal: &mut dyn Terminal,
        new_lines: Vec<String>,
        raw_lines: Vec<String>,
        cursor_pos: Option<(usize, usize)>,
        width: usize,
        height: usize,
        viewport_top: Option<usize>,
        home: RepaintHome,
        // First row to write. Rows above `viewport_top` scroll into the pane's history on their way up.
        first_row: Option<usize>,
    ) -> Result<(), (Vec<String>, Vec<String>)> {
        let viewport_top = viewport_top.unwrap_or_else(|| new_lines.len().saturating_sub(height));
        let (previous_viewport_top, hardware_cursor_row) = {
            let state = self.state.borrow();
            let previous_visible =
                Self::get_viewport_rows(&state.previous_lines, state.previous_viewport_top, height);
            let next_visible = Self::get_viewport_rows(&new_lines, viewport_top, height);
            if previous_visible.iter().any(|line| is_image_line(line))
                || next_visible.iter().any(|line| is_image_line(line))
            {
                return Err((new_lines, raw_lines));
            }
            (state.previous_viewport_top, state.hardware_cursor_row)
        };

        let mut buffer = FRAME_BEGIN.to_string();
        match home {
            RepaintHome::Absolute => buffer += "\x1b[H",
            RepaintHome::Relative => {
                let current_screen_row = hardware_cursor_row
                    .saturating_sub(previous_viewport_top)
                    .min(height.saturating_sub(1));
                if current_screen_row > 0 {
                    buffer += &format!("\x1b[{current_screen_row}A");
                }
            }
        }

        // A replacement document does not inherit the rows left to the multiplexer.
        if self.mux_live_start > 0 {
            let changed = {
                let state = self.state.borrow();
                (0..self.mux_live_start)
                    .find(|&index| state.previous_lines.get(index) != new_lines.get(index))
            };
            if let Some(index) = changed {
                self.mux_live_start = index;
            }
        }
        // A first row ahead of `viewport_top` scrolls rows above it into the pane's history on
        // their way up (senpi#9898).
        let first = first_row.unwrap_or(viewport_top).min(viewport_top);
        for index in first..(viewport_top + height) {
            if index > first {
                buffer += "\r\n";
            }
            if index < self.mux_live_start {
                continue;
            }
            buffer += &format!("\r\x1b[2K{SEGMENT_RESET}");
            buffer += new_lines.get(index).map(String::as_str).unwrap_or("");
        }

        let final_cursor_row = viewport_top + height.saturating_sub(1);
        buffer = self.finish_frame(buffer, cursor_pos, new_lines.len(), final_cursor_row, width);
        write_bounded(terminal, &buffer);

        self.note_mux_repaint(new_lines, raw_lines, viewport_top, width, height);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn render_viewport_shift(
        &mut self,
        terminal: &mut dyn Terminal,
        new_lines: Vec<String>,
        raw_lines: Vec<String>,
        cursor_pos: Option<(usize, usize)>,
        width: usize,
        height: usize,
        prev_viewport_top: usize,
        viewport_top: usize,
        hardware_cursor_row: usize,
    ) {
        let previous_viewport_bottom = {
            let state = self.state.borrow();
            (state.previous_lines.len().saturating_sub(1)).min(prev_viewport_top + height - 1)
        };
        let mut buffer = FRAME_BEGIN.to_string();
        buffer += &self.delete_changed_kitty_images(prev_viewport_top, previous_viewport_bottom);

        let current_screen_row = hardware_cursor_row
            .saturating_sub(prev_viewport_top)
            .min(height.saturating_sub(1));
        if current_screen_row > 0 {
            buffer += &format!("\x1b[{current_screen_row}A");
        }

        for row in 0..height {
            if row > 0 {
                buffer += "\r\n";
            }
            buffer += &format!("\r\x1b[2K{SEGMENT_RESET}");
            buffer += new_lines
                .get(viewport_top + row)
                .map(String::as_str)
                .unwrap_or("");
        }

        let final_cursor_row = viewport_top + height.saturating_sub(1);
        buffer = self.finish_frame(buffer, cursor_pos, new_lines.len(), final_cursor_row, width);
        write_bounded(terminal, &buffer);

        let kitty_image_ids = Self::collect_kitty_image_ids(&new_lines);
        let mut state = self.state.borrow_mut();
        state.cursor_row = new_lines.len().saturating_sub(1);
        state.max_lines_rendered = state.max_lines_rendered.max(new_lines.len());
        state.previous_viewport_top = viewport_top;
        Self::set_previous_lines(&mut state, new_lines, 0);
        Self::store_previous_raw_lines(&mut state, raw_lines);
        state.previous_kitty_image_ids = kitty_image_ids;
        state.previous_width = width as i64;
        state.previous_height = height as i64;
    }

    #[allow(clippy::too_many_arguments)]
    fn render_trailing_deletion(
        &mut self,
        terminal: &mut dyn Terminal,
        new_lines: Vec<String>,
        raw_lines: Vec<String>,
        cursor_pos: Option<(usize, usize)>,
        first_changed: usize,
        last_changed: usize,
        width: usize,
        height: usize,
        prev_viewport_top: usize,
        hardware_cursor_row: usize,
        preserve_mux_scrollback: bool,
    ) {
        let previous_lines_len = self.state.borrow().previous_lines.len();
        if previous_lines_len > new_lines.len() {
            let target_row = new_lines.len().saturating_sub(1);
            if target_row < prev_viewport_top {
                self.log_redraw(
                    &format!(
                        "deleted lines moved viewport up ({target_row} < {prev_viewport_top})"
                    ),
                    new_lines.len(),
                    height,
                );
                self.full_render(
                    terminal,
                    new_lines,
                    raw_lines,
                    cursor_pos,
                    width,
                    height,
                    true,
                    !preserve_mux_scrollback,
                    false,
                );
                return;
            }
            let extra_lines = previous_lines_len - new_lines.len();
            if extra_lines > height {
                self.log_redraw(
                    &format!("extraLines > height ({extra_lines} > {height})"),
                    new_lines.len(),
                    height,
                );
                self.full_render(
                    terminal,
                    new_lines,
                    raw_lines,
                    cursor_pos,
                    width,
                    height,
                    true,
                    !preserve_mux_scrollback,
                    false,
                );
                return;
            }
            let mut buffer = FRAME_BEGIN.to_string();
            buffer += &self.delete_changed_kitty_images(first_changed, last_changed);
            let current_screen_row = hardware_cursor_row as i64 - prev_viewport_top as i64;
            let target_screen_row = target_row as i64 - prev_viewport_top as i64;
            let line_diff = target_screen_row - current_screen_row;
            if line_diff > 0 {
                buffer += &format!("\x1b[{line_diff}B");
            } else if line_diff < 0 {
                buffer += &format!("\x1b[{}A", -line_diff);
            }
            buffer += "\r";
            let clear_start_offset = if new_lines.is_empty() { 0 } else { 1 };
            if extra_lines > 0 && clear_start_offset > 0 {
                buffer += &format!("\x1b[{clear_start_offset}B");
            }
            for i in 0..extra_lines {
                buffer += &format!("\r\x1b[2K{SEGMENT_RESET}");
                if i < extra_lines - 1 {
                    buffer += "\x1b[1B";
                }
            }
            let move_back = (extra_lines + clear_start_offset).saturating_sub(1);
            if move_back > 0 {
                buffer += &format!("\x1b[{move_back}A");
            }
            buffer = self.finish_frame(buffer, cursor_pos, new_lines.len(), target_row, width);
            write_bounded(terminal, &buffer);
            self.state.borrow_mut().cursor_row = target_row;
        } else {
            self.position_hardware_cursor(terminal, cursor_pos, new_lines.len());
        }
        let kitty_image_ids = Self::collect_kitty_image_ids(&new_lines);
        let mut state = self.state.borrow_mut();
        Self::set_previous_lines(&mut state, new_lines, 0);
        Self::store_previous_raw_lines(&mut state, raw_lines);
        state.previous_kitty_image_ids = kitty_image_ids;
        state.previous_width = width as i64;
        state.previous_height = height as i64;
        state.previous_viewport_top = prev_viewport_top;
    }

    /// The `PI_TUI_DEBUG` frame dump of senpi `doRender`.
    fn write_tui_debug_dump(&self, frame: TuiDebugFrame, new_lines: &[String], buffer: &str) {
        use std::hash::{BuildHasher, Hasher};
        let debug_dir = std::path::Path::new("/tmp/tui");
        if std::fs::create_dir_all(debug_dir).is_err() {
            return;
        }
        let suffix = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let debug_path = debug_dir.join(format!(
            "render-{}-{suffix:x}.log",
            jiff::Timestamp::now().as_millisecond()
        ));
        let state = self.state.borrow();
        let cursor_pos = frame.cursor_pos.map_or_else(
            || "null".to_owned(),
            |(row, col)| serde_json::json!({ "row": row, "col": col }).to_string(),
        );
        let pretty = |lines: &[String]| serde_json::to_string_pretty(lines).unwrap_or_default();
        let debug_data = [
            format!("firstChanged: {}", frame.first_changed),
            format!("viewportTop: {}", frame.viewport_top),
            format!("cursorRow: {}", state.cursor_row),
            format!("height: {}", frame.height),
            format!("lineDiff: {}", frame.line_diff),
            format!("hardwareCursorRow: {}", frame.hardware_cursor_row),
            format!("renderEnd: {}", frame.render_end),
            format!("finalCursorRow: {}", frame.final_cursor_row),
            format!("cursorPos: {cursor_pos}"),
            format!("newLines.length: {}", new_lines.len()),
            format!("previousLines.length: {}", state.previous_lines.len()),
            String::new(),
            "=== newLines ===".to_owned(),
            pretty(new_lines),
            String::new(),
            "=== previousLines ===".to_owned(),
            pretty(&state.previous_lines),
            String::new(),
            "=== buffer ===".to_owned(),
            serde_json::Value::String(buffer.to_owned()).to_string(),
        ]
        .join("\n");
        write_render_diagnostic_best_effort(&debug_path, &debug_data);
    }

    /// Replaces the committed rows from `prefix` on with `tail_norm`/`tail_raw` in place.
    fn commit_tail_in_place(
        state: &mut TuiBaseState,
        prefix: usize,
        tail_norm: Vec<String>,
        tail_raw: Vec<String>,
    ) {
        let prefix = prefix.min(state.previous_lines.len());
        state.release_line_bytes_from(prefix);
        state.previous_lines.truncate(prefix);
        state.previous_lines.extend(tail_norm);
        state.previous_raw_lines.truncate(prefix);
        state
            .previous_raw_lines
            .extend(tail_raw.into_iter().map(Self::stored_raw_line));
        state.index_rows_from(prefix);
        state.previous_kitty_image_ids = state
            .previous_kitty_rows
            .iter()
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        state.previous_lines_painted = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn try_render_staged_tail(
        &mut self,
        terminal: &mut dyn Terminal,
        doc_len: usize,
        tail_raw: &mut Vec<String>,
        width: usize,
        height: usize,
        mut prev_viewport_top: usize,
        mut viewport_top: usize,
        mut hardware_cursor_row: usize,
    ) -> bool {
        if !crate::mux::viewport_render_enabled()
            || crate::process_env::var("PI_TUI_DEBUG").as_deref() == Some("1")
        {
            return false;
        }
        {
            let state = self.state.borrow();
            if !state.overlay_stack.is_empty()
                || state.previous_lines_overlaid
                || state.previous_lines.is_empty()
                || state.previous_lines.len() < doc_len
                || state.previous_raw_lines.len() != state.previous_lines.len()
            {
                return false;
            }
            let new_total_len = doc_len + tail_raw.len();
            if state.clear_on_shrink && new_total_len < state.max_lines_rendered {
                return false;
            }
        }

        let cursor_pos = self
            .extract_cursor_position(tail_raw, height)
            .map(|(row, col)| (doc_len + row, col));

        let regular = self.regular_mode;
        let (mut tail_norm, previous_lines_len, first_changed, last_changed, pass_unchanged) = {
            let mut state = self.state.borrow_mut();
            let previous_lines_len = state.previous_lines.len();
            let new_total_len = doc_len + tail_raw.len();
            if new_total_len > previous_lines_len
                || previous_lines_len.saturating_sub(new_total_len) > height
            {
                return false;
            }
            let mut tail_norm = Vec::with_capacity(tail_raw.len());
            for (offset, raw_line) in tail_raw.iter().enumerate() {
                let idx = doc_len + offset;
                if idx < previous_lines_len && Self::raw_line_matches(&state, idx, raw_line) {
                    tail_norm.push(state.previous_lines[idx].clone());
                } else {
                    state.normalize_memo.remove(raw_line.as_str());
                    let (norm, _) = Self::normalize_line(&mut state, raw_line, regular);
                    tail_norm.push(norm);
                }
            }
            if tail_norm
                .iter()
                .any(|line| is_image_line(line) || !extract_kitty_image_ids(line).is_empty())
            {
                return false;
            }
            for (row, _) in &state.previous_kitty_rows {
                let row = *row;
                if row >= doc_len {
                    return false;
                }
                let reserved = Self::get_kitty_image_reserved_rows(
                    &state.previous_lines,
                    row,
                    previous_lines_len - 1,
                );
                if row + reserved > doc_len {
                    return false;
                }
            }
            let pass_unchanged = state.previous_lines_painted
                && state.previous_image_rows.is_empty()
                && state.previous_kitty_image_ids.is_empty();
            let mut first_changed = None;
            let mut last_changed = 0usize;
            for idx in doc_len..previous_lines_len.max(new_total_len) {
                // A removed row is a change even when it was empty.
                let old_line = state.previous_lines.get(idx).map(String::as_str);
                let new_line = tail_norm.get(idx - doc_len).map(String::as_str);
                if old_line != new_line {
                    if first_changed.is_none() {
                        first_changed = Some(idx);
                    }
                    last_changed = idx;
                }
            }
            (
                tail_norm,
                previous_lines_len,
                first_changed,
                last_changed,
                pass_unchanged,
            )
        };

        let new_total_len = doc_len + tail_norm.len();
        let Some(first_changed) = first_changed else {
            // Nothing is committed here, so the held frame must already have the new length.
            if previous_lines_len != new_total_len {
                return false;
            }
            self.position_hardware_cursor(terminal, cursor_pos, new_total_len);
            let mut state = self.state.borrow_mut();
            state.previous_viewport_top = prev_viewport_top;
            state.previous_height = height as i64;
            return true;
        };
        if first_changed < prev_viewport_top || first_changed >= new_total_len {
            return false;
        }
        // As in the full pass: a repainted row is live again for the mouse.
        self.mux_live_start = self.mux_live_start.min(first_changed);

        let mut buffer = FRAME_BEGIN.to_string();
        let prev_viewport_bottom = prev_viewport_top + height - 1;
        let move_target_row = first_changed;
        if move_target_row > prev_viewport_bottom {
            let current_screen_row = (hardware_cursor_row as i64 - prev_viewport_top as i64)
                .clamp(0, height as i64 - 1) as usize;
            let move_to_bottom = height - 1 - current_screen_row;
            if move_to_bottom > 0 {
                buffer += &format!("\x1b[{move_to_bottom}B");
            }
            let scroll = move_target_row - prev_viewport_bottom;
            buffer += &"\r\n".repeat(scroll);
            prev_viewport_top += scroll;
            viewport_top += scroll;
            hardware_cursor_row = move_target_row;
        }

        let current_screen_row = hardware_cursor_row as i64 - prev_viewport_top as i64;
        let target_screen_row = move_target_row as i64 - viewport_top as i64;
        let line_diff = target_screen_row - current_screen_row;
        if line_diff > 0 {
            buffer += &format!("\x1b[{line_diff}B");
        } else if line_diff < 0 {
            buffer += &format!("\x1b[{}A", -line_diff);
        }
        buffer += "\r";

        let render_end = last_changed.min(new_total_len.saturating_sub(1));
        let screen_bottom = viewport_top + height - 1;
        let mut passed_rows = 0usize;
        let mut default_state = false;
        let mut i = first_changed;
        while i <= render_end {
            if pass_unchanged && i > first_changed && i < render_end && i <= screen_bottom {
                let tail_idx = i - doc_len;
                let same = {
                    let state = self.state.borrow();
                    state.previous_lines.get(i).map(String::as_str)
                        == Some(tail_norm[tail_idx].as_str())
                };
                if same {
                    passed_rows += 1;
                    i += 1;
                    continue;
                }
            }
            if i > first_changed {
                if passed_rows > 0 {
                    buffer += &format!("\x1b[{passed_rows}B");
                    passed_rows = 0;
                }
                buffer += "\r\n";
            }
            let tail_idx = i - doc_len;
            buffer += "\x1b[2K";
            if !default_state {
                buffer += SEGMENT_RESET;
            }
            let line_width = visible_width(&tail_norm[tail_idx]);
            if line_width > width {
                self.log_over_wide_render(&tail_norm, width, tail_idx, line_width);
                let truncated_line = format!(
                    "{}{}",
                    slice_by_column(&tail_norm[tail_idx], 0, width, true),
                    SEGMENT_RESET
                );
                buffer += &row_from_default_state(&truncated_line);
                tail_norm[tail_idx] = truncated_line;
                default_state = true;
            } else {
                buffer += &row_from_default_state(&tail_norm[tail_idx]);
                default_state = leaves_default_state(&tail_norm[tail_idx], true);
            }
            i += 1;
        }

        let mut final_cursor_row = render_end;
        if previous_lines_len > new_total_len {
            if render_end < new_total_len.saturating_sub(1) {
                let move_down = new_total_len - 1 - render_end;
                buffer += &format!("\x1b[{move_down}B");
                final_cursor_row = new_total_len.saturating_sub(1);
            }
            let extra_lines = previous_lines_len - new_total_len;
            for _ in new_total_len..previous_lines_len {
                buffer += "\r\n\x1b[2K";
                if !default_state {
                    buffer += SEGMENT_RESET;
                }
                default_state = true;
            }
            buffer += &format!("\x1b[{extra_lines}A");
        }

        buffer = self.finish_frame(buffer, cursor_pos, new_total_len, final_cursor_row, width);
        write_bounded(terminal, &buffer);

        let raw_taken = std::mem::take(tail_raw);
        let mut state = self.state.borrow_mut();
        state.cursor_row = new_total_len.saturating_sub(1);
        state.max_lines_rendered = state.max_lines_rendered.max(new_total_len);
        // Erasing removed rows goes down to the previous frame's last row before moving back up,
        // which scrolls the terminal when that row was below the viewport.
        let lowest_row = if previous_lines_len > new_total_len {
            previous_lines_len - 1
        } else {
            final_cursor_row
        };
        let scroll_top = (lowest_row as i64 - height as i64 + 1).max(0) as usize;
        state.previous_viewport_top = prev_viewport_top.max(scroll_top);
        Self::commit_tail_in_place(&mut state, doc_len, tail_norm, raw_taken);
        state.previous_width = width as i64;
        state.previous_height = height as i64;
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn render_changed_range(
        &mut self,
        terminal: &mut dyn Terminal,
        mut new_lines: Vec<String>,
        raw_lines: Vec<String>,
        cursor_pos: Option<(usize, usize)>,
        width: usize,
        height: usize,
        first_changed: usize,
        last_changed: usize,
        append_start: bool,
        prev_viewport_top: &mut usize,
        viewport_top: &mut usize,
        hardware_cursor_row: &mut usize,
        needs_kitty_expansion: bool,
        unchanged_prefix: usize,
    ) {
        let mut buffer = FRAME_BEGIN.to_string();
        buffer += &self.delete_changed_kitty_images(first_changed, last_changed);
        let prev_viewport_bottom = *prev_viewport_top + height - 1;
        let move_target_row = if append_start {
            first_changed - 1
        } else {
            first_changed
        };
        if move_target_row > prev_viewport_bottom {
            let current_screen_row = (*hardware_cursor_row as i64 - *prev_viewport_top as i64)
                .clamp(0, height as i64 - 1) as usize;
            let move_to_bottom = height - 1 - current_screen_row;
            if move_to_bottom > 0 {
                buffer += &format!("\x1b[{move_to_bottom}B");
            }
            let scroll = move_target_row - prev_viewport_bottom;
            buffer += &"\r\n".repeat(scroll);
            *prev_viewport_top += scroll;
            *viewport_top += scroll;
            *hardware_cursor_row = move_target_row;
        }

        let current_screen_row = *hardware_cursor_row as i64 - *prev_viewport_top as i64;
        let target_screen_row = move_target_row as i64 - *viewport_top as i64;
        let line_diff = target_screen_row - current_screen_row;
        if line_diff > 0 {
            buffer += &format!("\x1b[{line_diff}B");
        } else if line_diff < 0 {
            buffer += &format!("\x1b[{}A", -line_diff);
        }
        buffer += if append_start { "\r\n" } else { "\r" };

        let render_end = last_changed.min(new_lines.len().saturating_sub(1));
        // A row inside the range that equals the frame this TUI painted is already on screen: pass
        // over it with a cursor move instead of rewriting it. Only rows on screen qualify (a move
        // down stops at the bottom where a line feed scrolls), never the last row (the frame ends
        // with the cursor where a full rewrite leaves it), and never while an image or a restored
        // frame is involved.
        let pass_unchanged_rows = {
            let state = self.state.borrow();
            let height_changed =
                state.previous_height != 0 && state.previous_height != height as i64;
            state.previous_lines_painted
                && !height_changed
                && !needs_kitty_expansion
                && !state.previous_lines.iter().any(|line| is_image_line(line))
        };
        let screen_bottom = *viewport_top + height - 1;
        let mut passed_rows = 0usize;
        // The terminal state is unknown at frame start; a row clear needs the segment reset only
        // until a row leaves the default state behind it.
        let mut default_state = false;
        let mut i = first_changed;
        while i <= render_end {
            if pass_unchanged_rows
                && i > first_changed
                && i < render_end
                && i <= screen_bottom
                && self.state.borrow().previous_lines.get(i) == Some(&new_lines[i])
            {
                passed_rows += 1;
                i += 1;
                continue;
            }
            if i > first_changed {
                if passed_rows > 0 {
                    buffer += &format!("\x1b[{passed_rows}B");
                }
                passed_rows = 0;
                buffer += "\r\n";
            }
            // PERF-DIVERGENCE(senpi tui.ts): upstream reads the immutable JS string per row; we borrow the row instead of cloning it (the over-wide branch assigns only after the borrow ends). Output bytes are identical.
            let line = &new_lines[i];
            let is_image = is_image_line(line);
            let image_reserved_rows = if is_image {
                Self::get_kitty_image_reserved_rows(&new_lines, i, render_end)
            } else {
                1
            };
            if image_reserved_rows > 1 {
                buffer += &format!("\x1b[2K{SEGMENT_RESET}");
                for _ in 1..image_reserved_rows {
                    buffer += &format!("\r\n\x1b[2K{SEGMENT_RESET}");
                }
                buffer += &format!("\x1b[{}A", image_reserved_rows - 1);
                buffer += line;
                buffer += &format!("\x1b[{}B", image_reserved_rows - 1);
                i += image_reserved_rows;
                default_state = false;
                continue;
            }

            buffer += "\x1b[2K";
            if !default_state {
                buffer += SEGMENT_RESET;
            }
            let line_width = visible_width(line);
            if !is_image && line_width > width {
                self.log_over_wide_render(&new_lines, width, i, line_width);
                let truncated_line =
                    format!("{}{}", slice_by_column(line, 0, width, true), SEGMENT_RESET);
                buffer += &row_from_default_state(&truncated_line);
                new_lines[i] = truncated_line;
                default_state = true;
                i += 1;
                continue;
            }
            buffer += &row_from_default_state(line);
            default_state = leaves_default_state(line, true);
            i += 1;
        }

        let mut final_cursor_row = render_end;
        let previous_lines_len = self.state.borrow().previous_lines.len();
        if previous_lines_len > new_lines.len() {
            if render_end < new_lines.len().saturating_sub(1) {
                let move_down = new_lines.len() - 1 - render_end;
                buffer += &format!("\x1b[{move_down}B");
                final_cursor_row = new_lines.len().saturating_sub(1);
            }
            let extra_lines = previous_lines_len - new_lines.len();
            for _ in new_lines.len()..previous_lines_len {
                buffer += "\r\n\x1b[2K";
                if !default_state {
                    buffer += SEGMENT_RESET;
                }
                default_state = true;
            }
            buffer += &format!("\x1b[{extra_lines}A");
        }

        buffer = self.finish_frame(buffer, cursor_pos, new_lines.len(), final_cursor_row, width);

        // senpi `PI_TUI_DEBUG=1`: dump each differential frame to `/tmp/tui/render-*.log`.
        if crate::process_env::var("PI_TUI_DEBUG").as_deref() == Some("1") {
            self.write_tui_debug_dump(
                TuiDebugFrame {
                    first_changed,
                    viewport_top: *viewport_top,
                    height,
                    line_diff,
                    hardware_cursor_row: *hardware_cursor_row,
                    render_end,
                    final_cursor_row,
                    cursor_pos,
                },
                &new_lines,
                &buffer,
            );
        }

        write_bounded(terminal, &buffer);

        let kitty_image_ids =
            needs_kitty_expansion.then(|| Self::collect_kitty_image_ids(&new_lines));
        let mut state = self.state.borrow_mut();
        state.cursor_row = new_lines.len().saturating_sub(1);
        state.max_lines_rendered = state.max_lines_rendered.max(new_lines.len());
        let scroll_top = (final_cursor_row as i64 - height as i64 + 1).max(0) as usize;
        state.previous_viewport_top = (*prev_viewport_top).max(scroll_top);
        Self::set_previous_lines(&mut state, new_lines, unchanged_prefix);
        Self::store_previous_raw_lines(&mut state, raw_lines);
        if let Some(kitty_image_ids) = kitty_image_ids {
            state.previous_kitty_image_ids = kitty_image_ids;
        }
        state.previous_width = width as i64;
        state.previous_height = height as i64;
    }

    #[allow(clippy::too_many_arguments)]
    fn full_render(
        &mut self,
        terminal: &mut dyn Terminal,
        new_lines: Vec<String>,
        raw_lines: Vec<String>,
        cursor_pos: Option<(usize, usize)>,
        width: usize,
        height: usize,
        clear: bool,
        clear_scrollback: bool,
        append_after_external_write: bool,
    ) {
        self.leave_no_rows();
        self.state.borrow_mut().full_redraw_count += 1;
        let mut buffer = FRAME_BEGIN.to_string();
        if clear {
            if clear_scrollback {
                // A full clear rewrites the scrollback, so no held rows are left stale (#2836).
                let mut state = self.state.borrow_mut();
                state.scrollback_stale = ScrollbackStale::None;
                state.scrollback_replay_count += 1;
            }
            let previous_kitty_ids = self.state.borrow().previous_kitty_image_ids.clone();
            {
                let mut state = self.state.borrow_mut();
                buffer += &Self::delete_kitty_images_in_state(&mut state, previous_kitty_ids);
            }
            buffer += "\x1b[2J\x1b[H";
            if clear_scrollback
                && !self.should_preserve_mux_scrollback()
                && crate::native_platform::node_platform() != "win32"
            {
                buffer += "\x1b[3J";
            }
        } else {
            if append_after_external_write {
                buffer += "\r\n";
            }
            buffer += &format!("\r\x1b[2K{SEGMENT_RESET}");
        }
        let mut i = 0;
        while i < new_lines.len() {
            if i > 0 {
                buffer += "\r\n";
            }
            let line = &new_lines[i];
            let is_image = is_image_line(line);
            let image_reserved_rows = if is_image {
                Self::get_kitty_image_reserved_rows(&new_lines, i, new_lines.len() - 1)
            } else {
                1
            };
            if image_reserved_rows > 1 && image_reserved_rows <= height {
                for _ in 1..image_reserved_rows {
                    buffer += "\r\n";
                }
                buffer += &format!("\x1b[{}A", image_reserved_rows - 1);
                buffer += line;
                buffer += &format!("\x1b[{}B", image_reserved_rows - 1);
                i += image_reserved_rows;
                continue;
            }
            buffer += line;
            i += 1;
        }
        let final_cursor_row = new_lines.len().saturating_sub(1);
        buffer = self.finish_frame(buffer, cursor_pos, new_lines.len(), final_cursor_row, width);
        write_bounded(terminal, &buffer);

        let mut state = self.state.borrow_mut();
        state.cursor_row = new_lines.len().saturating_sub(1);
        if clear {
            state.max_lines_rendered = new_lines.len();
        } else {
            state.max_lines_rendered = state.max_lines_rendered.max(new_lines.len());
        }
        let buffer_length = height.max(new_lines.len());
        state.previous_viewport_top = buffer_length.saturating_sub(height);
        let kitty_image_ids = Self::collect_kitty_image_ids(&new_lines);
        if !kitty_image_ids.is_empty() {
            state.main_screen_kitty_cache.note_lines(&new_lines);
        }
        state.previous_kitty_image_ids = kitty_image_ids;
        Self::set_previous_lines(&mut state, new_lines, 0);
        Self::store_previous_raw_lines(&mut state, raw_lines);
        state.previous_width = width as i64;
        state.previous_height = height as i64;
        if append_after_external_write {
            state.mouse_external_write_pending = false;
        }
        state.placement_epoch += 1;
    }

    fn build_hardware_cursor_sequence(
        &mut self,
        cursor_pos: Option<(usize, usize)>,
        total_lines: usize,
        columns: usize,
    ) -> String {
        let mut buffer = String::new();
        let mut state = self.state.borrow_mut();
        match cursor_pos {
            None if total_lines == 0 => {}
            None => {
                if state.last_cursor_visibility != Some(false) {
                    buffer += "\x1b[?25l";
                    state.last_cursor_visibility = Some(false);
                }
            }
            Some((row, col)) => {
                let target_row = row.min(total_lines.saturating_sub(1));
                let target_col = col.min(columns.saturating_sub(1));
                let row_delta = target_row as i64 - state.hardware_cursor_row as i64;
                if row_delta > 0 {
                    buffer += &format!("\x1b[{row_delta}B");
                } else if row_delta < 0 {
                    buffer += &format!("\x1b[{}A", -row_delta);
                }
                // Vertical moves keep the column, so a cursor already parked in this column needs
                // no move: a frame that changed nothing then writes nothing.
                if state.hardware_cursor_col != Some(target_col) {
                    buffer += &format!("\x1b[{}G", target_col + 1);
                    state.hardware_cursor_col = Some(target_col);
                }
                state.hardware_cursor_row = target_row;
                let show = state.show_hardware_cursor;
                if state.last_cursor_visibility != Some(show) {
                    buffer += if show { "\x1b[?25h" } else { "\x1b[?25l" };
                    state.last_cursor_visibility = Some(show);
                }
            }
        }
        buffer
    }

    fn finish_frame(
        &mut self,
        buffer: String,
        cursor_pos: Option<(usize, usize)>,
        total_lines: usize,
        hardware_cursor_row: usize,
        columns: usize,
    ) -> String {
        {
            let mut state = self.state.borrow_mut();
            state.hardware_cursor_row = hardware_cursor_row;
            // The rows this frame wrote left the cursor after the last of them.
            state.hardware_cursor_col = None;
        }
        let reports = self.frame_reports(&buffer);
        let cursor = self.build_hardware_cursor_sequence(cursor_pos, total_lines, columns);
        // A written frame also carries a pending window title.
        let title = self.take_pending_title();
        format!("{buffer}{cursor}{reports}{title}{FRAME_END}")
    }

    fn position_hardware_cursor(
        &mut self,
        terminal: &mut dyn Terminal,
        cursor_pos: Option<(usize, usize)>,
        total_lines: usize,
    ) {
        let buffer = self.build_hardware_cursor_sequence(
            cursor_pos,
            total_lines,
            terminal.columns() as usize,
        );
        if !buffer.is_empty() {
            let title = self.take_pending_title();
            terminal.write(&format!("{FRAME_BEGIN}{buffer}{title}{FRAME_END}"));
        }
    }

    /// Best-effort diagnostic for a component that rendered a line wider than the terminal
    /// (senpi's `formatOverWideRenderDiagnostic` + `writeRenderDiagnosticBestEffort`, gated by
    /// `overWideCrashDumpWritten` so only the first occurrence per session is logged unless
    /// `PI_TUI_STRICT_RENDER=1`). senpi additionally `stop()`s and throws under strict mode;
    /// that would panic across this crate's `unsafe_code = "forbid"`/`unwrap_used = "deny"`
    /// lint policy, so this port always truncates and logs instead of aborting the process.
    fn log_over_wide_render(
        &mut self,
        lines: &[String],
        terminal_width: usize,
        line_index: usize,
        line_width: usize,
    ) {
        let strict = crate::process_env::var("PI_TUI_STRICT_RENDER").as_deref() == Some("1");
        let already_written = self.state.borrow().over_wide_crash_dump_written;
        if !strict && already_written {
            return;
        }
        let body =
            format_over_wide_render_diagnostic(lines, terminal_width, line_index, line_width);
        let crash_log_path = default_diagnostic_log_directory().join("senpi-crash.log");
        write_render_diagnostic_best_effort(&crash_log_path, &body);
        self.state.borrow_mut().over_wide_crash_dump_written = true;
    }

    /// Dispatch to the visually topmost overlay under the pointer (senpi's
    /// `dispatchMouseToOverlay`). Callers - the alt-screen and main-screen mouse routers -
    /// consult this before falling back to the base [`Container::handle_mouse`] dispatch.
    pub fn dispatch_mouse_to_overlay(
        &mut self,
        event: &TuiMouseEvent,
    ) -> (bool, Option<TuiMouseDispatchResult>) {
        struct OverlayHitLayout {
            component: Rc<RefCell<dyn Component>>,
            row: i64,
            col: i64,
            width: usize,
            height: usize,
        }
        let layouts: Vec<OverlayHitLayout> = {
            let state = self.state.borrow();
            state
                .rendered_overlay_layouts
                .iter()
                .map(|l| OverlayHitLayout {
                    component: Rc::clone(&l.entry_component),
                    row: l.row,
                    col: l.col,
                    width: l.width,
                    height: l.height,
                })
                .collect()
        };
        for OverlayHitLayout {
            component,
            row,
            col,
            width,
            height,
        } in layouts.into_iter().rev()
        {
            if event.screen_x < col
                || event.screen_x >= col + width as i64
                || event.screen_y < row
                || event.screen_y >= row + height as i64
            {
                continue;
            }
            let sub_event = TuiMouseEvent {
                x: event.screen_x - col,
                y: event.screen_y - row,
                width,
                height,
                ..*event
            };
            let result = dispatch_mouse_event(&component, &sub_event);
            return match result {
                Some(mut r) if r.result.focus => {
                    r.focus_target = Some(Rc::clone(&component));
                    (true, Some(r))
                }
                other => (true, other),
            };
        }
        (false, None)
    }
}

impl Default for TuiBase {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(unused)]
fn ensure_get_capabilities_used() -> bool {
    get_capabilities().images_supported
}

#[cfg(test)]
mod tests {
    use super::{IMAGE_RAW_MARKER, SEGMENT_RESET, TuiBase, TuiBaseState};

    fn big_image_line() -> String {
        format!("\x1b_Ga=T,f=100,{}", "A".repeat(200_000))
    }

    fn stored_state(previous_lines: Vec<String>, raw_lines: Vec<String>) -> TuiBaseState {
        let mut state = TuiBaseState::default();
        state.replace_previous_lines(previous_lines);
        TuiBase::store_previous_raw_lines(&mut state, raw_lines);
        state
    }

    /// A throttled frame has a due time the host waits for; an input frame is due at once.
    #[test]
    fn a_throttled_frame_reports_when_it_is_due() {
        let mut base = TuiBase::default();
        assert_eq!(base.render_wait_ms(0), None, "no frame requested");
        base.request_render(false, 100);
        assert!(base.take_due_render(100));
        base.request_render(false, 105);
        let interval = base.min_render_interval_ms();
        assert_eq!(base.render_wait_ms(105), Some(interval - 5));
        assert!(!base.take_due_render(105));
        assert_eq!(base.render_wait_ms(100 + interval), Some(0));
        assert!(base.take_due_render(100 + interval));
        assert_eq!(base.render_wait_ms(100 + interval), None);
        base.request_render_from(false, "input", 100 + interval + 1);
        assert_eq!(base.render_wait_ms(100 + interval + 1), Some(0));
    }

    #[test]
    fn image_rows_are_stored_as_markers() {
        let image = big_image_line();
        let frame = vec![image.clone(), "plain text".to_owned()];
        let state = stored_state(frame.clone(), frame.clone());

        assert_eq!(state.previous_raw_lines[0], IMAGE_RAW_MARKER);
        assert_eq!(state.previous_raw_lines[1], "plain text");
        let raw_bytes: usize = state.previous_raw_lines.iter().map(String::len).sum();
        assert!(
            raw_bytes < 1_000,
            "previous_raw_lines kept {raw_bytes} bytes"
        );
        assert_eq!(state.previous_lines[0], image);
        assert!(state.previous_lines[0].len() > 200_000);
    }

    #[test]
    fn unchanged_image_row_is_detected() {
        let image = big_image_line();
        let frame = vec![image.clone()];
        let state = stored_state(frame.clone(), frame.clone());

        assert!(TuiBase::raw_line_matches(&state, 0, &image));
    }

    #[test]
    fn changed_image_row_is_detected() {
        let image = big_image_line();
        let frame = vec![image];
        let state = stored_state(frame.clone(), frame);

        let changed = big_image_line().replace("a=T,f=100", "a=T,f=200");
        assert!(!TuiBase::raw_line_matches(&state, 0, &changed));
    }

    #[test]
    fn image_row_matches_through_the_normalized_entry() {
        let image = big_image_line();
        let mut state = stored_state(vec![image.clone()], vec![image.clone()]);

        assert!(TuiBase::raw_line_matches(&state, 0, &image));
        // The bounded path stores the normalized form, i.e. the raw row plus `SEGMENT_RESET`.
        state.replace_previous_line(0, format!("{image}{SEGMENT_RESET}"));
        assert!(TuiBase::raw_line_matches(&state, 0, &image));
    }

    #[test]
    fn replacing_one_row_in_place_reindexes_image_rows() {
        let mut state = stored_state(vec!["a".to_owned(), "b".to_owned()], Vec::new());

        state.replace_previous_line(1, big_image_line());
        assert_eq!(state.previous_image_rows, [1]);

        state.replace_previous_line(1, "b".to_owned());
        assert!(state.previous_image_rows.is_empty());
    }

    #[test]
    fn text_rows_compare_exactly() {
        let frame = vec!["hello".to_owned(), String::new()];
        let state = stored_state(frame.clone(), frame);

        assert!(TuiBase::raw_line_matches(&state, 0, "hello"));
        assert!(!TuiBase::raw_line_matches(&state, 0, "hellp"));
        assert!(!TuiBase::raw_line_matches(&state, 0, "hell"));
        assert!(TuiBase::raw_line_matches(&state, 1, ""));
        assert!(!TuiBase::raw_line_matches(&state, 1, "\0"));
        assert!(!TuiBase::raw_line_matches(&state, 2, ""));
    }
}
