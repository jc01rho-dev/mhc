//! Port of senpi goal/provider-retry.ts.
use maho_agent::types::AgentMessage;
use maho_ai::types::ProviderDiagnosticCategory;

pub const PROVIDER_RETRY_BASE_MS: i64 = 15_000;
pub const PROVIDER_RETRY_CAP_MS: i64 = 30 * 60_000;
pub const PROVIDER_RETRY_WAKE_CAP_MS: i64 = 6 * 60 * 60_000;
const WAKE_MARGIN_MS: i64 = 1_000;
/// `setTimeout` fires at once for any delay above a signed 32-bit millisecond count; the wait stays under it.
const MAX_TIMER_DELAY_MS: i64 = 2_147_483_647;
/// Re-checks of a limit that never clears before the goal parks until input (senpi#4085).
pub const GOAL_LIMIT_WAIT_WAKE_LIMIT: u32 = 48;

fn iso_instant() -> Option<&'static regex::Regex> {
    static PATTERN: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z\b").ok()
        })
        .as_ref()
}

/// Prefer a provider's structured usage reset, then its retry-after marker. Legacy pool guidance
/// falls back to the earliest future ISO instant in the error only. All values are epoch ms.
pub fn provider_retry_at(messages: &[AgentMessage], now: i64) -> Option<i64> {
    let failure = crate::last_assistant_message::last_assistant_message(messages);
    if let Some(diagnostic) = failure.and_then(|message| message.provider_diagnostic.as_ref())
        && matches!(
            diagnostic.category,
            ProviderDiagnosticCategory::Quota | ProviderDiagnosticCategory::RateLimit
        )
        && let Some(reset) = diagnostic.resets_at
        && reset > now
    {
        return Some(reset);
    }
    let text = failure
        .and_then(|message| message.error_message.as_deref())
        .unwrap_or("");
    if let Some(retry_after) =
        maho_ai::utils::retry_hint::parse_retry_after_ms_marker(text).filter(|ms| *ms > 0)
        && let Ok(retry_after) = i64::try_from(retry_after)
    {
        return Some(now.saturating_add(retry_after));
    }
    iso_instant()?
        .find_iter(text)
        .filter_map(|found| {
            found
                .as_str()
                .parse::<jiff::Timestamp>()
                .ok()
                .map(|at| at.as_millisecond())
        })
        .filter(|at| *at > now)
        .min()
}

/// How long to wait before the `attempt`-th consecutive provider-recovery continuation.
pub fn provider_retry_delay_ms(attempt: u32, retry_at: Option<i64>, now: i64) -> i64 {
    if let Some(retry_at) = retry_at {
        return PROVIDER_RETRY_WAKE_CAP_MS.min(retry_at - now + WAKE_MARGIN_MS);
    }
    if attempt <= 1 {
        return 0;
    }
    PROVIDER_RETRY_CAP_MS.min(PROVIDER_RETRY_BASE_MS.saturating_mul(1_i64 << (attempt - 2).min(40)))
}

/// The turn ended on a provider refusing for a usage or rate limit, not on an outage (senpi#4085). An
/// OpenAI-compatible adapter reports a bare 429 as a status-only diagnostic (`unknown` + 429); that status is
/// still a limit. (`isLimitRefusal` in upstream provider-retry.ts.)
pub fn is_limit_refusal(messages: &[AgentMessage]) -> bool {
    let Some(diagnostic) = crate::last_assistant_message::last_assistant_message(messages)
        .and_then(|message| message.provider_diagnostic.as_ref())
    else {
        return false;
    };
    matches!(
        diagnostic.category,
        ProviderDiagnosticCategory::RateLimit | ProviderDiagnosticCategory::Quota
    ) || (diagnostic.category == ProviderDiagnosticCategory::Unknown
        && diagnostic.http_status == Some(429))
}

/// The floor a limit refusal keeps under its wait (senpi#4085): the goal re-checks a usage hold no faster
/// than the provider-retry ladder, doubling from one base step per attempt.
pub fn limit_wait_floor_ms(attempt: u32) -> i64 {
    PROVIDER_RETRY_CAP_MS
        .min(PROVIDER_RETRY_BASE_MS.saturating_mul(1_i64 << (attempt.max(1) - 1).min(40)))
}

/// The wait before the one resume after an exhausted fallback ladder (senpi#3709). Unlike
/// `provider_retry_delay_ms` it is not capped at the wake cap: an earlier wake would only hit the same limits
/// again.
pub fn exhausted_ladder_resume_delay_ms(resume_at: i64, now: i64) -> i64 {
    MAX_TIMER_DELAY_MS.min(
        resume_at
            .saturating_sub(now)
            .max(0)
            .saturating_add(WAKE_MARGIN_MS),
    )
}

/// A stable per-session offset in [0, `PROVIDER_RETRY_BASE_MS`): FNV-1a over the session id, so sessions that
/// failed together do not wake together after a restart.
fn restart_retry_spread_ms(session_id: &str) -> i64 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in session_id.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    i64::from(hash) % PROVIDER_RETRY_BASE_MS
}

