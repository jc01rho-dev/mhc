use super::*;

#[test]
fn a_filesystem_error_names_its_errno_and_never_its_text() {
    let error = Error::new(
        ErrorKind::PermissionDenied,
        "/home/someone/.secret/auth.json",
    );
    assert_eq!(describe_io_failure(&error), "EACCES");
    let missing = Error::new(ErrorKind::NotFound, "/home/someone/projects");
    assert_eq!(describe_io_failure(&missing), "ENOENT");
    assert_eq!(
        describe_io_failure(&Error::new(ErrorKind::IsADirectory, "x")),
        "EISDIR"
    );
}

#[test]
fn an_error_of_no_known_kind_is_an_unexpected_error() {
    let error = Error::other("/home/someone/quoted text");
    assert_eq!(describe_io_failure(&error), UNEXPECTED_ERROR);
}

#[test]
fn a_parse_error_names_its_position_and_never_the_source() {
    let Err(error) = serde_json::from_str::<serde_json::Value>("{\n  \"apiKey\": sk-secret }")
    else {
        panic!("the document is not JSON");
    };
    let reason = describe_json_failure(&error);
    assert!(
        reason.starts_with("not valid JSON at line 2 column "),
        "{reason}"
    );
    assert!(!reason.contains("secret"));
}
