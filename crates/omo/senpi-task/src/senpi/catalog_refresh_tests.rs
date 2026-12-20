//! Port of `packages/senpi-task/src/senpi/catalog-refresh.test.ts`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::{RefreshableModelCatalog, recheck_after_catalog_refresh, refreshable_model_catalog};
use crate::host::{CatalogRefreshOptions, CatalogRefreshReport, HostError, SenpiModelRegistry};

type RefreshHook = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

struct FakeCatalog {
    calls: Mutex<Vec<CatalogRefreshOptions>>,
    on_refresh: Option<RefreshHook>,
}

impl FakeCatalog {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            on_refresh: None,
        })
    }
    fn with_hook(hook: RefreshHook) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            on_refresh: Some(hook),
        })
    }
    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
    fn first_call(&self) -> CatalogRefreshOptions {
        self.calls.lock().unwrap()[0].clone()
    }
}

impl RefreshableModelCatalog for FakeCatalog {
    fn refresh_catalog(
        &self,
        options: CatalogRefreshOptions,
    ) -> Result<CatalogRefreshReport, String> {
        self.calls.lock().unwrap().push(options);
        if let Some(hook) = &self.on_refresh {
            hook()?;
        }
        Ok(CatalogRefreshReport::default())
    }
}

fn listing(initially_listed: bool) -> (Arc<AtomicBool>, Arc<Mutex<Vec<bool>>>) {
    (
        Arc::new(AtomicBool::new(initially_listed)),
        Arc::new(Mutex::new(Vec::new())),
    )
}

fn run_check<'a>(
    listed: &'a AtomicBool,
    checks: &'a Mutex<Vec<bool>>,
) -> impl FnMut(bool) -> &'static str + 'a {
    move |after_refresh| {
        checks.lock().unwrap().push(after_refresh);
        if listed.load(Ordering::SeqCst) {
            "served"
        } else {
            "refused"
        }
    }
}

fn empty_env() -> BTreeMap<String, String> {
    BTreeMap::new()
}

#[test]
fn already_listed_model_runs_without_a_refresh() {
    let catalog = FakeCatalog::new();
    let catalog_ref: &dyn RefreshableModelCatalog = catalog.as_ref();
    let (listed, checks) = listing(true);
    let mut check = run_check(&listed, &checks);
    let missed = |result: &&str| *result == "refused";

    let result = recheck_after_catalog_refresh(
        &mut check,
        &missed,
        Some(catalog_ref),
        Some(&empty_env()),
        None,
    );

    assert_eq!(result, "served");
    assert_eq!(catalog.call_count(), 0);
    assert_eq!(*checks.lock().unwrap(), vec![false]);
}

#[test]
fn miss_resolved_by_refresh_runs_one_forced_network_refresh_and_rechecks() {
    let listed = Arc::new(AtomicBool::new(false));
    let hook_listed = Arc::clone(&listed);
    let catalog = FakeCatalog::with_hook(Box::new(move || {
        hook_listed.store(true, Ordering::SeqCst);
        Ok(())
    }));
    let catalog_ref: &dyn RefreshableModelCatalog = catalog.as_ref();
    let checks = Arc::new(Mutex::new(Vec::new()));
    let mut check = run_check(&listed, &checks);
    let missed = |result: &&str| *result == "refused";

    let result = recheck_after_catalog_refresh(
        &mut check,
        &missed,
        Some(catalog_ref),
        Some(&empty_env()),
        None,
    );

    assert_eq!(result, "served");
    assert_eq!(catalog.call_count(), 1);
    let options = catalog.first_call();
    assert!(options.allow_network);
    assert!(options.force);
    assert_eq!(*checks.lock().unwrap(), vec![false, true]);
}

#[test]
fn model_absent_after_refresh_keeps_the_refusal_after_exactly_one_refresh() {
    let catalog = FakeCatalog::new();
    let catalog_ref: &dyn RefreshableModelCatalog = catalog.as_ref();
    let (listed, checks) = listing(false);
    let mut check = run_check(&listed, &checks);
    let missed = |result: &&str| *result == "refused";

    let result = recheck_after_catalog_refresh(
        &mut check,
        &missed,
        Some(catalog_ref),
        Some(&empty_env()),
        None,
    );

    assert_eq!(result, "refused");
    assert_eq!(catalog.call_count(), 1);
    assert_eq!(*checks.lock().unwrap(), vec![false, true]);
}

