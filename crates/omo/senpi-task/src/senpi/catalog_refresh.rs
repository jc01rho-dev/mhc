//! Confirm a catalog-miss refusal against exactly one live refresh (omo #16731/#16732).
//!
//! Port of `packages/senpi-task/src/senpi/catalog-refresh.ts`. A model check that refuses because
//! the catalog does not list a model is answering from the catalog's last refresh; an extension
//! provider's persisted catalog can lag its live gateway. The miss is therefore confirmed against
//! ONE forced refresh before the refusal stands, and a model still absent keeps its first answer.
//!
//! The fork's task manager is synchronous (the TS promise surface is documented as blocking in
//! `manager/types.rs`), so the refresh port is blocking. Async hosts bridge their runtime with a
//! short-lived worker thread (see the maho-cli `Registry` override).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::host::{CatalogRefreshOptions, CatalogRefreshReport, HostError, SenpiModelRegistry};

/// senpi's OFFLINE switch under every brand prefix (`envValue("OFFLINE")`): offline keeps the
/// refresh to stored catalogs, exactly like the /model picker's on-request refresh.
const OFFLINE_ENV_NAMES: [&str; 3] = ["OMO_OFFLINE", "SENPI_OFFLINE", "PI_OFFLINE"];

/// The refresh half of senpi's `ModelRuntime`; a live model registry may expose it as
/// `modelRuntime.refresh`. Object-safe and blocking so the synchronous manager can call it.
pub trait RefreshableModelCatalog: Send + Sync {
    /// Refresh the live catalog once. Network is allowed unless an OFFLINE env var is set;
    /// `force` bypasses provider freshness windows. Per-provider errors are reported in the
    /// result rather than failing the whole refresh; a transport failure is `Err`.
    fn refresh_catalog(
        &self,
        options: CatalogRefreshOptions,
    ) -> Result<CatalogRefreshReport, String>;
}

/// Sink for a refresh failure message: the provider name and its error.
pub type CatalogRefreshWarn<'a> = Option<&'a dyn Fn(&str, &str)>;

/// Run `check`; when it reports a catalog miss, refresh the catalog once and return the re-run's
/// answer. `check(false)` is the first read; the one re-run receives `after_refresh = true` so a
/// caller caching catalog reads can read past its cache. With no refreshable catalog the check
/// answers once and no re-run happens. A failed refresh is reported to `warn` and the re-run still
/// decides, so the refusal never gets weaker than the stored catalog.
pub fn recheck_after_catalog_refresh<T>(
    check: &mut dyn FnMut(bool) -> T,
    missed: &dyn Fn(&T) -> bool,
    catalog: Option<&dyn RefreshableModelCatalog>,
    env: Option<&BTreeMap<String, String>>,
    warn: CatalogRefreshWarn<'_>,
) -> T {
    let first = check(false);
    let Some(catalog) = catalog else {
        return first;
    };
    if !missed(&first) {
        return first;
    }
    let is_offline = |value: &str| {
        let trimmed = value.trim();
        !trimmed.is_empty() && !matches!(trimmed.to_ascii_lowercase().as_str(), "0" | "false")
    };
    let offline = match env {
        Some(env) => OFFLINE_ENV_NAMES
            .iter()
            .any(|name| env.get(*name).is_some_and(|value| is_offline(value))),
        None => maho_support::env_vars()
            .any(|(key, value)| OFFLINE_ENV_NAMES.contains(&key.as_str()) && is_offline(&value)),
    };
    let options = CatalogRefreshOptions {
        allow_network: !offline,
        force: true,
    };
    match catalog.refresh_catalog(options) {
        Ok(report) if !report.errors.is_empty() => {
            if let Some(warn) = warn {
                let detail = report
                    .errors
                    .iter()
                    .map(|(provider, message)| format!("{provider}: {message}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                warn(
                    "model catalog refresh failed for some providers; their stored catalogs decide the re-check",
                    &detail,
                );
            }
        }
        Ok(_) => {}
        Err(error) => {
            if let Some(warn) = warn {
                warn(
                    "model catalog refresh failed; the stored catalog decides the re-check",
                    &error,
                );
            }
        }
    }
    check(true)
}

/// Adapts a host [`SenpiModelRegistry`] whose runtime supports refresh to the manager's catalog
/// port. The capability check is the fork analog of the TS `Reflect.get(registry, "modelRuntime")`
/// structural probe.
pub struct SenpiRegistryCatalog(Arc<dyn SenpiModelRegistry>);

impl RefreshableModelCatalog for SenpiRegistryCatalog {
    fn refresh_catalog(
        &self,
        options: CatalogRefreshOptions,
    ) -> Result<CatalogRefreshReport, String> {
        self.0
            .refresh_catalog_blocking(options)
            .map_err(|error: HostError| error.message)
    }
}

/// The refreshable catalog under a live senpi model registry; `None` for a registry port without
/// one. Mirrors `refreshableModelCatalog(registry)` in the upstream module.
pub fn refreshable_model_catalog(
    registry: &Arc<dyn SenpiModelRegistry>,
) -> Option<Arc<dyn RefreshableModelCatalog>> {
    if registry.catalog_refresh_supported() {
        let catalog: Arc<dyn RefreshableModelCatalog> =
            Arc::new(SenpiRegistryCatalog(Arc::clone(registry)));
        Some(catalog)
    } else {
        None
    }
}

#[cfg(test)]
#[path = "catalog_refresh_tests.rs"]
mod tests;
