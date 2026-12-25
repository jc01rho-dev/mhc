use omo_config_core::canonicalize_legacy_category_names;
use serde_json::Value;

use crate::transform_types::ConfigMigrationTransformResult;

// Use a fresh marker even for configs that already ran the deep merge.
pub const CATEGORY_RETIREMENT_MIGRATION_ID: &str = "2026-12-category-retirement";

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
