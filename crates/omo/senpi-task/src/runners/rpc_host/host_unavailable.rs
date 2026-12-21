//! Typed host-unavailable refusal (`runners/rpc-host/daemon-contract.ts`, senpi#8586 / omo#8975).

/// Why a host endpoint cannot serve this child (`HostUnavailableReason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostUnavailableReason {
    /// The host a nested child would attach to discovers extensions; the child runs isolated instead (omo#8975).
    ProfileIsolationUnmet,
}

impl HostUnavailableReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProfileIsolationUnmet => "profile_isolation_unmet",
        }
    }
}

/// senpi `HostUnavailableError`: the host this child needed cannot be used; `fallback_allowed` says the child may
/// run as its own isolated process instead (omo#8975).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}: {detail}", .reason.as_str())]
pub struct HostUnavailableError {
    pub reason: HostUnavailableReason,
    pub fallback_allowed: bool,
    pub detail: String,
}

impl HostUnavailableError {
    pub fn new(
        reason: HostUnavailableReason,
        fallback_allowed: bool,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            reason,
            fallback_allowed,
            detail: detail.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_isolation_unmet_names_its_reason_and_detail() {
        let error = HostUnavailableError::new(
            HostUnavailableReason::ProfileIsolationUnmet,
            true,
            "/rpc/shards/p-1.sock discovers extensions",
        );
        assert_eq!(error.reason.as_str(), "profile_isolation_unmet");
        assert!(error.fallback_allowed);
        assert_eq!(
            error.to_string(),
            "profile_isolation_unmet: /rpc/shards/p-1.sock discovers extensions"
        );
    }
}
