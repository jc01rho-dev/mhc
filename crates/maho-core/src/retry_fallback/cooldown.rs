use regex::Regex;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Default)]
pub struct SelectorFailure<'a> {
    pub retry_after_ms: Option<f64>,
    pub error_message: Option<&'a str>,
}

pub struct SelectorCooldowns {
    expires_at_by_selector: HashMap<String, f64>,
    /// senpi `statedResetAtBySelector`: the wall-clock instant a provider said its limit resets, kept only for a
    /// hold whose length the provider stated (a guessed default carries none).
    stated_reset_at_by_selector: HashMap<String, f64>,
    now: Box<dyn Fn() -> f64 + Send + Sync>,
    random: Box<dyn Fn() -> f64 + Send + Sync>,
    patterns: Vec<(Regex, f64)>,
}

impl SelectorCooldowns {
    pub fn new(
        now: impl Fn() -> f64 + Send + Sync + 'static,
        random: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> Result<Self, regex::Error> {
        let patterns = [
            (r"usage[- ]limit|quota|insufficient_quota|billing|credits[-_ ]required|credits are required", 1_800_000.0),
            (r"rate[ -]?limit|429|too many requests", 30_000.0),
            (r"overloaded|capacity", 45_000.0),
            (r"5xx|\b5\d\d\b|server|internal error", 20_000.0),
            (r"timed? out|timeout|econnreset|econnrefused|etimedout|socket hang up|socket connection was closed|network.?error|connection.?error|connection.?refused|connection.?lost|other side closed|fetch failed|getaddrinfo|enotfound|eai_again|upstream.?connect|reset before headers|terminated|websocket.?closed|websocket.?error|ended without|stream ended before message_stop|stream ended before a terminal response event|http2 request did not get a response", 60_000.0),
        ].into_iter().map(|(pattern, duration)| Regex::new(pattern).map(|regex| (regex, duration))).collect::<Result<_, _>>()?;
        Ok(Self {
            expires_at_by_selector: HashMap::new(),
            stated_reset_at_by_selector: HashMap::new(),
            now: Box::new(now),
            random: Box::new(random),
            patterns,
        })
    }

    pub fn note(&mut self, base_selector: &str, failure: SelectorFailure<'_>) {
        let duration = self.duration_for(failure);
        // Only a length the provider stated pins a wall-clock reset; a guessed default never does.
        if let Some(ms) = self.stated_duration_for(failure) {
            self.stated_reset_at_by_selector
                .insert(base_selector.to_owned(), (self.now)() + ms);
        } else {
            self.stated_reset_at_by_selector.remove(base_selector);
        }
        self.expires_at_by_selector
            .insert(base_selector.to_owned(), (self.now)() + duration);
    }

    pub fn is_suppressed(&mut self, base_selector: &str) -> bool {
        let Some(expires_at) = self.expires_at_by_selector.get(base_selector) else {
            return false;
        };
        if (self.now)() < *expires_at {
            return true;
        }
        self.expires_at_by_selector.remove(base_selector);
        self.stated_reset_at_by_selector.remove(base_selector);
        false
    }

    /// The injected-clock time the selector's cooldown lifts at, if one is recorded.
    pub fn expires_at(&self, base_selector: &str) -> Option<f64> {
        self.expires_at_by_selector.get(base_selector).copied()
    }

    /// The session clock these cooldowns read.
    pub fn now(&self) -> f64 {
        (self.now)()
    }

    /// senpi `statedResetAt`: when a live suppression ends, if the provider stated it; `None` for a guessed
    /// default or no suppression. Declared `&self` so a reader holding a clone of a snapshot can ask it, so it
    /// tests the stored deadline itself instead of evicting through `is_suppressed` (senpi `isSuppressed(baseSelector)
    /// ? statedResetAtBySelector.get(baseSelector) : undefined`).
    pub fn stated_reset_at(&self, base_selector: &str) -> Option<f64> {
        let expires_at = self.expires_at_by_selector.get(base_selector)?;
        if (self.now)() >= *expires_at {
            return None;
        }
        self.stated_reset_at_by_selector.get(base_selector).copied()
    }

    pub fn clear(&mut self, base_selector: &str) {
        self.expires_at_by_selector.remove(base_selector);
        self.stated_reset_at_by_selector.remove(base_selector);
    }
    pub fn clear_all(&mut self) {
        self.expires_at_by_selector.clear();
        self.stated_reset_at_by_selector.clear();
    }

    /// The length a provider stated for `failure`, before the default-duration fallback. Only a length the
    /// provider named counts; a guessed default never does.
    fn stated_duration_for(&self, failure: SelectorFailure<'_>) -> Option<f64> {
        // Reset hints are wall-clock times; the stored deadline stays on the injected clock.
        let reset_ms = failure.error_message.and_then(|text| {
            crate::credential_pool::reset_time::usage_limit_reset_ms(text, (self.now)() as i64)
        });
        let retry_ms = failure.retry_after_ms.filter(|n| n.is_finite() && *n > 0.0);
        let hinted_ms = reset_ms
            .map(|ms| ms as f64)
            .unwrap_or(0.0)
            .max(retry_ms.unwrap_or(0.0));
        // The cap is senpi's own (`Math.min(MAX_SLOT_BLOCK_MS, hintedMs)` in `statedDurationMs`): a reset further
        // out than the ceiling is still a stated length, but neither the hold nor the instant it reports may exceed
        // the ceiling, so the two cannot disagree. `a_stated_length_past_the_ceiling_is_capped_whole` pins it.
        (hinted_ms > 0.0).then(|| {
            hinted_ms.min(crate::credential_pool::failover_consts::MAX_SLOT_BLOCK_MS as f64)
        })
    }

    fn duration_for(&self, failure: SelectorFailure<'_>) -> f64 {
        if let Some(stated) = self.stated_duration_for(failure) {
            return stated;
        }
        // senpi#4712: a pool refusal's account names are display-only, so they pick no duration either. The
        // classifier reads the fixed heading the renderer writes, which is case-sensitive, so the text is
        // classified as written and only its result is lowercased for the duration patterns.
        let classified =
            super::classification_text::fallback_classification_text(failure.error_message);
        let message = classified.as_deref().unwrap_or_default().to_lowercase();
        for (index, (pattern, duration)) in self.patterns.iter().enumerate() {
            if pattern.is_match(&message) {
                return duration
                    + if index == 2 {
                        ((self.random)().clamp(0.0, 1.0) * 30_000.0).round()
                    } else {
                        0.0
                    };
            }
        }
        300_000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    fn clock(jitter: f64) -> (Arc<AtomicU32>, SelectorCooldowns) {
        let time = Arc::new(AtomicU32::new(0));
        let read = Arc::clone(&time);
        let cooldowns = SelectorCooldowns::new(
            move || f64::from(read.load(Ordering::SeqCst)),
            move || jitter,
        )
        .unwrap();
        (time, cooldowns)
    }

    #[test]
    fn positive_retry_after_precedes_quota() {
        let (time, mut cooldowns) = clock(0.0);
        time.store(1_000, Ordering::SeqCst);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                retry_after_ms: Some(5_000.0),
                error_message: Some("quota exceeded"),
            },
        );
        time.store(5_999, Ordering::SeqCst);
        assert!(cooldowns.is_suppressed("a/m"));
        time.store(6_000, Ordering::SeqCst);
        assert!(!cooldowns.is_suppressed("a/m"));
    }

