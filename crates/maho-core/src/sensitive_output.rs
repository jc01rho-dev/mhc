//! Port of senpi packages/coding-agent/src/core/sensitive-output.ts.

use std::sync::OnceLock;

use regex::Regex;

/// An environment assignment whose name contains a credential word. One class up to the `=`, anchored at a
/// word start; the name test runs once per assignment on that name only (senpi#4283).
fn env_assignment() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\b([A-Z][A-Z0-9_]*)=([^\s'"]+)"#).expect("env assignment regex")
    })
}

fn env_secret_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"API_KEY|SECRET|TOKEN|PASSWORD|AUTH").expect("env secret word regex")
    })
}

fn authorization_bearer() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)\b(Authorization:\s*Bearer\s+)([^\s'"]+)"#)
            .expect("authorization bearer regex")
    })
}

fn bearer_sk() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\b(Bearer\s+)(sk-[A-Za-z0-9._-]+)"#).expect("bearer sk regex"))
}

/// An authorization header or a credential query parameter keeps its name and loses its value. The log writers used
/// to carry their own copy of this pattern; it lives here now (senpi#6337).
fn log_credential_text() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)((?:authorization\s*[:=]\s*(?:bearer|basic)\s+)|(?:bearer\s+)|(?:[?&](?:api[_-]?key|token|secret|password|auth(?:orization)?)=))(?:\[redacted\]|[^\s&,"'}\]])+"#)
            .expect("log credential text regex")
    })
}

const REDACTED: &str = "[REDACTED]";

pub fn redact_sensitive_output(text: &str) -> String {
    let redacted = env_assignment().replace_all(text, |captures: &regex::Captures<'_>| {
        let name = &captures[1];
        if env_secret_word().is_match(&name[1..]) {
            format!("{name}={REDACTED}")
        } else {
            captures[0].to_owned()
        }
    });
    let redacted = authorization_bearer().replace_all(&redacted, "${1}[REDACTED]");
    let redacted = bearer_sk().replace_all(&redacted, "${1}[REDACTED]");
    redact_sensitive_token_values(&redacted, REDACTED)
}

/// Resolved config reference values first, then pi-ai's credential-shape scanner (known key prefixes and JWTs).
pub fn redact_sensitive_token_values(text: &str, replacement: &str) -> String {
    maho_ai::utils::secret_redaction::redact_credential_shapes_with(
        &crate::config_reference_redaction::redact_resolved_reference_values(text, replacement),
        replacement,
    )
}

/// Every diagnostic log writer (session, config-reload, compaction) runs each string it writes through this before
/// truncating it (senpi#6337): a resolved reference value or a credential shape is replaced, then an authorization
/// header or credential query parameter keeps its name with the value replaced. Truncating first could leave a prefix
/// of a value that no longer matches. Upstream's fourth caller, `moved-path-guard/guard-log.ts`, has no Rust
/// counterpart: `maho-ext-moved-path-guard` carries only `tool_classes.rs`.
pub fn redact_log_text(text: &str) -> String {
    log_credential_text()
        .replace_all(
            &redact_sensitive_token_values(text, "[redacted]"),
            "${1}[redacted]",
        )
        .into_owned()
}

/// pi-ai's credential-shape scanner, re-exported so maho-core and omo callers share one implementation.
pub use maho_ai::utils::secret_redaction::redact_credential_shapes_with as redact_credential_shapes;

