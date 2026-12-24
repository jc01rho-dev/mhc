//! Port of senpi packages/ai/src/api/strict-tool-rejections.ts (senpi#9396).

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

use crate::session_resources::register_session_resource_cleanup;

/// Why Claude refused a request's strict tools, as recorded in a fallback diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictToolRejectionReason {
    /// The strict tools exceed Claude's limits.
    StrictToolLimitsExceeded,
    /// A strict tool schema has a keyword that is not part of JSON Schema, which Claude 5.6 and later reject.
    StrictToolSchemaUnsupported,
    /// The reply stopped because Claude could not produce output matching a strict schema.
    SchemaEnforcementFailed,
}

impl StrictToolRejectionReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StrictToolLimitsExceeded => "strict_tool_limits_exceeded",
            Self::StrictToolSchemaUnsupported => "strict_tool_schema_unsupported",
            Self::SchemaEnforcementFailed => "schema_enforcement_failed",
        }
    }
}

/// Claude rejects (on the Anthropic API and on Bedrock) a request whose strict tools exceed its limits with one of
/// these messages. Observed limits: 20 strict tools, and 16 optional or union-typed parameters across all strict tools.
const STRICT_TOOL_LIMIT_ERROR_MESSAGES: [&str; 3] = [
    "The compiled grammar is too large",
    "Too many strict tools (",
    "Schemas contains too many parameters with union types (",
];

/// Claude 5.6 and later reject keywords outside JSON Schema in strict schemas, such as OpenAPI's nullable.
const STRICT_TOOL_SCHEMA_ERROR_MESSAGE: &str =
    "is not supported, because it is not a JSON Schema keyword";

/// Returns why a provider error message rejects the request's strict tools, or None for any other error.
pub fn strict_tool_rejection_reason(message: &str) -> Option<StrictToolRejectionReason> {
    if STRICT_TOOL_LIMIT_ERROR_MESSAGES
        .iter()
        .any(|limit_message| message.contains(limit_message))
    {
        return Some(StrictToolRejectionReason::StrictToolLimitsExceeded);
    }
    if message.contains(STRICT_TOOL_SCHEMA_ERROR_MESSAGE) {
        return Some(StrictToolRejectionReason::StrictToolSchemaUnsupported);
    }
    None
}

/// Sessions whose strict tools Claude rejected or could not follow. Their later requests send strict-prefer
/// tools non-strict right away: the tool set rarely changes between turns, so trying strict again would only
/// repeat the failure, and switching back to strict later would rewrite the tool definitions and miss the prompt
/// cache. Shared by the Anthropic and Bedrock providers, which run the same Claude checks.
const MAX_SESSIONS_WITH_REJECTED_STRICT_TOOLS: usize = 10_000;

static SESSIONS_WITH_REJECTED_STRICT_TOOLS: LazyLock<Mutex<RejectedStrictToolsSessions>> =
    LazyLock::new(|| Mutex::new(RejectedStrictToolsSessions::default()));

#[derive(Default)]
struct RejectedStrictToolsSessions {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl RejectedStrictToolsSessions {
    fn insert(&mut self, session_id: String) {
        if !self.set.insert(session_id.clone()) {
            return;
        }
        self.order.push_back(session_id);
        while self.set.len() > MAX_SESSIONS_WITH_REJECTED_STRICT_TOOLS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.set.remove(&oldest);
        }
    }
}

static REJECTED_STRICT_TOOLS_CLEANUP: LazyLock<()> = LazyLock::new(|| {
    let _ = register_session_resource_cleanup(Arc::new(|session_id: Option<&str>| {
        let mut sessions = SESSIONS_WITH_REJECTED_STRICT_TOOLS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match session_id {
            Some(session_id) => {
                sessions.set.remove(session_id);
                sessions.order.retain(|id| id != session_id);
            }
            None => {
                sessions.set.clear();
                sessions.order.clear();
            }
        }
        Ok(())
    }));
});

/// Records that Claude rejected a session's strict tools; does nothing without a session.
pub fn mark_strict_tools_rejected(session_id: Option<&str>) {
    let _ = LazyLock::force(&REJECTED_STRICT_TOOLS_CLEANUP);
    let Some(session_id) = session_id else {
        return;
    };
    SESSIONS_WITH_REJECTED_STRICT_TOOLS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(session_id.to_owned());
}

/// Returns true when Claude rejected the strict tools of an earlier request of this session.
pub fn have_strict_tools_been_rejected(session_id: Option<&str>) -> bool {
    let _ = LazyLock::force(&REJECTED_STRICT_TOOLS_CLEANUP);
    let Some(session_id) = session_id else {
        return false;
    };
    SESSIONS_WITH_REJECTED_STRICT_TOOLS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .set
        .contains(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_tool_rejection_reason_matches_observed_claude_errors() {
        assert_eq!(
            strict_tool_rejection_reason("The compiled grammar is too large"),
            Some(StrictToolRejectionReason::StrictToolLimitsExceeded)
        );
        assert_eq!(
            strict_tool_rejection_reason("Too many strict tools (21)"),
            Some(StrictToolRejectionReason::StrictToolLimitsExceeded)
        );
        assert_eq!(
            strict_tool_rejection_reason(
                "Schemas contains too many parameters with union types (17)"
            ),
            Some(StrictToolRejectionReason::StrictToolLimitsExceeded)
        );
        assert_eq!(
            strict_tool_rejection_reason(
                "tools.create_ticket.input_schema: property 'x-order' at '#/properties/title' is not supported, because it is not a JSON Schema keyword. Remove it."
            ),
            Some(StrictToolRejectionReason::StrictToolSchemaUnsupported)
        );
        assert_eq!(strict_tool_rejection_reason("invalid request"), None);
    }

    #[test]
    fn rejected_strict_tools_are_tracked_per_session_and_cleaned_up() {
        let session = "strict-tool-rejections-test-session";
        assert!(!have_strict_tools_been_rejected(Some(session)));
        mark_strict_tools_rejected(None);
        assert!(!have_strict_tools_been_rejected(None));
        mark_strict_tools_rejected(Some(session));
        assert!(have_strict_tools_been_rejected(Some(session)));
        assert!(!have_strict_tools_been_rejected(Some("other-session")));
        let _ = crate::session_resources::cleanup_session_resources(Some(session));
        assert!(!have_strict_tools_been_rejected(Some(session)));
    }
}
