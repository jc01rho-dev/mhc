//! Port of senpi mcp/list-cache-hints.ts (D-45): a list result's caching hints.
//!
//! A modern list result may carry `ttlMs` and `cacheScope`. The hints record when the last page of a list
//! arrived, the smallest positive `ttlMs` over its pages, and its `cacheScope`, which is recorded only: the
//! catalog cache is already keyed by credential identity. A zero `ttlMs` sets no expiry, and `ttlMs` is never a
//! polling interval: only an access checks it (senpi 3abc4713e6).
use crate::catalog_cache::McpCachedServerCatalog;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

/// One listed kind of a server's catalog (upstream `McpListKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum McpListKind {
    Tools,
    Prompts,
    Resources,
    ResourceTemplates,
}

impl McpListKind {
    /// The kind's key in the hints record.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::Prompts => "prompts",
            Self::Resources => "resources",
            Self::ResourceTemplates => "resourceTemplates",
        }
    }
}

/// Every kind a full catalog collection lists (upstream `MCP_LIST_KINDS`).
pub const MCP_LIST_KINDS: [McpListKind; 4] = [
    McpListKind::Tools,
    McpListKind::Prompts,
    McpListKind::Resources,
    McpListKind::ResourceTemplates,
];

/// A list result's caching hints: when its last page arrived, the smallest positive `ttlMs` over its pages, and
/// its `cacheScope` (recorded only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpListCacheHints {
    pub received_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<String>,
}

/// Hints by kind, keyed by [`McpListKind::as_str`] (upstream `McpListHintsByKind`).
pub type McpListHintsByKind = BTreeMap<String, McpListCacheHints>;

/// The current wall clock in milliseconds, the unit every hint is stored in (upstream `Date.now()`).
pub fn now_ms() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64
}

/// Whether any of `kinds` was listed with a positive `ttlMs` that has run out by `now`.
pub fn mcp_lists_past_ttl(
    cached: &McpCachedServerCatalog,
    kinds: &[McpListKind],
    now: f64,
) -> bool {
    kinds.iter().any(|kind| {
        let Some(hints) = cached
            .list_cache_hints
            .as_ref()
            .and_then(|hints| hints.get(kind.as_str()))
        else {
            return false;
        };
        hints
            .ttl_ms
            .is_some_and(|ttl_ms| ttl_ms > 0.0 && now >= hints.received_at + ttl_ms)
    })
}

/// A finite, positive `ttlMs`: zero (or a malformed value) sets no expiry.
fn normalize_ttl_ms(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|ttl_ms| ttl_ms.is_finite() && *ttl_ms > 0.0)
}

/// Folds each list's pages into its cache hints: a fresh collection starts empty, so an absent hint means the
/// list carried none. Interior mutability lets the paginator's page closure record without borrowing it
/// exclusively.
#[derive(Debug, Default)]
pub struct McpListCacheHintsRecorder {
    hints: Mutex<McpListHintsByKind>,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl Default for McpListCacheHintsRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl McpListCacheHintsRecorder {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(now_ms))
    }

    /// A recorder that stamps pages from `now`: tests pin the instant every list arrives at.
    pub fn with_clock(now: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        Self {
            hints: Mutex::default(),
            now,
        }
    }

    /// Fold one page of `kind` into its hints.
    pub fn observe(&self, kind: McpListKind, page: &Value) {
        let ttl_ms = normalize_ttl_ms(page.get("ttlMs"));
        let cache_scope = page
            .get("cacheScope")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut hints = self
            .hints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = hints.get(kind.as_str()).cloned();
        let smallest_ttl_ms = match (
            ttl_ms,
            previous.as_ref().and_then(|previous| previous.ttl_ms),
        ) {
            (Some(ttl_ms), Some(previous)) => Some(ttl_ms.min(previous)),
            (ttl_ms, previous) => ttl_ms.or(previous),
        };
        let scope = cache_scope.or_else(|| {
            previous
                .as_ref()
                .and_then(|previous| previous.cache_scope.clone())
        });
        if smallest_ttl_ms.is_none() && scope.is_none() {
            return;
        }
        hints.insert(
            kind.as_str().into(),
            McpListCacheHints {
                received_at: (self.now)(),
                ttl_ms: smallest_ttl_ms,
                cache_scope: scope,
            },
        );
    }

    /// The recorded hints, or none when no list carried any.
    pub fn result(&self) -> Option<McpListHintsByKind> {
        let hints = self
            .hints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if hints.is_empty() {
            None
        } else {
            Some(hints.clone())
        }
    }
}

/// Read persisted hints back: an entry without a numeric `receivedAt` is dropped, and a zero `ttlMs` means no
/// expiry.
pub fn normalize_list_cache_hints(value: Option<&Value>) -> Option<McpListHintsByKind> {
    let value = value?.as_object()?;
    let mut hints = McpListHintsByKind::new();
    for kind in MCP_LIST_KINDS {
        let Some(entry) = value.get(kind.as_str()).and_then(Value::as_object) else {
            continue;
        };
        let Some(received_at) = entry.get("receivedAt").and_then(Value::as_f64) else {
            continue;
        };
        hints.insert(
            kind.as_str().into(),
            McpListCacheHints {
                received_at,
                ttl_ms: normalize_ttl_ms(entry.get("ttlMs")),
                cache_scope: entry
                    .get("cacheScope")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        );
    }
    if hints.is_empty() { None } else { Some(hints) }
}

/// Why a refresh is requested outside a server notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpListRefreshReason {
    Ttl,
}

