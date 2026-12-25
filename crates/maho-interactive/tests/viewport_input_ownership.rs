//! Port of senpi `packages/tui/test/viewport-input-ownership.test.ts` (senpi#9185): a focused
//! component that keeps the viewport keys receives the page keys before the transcript scrolls.

use std::rc::Rc;
use std::sync::Arc;

use maho_core::session_manager::SessionTreeNode;
use maho_interactive::components::custom_editor::{CustomEditor, CustomEditorOptions};
use maho_interactive::components::extension_editor::editor_theme;
use maho_interactive::components::session_selector::{
    SessionSelectorComponent, arm_session_load_finished,
};
use maho_interactive::components::session_selector_search::SessionInfo;
use maho_interactive::components::tree_selector::{FilterMode, TreeSelectorComponent};
use maho_interactive::theme::{ColorMode, Theme};
use maho_tui::autocomplete::{
    ApplyCompletionResult, AutocompleteItem, AutocompleteProvider, AutocompleteSuggestions,
};
use maho_tui::components::editor::EditorTuiHost;
use maho_tui::editor_component::EditorComponent;
use maho_tui::keybindings::KeybindingsManager;
use maho_tui::tui::Component;
use maho_tui::tui_alt_screen::TuiAltScreen;

struct Host;
impl EditorTuiHost for Host {
    fn request_render(&self) {}
    fn terminal_rows(&self) -> usize {
        36
    }
}

fn theme() -> Theme {
    Theme::builtin("dark", ColorMode::Truecolor).expect("builtin dark theme")
}

fn keybindings() -> Arc<KeybindingsManager> {
    Arc::new(KeybindingsManager::new(
        maho_core::keybindings::keybindings().clone(),
        maho_tui::keybindings::KeybindingsConfig::default(),
    ))
}

struct Completions;

impl AutocompleteProvider for Completions {
    fn get_suggestions(
        &mut self,
        _lines: &[String],
        _cursor_line: usize,
        _cursor_col: usize,
        _force: bool,
    ) -> Option<AutocompleteSuggestions> {
        // Tab applies a lone suggestion at once, so a menu needs two.
        let items = ["first", "second"].map(|value| AutocompleteItem {
            value: value.to_string(),
            label: value.to_string(),
            description: None,
        });
        Some(AutocompleteSuggestions {
            items: items.into(),
            prefix: String::new(),
        })
    }

    fn apply_completion(
        &self,
        _lines: &[String],
        _cursor_line: usize,
        _cursor_col: usize,
        item: &AutocompleteItem,
        _prefix: &str,
    ) -> ApplyCompletionResult {
        ApplyCompletionResult {
            lines: vec![item.value.clone()],
            cursor_line: 0,
            cursor_col: item.value.len(),
        }
    }
}

#[test]
fn the_prompt_editor_keeps_the_page_keys_only_while_its_completion_menu_is_open() {
    let mut editor = CustomEditor::new(
        Rc::new(Host),
        editor_theme(&theme()),
        keybindings(),
        CustomEditorOptions::default(),
    );
    editor.set_autocomplete_provider(Box::new(Completions));
    assert!(!editor.captures_viewport_input());
    editor.handle_input("\t");
    assert!(editor.captures_viewport_input());
    editor.handle_input("\x1b");
    assert!(!editor.captures_viewport_input());
}

#[test]
fn the_alt_screen_leaves_page_keys_to_a_focused_custom_editor_while_its_menu_is_open() {
    let mut editor = CustomEditor::new(
        Rc::new(Host),
        editor_theme(&theme()),
        keybindings(),
        CustomEditorOptions::default(),
    );
    editor.set_autocomplete_provider(Box::new(Completions));
    let editor = Rc::new(std::cell::RefCell::new(editor));
    let focus: Rc<std::cell::RefCell<dyn Component>> = editor.clone();
    let mut alt = TuiAltScreen::new();
    alt.base.set_focus(Some(focus));
    assert!(alt.handle_viewport_input("\x1b[6~", false));
    alt.handle_terminal_input("\t", false);
    assert!(editor.borrow().editor.is_showing_autocomplete());
    assert!(!alt.handle_viewport_input("\x1b[6~", false));
}

#[test]
fn the_session_selector_keeps_the_page_keys_until_renaming_starts() {
    let mut selector = SessionSelectorComponent::new(
        &theme(),
        keybindings(),
        Box::new(|_| Vec::new()),
        Box::new(|_| Vec::new()),
        Box::new(|_| {}),
        Box::new(|| {}),
        Box::new(|| {}),
        Box::new(|| {}),
        None,
        None,
        None,
        None,
    );
    assert!(selector.captures_viewport_input());
    selector.enter_rename_mode("/s/a.jsonl", None);
    assert!(!selector.captures_viewport_input());
    selector.handle_input("\x1b");
    assert!(selector.captures_viewport_input());
}

