//! Idle eligibility is separate from warming and compaction thresholds.
use crate::policy::{
    AppendOnlyTrigger, AppendOnlyTriggerInput, CompactionYield, append_only_idle_after_ms,
    should_trigger_append_only, should_trigger_compaction,
};
use crate::speculation_lead::WARM_GENERATION_FLOOR_RATIO;
use maho_core::compaction::settings::CompactionSettings;
use maho_core::compaction::settings::CompactionStrategy;
use maho_ext_api::ExtensionMode;

pub const IDLE_COMPACTION_INSTRUCTIONS: &str =
    "Proactively compact at idle before the next agent turn, while the user is not waiting.";
pub struct IdleCompactionDecision<'a> {
    pub will_retry: bool,
    pub aborted: bool,
    pub settings: &'a CompactionSettings,
    pub tokens: Option<f64>,
    pub context_window: f64,
    pub breaker_tripped: bool,
    pub last_yield: Option<CompactionYield>,
    pub mode: ExtensionMode,
    pub last_cache_touch_ms: Option<f64>,
    pub now_ms: Option<f64>,
    pub cache_ttl_ms: Option<f64>,
}
fn is_idle_eligible(decision: &IdleCompactionDecision<'_>) -> bool {
    !decision.will_retry
        && !decision.aborted
        && matches!(decision.mode, ExtensionMode::Tui | ExtensionMode::Rpc)
        && decision.settings.enabled
        && decision.settings.idle_compaction_enabled != Some(false)
        && !decision.breaker_tripped
        && decision.tokens.is_some()
}
pub fn should_run_idle_compaction(decision: &IdleCompactionDecision<'_>) -> bool {
    if !is_idle_eligible(decision) {
        return false;
    }
    if decision.settings.strategy == Some(CompactionStrategy::AppendOnly) {
        return should_trigger_append_only(&AppendOnlyTriggerInput {
            tokens: decision.tokens,
            pending_input_tokens: None,
            context_window: decision.context_window,
            reserve_tokens: decision.settings.reserve_tokens as f64,
            cache_ttl_ms: decision.cache_ttl_ms.unwrap_or(0.0),
            last_cache_touch_ms: decision.last_cache_touch_ms,
            now_ms: decision
                .now_ms
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64),
            idle_after_ms: decision.settings.idle_compaction_after_ms,
            idle_min_tokens: decision.settings.idle_compaction_min_tokens,
            active_turn: false,
            manual: false,
        }) == Some(AppendOnlyTrigger::Idle);
    }
    should_trigger_compaction(
        decision.tokens,
        decision.context_window,
        decision.settings,
        decision.last_yield,
    )
}
/// True when only a warm provider cache keeps an append-only context from compacting at idle.
pub fn waits_for_cold_cache(decision: &IdleCompactionDecision<'_>) -> bool {
    decision.settings.strategy == Some(CompactionStrategy::AppendOnly)
        && should_run_idle_compaction(&IdleCompactionDecision {
            last_cache_touch_ms: None,
            ..*decision
        })
}
/// The untouched-cache time an append-only context needs before an idle rewrite; `None` for the rewrite strategy,
/// whose idle path has no cache condition.
pub fn append_only_idle_after(
    settings: &CompactionSettings,
    cache_ttl_ms: Option<f64>,
) -> Option<std::time::Duration> {
    (settings.strategy == Some(CompactionStrategy::AppendOnly)).then(|| {
        let idle_after_ms = append_only_idle_after_ms(
            settings.idle_compaction_after_ms,
            cache_ttl_ms.unwrap_or(0.0),
        );
        // Bounded so that no configured value overflows the timer.
        std::time::Duration::from_millis(idle_after_ms.min(f64::from(u32::MAX)) as u64)
    })
}
/// Waits until the provider cache has gone `idle_after` without a touch; a keepalive ping moves the deadline.
/// False when the idle period ends first (a prompt, a compaction, or a shutdown).
pub async fn wait_for_cold_cache(
    last_touch: impl Fn() -> Option<tokio::time::Instant>,
    idle_after: std::time::Duration,
    idle: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    loop {
        if !*idle.borrow_and_update() {
            return false;
        }
        let Some(cold_at) = last_touch().map(|touch| touch + idle_after) else {
            return true;
        };
        if tokio::time::Instant::now() >= cold_at {
            return true;
        }
        tokio::select! {
            () = tokio::time::sleep_until(cold_at) => {}
            changed = idle.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
        }
    }
}
/// Whether a finished idle summary may replace the context. The append-only caller has waited for a cold cache.
pub fn may_apply_idle_summary(
    tokens: Option<f64>,
    context_window: f64,
    settings: &CompactionSettings,
    last_yield: Option<CompactionYield>,
) -> bool {
    if settings.strategy != Some(CompactionStrategy::AppendOnly) {
        return should_trigger_compaction(tokens, context_window, settings, last_yield);
    }
    settings.enabled
        && settings.idle_compaction_enabled != Some(false)
        && should_trigger_append_only(&AppendOnlyTriggerInput {
            tokens,
            pending_input_tokens: None,
            context_window,
            reserve_tokens: settings.reserve_tokens as f64,
            cache_ttl_ms: 0.0,
            last_cache_touch_ms: None,
            now_ms: 0.0,
            idle_after_ms: settings.idle_compaction_after_ms,
            idle_min_tokens: settings.idle_compaction_min_tokens,
            active_turn: false,
            manual: false,
        }) == Some(AppendOnlyTrigger::Idle)
}
pub fn should_warm_at_idle(decision: &IdleCompactionDecision<'_>) -> bool {
    is_idle_eligible(decision)
        && decision
            .tokens
            .is_some_and(|tokens| tokens >= decision.context_window * WARM_GENERATION_FLOOR_RATIO)
}
