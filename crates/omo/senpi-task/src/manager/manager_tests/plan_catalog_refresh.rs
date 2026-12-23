//! Port of `packages/senpi-task/src/manager/plan-catalog-refresh.integration.test.ts` (#16731).
//!
//! The upstream test drives a real senpi registry whose `router` provider serves a model only after
//! a refresh. The fork's planner is a native closure and the host refresh crosses the blocking
//! [`RefreshableModelCatalog`] seam, so the same contract is exercised with a counting fake
//! catalog and a planner that refuses `model_unavailable` until the catalog refresh flips the
//! gateway's stored list.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::fakes::{HarnessOptions, base_spec, make_manager};
use crate::manager::types::{
    ChildPlanner, ManagerStartSpec, ModelCatalogResolver, PlanResolutionCode, PlanResolutionError,
    ResolvedChildPlan, StartResult,
};
use crate::senpi::{CatalogRefreshOptions, CatalogRefreshReport, RefreshableModelCatalog};
use crate::state::{ResolvedModelRecord, ResolvedModelSource};

struct FakeCatalog {
    refreshes: Arc<AtomicUsize>,
    /// When set, a refresh publishes the new gateway model list (the persisted extension catalog
    /// is rewritten by the host's `refreshModels({ persist })`); `None` models a gateway that still
    /// does not serve the pinned model after a refresh.
    flip_served: Option<Arc<AtomicBool>>,
}

impl RefreshableModelCatalog for FakeCatalog {
    fn refresh_catalog(
        &self,
        _options: CatalogRefreshOptions,
    ) -> Result<CatalogRefreshReport, String> {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        if let Some(served) = &self.flip_served {
            served.store(true, Ordering::SeqCst);
        }
        Ok(CatalogRefreshReport::default())
    }
}

fn planner(served: Arc<AtomicBool>) -> ChildPlanner {
    Arc::new(move |_spec: &ManagerStartSpec| {
        if served.load(Ordering::SeqCst) {
            Ok(ResolvedChildPlan {
                model: "router/flash-1017".to_string(),
                resolved_model: Some(ResolvedModelRecord::new(
                    ResolvedModelSource::Explicit,
                    "router",
                    "flash-1017",
                )),
                ..ResolvedChildPlan::default()
            })
        } else {
            Err(Box::new(PlanResolutionError::new(
                PlanResolutionCode::ModelUnavailable,
                "model registry does not serve router/flash-1017",
            )))
        }
    })
}

fn resolver(catalog: Arc<FakeCatalog>) -> ModelCatalogResolver {
    Arc::new(move || {
        let catalog: Arc<dyn RefreshableModelCatalog> = catalog.clone();
        Some(catalog)
    })
}

// The upstream test.each covers both a category pin (`{ category: "quick" }`) and an explicit
// `model` pin; the fork planner resolves both into the same `model_unavailable` plan error, so one
// spawn contract covers the two targets.
#[test]
fn spawn_confirms_a_model_unavailable_miss_against_one_refresh_then_starts() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(AtomicBool::new(false));
    let catalog = Arc::new(FakeCatalog {
        refreshes: refreshes.clone(),
        flip_served: Some(served.clone()),
    });
    let harness = make_manager(HarnessOptions {
        planner: Some(planner(served)),
        model_catalog: Some(resolver(catalog)),
        ..Default::default()
    });

    let result = harness.manager.start(&base_spec());

    let StartResult::Started(started) = result else {
        panic!("expected the spawn to start after the one catalog refresh");
    };
    let resolved = started
        .resolved_model
        .expect("a started task records its resolved model");
    assert_eq!(resolved.provider, "router");
    assert_eq!(resolved.model_id, "flash-1017");
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
}

#[test]
fn pinned_model_absent_after_refresh_is_refused_with_the_same_error_after_one_refresh() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(AtomicBool::new(false));
    let catalog = Arc::new(FakeCatalog {
        refreshes: refreshes.clone(),
        flip_served: None,
    });
    let harness = make_manager(HarnessOptions {
        planner: Some(planner(served)),
        model_catalog: Some(resolver(catalog)),
        ..Default::default()
    });

    let result = harness.manager.start(&base_spec());

    let StartResult::PlanUnresolved(error) = result else {
        panic!("expected the same plan_unresolved refusal the unrefreshed planner gives");
    };
    assert_eq!(error.code, PlanResolutionCode::ModelUnavailable);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
}

#[test]
fn already_listed_model_spawns_without_a_refresh() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(AtomicBool::new(true));
    let catalog = Arc::new(FakeCatalog {
        refreshes: refreshes.clone(),
        flip_served: None,
    });
    let harness = make_manager(HarnessOptions {
        planner: Some(planner(served)),
        model_catalog: Some(resolver(catalog)),
        ..Default::default()
    });

    let result = harness.manager.start(&base_spec());

    assert!(
        matches!(result, StartResult::Started(_)),
        "a stored-catalog hit must spawn without refreshing"
    );
    assert_eq!(refreshes.load(Ordering::SeqCst), 0);
}
