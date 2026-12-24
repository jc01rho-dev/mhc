//! Port of senpi `packages/coding-agent/src/core/compaction/compaction-settings.ts`.

use super::ideal_settings::{IdealCompactionSettings, default_ideal_compaction_settings};
pub use maho_ext_api::CompactionStrategy;

/// `CompactionSettings`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactionSettings {
    pub enabled: bool,
    pub reserve_tokens: i64,
    pub keep_recent_tokens: i64,
    pub speculative_enabled: Option<bool>,
    pub speculative_fraction: Option<f64>,
    pub speculative_cooldown_ms: Option<f64>,
    pub restoration_enabled: Option<bool>,
    pub restoration_max_items: Option<f64>,
    pub restoration_max_tokens_per_item: Option<f64>,
    pub restoration_max_total_tokens: Option<f64>,
    pub restoration_context_ratio: Option<f64>,
    pub idle_compaction_enabled: Option<bool>,
    /// senpi#9268: `rewrite` (default) or `append-only`.
    pub strategy: Option<CompactionStrategy>,
    pub summary_cap_ratio: Option<f64>,
    pub idle_compaction_after_ms: Option<f64>,
    pub idle_compaction_min_tokens: Option<f64>,
    pub summarization_max_duration_ms: Option<f64>,
    pub ideal: IdealCompactionSettings,
}

/// `DEFAULT_COMPACTION_SETTINGS`.
pub fn default_compaction_settings() -> CompactionSettings {
    CompactionSettings {
        enabled: true,
        reserve_tokens: 32768,
        keep_recent_tokens: 20000,
        speculative_enabled: Some(true),
        speculative_fraction: Some(0.75),
        speculative_cooldown_ms: Some(30000.0),
        restoration_enabled: Some(true),
        restoration_max_items: Some(10.0),
        restoration_max_tokens_per_item: Some(5000.0),
        restoration_max_total_tokens: Some(50_000.0),
        restoration_context_ratio: Some(0.15),
        idle_compaction_enabled: Some(true),
        strategy: Some(CompactionStrategy::Rewrite),
        summary_cap_ratio: Some(0.6),
        idle_compaction_after_ms: Some(300_000.0),
        idle_compaction_min_tokens: Some(200_000.0),
        summarization_max_duration_ms: None,
        ideal: default_ideal_compaction_settings(),
    }
}

/// senpi cursorOverflowCompactionSettings overrides: overflow recovery on Cursor keeps no recent
/// tail and skips restoration.
impl maho_ai::utils::overflow::CursorCompactionSettings for CompactionSettings {
    fn with_cursor_overflow_overrides(self) -> Self {
        CompactionSettings {
            keep_recent_tokens: 0,
            restoration_enabled: Some(false),
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_overflow_drops_the_recent_tail_and_restoration_only_for_cursor_overflow() {
        use maho_ai::utils::overflow::cursor_overflow_compaction_settings;
        let settings = default_compaction_settings();
        let cursor =
            cursor_overflow_compaction_settings(settings, Some("cursor"), Some("overflow"));
        assert_eq!(cursor.keep_recent_tokens, 0);
        assert_eq!(cursor.restoration_enabled, Some(false));
        assert_eq!(
            cursor_overflow_compaction_settings(settings, Some("cursor"), Some("threshold")),
            settings
        );
        assert_eq!(
            cursor_overflow_compaction_settings(settings, Some("anthropic"), Some("overflow")),
            settings
        );
    }

    #[test]
    fn the_defaults_match_the_pinned_source() {
        let settings = default_compaction_settings();
        assert!(settings.enabled);
        assert_eq!(settings.reserve_tokens, 32768);
        assert_eq!(settings.keep_recent_tokens, 20000);
        assert_eq!(settings.speculative_enabled, Some(true));
        assert_eq!(settings.speculative_fraction, Some(0.75));
        assert_eq!(settings.speculative_cooldown_ms, Some(30000.0));
        assert_eq!(settings.restoration_max_items, Some(10.0));
        assert_eq!(settings.restoration_max_tokens_per_item, Some(5000.0));
        assert_eq!(settings.restoration_max_total_tokens, Some(50_000.0));
        assert_eq!(settings.restoration_context_ratio, Some(0.15));
        assert_eq!(settings.idle_compaction_enabled, Some(true));
        assert_eq!(settings.ideal, default_ideal_compaction_settings());
    }
}
