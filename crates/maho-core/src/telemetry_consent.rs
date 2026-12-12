//! The one place a session's caller-attributed telemetry is decided (senpi `core/telemetry-consent.ts`,
//! senpi#7446).
//!
//! Effective permission = the host permits AND every caller of the session permits explicitly. A caller grant
//! never overrides a host opt-out, an unanswered or declined caller never exports, and one session's callers
//! never decide for another session of the same host process. Every gate (provider attribution, the extension
//! context, a worker session) reads this module; none keeps its own copy of the rule.

use std::collections::HashMap;

/// A caller's answer. `Unanswered` is an answer too: it is what an older peer that sends nothing gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TelemetryConsent {
    Granted,
    Declined,
    Unanswered,
}

impl TelemetryConsent {
    /// The answer a caller with this install-telemetry expectation gives (senpi#7446): granted, or declined.
    pub fn from_permitted(permitted: bool) -> Self {
        if permitted {
            Self::Granted
        } else {
            Self::Declined
        }
    }
}

pub const TELEMETRY_CONSENTS: [TelemetryConsent; 3] = [
    TelemetryConsent::Granted,
    TelemetryConsent::Declined,
    TelemetryConsent::Unanswered,
];

/// The wire field a caller answers with on `open_session` and `attach_session`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TelemetryDeclaration {
    pub consent: TelemetryConsent,
}

/// The refusal text for a malformed telemetry answer (senpi `sessionTelemetryConsentError`).
pub fn telemetry_consent_error(value: &serde_json::Value) -> Option<&'static str> {
    match value.get("consent") {
        Some(serde_json::Value::String(answer))
            if matches!(answer.as_str(), "granted" | "declined" | "unanswered") =>
        {
            None
        }
        _ => Some("telemetry.consent must be granted, declined or unanswered."),
    }
}

/// The decision itself, at collection and again at delivery: the host's setting AND the callers' verdict for that use.
pub fn telemetry_permitted(host_permits: bool, callers_permit: bool) -> bool {
    host_permits && callers_permit
}

/// What a session's callers permit, per use. `events` (telemetry events) needs every caller's explicit grant: an
/// unknown answer is never promoted. `attribution` (provider attribution headers, app identity only and no user
/// data) keeps the host's rule for an unanswered caller and is removed by an explicit decline or revoke from any
/// caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TelemetryCallersVerdict {
    pub events: bool,
    pub attribution: bool,
}

/// A classic launch: no caller but the host, so the host's setting alone decides both uses.
pub const HOST_ONLY_VERDICT: TelemetryCallersVerdict = TelemetryCallersVerdict {
    events: true,
    attribution: true,
};

/// Who a session's standing answer belongs to: the host process itself (a classic launch, whose own settings are
/// the caller's), or the caller that opened the session over the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryStanding {
    Host,
    Consent(TelemetryConsent),
}

/// The callers of one session. `standing` is the answer the session keeps with no caller attached (a retained
/// session keeps running after its opener leaves); every attached connection adds its own live answer.
///
/// An attach only adds the caller's live answer, which leaves with it. On a session a caller opened, the open and
/// every deliberate change (`set_telemetry_consent`) also become the standing answer, so a revocation outlives the
/// connection that sent it, and a caller that merely attaches and leaves changes nothing after it is gone. A
/// host-owned session's standing answer is always the host's own policy.
#[derive(Debug, Clone)]
pub struct SessionTelemetryCallers {
    standing: TelemetryStanding,
    live: HashMap<String, TelemetryConsent>,
}

impl SessionTelemetryCallers {
    pub fn new(standing: TelemetryStanding) -> Self {
        Self {
            standing,
            live: HashMap::new(),
        }
    }

    /// A connection attached with this answer; it counts only while the connection stays attached.
    pub fn attach(&mut self, connection: &str, consent: TelemetryConsent) {
        self.live.insert(connection.to_owned(), consent);
    }

    /// A connection opened the session or changed its answer on purpose: it is live and it is what the session keeps.
    pub fn answer(&mut self, connection: &str, consent: TelemetryConsent) {
        self.live.insert(connection.to_owned(), consent);
        if self.standing != TelemetryStanding::Host {
            self.standing = TelemetryStanding::Consent(consent);
        }
    }

    /// An independent copy: a change is applied to it and kept only once the session confirmed the result.
    pub fn copy(&self) -> Self {
        self.clone()
    }

    /// A connection stopped being attached; its live answer goes with it, the standing one stays.
    pub fn leave(&mut self, connection: &str) {
        self.live.remove(connection);
    }

    /// The answer a restart or a handover reopens this session with; absent for a host-owned session.
    pub fn standing_consent(&self) -> Option<TelemetryConsent> {
        match self.standing {
            TelemetryStanding::Host => None,
            TelemetryStanding::Consent(consent) => Some(consent),
        }
    }

    /// Both uses, from the same answers: the only place unanswered and declined are told apart.
    pub fn verdict(&self) -> TelemetryCallersVerdict {
        let mut answers: Vec<TelemetryConsent> = self.live.values().copied().collect();
        if let TelemetryStanding::Consent(consent) = self.standing {
            answers.push(consent);
        }
        TelemetryCallersVerdict {
            events: answers
                .iter()
                .all(|consent| *consent == TelemetryConsent::Granted),
            attribution: !answers.contains(&TelemetryConsent::Declined),
        }
    }
}

/// The verdict a session starts with, before any connection is attached: its opener's answer alone.
pub fn opening_callers_verdict(
    opener_consent: Option<TelemetryConsent>,
) -> TelemetryCallersVerdict {
    SessionTelemetryCallers::new(match opener_consent {
        Some(consent) => TelemetryStanding::Consent(consent),
        None => TelemetryStanding::Host,
    })
    .verdict()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// telemetry-consent.test.ts: an unanswered caller never exports events but keeps attribution; a decline
    /// removes both; a host-owned session's standing answer is the host's own policy.
    #[test]
    fn an_unanswered_caller_never_exports_but_a_decline_removes_attribution_too() {
        let mut silent =
            SessionTelemetryCallers::new(TelemetryStanding::Consent(TelemetryConsent::Unanswered));
        assert_eq!(
            silent.verdict(),
            TelemetryCallersVerdict {
                events: false,
                attribution: true
            }
        );
        silent.answer("desktop", TelemetryConsent::Granted);
        assert_eq!(
            silent.verdict(),
            TelemetryCallersVerdict {
                events: true,
                attribution: true
            }
        );
        silent.attach("observer", TelemetryConsent::Declined);
        assert_eq!(
            silent.verdict(),
            TelemetryCallersVerdict {
                events: false,
                attribution: false
            }
        );
        silent.leave("observer");
        assert!(silent.verdict().events);
        assert_eq!(silent.standing_consent(), Some(TelemetryConsent::Granted));

        let mut host_owned = SessionTelemetryCallers::new(TelemetryStanding::Host);
        host_owned.answer("stdio", TelemetryConsent::Declined);
        // A decline counts while its connection is attached, but never becomes the session's standing answer.
        assert_eq!(
            host_owned.verdict(),
            TelemetryCallersVerdict {
                events: false,
                attribution: false
            }
        );
        assert_eq!(host_owned.standing_consent(), None);
        host_owned.leave("stdio");
        assert_eq!(host_owned.verdict(), HOST_ONLY_VERDICT);
        assert_eq!(opening_callers_verdict(None), HOST_ONLY_VERDICT);
        assert!(!telemetry_permitted(false, true));
        assert!(telemetry_permitted(true, true));
    }
}
