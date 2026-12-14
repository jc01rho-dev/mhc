use maho_ext_api::{ExtensionError, UserFacingErrorInfo};
use maho_rpc::extension_error_event::extension_error_event;

const LOG: &str = "~/.maho/agent/maho-debug.log";
const STACK_FRAME: &str = "at secretFrame (/home/user/private/flaky.js:9:9)";

fn failure(user_facing: Option<UserFacingErrorInfo>) -> ExtensionError {
    ExtensionError {
        extension_path: "/opt/app/flaky.js".to_owned(),
        event: "tool_call".to_owned(),
        error: "boom".to_owned(),
        stack: Some(format!("Error: boom\n    {STACK_FRAME}")),
        user_facing,
    }
}

#[test]
fn an_uncoded_record_carries_the_notice_and_log_path_but_never_the_stack() {
    let record = extension_error_event(&failure(None), LOG);
    assert_eq!(record["type"], "extension_error");
    assert_eq!(record["extensionPath"], "/opt/app/flaky.js");
    assert_eq!(record["event"], "tool_call");
    assert_eq!(record["error"], "boom");
    assert_eq!(record["notice"]["kind"], "unexpected");
    assert_eq!(record["notice"]["source"], "flaky");
    assert_eq!(record["notice"]["logPath"], LOG);
    let wire = record.to_string();
    assert!(record.get("stack").is_none());
    assert!(record["notice"].get("stack").is_none());
    assert!(!wire.contains("secretFrame"), "{wire}");
    assert!(!wire.contains("/home/user/private"), "{wire}");
}

#[test]
fn a_coded_record_carries_the_contract_notice_and_never_the_stack() {
    let record = extension_error_event(
        &failure(Some(UserFacingErrorInfo {
            code: "NEEDS_LOGIN".to_owned(),
            message: "Sign in first.".to_owned(),
            action: Some("Run /login.".to_owned()),
            docs_url: Some("https://example.com/login".to_owned()),
        })),
        LOG,
    );
    assert_eq!(record["notice"]["kind"], "user");
    assert_eq!(record["notice"]["code"], "NEEDS_LOGIN");
    assert_eq!(record["notice"]["docsUrl"], "https://example.com/login");
    assert!(record["notice"].get("logPath").is_none());
    assert!(record.get("stack").is_none());
    assert!(!record.to_string().contains("secretFrame"));
}
