//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[path = "autocomplete_slash_dollar_tests.rs"]
pub mod autocomplete_slash_dollar_tests;
#[path = "editor_marker_tests.rs"]
pub mod editor_marker_tests;
#[path = "editor_tests.rs"]
pub mod editor_tests;
#[path = "input_tests.rs"]
pub mod input_tests;
#[path = "issue_622_tests.rs"]
pub mod issue_622_tests;
#[path = "layout_tests.rs"]
pub mod layout_tests;
#[path = "main_screen_kitty_cache_tests.rs"]
pub mod main_screen_kitty_cache_tests;
#[path = "markdown_emphasis.rs"]
pub mod markdown_emphasis;
#[path = "markdown_golden.rs"]
pub mod markdown_golden;
#[path = "mouse_input_tests.rs"]
pub mod mouse_input_tests;
#[path = "regression_3669_tests.rs"]
pub mod regression_3669_tests;
#[path = "scrollback_replay_hold_tests.rs"]
pub mod scrollback_replay_hold_tests;
#[path = "select_list_tests.rs"]
pub mod select_list_tests;
#[cfg(target_os = "linux")]
#[path = "terminal_pty.rs"]
pub mod terminal_pty;
#[path = "terminal_title_frame.rs"]
pub mod terminal_title_frame;
#[path = "text_box_reuse_tests.rs"]
pub mod text_box_reuse_tests;
#[path = "tui_lifecycle_tests.rs"]
pub mod tui_lifecycle_tests;
#[path = "tui_main_screen_mouse.rs"]
pub mod tui_main_screen_mouse;
#[path = "tui_screen_golden.rs"]
pub mod tui_screen_golden;
#[path = "width_golden.rs"]
pub mod width_golden;
#[path = "write_backpressure_tests.rs"]
pub mod write_backpressure_tests;

// Helpers several test modules share, declared once so each file compiles once.
#[path = "common/mod.rs"]
pub mod common;
#[path = "cursor_marker_output_tests.rs"]
pub mod cursor_marker_output_tests;