/// What one connection serves and how a stale list refresh is requested (upstream `McpListRefreshSource`).
#[derive(Clone)]
pub struct McpListRefreshSource {
    /// The catalog the session currently serves for this connection.
    pub catalog: Arc<dyn Fn() -> Option<McpCachedServerCatalog> + Send + Sync>,
    /// Enter the list-changed refresh path; coalescing and the burst guard apply there.
    pub refresh: Arc<dyn Fn(McpListRefreshReason) + Send + Sync>,
}

/// A consumer read `kinds` of this connection's catalog: past its `ttlMs`, schedule one refresh. The read
/// itself is served from the current catalog and never waits (upstream `noteMcpListAccess`).
pub fn note_mcp_list_access(
    source: Option<&McpListRefreshSource>,
    kinds: &[McpListKind],
    now: f64,
) {
    let Some(source) = source else {
        return;
    };
    let Some(catalog) = (source.catalog)() else {
        return;
    };
    if mcp_lists_past_ttl(&catalog, kinds, now) {
        (source.refresh)(McpListRefreshReason::Ttl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog(hints: McpListHintsByKind) -> McpCachedServerCatalog {
        McpCachedServerCatalog {
            modern: true,
            config_hash: "h".into(),
            credential_identity: None,
            fetched_at: 0.0,
            tools: Vec::new(),
            resources: Vec::new(),
            resource_templates: Vec::new(),
            prompts: Vec::new(),
            instructions: None,
            list_cache_hints: Some(hints),
        }
    }

    #[test]
    fn a_zero_ttl_sets_no_expiry() {
        let recorder = McpListCacheHintsRecorder::new();
        recorder.observe(
            McpListKind::Tools,
            &json!({"ttlMs": 0, "cacheScope": "private"}),
        );
        let hints = recorder.result().expect("the scope is still recorded");
        assert_eq!(hints["tools"].ttl_ms, None);
        assert_eq!(hints["tools"].cache_scope.as_deref(), Some("private"));
        assert!(!mcp_lists_past_ttl(
            &catalog(hints),
            &[McpListKind::Tools],
            f64::MAX
        ));
    }

    #[test]
    fn the_smallest_positive_ttl_over_the_pages_wins() {
        // One instant for every page, like upstream's frozen `Date`.
        let recorder = McpListCacheHintsRecorder::with_clock(Arc::new(|| 1000.0));
        recorder.observe(McpListKind::Tools, &json!({"ttlMs": 500}));
        recorder.observe(McpListKind::Tools, &json!({"ttlMs": 200}));
        recorder.observe(McpListKind::Tools, &json!({"ttlMs": 900}));
        let hints = recorder.result().expect("hints");
        assert_eq!(hints["tools"].ttl_ms, Some(200.0));
        let cached = catalog(hints);
        let received_at = cached.list_cache_hints.as_ref().unwrap()["tools"].received_at;
        assert_eq!(received_at, 1000.0);
        assert!(!mcp_lists_past_ttl(
            &cached,
            &[McpListKind::Tools],
            received_at + 199.0
        ));
        assert!(mcp_lists_past_ttl(
            &cached,
            &[McpListKind::Tools],
            received_at + 201.0
        ));
        assert!(
            !mcp_lists_past_ttl(&cached, &[McpListKind::Prompts], f64::MAX),
            "an unlisted kind has no hint"
        );
    }

    #[test]
    fn a_persisted_zero_ttl_normalizes_away() {
        let hints = normalize_list_cache_hints(Some(&json!({
            "tools": {"receivedAt": 10, "ttlMs": 0},
            "prompts": {"receivedAt": 20, "ttlMs": 5, "cacheScope": "private"},
            "resources": {"ttlMs": 5},
        })))
        .expect("hints");
        assert_eq!(hints.len(), 2);
        assert_eq!(hints["tools"].ttl_ms, None);
        assert_eq!(hints["prompts"].ttl_ms, Some(5.0));
        assert_eq!(hints["prompts"].cache_scope.as_deref(), Some("private"));
        assert!(normalize_list_cache_hints(Some(&json!({}))).is_none());
    }

    #[test]
    fn an_access_past_the_ttl_requests_one_refresh() {
        let requested = Arc::new(Mutex::new(Vec::new()));
        let sink = requested.clone();
        let source = McpListRefreshSource {
            catalog: Arc::new(|| {
                Some(catalog(McpListHintsByKind::from([(
                    "tools".to_owned(),
                    McpListCacheHints {
                        received_at: 0.0,
                        ttl_ms: Some(10.0),
                        cache_scope: None,
                    },
                )])))
            }),
            refresh: Arc::new(move |reason| sink.lock().unwrap().push(reason)),
        };
        note_mcp_list_access(Some(&source), &[McpListKind::Tools], 5.0);
        assert!(requested.lock().unwrap().is_empty());
        note_mcp_list_access(Some(&source), &[McpListKind::Tools], 10.0);
        assert_eq!(*requested.lock().unwrap(), vec![McpListRefreshReason::Ttl]);
    }
}
