use super::*;

fn left_press(x: i64) -> TuiMouseEvent {
    TuiMouseEvent {
        event_type: TuiMouseEventType::Press,
        button: TuiMouseButton::Left,
        x,
        y: 0,
        screen_x: x,
        screen_y: 0,
        width: 40,
        height: 1,
        shift: false,
        alt: false,
        ctrl: false,
        wheel_delta: None,
        click_count: None,
    }
}

#[test]
fn mouse_click_offsets_by_custom_prompt_width() {
    let mut input = Input::new(InputOptions {
        prompt: Some("Search: ".into()),
        ..Default::default()
    });
    input.set_value("abcdef");
    input.render(40);
    input.handle_mouse(&left_press(8 + 2));
    assert_eq!(input.cursor, 2);
    input.handle_mouse(&left_press(8));
    assert_eq!(input.cursor, 0);
}

#[test]
fn replacing_a_value_snaps_the_cursor_to_a_grapheme_boundary() {
    for original in ["a", "ab"] {
        let mut input = Input::new(InputOptions::default());
        for ch in original.chars() {
            input.handle_input(&ch.to_string());
        }
        input.set_value("e\u{301}x");
        assert_eq!(input.cursor, "e\u{301}x".len());
        input.handle_input("z");
        assert_eq!(input.get_value(), "e\u{301}xz");
    }
}

#[test]
fn set_value_ends_the_previous_edit_and_appends() {
    let mut input = Input::new(InputOptions::default());
    input.handle_input("draft");
    input.handle_input("\x01");
    input.set_value("draft");
    input.handle_input("!");
    assert_eq!(input.get_value(), "draft!");
    input.handle_input("\x1b[45;5u");
    assert_eq!(input.get_value(), "draft");
    input.handle_input("\x1b[45;5u");
    assert_eq!(input.get_value(), "");
}

#[test]
fn set_value_undoes_new_typing_separately_from_a_clear() {
    let mut input = Input::new(InputOptions::default());
    input.handle_input("draft");
    input.set_value("");
    input.handle_input("x");
    input.handle_input("\x1b[45;5u");
    assert_eq!(input.get_value(), "");
    input.handle_input("\x1b[45;5u");
    assert_eq!(input.get_value(), "draft");
}

#[test]
fn set_value_separates_kills_and_cancels_yank_pop() {
    let mut input = Input::new(InputOptions::default());
    input.handle_input("one two");
    input.handle_input("\x17");
    input.set_value("next");
    input.handle_input("\x17");
    input.handle_input("\x19");
    assert_eq!(input.get_value(), "next");
    input.set_value("replacement");
    input.handle_input("\x1by");
    assert_eq!(input.get_value(), "replacement");
}

#[test]
fn set_value_does_not_make_a_secret_prefill_undoable() {
    let mut input = Input::new(InputOptions {
        secret: true,
        ..InputOptions::default()
    });
    input.set_value("previous");
    input.handle_input("\x01");
    input.set_value("new");
    input.handle_input("!");
    assert_eq!(input.get_value(), "new!");
    input.handle_input("\x1b[45;5u");
    input.handle_input("\x1b[45;5u");
    assert_eq!(input.get_value(), "new");
}
