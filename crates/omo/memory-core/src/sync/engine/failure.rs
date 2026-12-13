use super::error::EngineError;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncFailureKind {
    StrandedLock,
    AuthExpired,
    Offline,
    /// A 4xx refusal from the sync service whose code is on the contract's closed list (#12123):
    /// `code` names it and `reason` is OmO's own copy, never the service's message text.
    ServiceRefused,
    /// The service's client floor refuses this build (HTTP 426) or names a client update (#14483):
    /// nothing passes until OmO is updated, so the engine paces its retries instead of racing them.
    ClientUpdateRequired,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFailure {
    pub kind: SyncFailureKind,
    pub paths: Vec<String>,
    pub reason: String,
    pub action: String,
    /// The service refusal code for a [`SyncFailureKind::ServiceRefused`] failure, so a client can
    /// act on it; `None` for every other failure and for a code outside the closed list.
    pub code: Option<&'static str>,
}
pub const OFFLINE_SHOWN_AFTER_ATTEMPTS: u64 = 3;

/// The service refusals a client can act on (#12123), each with OmO's own copy; the app tells
/// "not available yet" from an account or device problem by the code, and what to do by the text.
pub const SERVICE_REFUSALS: [(&str, &str, &str); 7] = [
    (
        "not_available",
        "Memory sync isn't available yet. Your memory stays on this device until it launches.",
        "Nothing to do: sync starts on its own once memory sync launches.",
    ),
    (
        "entitlement_required",
        "Memory sync isn't included in this account's plan.",
        "Check the OmO plan for this account, or ask the account's owner.",
    ),
    (
        "access_not_open",
        "OmO isn't open to this account yet.",
        "Nothing to do: OmO opens sync to this account on its own.",
    ),
    (
        "device_revoked",
        "This device was removed from your account. Sign in again to sync.",
        "Sign in to OmO again on this device to sync memory.",
    ),
    (
        "reauth_required",
        "Your sign-in has expired. Sign in again to sync.",
        "Sign in to OmO again from the OmO desktop app on this computer.",
    ),
    (
        "account_deleted",
        "This account was deleted.",
        "Sign in to another OmO account, or create one, to sync memory.",
    ),
    (
        "client_update_required",
        "Update OmO to keep syncing.",
        "Update OmO on this device to keep syncing; sync is paused until then.",
    ),
];

/// The contract's two alias names for a client update collapse into one code (#12123).
pub fn canonical_service_code(code: &str) -> &str {
    match code {
        "client_upgrade_required" | "update_required" => "client_update_required",
        other => other,
    }
}

/// OmO's copy for a service code on the closed list: the canonical code, its reason and its
/// action. `None` for any other code, which keeps the generic refusal with no code.
pub fn service_refusal(code: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let name = canonical_service_code(code);
    SERVICE_REFUSALS
        .iter()
        .find(|(known, _, _)| *known == name)
        .map(|(known, reason, action)| (*known, *reason, *action))
}

pub fn is_failure_shown(kind: SyncFailureKind, attempts: u64) -> bool {
    kind != SyncFailureKind::Offline || attempts >= OFFLINE_SHOWN_AFTER_ATTEMPTS
}

fn failure(
    kind: SyncFailureKind,
    reason: &str,
    action: &str,
    code: Option<&'static str>,
) -> SyncFailure {
    SyncFailure {
        kind,
        paths: vec![],
        reason: reason.into(),
        action: action.into(),
        code,
    }
}

/// The service refused a request: a code on the closed list says why with OmO's own copy (#12123),
/// the client floor (HTTP 426) means this build is too old, and any other code keeps the generic
/// refusal with no code. The service's message text never reaches a person.
fn describe_refusal(error: &EngineError) -> Option<SyncFailure> {
    let (code, status, transient, auth_first) = match error {
        EngineError::Http(http) => (http.code.as_str(), http.status, http.transient, true),
        // The account routes' refusals are the ones the settings page reads: there the closed-list
        // code decides, a 401 included (device_revoked, reauth_required), as upstream's RPC does.
        EngineError::Account(account) => (
            account.code.as_str(),
            account.status,
            account.status >= 500,
            false,
        ),
        _ => return None,
    };
    if transient || (auth_first && status == 401) {
        return None;
    }
    let code = if status == 426 {
        "client_update_required"
    } else {
        canonical_service_code(code)
    };
    service_refusal(code).map(|(code, reason, action)| {
        // The client floor is its own kind: only an update lifts it (#14483).
        let kind = if code == "client_update_required" {
            SyncFailureKind::ClientUpdateRequired
        } else {
            SyncFailureKind::ServiceRefused
        };
        failure(kind, reason, action, Some(code))
    })
}

pub fn describe_sync_failure(error: &EngineError) -> SyncFailure {
    if let EngineError::StrandedLock(paths) = error {
        return SyncFailure {
            kind: SyncFailureKind::StrandedLock,
            paths: paths.clone(),
            reason: "A git lock file left in the memory repository blocks sync, and OmO did not remove it on its own.".into(),
            action: if paths.len() == 1 {
                format!("If no other session is working on this memory, run /memory unlock {}, or restart OmO.", paths[0])
            } else {
                format!("If no other session is working on this memory, run /memory unlock for each: {}; or restart OmO.", paths.join(", "))
            },
            code: None,
        };
    }
    if let Some(refusal) = describe_refusal(error) {
        return refusal;
    }
    let (kind, reason, action) = match error {
        EngineError::Auth => (
            SyncFailureKind::AuthExpired,
            "This device's OmO sign-in has expired or was refused, so memory sync cannot reach your account.",
            "Sign in to OmO again from the OmO desktop app on this computer.",
        ),
        EngineError::Http(e) if e.status == 401 => (
            SyncFailureKind::AuthExpired,
            "This device's OmO sign-in has expired or was refused, so memory sync cannot reach your account.",
            "Sign in to OmO again from the OmO desktop app on this computer.",
        ),
        EngineError::Account(e) if e.status == 401 => (
            SyncFailureKind::AuthExpired,
            "This device's OmO sign-in has expired or was refused, so memory sync cannot reach your account.",
            "Sign in to OmO again from the OmO desktop app on this computer.",
        ),
        EngineError::Network => (
            SyncFailureKind::Offline,
            "Memory sync cannot reach the OmO sync service.",
            "Check your internet connection. Sync resumes on its own once the service is reachable.",
        ),
        EngineError::Http(e) if e.transient => (
            SyncFailureKind::Offline,
            "Memory sync cannot reach the OmO sync service.",
            "Check your internet connection. Sync resumes on its own once the service is reachable.",
        ),
        _ => (
            SyncFailureKind::Unknown,
            "Memory sync stopped on an unexpected error.",
            "Sync retries on its own. If this stays, restart OmO; the error is in the memory log.",
        ),
    };
    failure(kind, reason, action, None)
}
#[cfg(test)]
mod tests {
    use super::super::adapters::http_transport::SyncHttpError;
    use super::*;
    #[test]
    fn offline_visibility_requires_three_attempts() {
        assert!(!is_failure_shown(SyncFailureKind::Offline, 2));
        assert!(is_failure_shown(SyncFailureKind::Offline, 3));
        assert!(is_failure_shown(SyncFailureKind::Unknown, 1));
    }
    #[test]
    fn status_never_leaks_raw_errors() {
        let a = describe_sync_failure(&EngineError::Other("password=secret".into()));
        assert!(!a.reason.contains("password"));
        assert_eq!(
            describe_sync_failure(&EngineError::Auth).kind,
            SyncFailureKind::AuthExpired
        );
        assert_eq!(
            describe_sync_failure(&EngineError::Network).kind,
            SyncFailureKind::Offline
        );
    }
    #[test]
    fn auth_expired_points_to_the_desktop_app_on_this_computer() {
        let refused = SyncHttpError::new("auth", 401, false);
        for error in [EngineError::Auth, EngineError::Http(refused)] {
            let failure = describe_sync_failure(&error);
            assert_eq!(failure.kind, SyncFailureKind::AuthExpired);
            assert_eq!(
                failure.action,
                "Sign in to OmO again from the OmO desktop app on this computer."
            );
        }
    }
    #[test]
    fn every_closed_list_code_carries_its_code_and_omo_copy() {
        for (code, reason, _) in SERVICE_REFUSALS {
            let failure =
                describe_sync_failure(&EngineError::Http(SyncHttpError::new(code, 403, false)));
            let expected = if code == "client_update_required" {
                // Only an update lifts the client floor, so it is paced apart (#14483).
                SyncFailureKind::ClientUpdateRequired
            } else {
                SyncFailureKind::ServiceRefused
            };
            assert_eq!(failure.kind, expected, "{code}");
            assert_eq!(failure.code, Some(code), "{code}");
            assert_eq!(failure.reason, reason, "{code}");
        }
    }
    #[test]
    fn the_two_client_update_aliases_collapse_into_one_code() {
        for alias in ["client_upgrade_required", "update_required"] {
            let failure =
                describe_sync_failure(&EngineError::Http(SyncHttpError::new(alias, 403, false)));
            assert_eq!(failure.code, Some("client_update_required"), "{alias}");
            assert_eq!(
                failure.kind,
                SyncFailureKind::ClientUpdateRequired,
                "{alias}"
            );
        }
    }
    #[test]
    fn the_client_floor_carries_the_update_code_whatever_the_body_says() {
        let failure = describe_sync_failure(&EngineError::Http(SyncHttpError::new(
            "unknown", 426, false,
        )));
        assert_eq!(failure.code, Some("client_update_required"));
        assert_eq!(failure.kind, SyncFailureKind::ClientUpdateRequired);
        assert_eq!(
            failure.action,
            "Update OmO on this device to keep syncing; sync is paused until then."
        );
    }
    #[test]
    fn an_account_route_refusal_reports_its_code_too() {
        use crate::sync::account::http::AccountHttpError;
        let failure = describe_sync_failure(&EngineError::Account(AccountHttpError {
            code: "device_revoked".into(),
            status: 401,
        }));
        assert_eq!(failure.kind, SyncFailureKind::ServiceRefused);
        assert_eq!(failure.code, Some("device_revoked"));
    }
    #[test]
    fn a_code_outside_the_contract_keeps_the_generic_refusal_with_no_code() {
        let failure = describe_sync_failure(&EngineError::Http(SyncHttpError::new(
            "private-detail",
            403,
            false,
        )));
        assert_eq!(failure.kind, SyncFailureKind::Unknown);
        assert_eq!(failure.code, None);
        assert_eq!(canonical_service_code("private-detail"), "private-detail");
        assert!(service_refusal("private-detail").is_none());
        assert!(!failure.reason.contains("private-detail"));
        assert!(!failure.action.contains("private-detail"));
    }
}
