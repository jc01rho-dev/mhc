//! Port of senpi modes/rpc/extension-error-event.ts.

use maho_core::extensions::error_notice::describe_extension_error;
use maho_ext_api::ExtensionError;
use serde_json::{Value, json};

/// The RPC `extension_error` record. `error` stays the raw message for existing clients; `notice` is what a
/// client shows a person (senpi#4990). Neither carries the stack, which stays in the host's debug log.
pub fn extension_error_event(failure: &ExtensionError, log_path: &str) -> Value {
    json!({
        "type": "extension_error",
        "extensionPath": failure.extension_path,
        "event": failure.event,
        "error": failure.error,
        "notice": describe_extension_error(failure, Some(log_path)).to_json(),
    })
}
