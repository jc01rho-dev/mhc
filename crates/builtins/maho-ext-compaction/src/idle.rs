//! Idle eligibility is separate from warming and compaction thresholds.
use crate::policy::{
    AppendOnlyTrigger, AppendOnlyTriggerInput, CompactionYield, should_trigger_append_only,
    should_trigger_compaction,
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
pub fn should_warm_at_idle(decision: &IdleCompactionDecision<'_>) -> bool {
    is_idle_eligible(decision)
        && decision
            .tokens
            .is_some_and(|tokens| tokens >= decision.context_window * WARM_GENERATION_FLOOR_RATIO)
}
