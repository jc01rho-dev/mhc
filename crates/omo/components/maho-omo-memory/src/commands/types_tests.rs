use super::{display_line, respond};
use crate::commands::test_support::{FakeContextOptions, fake_command_context};

const SECRET: &str = "ghp_AAAABBBBCCCCDDDD1111";

fn reply(text: &str) -> String {
    let fake = fake_command_context(FakeContextOptions::default());
    respond(&fake.ctx, text, super::NotifyLevel::Info).text
}

#[test]
fn a_secret_split_or_prefixed_by_display_controls_stays_masked() {
    let cases = [
        format!("x\u{200b}{SECRET}"),
        format!("x\u{0007}{SECRET}"),
        "ghp_AAAABBBB\u{200b}CCCCDDDD1111".to_owned(),
        "ghp_AAAABBBB\u{1b}[32mCCCCDDDD1111".to_owned(),
        "ghp_AAAABBBB\u{1b}[mCCCCDDDD1111".to_owned(),
        "ghp_AAAABBBB\u{000b}CCCCDDDD1111".to_owned(),
        "ghp_AAAABBBB\u{000c}CCCCDDDD1111".to_owned(),
        "ghp_AAAABBBB\rCCCCDDDD1111".to_owned(),
        "ghp_AAAABBBB\u{3164}CCCCDDDD1111".to_owned(),
        "ghp_AAAABBBB\u{1b}CCCCDDDD1111".to_owned(),
    ];
    for stored in cases {
        for answer in [
            reply(&format!("before {stored} after")),
            reply(&format!("before {} after", display_line(&stored))),
        ] {
            assert!(answer.contains("***"), "{answer:?}");
            assert!(!answer.contains("DDDD1111"), "{answer:?}");
        }
    }
}

#[test]
fn an_escape_sequence_cannot_hide_the_condition_of_a_rule() {
    for stored in [
        "Allow deployment\u{1b}] only after approval",
        "Allow deployment\u{1b}] only after approval\u{0007}",
        "Allow deployment\u{009d} only after approval",
    ] {
        let answer = reply(stored);
        assert!(answer.contains("only after approval"), "{answer:?}");
        assert!(!answer.chars().any(char::is_control), "{answer:?}");
    }
}

#[test]
fn crlf_is_normalized_before_masking_and_plain_text_agrees_with_respond() {
    assert_eq!(super::plain_text("a\r\nb"), "a\nb");
    assert_eq!(display_line("a\r\nb"), "a b");
}

#[test]
fn words_around_ordinary_white_space_are_never_masked_as_one_value() {
    for blank in ["\t", "\n"] {
        let stored = format!("token=example{blank}Never deploy automatically");
        assert_eq!(reply(&stored), stored);
        assert_eq!(
            display_line(&stored),
            "token=example Never deploy automatically"
        );
    }
}