fn entry(id: &str, parent_id: Option<&str>, role: &str, text: &str) -> SessionTreeNode {
    SessionTreeNode {
        entry: serde_json::json!({
            "id": id,
            "parentId": parent_id,
            "type": "message",
            "message": { "role": role, "content": [{ "type": "text", "text": text }] }
        }),
        children: Vec::new(),
        label: None,
        label_timestamp: None,
    }
}

fn tree() -> Vec<SessionTreeNode> {
    let mut root = entry("root", None, "user", "root question");
    root.children = vec![
        entry("leaf-a", Some("root"), "assistant", "assistant: answer a"),
        entry("leaf-b", Some("root"), "assistant", "assistant: answer b"),
    ];
    vec![root]
}

#[test]
fn the_tree_selector_keeps_the_page_keys_until_a_label_is_being_edited() {
    let mut selector = TreeSelectorComponent::new(
        &theme(),
        keybindings(),
        tree(),
        Some("leaf-b"),
        24,
        Box::new(|_| {}),
        Box::new(|| {}),
        None,
        None,
        Some(FilterMode::Default),
        None,
    );
    assert!(selector.captures_viewport_input());
    selector.show_label_input("leaf-b", None);
    assert!(!selector.captures_viewport_input());
    selector.handle_input("\x1b");
    assert!(selector.captures_viewport_input());
}

fn native_mode() -> (
    maho_interactive::interactive_mode::InteractiveMode,
    tempfile::TempDir,
) {
    let (mode, directory, _session) =
        super::runtime35_native::native_mode_with_session_and_provider_retaining_session(
            None,
            |cwd| maho_core::session_manager::SessionManager::in_memory(cwd, None, None),
            "faux",
            "faux-1",
            false,
        );
    (mode, directory)
}

#[test]
fn the_mode_answers_for_the_editor_that_would_receive_the_next_key() {
    let (mut mode, _directory) = native_mode();
    assert!(!mode.captures_viewport_input());
    mode.editor.editor.set_text("/thi");
    mode.render(80);
    mode.handle_input_at("\t", 0);
    assert!(mode.editor.editor.is_showing_autocomplete());
    assert!(mode.captures_viewport_input());
    mode.handle_input_at("\x1b", 1);
    assert!(!mode.captures_viewport_input());
}

#[tokio::test]
async fn the_mode_answers_for_the_open_dialog() {
    use maho_interactive::interactive_extension_ui::UiRequest;
    let (mut mode, _directory) = native_mode();
    // A select dialog is not a list over the viewport; the session selector is.
    let (reply, _answer) = tokio::sync::oneshot::channel();
    mode.handle_ui_request(UiRequest::Select {
        title: "Pick".into(),
        options: vec!["a".into(), "b".into()],
        timeout_ms: None,
        reply,
        private: Default::default(),
    });
    assert!(mode.render(80).join("\n").contains("Pick"));
    assert!(!mode.captures_viewport_input());
    mode.handle_input_at("\x1b", 0);

    mode.submit("/resume", Default::default())
        .await
        .expect("session selector");
    assert!(mode.render(80).join("\n").contains("Resume Session"));
    assert!(mode.captures_viewport_input());
    mode.handle_input_at("\x1b", 1);
    assert!(!mode.captures_viewport_input());
}

#[test]
fn a_loaded_session_selector_still_keeps_the_page_keys() {
    let session = SessionInfo {
        path: "/s/a.jsonl".to_owned(),
        id: "a".to_owned(),
        cwd: "/s".to_owned(),
        name: None,
        parent_session_path: None,
        modified_ms: 1_000,
        message_count: 1,
        first_message: "a".to_owned(),
        all_messages_text: String::new(),
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    arm_session_load_finished(done_tx);
    let mut selector = SessionSelectorComponent::new(
        &theme(),
        keybindings(),
        Box::new(move |_| vec![session.clone()]),
        Box::new(|_| Vec::new()),
        Box::new(|_| {}),
        Box::new(|| {}),
        Box::new(|| {}),
        Box::new(|| {}),
        None,
        None,
        Some("/s/a.jsonl"),
        None,
    );
    done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("session list load finished");
    let rendered = selector.render(80).join("\n");
    assert!(rendered.contains("Resume Session"), "{rendered}");
    assert!(selector.captures_viewport_input());
    selector.enter_rename_mode("/s/a.jsonl", None);
    assert!(!selector.captures_viewport_input());
}
