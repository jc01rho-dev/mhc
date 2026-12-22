//! Confirm a memory model miss against one catalog refresh (omo #16732).
//!
//! Port of `packages/omo-senpi/src/components/memory/model-resolution-recheck.ts`. A reflection or
//! facts category whose models the live registry does not list is confirmed against one catalog
//! refresh before the run gives up on it or rides a model beyond the category. A resolution with a
//! `source` is such a beyond-category ride: the category itself resolved nothing. A model still
//! absent keeps its first answer.

use std::collections::BTreeMap;
use std::sync::Arc;

use senpi_task::host::{HostError, SenpiModelRegistry};
use senpi_task::senpi::{recheck_after_catalog_refresh, refreshable_model_catalog};

use super::resolve_model::ReflectionModelResolution;

/// Run a memory model resolution; on a `model_unavailable` category miss (or a beyond-category
/// fallback ride), refresh the live catalog once and re-run. `resolve` is the fork's synchronous
/// resolution thunk (the host registry is a sync port), unlike the upstream async closure.
pub fn resolve_memory_model_after_refresh<F>(
    resolve: F,
    registry: &Arc<dyn SenpiModelRegistry>,
    env: Option<&BTreeMap<String, String>>,
    warn: senpi_task::senpi::CatalogRefreshWarn<'_>,
) -> Result<ReflectionModelResolution, HostError>
where
    F: Fn() -> Result<ReflectionModelResolution, HostError> + Send + Sync,
{
    let catalog = refreshable_model_catalog(registry);
    let missed = |resolution: &Result<ReflectionModelResolution, HostError>| {
        // A category that resolved to nothing because its model is not in the catalog.
        matches!(
            resolution,
            Ok(ReflectionModelResolution::CategoryUnavailable { cause, .. })
                if *cause == "model_unavailable"
        ) ||
        // A resolution with a source rode a model beyond the category (session inherit or registry
        // fallback): the pinned category itself resolved nothing, so confirm it against a refresh.
        matches!(
            resolution,
            Ok(ReflectionModelResolution::Resolved { source, .. }) if source.is_some()
        )
    };
    let catalog_ref: Option<&dyn senpi_task::senpi::RefreshableModelCatalog> = match &catalog {
        Some(catalog) => Some(catalog.as_ref()),
        None => None,
    };
    recheck_after_catalog_refresh(&mut |_| resolve(), &missed, catalog_ref, env, warn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts_model::resolve_facts_model;
    use crate::worker::resolve_model::{ReflectionModelResolution, resolve_reflection_model};
    use senpi_task::host::{
        CatalogRefreshOptions, CatalogRefreshReport, HostError, SenpiModelRegistry,
    };
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    // #16732: the reflection/facts category pins a model only the refreshed extension catalog lists.
    struct StaleRegistry {
        models: Mutex<Vec<Value>>,
        refreshed: Vec<Value>,
        refreshes: AtomicUsize,
    }

    impl StaleRegistry {
        fn new(refreshed: Vec<Value>) -> Arc<Self> {
            Arc::new(Self {
                models: Mutex::new(Vec::new()),
                refreshed,
                refreshes: AtomicUsize::new(0),
            })
        }
        fn refreshes(&self) -> usize {
            self.refreshes.load(Ordering::SeqCst)
        }
    }

    impl SenpiModelRegistry for StaleRegistry {
        fn get_available(&self) -> Result<Value, HostError> {
            Ok(json!(self.models.lock().unwrap().clone()))
        }
        fn find(&self, provider: &str, id: &str) -> Option<Value> {
            self.models
                .lock()
                .unwrap()
                .iter()
                .find(|model| model["provider"] == provider && model["id"] == id)
                .cloned()
        }
        fn catalog_refresh_supported(&self) -> bool {
            true
        }
        fn refresh_catalog_blocking(
            &self,
            _options: CatalogRefreshOptions,
        ) -> Result<CatalogRefreshReport, HostError> {
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            let mut models = self.models.lock().unwrap();
            models.extend(self.refreshed.iter().cloned());
            Ok(CatalogRefreshReport::default())
        }
    }

    fn flash_model() -> Value {
        json!({"provider": "router", "id": "flash-1017"})
    }

    #[test]
    fn reflection_category_pinned_model_resolves_after_one_refresh_in_category() {
        let registry = StaleRegistry::new(vec![flash_model()]);
        let dyn_registry: Arc<dyn SenpiModelRegistry> = registry.clone();
        let config = json!({"categories": {"quick": {"models": ["router/flash-1017"]}}});

        let stale =
            resolve_reflection_model("quick", &config, Some(dyn_registry.as_ref()), None).unwrap();
        assert!(
            !matches!(stale, ReflectionModelResolution::Resolved { ref model, .. } if model == "router/flash-1017"),
            "the stale catalog must not already resolve the pinned category model"
        );

        let result = resolve_memory_model_after_refresh(
            || resolve_reflection_model("quick", &config, Some(dyn_registry.as_ref()), None),
            &dyn_registry,
            Some(&BTreeMap::new()),
            None,
        )
        .unwrap();

        match result {
            ReflectionModelResolution::Resolved { model, source, .. } => {
                assert_eq!(model, "router/flash-1017");
                assert!(
                    source.is_none(),
                    "the refreshed in-category resolution carries no beyond-category ride source"
                );
            }
            other => panic!("expected the pinned model to resolve after refresh, got {other:?}"),
        }
        assert_eq!(registry.refreshes(), 1);
    }

    #[test]
    fn facts_category_model_resolves_after_one_refresh_instead_of_skipping() {
        let registry = StaleRegistry::new(vec![flash_model()]);
        let dyn_registry: Arc<dyn SenpiModelRegistry> = registry.clone();
        let config = json!({"categories": {"quick": {"models": ["router/flash-1017"]}}});

        let stale =
            resolve_facts_model(&config, Some(dyn_registry.as_ref()), None, "agent-test").unwrap();
        assert!(
            matches!(
                stale,
                ReflectionModelResolution::CategoryUnavailable {
                    cause: "model_unavailable",
                    ..
                }
            ),
            "facts skip an unavailable quick category before the refresh"
        );

        let result = resolve_memory_model_after_refresh(
            || resolve_facts_model(&config, Some(dyn_registry.as_ref()), None, "agent-test"),
            &dyn_registry,
            Some(&BTreeMap::new()),
            None,
        )
        .unwrap();

        assert!(
            matches!(result, ReflectionModelResolution::Resolved { model, .. } if model == "router/flash-1017"),
            "facts get the refreshed category model instead of skipping"
        );
        assert_eq!(registry.refreshes(), 1);
    }

    #[test]
    fn facts_model_absent_after_refresh_keeps_the_first_answer_after_one_refresh() {
        let registry = StaleRegistry::new(Vec::new());
        let dyn_registry: Arc<dyn SenpiModelRegistry> = registry.clone();
        let config = json!({"categories": {"quick": {"models": ["router/ghost"]}}});

        let result = resolve_memory_model_after_refresh(
            || resolve_facts_model(&config, Some(dyn_registry.as_ref()), None, "agent-test"),
            &dyn_registry,
            Some(&BTreeMap::new()),
            None,
        )
        .unwrap();

        assert!(
            matches!(
                result,
                ReflectionModelResolution::CategoryUnavailable {
                    cause: "model_unavailable",
                    ..
                }
            ),
            "a model the refresh still does not list keeps the same refusal"
        );
        assert_eq!(registry.refreshes(), 1);
    }
}