    #[test]
    fn duration_classes_expire_at_their_boundaries() {
        for (message, duration) in [
            ("usage limit reached", 1_800_000),
            ("insufficient_quota", 1_800_000),
            ("Billing limit reached", 1_800_000),
            ("429 Usage credits are required for this model.", 1_800_000),
            ("429 credits_required", 1_800_000),
            ("rate limit exceeded", 30_000),
            ("HTTP 429", 30_000),
            ("Too Many Requests", 30_000),
            ("service overloaded", 45_000),
            ("capacity unavailable", 45_000),
            ("HTTP 503", 20_000),
            ("server error", 20_000),
            ("internal error", 20_000),
            ("Request timed out.", 60_000),
            ("fetch failed", 60_000),
            ("Network connection lost.", 60_000),
            ("getaddrinfo ENOTFOUND", 60_000),
            ("HTTP 500 internal error - request timed out", 20_000),
            ("Stream ended without finish_reason", 60_000),
            ("Anthropic stream ended before message_stop", 60_000),
            ("stream ended before a terminal response event", 60_000),
            ("http2 request did not get a response", 60_000),
            ("weird provider hiccup", 300_000),
            ("", 300_000),
        ] {
            let (time, mut cooldowns) = clock(0.0);
            cooldowns.note(
                "a/m",
                SelectorFailure {
                    error_message: Some(message),
                    ..Default::default()
                },
            );
            time.store(duration - 1, Ordering::SeqCst);
            assert!(cooldowns.is_suppressed("a/m"), "{message}");
            time.store(duration, Ordering::SeqCst);
            assert!(!cooldowns.is_suppressed("a/m"), "{message}");
        }
    }

