use maho_ext_api::user_facing_error::{sanitize_user_facing_info, strip_ansi_sequences};
use maho_ext_api::{
    ExtensionError, ExtensionFailure, UserFacingError, UserFacingErrorInfo,
    extension_failure_fields, user_facing_error_of,
};

fn info(code: &str, message: &str) -> UserFacingErrorInfo {
    UserFacingErrorInfo {
        code: code.to_owned(),
        message: message.to_owned(),
        action: None,
        docs_url: None,
    }
}

fn failure_with(info: UserFacingErrorInfo) -> ExtensionFailure {
    ExtensionFailure {
        user_facing: Some(Box::new(info)),
        ..ExtensionFailure::new("raw")
    }
}

#[test]
fn the_class_and_a_structural_failure_carry_the_same_contract() {
    let contract = UserFacingErrorInfo {
        action: Some("Wait until 09:00.".to_owned()),
        ..info("QUOTA_EXHAUSTED", "The image quota is used up.")
    };
    let from_class: ExtensionFailure = UserFacingError::new(contract.clone()).into();
    let structural = failure_with(contract.clone());
    assert_eq!(user_facing_error_of(&from_class), Some(contract.clone()));
    assert_eq!(user_facing_error_of(&structural), Some(contract));
    assert_eq!(
        UserFacingError::new(info("C", "m")).message(),
        "C: m",
        "the raw message carries the code"
    );
    assert!(
        from_class.message.starts_with("QUOTA_EXHAUSTED: "),
        "{}",
        from_class.message
    );
}

#[test]
fn a_failure_without_a_usable_contract_is_unexpected() {
    assert_eq!(user_facing_error_of(&ExtensionFailure::new("x")), None);
    for rejected in [
        info("", "m"),
        info("C", ""),
        info("C", "  \n "),
        info("not a code", "m"),
        info("1LEADING_DIGIT", "m"),
        info(&"A".repeat(65), "m"),
    ] {
        assert_eq!(
            user_facing_error_of(&failure_with(rejected.clone())),
            None,
            "{rejected:?}"
        );
    }
    let longest = info(&"A".repeat(64), "m");
    assert_eq!(
        user_facing_error_of(&failure_with(longest.clone())),
        Some(longest)
    );
}

#[test]
fn only_http_links_survive_as_docs_urls() {
    let with = |url: &str| UserFacingErrorInfo {
        docs_url: Some(url.to_owned()),
        ..info("C", "m")
    };
    for kept in ["https://example.com/help", "HTTP://example.com"] {
        assert_eq!(
            sanitize_user_facing_info(&with(kept)).and_then(|info| info.docs_url),
            Some(kept.to_owned())
        );
    }
    for dropped in [
        "file:///etc/passwd",
        "https://",
        "https://a b",
        "example.com",
    ] {
        let sanitized = sanitize_user_facing_info(&with(dropped));
        assert_eq!(sanitized, Some(info("C", "m")), "{dropped}");
    }
}

#[test]
fn coded_fields_reduce_to_one_clean_line() {
    let sanitized = sanitize_user_facing_info(&UserFacingErrorInfo {
        code: "C".to_owned(),
        message: "line1\nline2 \u{1b}[31mred\u{1b}[0m".to_owned(),
        action: Some("do\r\nthis\u{7}".to_owned()),
        docs_url: None,
    });
    assert_eq!(
        sanitized,
        Some(UserFacingErrorInfo {
            code: "C".to_owned(),
            message: "line1 line2 red".to_owned(),
            action: Some("do this".to_owned()),
            docs_url: None,
        })
    );
}

#[test]
fn a_field_is_capped_by_characters() {
    let sanitized = sanitize_user_facing_info(&info("C", &"\u{1f600}".repeat(1500)));
    assert_eq!(
        sanitized.map(|info| info.message.chars().count()),
        Some(1000)
    );
}

#[test]
fn failure_fields_carry_message_stack_and_the_contract() {
    let mut failure = failure_with(info("C", "m"));
    failure.stack = Some("Error: raw\n    at x (a.rs:1:1)".to_owned());
    let fields = extension_failure_fields(&failure);
    assert_eq!(fields.error, "raw");
    assert_eq!(fields.stack, failure.stack);
    assert_eq!(fields.user_facing, Some(info("C", "m")));

    let error = ExtensionError::from_failure("/opt/app/omo.js", "context", &failure);
    assert_eq!(error.extension_path, "/opt/app/omo.js");
    assert_eq!(error.event, "context");
    assert_eq!(error.error, "raw");
    assert_eq!(error.stack, failure.stack);
    assert_eq!(error.user_facing, Some(info("C", "m")));

    let plain = ExtensionError::from_failure("x", "y", &ExtensionFailure::new("boom"));
    assert_eq!(plain.user_facing, None);
    assert_eq!(plain.stack, None);
}

#[test]
fn terminal_sequences_are_removed_and_unfinished_ones_are_kept() {
    for (raw, expected) in [
        ("a\u{1b}]52;c;Zm9v\u{7}b", "ab"),
        ("a\u{1b}]0;title\u{1b}\\b", "ab"),
        ("a\u{1b}]0;title\u{9c}b", "ab"),
        ("a\u{1b}]52;c;payload", "a"),
        ("a\u{1b}[31mred\u{1b}[0m", "ared"),
        ("a\u{9b}2Jb", "ab"),
        ("a\u{1b}[123", "a\u{1b}[123"),
        ("plain", "plain"),
    ] {
        assert_eq!(strip_ansi_sequences(raw), expected, "{raw:?}");
    }
}
