//! Display text cleanup for user-facing memory command replies (pin `display-text.ts`).

/// Characters a terminal or UI drops or treats as invisible formatting.
fn is_unsafe_display_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{0000}'..='\u{001f}'
            | '\u{007f}'..='\u{009f}'
            | '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

/// Replace every display-dropped control with `replacement` (pin `stripDisplayControls`).
pub fn strip_display_controls(value: &str, replacement: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        if is_unsafe_display_control(ch) {
            output.push_str(replacement);
        } else {
            output.push(ch);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_controls_are_replaced_and_ordinary_text_stays() {
        assert_eq!(strip_display_controls("a\u{200b}b\u{0007}c", ""), "abc");
        assert_eq!(
            strip_display_controls("a\u{200b}b", "\u{200b}"),
            "a\u{200b}b"
        );
        assert_eq!(strip_display_controls("plain text", ""), "plain text");
    }

    #[test]
    fn keeps_joiners_and_ordinary_text_and_drops_controls() {
        assert_eq!(
            strip_display_controls("배포 전에 \u{001b}[32m확인\u{001b}[0m\u{0007}\u{202e}", ""),
            "배포 전에 [32m확인[0m"
        );
        assert_eq!(
            strip_display_controls("می\u{200c}خواهم", ""),
            "می\u{200c}خواهم"
        );
    }
}
