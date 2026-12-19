use omo_config_core::canonicalize_legacy_category_names;
use serde_json::Value;

use crate::transform_types::ConfigMigrationTransformResult;

// A new id, not the 2026-09-category-deep-split one: a config that ran the split carries its marker,
// which would otherwise skip this rewrite of the split names back to `deep` (#16620).
pub const CATEGORY_DEEP_MERGE_MIGRATION_ID: &str = "2026-12-category-deep-merge";

pub fn transform_category_deep_merge(document: &Value) -> ConfigMigrationTransformResult {
    let canonicalized = canonicalize_legacy_category_names(document);
    ConfigMigrationTransformResult {
        diagnostics: canonicalized
            .renames
            .iter()
            .map(|rename| {
                if rename.dropped {
                    format!(
                        "{} removed: {} is already configured",
                        rename.path, rename.canonical
                    )
                } else {
                    format!("{} renamed to {}", rename.path, rename.canonical)
                }
            })
            .collect(),
        document: canonicalized.document,
    }
}