/// Every sink of provider error text uses this: the session's own rules (environment assignments, resolved config
/// references) and pi-ai's value-based credential redaction, the same rules the provider stream applies.
pub fn redact_secrets(text: &str, replacement: &str) -> String {
    let session = redact_sensitive_output(text);
    let marked = if replacement == REDACTED {
        session
    } else {
        session.replace(REDACTED, replacement)
    };
    maho_ai::utils::secret_redaction::redact_secrets_with(
        &redact_sensitive_token_values(&marked, replacement),
        replacement,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_env_assignments() {
        assert_eq!(
            redact_sensitive_output("OPENAI_API_KEY=sk-live-abc"),
            "OPENAI_API_KEY=[REDACTED]"
        );
        assert_eq!(
            redact_sensitive_output("GITHUB_TOKEN=xyz"),
            "GITHUB_TOKEN=[REDACTED]"
        );
    }

    #[test]
    fn redacts_authorization_bearer_headers() {
        assert_eq!(
            redact_sensitive_output("Authorization: Bearer abc.def"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_sensitive_output("authorization: bearer abc"),
            "authorization: bearer [REDACTED]"
        );
    }

    #[test]
    fn redacts_bearer_sk_tokens() {
        assert_eq!(
            redact_sensitive_output("Bearer sk-1234567890"),
            "Bearer [REDACTED]"
        );
    }

    #[test]
    fn redacts_github_tokens() {
        assert_eq!(
            redact_sensitive_output("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ"),
            "[REDACTED]"
        );
        assert_eq!(
            redact_sensitive_output("github_pat_abcdefghijklmnopqrstuv"),
            "[REDACTED]"
        );
    }

    #[test]
    fn leaves_ordinary_text_untouched() {
        assert_eq!(
            redact_sensitive_output("just a normal line"),
            "just a normal line"
        );
    }

    #[test]
    fn credential_shapes_and_resolved_references_are_redacted() {
        crate::config_reference_redaction::remember_resolved_reference_value(
            "core-rest-04-resolved-value-1234",
        );
        assert_eq!(
            redact_sensitive_token_values(
                "key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123 and core-rest-04-resolved-value-1234",
                "<gone>"
            ),
            "key <gone> and <gone>"
        );
    }

    #[test]
    fn an_environment_assignment_past_the_old_name_window_is_redacted() {
        let name = format!("{}_TOKEN", "A".repeat(130));
        assert_eq!(
            redact_sensitive_output(&format!("{name}=short")),
            format!("{name}=[REDACTED]")
        );
        assert_eq!(
            redact_sensitive_output("TOKEN_COUNT=3 PATH=/bin"),
            "TOKEN_COUNT=3 PATH=/bin"
        );
    }

    #[test]
    fn redact_secrets_applies_session_rules_and_provider_value_redaction() {
        assert_eq!(
            redact_secrets("MY_API_KEY=abc password: \"Hunter2!xyz9\", next", "<x>"),
            "MY_API_KEY=<x> password: \"<x>\", next"
        );
        assert_eq!(
            redact_sensitive_output("password: \"Hunter2!xyz9\""),
            "password: \"Hunter2!xyz9\"",
            "value-based provider redaction belongs to redact_secrets only"
        );
    }

    #[test]
    fn a_custom_replacement_is_honored() {
        assert_eq!(
            redact_sensitive_token_values("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ", "<gone>"),
            "<gone>"
        );
    }

    #[test]
    fn env_assignment_needs_a_credential_word_after_the_first_letter() {
        assert_eq!(
            redact_sensitive_output("MY_SECRET_VALUE=abc"),
            "MY_SECRET_VALUE=[REDACTED]"
        );
        assert_eq!(redact_sensitive_output("PATH=/usr/bin"), "PATH=/usr/bin");
        assert_eq!(redact_sensitive_output("SECRET=abc"), "SECRET=abc");
        assert_eq!(redact_sensitive_output("XSECRET=abc"), "XSECRET=[REDACTED]");
    }

    #[test]
    fn long_env_name_stays_linear() {
        let text = format!("{}=value", "A".repeat(200_000));
        assert_eq!(redact_sensitive_output(&text), text);
    }

    /// senpi test/suite/regressions/6337-log-writers-registered-secrets.test.ts: the log writers' own pass. The
    /// registry is process-global and other tests in this binary remember values, so each case asserts on text that
    /// holds only the value under test.
    #[test]
    fn log_text_redacts_registered_values_and_credential_shapes() {
        let resolved = format!("logtext{}-value", "9".repeat(6));
        crate::config_reference_redaction::remember_resolved_reference_value(&resolved);
        assert_eq!(redact_log_text(&resolved), "[redacted]");
        assert_eq!(
            redact_log_text(&format!("echoed {resolved}")),
            "echoed [redacted]"
        );
        assert_eq!(
            redact_log_text("Authorization: Bearer abc.def"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(
            redact_log_text("GET /v1?api_key=abc123&x=1"),
            "GET /v1?api_key=[redacted]&x=1"
        );
        // Upstream `LOG_CREDENTIAL_TEXT` has no placeholder exception, so an already bracketed placeholder is still
        // matched as the query value and replaced with `[redacted]`.
        assert_eq!(
            redact_log_text("GET /v1?api_key=<redacted>&x=1"),
            "GET /v1?api_key=[redacted]&x=1"
        );
        assert_eq!(
            redact_log_text("settings changed: theme dark, model sonnet"),
            "settings changed: theme dark, model sonnet"
        );
    }

    #[test]
    fn log_text_redacts_an_already_redacted_value_once() {
        let credential = concat!("sk-", "placeholder", "1234");
        let bearer = format!("Authorization: Bearer {credential}");
        let query = format!("GET /v1?api_key={credential}&x=1");
        let json = format!("{{\"message\":\"Bearer {credential}\"}}");

        for text in [&bearer, &query, &json] {
            let once = redact_log_text(text);
            assert!(!once.contains("]]"), "no doubled bracket in {once:?}");
            assert_eq!(once.matches("[redacted]").count(), 1, "{once:?}");
            assert_eq!(redact_log_text(&once), once, "idempotent for {text:?}");
        }
        assert_eq!(redact_log_text(&bearer), "Authorization: Bearer [redacted]");
        assert_eq!(redact_log_text(&query), "GET /v1?api_key=[redacted]&x=1");
        assert_eq!(
            redact_log_text(&json),
            "{\"message\":\"Bearer [redacted]\"}"
        );
    }

    #[test]
    fn redacts_credential_shapes_beyond_github_tokens() {
        let r = |t: &str| redact_credential_shapes(t, "[X]");
        assert_eq!(r("key sk-abcdefgh12345 end"), "key [X] end");
        assert_eq!(r("id AKIAABCDEFGHIJKLMNOP."), "id [X].");
        assert_eq!(r("AKIAABCDEFGHIJKLMNOPQ"), "AKIAABCDEFGHIJKLMNOPQ");
        assert_eq!(r("gho_ABCDEFGHIJKLMNOPQRSTUV"), "[X]");
        assert_eq!(r("xoxb-1234567890-abc"), "[X]");
        assert_eq!(r("AIza0123456789012345678901234567890"), "[X]");
        assert_eq!(r("eyJhbGciOiJIUzI1.eyJzdWIxMjM.c2lnbmF0dXJl"), "[X]");
    }

    #[test]
    fn shapes_only_match_at_a_word_start() {
        let r = |t: &str| redact_credential_shapes(t, "[X]");
        assert_eq!(r("disk-abcdefghijkl"), "disk-abcdefghijkl");
        assert_eq!(r("https://h/path/sk-abcdefgh1234"), "https://h/path/[X]");
        assert_eq!(r("sk-ab"), "sk-ab");
    }

    #[test]
    fn percent_encoded_prefix_is_read_as_what_it_encodes() {
        let r = |t: &str| redact_credential_shapes(t, "[X]");
        assert_eq!(r("x%3Dsk-abcdefgh1234"), "x%3D[X]");
        assert_eq!(r("a=%2"), "a=%2");
    }

    #[test]
    fn non_ascii_text_survives_redaction() {
        let r = |t: &str| redact_credential_shapes(t, "[X]");
        assert_eq!(
            r("caf\u{e9} \u{1f600} sk-abcdefgh1234 \u{1f600}"),
            "caf\u{e9} \u{1f600} [X] \u{1f600}"
        );
    }
}
