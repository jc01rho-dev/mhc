use crate::method_effects::{MethodEffect, method_effect};

/// Whether the command itself refreshes activity, apart from attached-client keepalives: every command but a read.
pub fn refreshes_session_activity(command: &str) -> bool {
    method_effect(command) != Some(MethodEffect::Read)
}
