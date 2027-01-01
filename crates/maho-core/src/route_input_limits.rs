//! Port of senpi packages/coding-agent/src/core/route-input-limits.ts.
//!
//! Input limits that routes stated when they refused a request: a router in front of a model may
//! take less than the model does (senpi#10143). The limit becomes the model's window, so the
//! footer, the compaction threshold and the size checks before a switch or a fallback all read
//! the same number.

use maho_ai::types::Model;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// How long a learned limit holds. A route can be raised, and only a request above the old limit shows it.
pub const ROUTE_INPUT_LIMIT_TTL_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RouteInputLimit {
    limit: u64,
    learned_at_ms: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// `JSON.stringify([provider, baseUrl, id])`: the route a limit belongs to.
fn route_of(model: &Model) -> String {
    Value::Array(vec![
        Value::String(model.provider.clone()),
        Value::String(model.base_url.clone()),
        Value::String(model.id.clone()),
    ])
    .to_string()
}

/// The stored limits merged over `current`, the newer entry winning per route.
fn read_limits(
    path: Option<&Path>,
    current: &BTreeMap<String, RouteInputLimit>,
) -> BTreeMap<String, RouteInputLimit> {
    let mut limits = current.clone();
    let Some(path) = path else {
        return limits;
    };
    // No file yet, or a damaged one: the route states its limit again.
    let Ok(text) = std::fs::read_to_string(path) else {
        return limits;
    };
    let Ok(Value::Object(stored)) = serde_json::from_str::<Value>(&text) else {
        return limits;
    };
    for (route, entry) in stored {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let limit = entry
            .get("limit")
            .and_then(Value::as_u64)
            .filter(|limit| *limit > 0);
        let learned_at_ms = entry.get("learnedAt").and_then(Value::as_f64);
        let (Some(limit), Some(learned_at_ms)) = (limit, learned_at_ms) else {
            continue;
        };
        let learned_at_ms = learned_at_ms as i64;
        if limits.get(&route).map_or(0, |entry| entry.learned_at_ms) < learned_at_ms {
            limits.insert(
                route,
                RouteInputLimit {
                    limit,
                    learned_at_ms,
                },
            );
        }
    }
    limits
}

#[derive(Default)]
struct Inner {
    limits: Option<BTreeMap<String, RouteInputLimit>>,
    /// The window each lowered route had, for when its limit lapses.
    configured: BTreeMap<String, u64>,
}

pub struct RouteInputLimits {
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
}

impl RouteInputLimits {
    /// Without a `path` the limits last as long as this process.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            inner: Mutex::new(Inner::default()),
        }
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Remembers `limit` for the route of `model` when it is below the window in use. Returns whether it was.
    pub fn learn(&self, model: &mut Model, limit: u64) -> bool {
        self.learn_at(model, limit, now_ms())
    }

    fn learn_at(&self, model: &mut Model, limit: u64, now: i64) -> bool {
        if limit >= model.context_window {
            return false;
        }
        let mut inner = self.inner();
        // Another process may have learned a limit since this one read the file.
        let current = inner.limits.take().unwrap_or_default();
        let mut limits = read_limits(self.path.as_deref(), &current);
        limits.insert(
            route_of(model),
            RouteInputLimit {
                limit,
                learned_at_ms: now,
            },
        );
        self.save(&limits, now);
        inner.limits = Some(limits);
        drop(inner);
        self.apply_at(model, now);
        true
    }

    /// Gives `model` the window its route takes, or its own again once the limit has lapsed.
    pub fn apply(&self, model: &mut Model) {
        self.apply_at(model, now_ms());
    }

    fn apply_at(&self, model: &mut Model, now: i64) {
        let key = route_of(model);
        let mut inner = self.inner();
        if inner.limits.is_none() {
            let loaded = read_limits(self.path.as_deref(), &BTreeMap::new());
            inner.limits = Some(loaded);
        }
        if inner.limits.as_ref().is_none_or(|limits| limits.is_empty()) {
            return;
        }
        let learned = inner
            .limits
            .as_ref()
            .and_then(|limits| limits.get(&key).copied());
        let configured = inner
            .configured
            .get(&key)
            .copied()
            .unwrap_or(model.context_window);
        if let Some(learned) = learned.filter(|learned| {
            learned.limit < configured && now - learned.learned_at_ms < ROUTE_INPUT_LIMIT_TTL_MS
        }) {
            inner.configured.insert(key, configured);
            model.context_window = learned.limit;
        } else if let Some(configured) = inner.configured.remove(&key) {
            model.context_window = configured;
        }
    }

    fn save(&self, limits: &BTreeMap<String, RouteInputLimit>, now: i64) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let kept: Map<String, Value> = limits
            .iter()
            .filter(|(_, entry)| now - entry.learned_at_ms < ROUTE_INPUT_LIMIT_TTL_MS)
            .map(|(route, entry)| {
                (
                    route.clone(),
                    serde_json::json!({"limit": entry.limit, "learnedAt": entry.learned_at_ms}),
                )
            })
            .collect();
        // The file only spares the next process one refusal; a read-only agent directory must not fail the turn.
        let Some(parent) = path.parent() else {
            return;
        };
        let _ = std::fs::create_dir_all(parent);
        let temporary = PathBuf::from(format!(
            "{}.{}.tmp",
            path.to_string_lossy(),
            std::process::id()
        ));
        let Ok(text) = serde_json::to_string_pretty(&Value::Object(kept)) else {
            return;
        };
        if std::fs::write(&temporary, format!("{text}\n")).is_err() {
            return;
        }
        let _ = std::fs::rename(&temporary, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(over: &[(&str, Value)]) -> Model {
        let mut model: Model = serde_json::from_value(serde_json::json!({
            "id": "gpt-6.3-astra", "name": "gpt-6.3-astra", "api": "openai-completions",
            "provider": "router", "baseUrl": "http://router.test/v1", "reasoning": false,
            "input": [], "contextWindow": 600_000, "maxTokens": 128_000,
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
        }))
        .expect("model");
        for (key, value) in over {
            match *key {
                "provider" => model.provider = value.as_str().unwrap_or_default().to_owned(),
                "baseUrl" => model.base_url = value.as_str().unwrap_or_default().to_owned(),
                "id" => model.id = value.as_str().unwrap_or_default().to_owned(),
                "contextWindow" => model.context_window = value.as_u64().unwrap_or_default(),
                _ => {}
            }
        }
        model
    }

    #[test]
    fn lowers_the_window_of_the_route_that_refused_and_of_no_other() {
        let limits = RouteInputLimits::new(None);
        let mut refused = route(&[]);
        assert!(limits.learn(&mut refused, 272_000));
        assert_eq!(refused.context_window, 272_000);

        let mut same = route(&[]);
        let mut others = [
            route(&[("provider", serde_json::json!("openai"))]),
            route(&[("baseUrl", serde_json::json!("http://other.test/v1"))]),
            route(&[("id", serde_json::json!("gpt-6-sol"))]),
        ];
        limits.apply(&mut same);
        for model in &mut others {
            limits.apply(model);
        }
        assert_eq!(same.context_window, 272_000);
        assert_eq!(
            others.map(|model| model.context_window),
            [600_000, 600_000, 600_000]
        );
    }

    #[test]
    fn never_raises_a_window() {
        let limits = RouteInputLimits::new(None);
        let mut model = route(&[("contextWindow", serde_json::json!(256_000))]);
        assert!(!limits.learn(&mut model, 272_000));
        assert_eq!(model.context_window, 256_000);
    }

    #[test]
    fn outlasts_a_restart_and_lapses_after_a_day_in_a_running_process_too() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("route-input-limits.json");
        let started = 1_000_000;
        let mut first = route(&[]);
        let limits = RouteInputLimits::new(Some(path.clone()));
        limits.learn_at(&mut first, 272_000, started);

        let mut restarted = route(&[]);
        RouteInputLimits::new(Some(path.clone())).apply_at(&mut restarted, started);
        assert_eq!(restarted.context_window, 272_000);

        let later = started + ROUTE_INPUT_LIMIT_TTL_MS;
        limits.apply_at(&mut first, later);
        assert_eq!(first.context_window, 600_000);
        let mut next = route(&[]);
        RouteInputLimits::new(Some(path)).apply_at(&mut next, later);
        assert_eq!(next.context_window, 600_000);
    }

    #[test]
    fn keeps_what_another_process_learned_and_survives_a_damaged_file() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("route-input-limits.json");
        let one = RouteInputLimits::new(Some(path.clone()));
        let two = RouteInputLimits::new(Some(path.clone()));
        let mut untouched = route(&[]);
        two.apply_at(&mut untouched, 1_000);
        let mut first = route(&[]);
        one.learn_at(&mut first, 272_000, 1_000);
        let mut second = route(&[("provider", serde_json::json!("second"))]);
        two.learn_at(&mut second, 100_000, 1_000);
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("file")).expect("json");
        assert_eq!(stored.as_object().map(|stored| stored.len()), Some(2));

        std::fs::write(&path, "{ not json").expect("write");
        let mut model = route(&[]);
        RouteInputLimits::new(Some(path)).apply_at(&mut model, 1_000);
        assert_eq!(model.context_window, 600_000);
    }
}