    #[test]
    fn pool_refusal_account_names_pick_no_duration() {
        // senpi#4712: the blocked-account list is display text. Its account names ("Opus weekly limit",
        // "rate_limit") must not be read as the failure's own limit, and the heading match is
        // case-sensitive, so classification has to run on the message as written before lowercasing.
        let message = "All Claude accounts for anthropic-subscription are currently blocked (authentication error).\n  account 'billing-team': auth_error\n  account 'Opus weekly limit': rate_limit\n  /login anthropic-subscription - re-authenticate to refresh the blocked account\n  /claude-account list - inspect account states (retry-after-ms: 60000)";
        let (time, mut cooldowns) = clock(0.0);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                error_message: Some(message),
                ..Default::default()
            },
        );
        // Not the 30s rate-limit duration the account list would otherwise select; the generic default.
        time.store(299_999, Ordering::SeqCst);
        assert!(cooldowns.is_suppressed("a/m"));
        time.store(300_000, Ordering::SeqCst);
        assert!(!cooldowns.is_suppressed("a/m"));
    }

    #[test]
    fn capacity_jitter_reaches_thirty_seconds() {
        let (time, mut cooldowns) = clock(1.0);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                error_message: Some("capacity exhausted"),
                ..Default::default()
            },
        );
        time.store(74_999, Ordering::SeqCst);
        assert!(cooldowns.is_suppressed("a/m"));
        time.store(75_000, Ordering::SeqCst);
        assert!(!cooldowns.is_suppressed("a/m"));
    }

    /// senpi `statedResetAt` (senpi#7870): only a hold whose length the provider stated records the
    /// instant it lifts at; a guessed default records none, and the record dies with the hold.
    #[test]
    fn only_a_stated_length_records_the_reset_instant() {
        let (time, mut cooldowns) = clock(0.0);
        time.store(1_000, Ordering::SeqCst);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                error_message: Some("quota exceeded, resets in 2 hours"),
                ..Default::default()
            },
        );
        assert_eq!(cooldowns.stated_reset_at("a/m"), Some(7_201_000.0));
        // A guessed default (no stated length) replaces the record and leaves no instant.
        cooldowns.note(
            "b/m",
            SelectorFailure {
                error_message: Some("quota exceeded"),
                ..Default::default()
            },
        );
        assert_eq!(cooldowns.stated_reset_at("b/m"), None);
        // Re-noting the same selector with a guessed default drops the earlier stated instant.
        cooldowns.note(
            "a/m",
            SelectorFailure {
                error_message: Some("quota exceeded"),
                ..Default::default()
            },
        );
        assert_eq!(cooldowns.stated_reset_at("a/m"), None);
        // An expired hold leaves nothing behind.
        cooldowns.note(
            "c/m",
            SelectorFailure {
                retry_after_ms: Some(100.0),
                ..Default::default()
            },
        );
        assert_eq!(cooldowns.stated_reset_at("c/m"), Some(1_100.0));
        time.store(1_100, Ordering::SeqCst);
        assert!(!cooldowns.is_suppressed("c/m"));
        assert_eq!(cooldowns.stated_reset_at("c/m"), None);
    }

    /// senpi `statedResetAt` reads the live suppression itself (senpi#7870): a hold whose deadline passed reports no
    /// instant even when the caller never asked `is_suppressed` to evict it. The stored clock is the only judge.
    #[test]
    fn a_passed_deadline_reports_no_reset_without_an_eviction() {
        let (time, mut cooldowns) = clock(0.0);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                retry_after_ms: Some(100.0),
                ..Default::default()
            },
        );
        assert_eq!(cooldowns.stated_reset_at("a/m"), Some(100.0));
        time.store(100, Ordering::SeqCst);
        // No `is_suppressed` call: the reader alone must see the hold as over.
        assert_eq!(cooldowns.stated_reset_at("a/m"), None);
        assert_eq!(cooldowns.expires_at("a/m"), Some(100.0));
        // An unknown selector has no instant either.
        assert_eq!(cooldowns.stated_reset_at("unknown/m"), None);
    }

    /// senpi `statedDurationMs` caps a stated length at `MAX_SLOT_BLOCK_MS` (`Math.min(MAX_SLOT_BLOCK_MS, hintedMs)`),
    /// so neither the hold nor the reset it reports can run past the ceiling - the two never disagree.
    #[test]
    fn a_stated_length_past_the_ceiling_is_capped_whole() {
        let (time, mut cooldowns) = clock(0.0);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                // A year, far past the ceiling.
                retry_after_ms: Some(365.0 * 24.0 * 3_600_000.0),
                ..Default::default()
            },
        );
        let ceiling = crate::credential_pool::failover_consts::MAX_SLOT_BLOCK_MS as f64;
        assert_eq!(cooldowns.expires_at("a/m"), Some(ceiling));
        assert_eq!(cooldowns.stated_reset_at("a/m"), Some(ceiling));
        // The hold ends exactly at the ceiling it reported, so nothing re-probes early or late.
        time.store(ceiling as u32, Ordering::SeqCst);
        assert!(!cooldowns.is_suppressed("a/m"));
        assert_eq!(cooldowns.stated_reset_at("a/m"), None);
    }

    #[test]
    fn expired_selectors_are_evicted() {
        let (time, mut cooldowns) = clock(0.0);
        cooldowns.note(
            "a/m",
            SelectorFailure {
                retry_after_ms: Some(100.0),
                ..Default::default()
            },
        );
        time.store(99, Ordering::SeqCst);
        assert!(cooldowns.is_suppressed("a/m"));
        time.store(100, Ordering::SeqCst);
        assert!(!cooldowns.is_suppressed("a/m"));
        assert!(!cooldowns.is_suppressed("a/m"));
    }

    #[test]
    fn clear_one_or_all_selectors() {
        let (_, mut cooldowns) = clock(0.0);
        for selector in ["a/m", "b/m"] {
            cooldowns.note(
                selector,
                SelectorFailure {
                    retry_after_ms: Some(100.0),
                    ..Default::default()
                },
            );
        }
        cooldowns.clear("a/m");
        assert!(!cooldowns.is_suppressed("a/m"));
        assert!(cooldowns.is_suppressed("b/m"));
        cooldowns.clear_all();
        assert!(!cooldowns.is_suppressed("b/m"));
    }
}
