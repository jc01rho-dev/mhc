//! The FAP `harnesses` tool: the agents this host can run a thread on, each with what it supports (#15871).
//!
//! Upstream counterpart: `thread/tools/harnesses.ts` and `thread/contracts/harnesses.ts`. omo is a FAP host whose
//! one harness is omo itself. `binary` is always null: the launcher's absolute path names the user's home.

use serde::{Deserialize, Serialize};

const OMO_HARNESS_ID: &str = "omo";

/// FAP's permission presets; omo's own modes add `workspace` and `ask`, which FAP does not name.
pub const HARNESS_PRESETS: [&str; 4] = ["full-access", "auto", "accept-edits", "read-only"];

/// The thinking levels every FAP harness row names.
pub const HARNESS_REASONING: [&str; 8] = [
    "off",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "persistent",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCapabilities {
    pub steer: bool,
    pub resume: bool,
    pub fork: bool,
    /// Absent: the harness takes no `json_schema`, so a create carrying one is refused `unsupported`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<String>,
    pub usage: String,
    pub presets: Vec<String>,
    pub reasoning: Vec<String>,
    pub handover: String,
    pub models: String,
    pub placement: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessRow {
    pub id: String,
    pub label: String,
    pub origin: String,
    pub capabilities: HarnessCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    pub binary: Option<String>,
    pub version: Option<String>,
    pub available: bool,
    pub route: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessesOk {
    pub kind: String,
    pub device: String,
    pub harnesses: Vec<HarnessRow>,
    pub rejected: Vec<Value>,
}

use serde_json::Value;

/// Each value is what omo's thread tools do today: steer through the gateway's `steer`/`auto` lanes, resume by
/// opening an existing thread, every FAP preset and reasoning level `thread_create` takes, skills handed over in
/// the new session's own registry. `models` stays `free` and `structured_output` absent until omo answers
/// `models` and takes `json_schema`. `fork` is the engine's `open_session_fork` capability, the same check
/// `thread_create` makes before a `fork_from`, so the row never offers a fork the create would refuse.
pub fn harnesses_result(fork: bool, version: Option<String>) -> HarnessesOk {
    HarnessesOk {
        kind: "ok".to_owned(),
        device: "local".to_owned(),
        harnesses: vec![HarnessRow {
            id: OMO_HARNESS_ID.to_owned(),
            label: "omo".to_owned(),
            origin: "builtin".to_owned(),
            capabilities: HarnessCapabilities {
                steer: true,
                resume: true,
                fork,
                structured_output: None,
                usage: "none".to_owned(),
                presets: HARNESS_PRESETS
                    .iter()
                    .map(|preset| (*preset).to_owned())
                    .collect(),
                reasoning: HARNESS_REASONING
                    .iter()
                    .map(|level| (*level).to_owned())
                    .collect(),
                handover: "native".to_owned(),
                models: "free".to_owned(),
                placement: "local".to_owned(),
            },
            default_model: None,
            binary: None,
            version,
            available: true,
            route: "local".to_owned(),
        }],
        rejected: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::adapter::BoxFuture;
    use crate::thread::host_view::{ThreadHost, ThreadHostSession, ThreadHostView};
    use std::sync::Arc;

    struct CapsHost(Vec<String>);

    impl crate::thread::host_view::SessionCommandPort for CapsHost {
        fn send(
            &self,
            _command: serde_json::Value,
        ) -> BoxFuture<Result<serde_json::Value, String>> {
            Box::pin(async { Ok(serde_json::json!({ "success": true })) })
        }
    }

    impl ThreadHost for CapsHost {
        fn list_view(&self) -> BoxFuture<Result<ThreadHostView, String>> {
            Box::pin(async { Ok(ThreadHostView::default()) })
        }
        fn session_port(
            &self,
            _session: &ThreadHostSession,
        ) -> Arc<dyn crate::thread::host_view::SessionCommandPort> {
            Arc::new(CapsHost(Vec::new()))
        }
        fn capabilities(&self) -> BoxFuture<Result<Vec<String>, String>> {
            let caps = self.0.clone();
            Box::pin(async move { Ok(caps) })
        }
    }

    #[test]
    fn the_harnesses_body_mirrors_the_hosts_fork_capability() {
        futures::executor::block_on(async {
            for (caps, expected) in [
                (vec!["open_session_fork".to_owned()], true),
                (Vec::new(), false),
            ] {
                let host: Arc<dyn ThreadHost> = Arc::new(CapsHost(caps));
                let session_host =
                    crate::thread::control::local_session_host::LocalSessionHost::new(
                        host,
                        Vec::new(),
                        String::new(),
                    );
                use crate::thread::control::port::SessionHost as _;
                let fork = session_host.forks().await.expect("forks");
                assert_eq!(fork, expected);
                let result = harnesses_result(fork, None);
                assert_eq!(result.harnesses[0].capabilities.fork, expected);
            }
        });
    }

    #[test]
    fn omo_is_the_one_harness_and_binary_is_never_named() {
        let forked = harnesses_result(true, Some("5.1.106".into()));
        assert_eq!(forked.kind, "ok");
        assert_eq!(forked.device, "local");
        assert_eq!(forked.harnesses.len(), 1);
        let row = &forked.harnesses[0];
        assert_eq!(row.id, "omo");
        assert!(row.binary.is_none());
        assert!(row.capabilities.fork);
        assert_eq!(row.capabilities.presets, HARNESS_PRESETS);
        assert_eq!(row.capabilities.reasoning.len(), 7);
        assert!(row.capabilities.structured_output.is_none());

        let plain = harnesses_result(false, None);
        assert!(!plain.harnesses[0].capabilities.fork);
    }
}