#[test]
fn offline_env_vars_keep_the_refresh_off_the_network() {
    for name in ["OMO_OFFLINE", "SENPI_OFFLINE", "PI_OFFLINE"] {
        let catalog = FakeCatalog::new();
        let catalog_ref: &dyn RefreshableModelCatalog = catalog.as_ref();
        let (listed, checks) = listing(false);
        let mut check = run_check(&listed, &checks);
        let missed = |result: &&str| *result == "refused";
        let env = BTreeMap::from([(name.to_string(), "1".to_string())]);

        recheck_after_catalog_refresh(&mut check, &missed, Some(catalog_ref), Some(&env), None);

        let options = catalog.first_call();
        assert!(!options.allow_network, "{name} must force offline refresh");
        assert!(options.force);
    }
}

// The upstream "concurrent misses and the 30s reuse window share one refresh" case relies on a
// module-level in-flight promise and fake clocks. The fork's manager is synchronous and its starts
// are admission-serialized, so there is no shared in-flight refresh promise; the ported guarantee
// is per-decision exactly-once (the tests above: one refresh, one re-run, refusal never weakens).
// Sequential independent misses therefore each refresh once; cross-spawn 30s de-duplication is an
// unported JS single-process optimization, not a correctness gap for #16731/#16732.

#[test]
fn rejected_refresh_is_reported_and_the_recheck_still_decides() {
    let catalog = FakeCatalog::with_hook(Box::new(|| Err("gateway down".to_string())));
    let catalog_ref: &dyn RefreshableModelCatalog = catalog.as_ref();
    let (listed, checks) = listing(false);
    let mut check = run_check(&listed, &checks);
    let missed = |result: &&str| *result == "refused";
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let warn_warnings = Arc::clone(&warnings);
    let warn = move |message: &str, detail: &str| {
        warn_warnings
            .lock()
            .unwrap()
            .push((message.to_string(), detail.to_string()));
    };

    let result = recheck_after_catalog_refresh(
        &mut check,
        &missed,
        Some(catalog_ref),
        Some(&empty_env()),
        Some(&warn),
    );

    assert_eq!(result, "refused");
    assert_eq!(*checks.lock().unwrap(), vec![false, true]);
    let warnings = warnings.lock().unwrap();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].0.contains("refresh failed"));
    assert_eq!(warnings[0].1, "gateway down");
}

#[test]
fn no_refreshable_catalog_answers_once_without_a_recheck() {
    let (listed, checks) = listing(false);
    let mut check = run_check(&listed, &checks);
    let missed = |result: &&str| *result == "refused";

    let result = recheck_after_catalog_refresh(&mut check, &missed, None, Some(&empty_env()), None);

    assert_eq!(result, "refused");
    assert_eq!(*checks.lock().unwrap(), vec![false]);
}

struct RuntimeRegistry {
    refresh_supported: bool,
}

impl SenpiModelRegistry for RuntimeRegistry {
    fn get_available(&self) -> Result<Value, HostError> {
        Ok(json!([]))
    }
    fn find(&self, _provider: &str, _id: &str) -> Option<Value> {
        None
    }
    fn catalog_refresh_supported(&self) -> bool {
        self.refresh_supported
    }
}

#[test]
fn refreshable_model_catalog_only_returns_runtimes_with_refresh() {
    let with_refresh: Arc<dyn SenpiModelRegistry> = Arc::new(RuntimeRegistry {
        refresh_supported: true,
    });
    let without_refresh: Arc<dyn SenpiModelRegistry> = Arc::new(RuntimeRegistry {
        refresh_supported: false,
    });

    assert!(refreshable_model_catalog(&with_refresh).is_some());
    assert!(refreshable_model_catalog(&without_refresh).is_none());
}