/// The wait a restart re-arms for a run that ended on a provider error (senpi#7449): the backoff the failed run
/// had earned, measured from the failed answer, so the remainder is honoured rather than restarted. A backoff that
/// already ran out waits the wake margin, so the wake never runs during start, and every wait gains a
/// per-session offset.
pub fn restart_provider_retry_delay_ms(
    messages: &[AgentMessage],
    attempts: u32,
    session_id: &str,
    now: i64,
) -> i64 {
    let failed_at = crate::last_assistant_message::last_assistant_message(messages)
        .map_or(now, |message| message.timestamp);
    let backoff =
        provider_retry_delay_ms(attempts, provider_retry_at(messages, failed_at), failed_at);
    let since_failure = if is_limit_refusal(messages) {
        backoff.max(limit_wait_floor_ms(attempts))
    } else {
        backoff
    };
    (failed_at + since_failure - now).max(WAKE_MARGIN_MS) + restart_retry_spread_ms(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delay_prefers_stated_time_then_backs_off() {
        assert_eq!(provider_retry_delay_ms(1, Some(10_000), 0), 11_000);
        assert_eq!(
            provider_retry_delay_ms(1, Some(i64::MAX / 4), 0),
            PROVIDER_RETRY_WAKE_CAP_MS
        );
        assert_eq!(provider_retry_delay_ms(1, None, 0), 0);
        assert_eq!(provider_retry_delay_ms(2, None, 0), PROVIDER_RETRY_BASE_MS);
        assert_eq!(
            provider_retry_delay_ms(3, None, 0),
            2 * PROVIDER_RETRY_BASE_MS
        );
        assert_eq!(provider_retry_delay_ms(30, None, 0), PROVIDER_RETRY_CAP_MS);
    }
    #[test]
    fn no_messages_means_no_retry_time() {
        assert_eq!(provider_retry_at(&[], 0), None);
    }

    fn refusal(
        category: ProviderDiagnosticCategory,
        message: &str,
        timestamp: i64,
    ) -> AgentMessage {
        let mut message = maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(maho_ai::types::StopReason::Error),
                error_message: Some(message.to_owned()),
                ..Default::default()
            },
        );
        message.timestamp = timestamp;
        message.provider_diagnostic = Some(maho_ai::types::ProviderDiagnostic {
            category,
            http_status: None,
            code: None,
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredStatus,
            resets_at: None,
            account_pool: None,
        });
        AgentMessage::Llm(maho_ai::types::Message::Assistant(std::sync::Arc::new(
            message,
        )))
    }

    /// senpi#7449: a restart re-arms the backoff the failed run had earned, measured from the failed answer,
    /// so the remainder is honoured instead of restarted - and a limit refusal keeps its floor.
    #[test]
    fn a_restart_rearms_the_earned_backoff_from_the_failed_answer() {
        let failure = refusal(
            ProviderDiagnosticCategory::RateLimit,
            "429 rate limit exceeded",
            1_000_000,
        );
        // Attempt 2 earns one base step (15s) but a limit refusal keeps its floor for attempt 2
        // (30s), so 30s - 5s elapsed remain, plus the spread.
        let delay =
            restart_provider_retry_delay_ms(std::slice::from_ref(&failure), 2, "s", 1_005_000);
        assert!(
            (delay - (25_000 + restart_retry_spread_ms("s"))).abs() <= 1,
            "{delay}"
        );
        // A backoff that already ran out waits the wake margin instead of firing during start.
        let delay =
            restart_provider_retry_delay_ms(std::slice::from_ref(&failure), 2, "s", 2_000_000);
        assert!(
            (delay - (WAKE_MARGIN_MS + restart_retry_spread_ms("s"))).abs() <= 1,
            "{delay}"
        );
        // The spread is stable per session and inside one base step, so sessions do not wake together.
        assert_eq!(restart_retry_spread_ms("s"), restart_retry_spread_ms("s"));
        for id in ["a", "session-0021", "éàü"] {
            let spread = restart_retry_spread_ms(id);
            assert!(
                (0..PROVIDER_RETRY_BASE_MS).contains(&spread),
                "{id}: {spread}"
            );
        }
        assert_ne!(
            restart_retry_spread_ms("session-a"),
            restart_retry_spread_ms("session-b")
        );
        // A usage hold keeps its floor even when its own backoff says zero.
        assert_eq!(limit_wait_floor_ms(1), PROVIDER_RETRY_BASE_MS);
        assert_eq!(limit_wait_floor_ms(2), 2 * PROVIDER_RETRY_BASE_MS);
        assert_eq!(limit_wait_floor_ms(99), PROVIDER_RETRY_CAP_MS);
        let quota = refusal(
            ProviderDiagnosticCategory::Quota,
            "quota exhausted",
            1_000_000,
        );
        let delay = restart_provider_retry_delay_ms(&[quota], 1, "s", 1_000_000);
        assert!(
            (delay - (PROVIDER_RETRY_BASE_MS + restart_retry_spread_ms("s"))).abs() <= 1,
            "{delay}"
        );
    }
}
