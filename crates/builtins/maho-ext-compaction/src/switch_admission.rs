use crate::model_usability_budget::ModelUsabilityBudgetProjection;
use maho_ai::types::Model;
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct PendingModelSwitch {
    pub model: Model,
    pub projection: ModelUsabilityBudgetProjection,
    pub persist_default: bool,
    pub origin: Value,
    pub notice: String,
}
pub fn create_pending_model_switch(
    model: Model,
    projection: ModelUsabilityBudgetProjection,
    persist_default: bool,
    origin: Value,
) -> PendingModelSwitch {
    let notice = format!(
        "{} needs {} fewer tokens than this conversation holds. It is compacted on your next message, and the switch applies after that.",
        model.id, projection.shortfall_tokens
    );
    PendingModelSwitch {
        model,
        projection,
        persist_default,
        origin,
        notice,
    }
}
/// That size is in the reported tokens the switch is charged in, while the cut adds up estimates of
/// its own. `charged_tokens` and `keep_budget_tokens` are the transcript in both units; without the
/// conversion a dense one looks too small to compact (senpi#9737).
pub fn pending_switch_keep_recent_tokens(
    projection: &ModelUsabilityBudgetProjection,
    charged_tokens: f64,
    keep_budget_tokens: f64,
) -> f64 {
    let overhead = projection.required_tokens - projection.live_context_tokens;
    let keep_tokens = projection.post_compaction_required_tokens - overhead;
    let estimated_per_charged = if charged_tokens > 0.0 {
        keep_budget_tokens / charged_tokens
    } else {
        1.0
    };
    (keep_tokens * estimated_per_charged.min(1.0))
        .floor()
        .max(1.0)
}
