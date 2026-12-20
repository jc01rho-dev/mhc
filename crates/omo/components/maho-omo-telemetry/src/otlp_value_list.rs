//! Port of `packages/omo-senpi/src/components/telemetry/otlp-value-list.ts`.
//!
//! The collector's value-list shape, applied before anything leaves the machine: only shipped provider
//! kinds (and well-formed counts) are kept, each kind once; nothing known leaves the attribute out.

use crate::model_vocabulary::KNOWN_PROVIDERS;

const MAX_ITEMS: usize = 64;

/// Wire keys that carry a comma list of provider kinds; `true` when each item is `kind:count`.
fn list_counted(wire: &str) -> Option<bool> {
    match wire {
        "omo.providers" => Some(false),
        "omo.connected_account_count" => Some(true),
        _ => None,
    }
}

pub fn is_value_list_wire_key(wire: &str) -> bool {
    list_counted(wire).is_some()
}

fn is_provider_kind(name: &str) -> bool {
    name == "custom" || KNOWN_PROVIDERS.contains(&name)
}

/// An exact count `0` through `9_999_999`, or the same digits with the capped `_plus` suffix.
fn is_valid_count(count: &str) -> bool {
    let digits = count.strip_suffix("_plus").unwrap_or(count);
    if digits.is_empty() || digits.len() > 7 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    digits == "0" || !digits.starts_with('0')
}

/// The collector's value-list shape, applied before anything leaves the machine: only shipped provider
/// kinds (and well-formed counts) are kept, each kind once; `None` when nothing known is left, so the
/// attribute is left out.
pub fn known_value_list(wire: &str, raw: &str) -> Option<String> {
    let counted = list_counted(wire)?;
    let mut seen: Vec<&str> = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    for item in raw.split(',') {
        let mut parts = item.trim().split(':');
        let name = parts.next().unwrap_or_default();
        let count = parts.next();
        let extra = parts.next();
        if extra.is_some() || seen.contains(&name) || !is_provider_kind(name) {
            continue;
        }
        let entry = match count {
            Some(count) if counted && is_valid_count(count) => format!("{name}:{count}"),
            None if !counted => name.to_string(),
            _ => continue,
        };
        seen.push(name);
        kept.push(entry);
        if kept.len() == MAX_ITEMS {
            break;
        }
    }
    if kept.is_empty() {
        None
    } else {
        Some(kept.join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otlp_projection::project_otlp_event;
    use serde_json::{Map, Value, json};

    fn props(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn a_provider_list_keeps_only_shipped_kinds_once_each() {
        assert_eq!(
            known_value_list("omo.providers", "openai,anthropic,openai").as_deref(),
            Some("openai,anthropic")
        );
        assert_eq!(
            known_value_list("omo.providers", "openai,my-private-gateway").as_deref(),
            Some("openai")
        );
        assert_eq!(
            known_value_list("omo.providers", "my-private-gateway"),
            None
        );
        assert_eq!(known_value_list("omo.providers", ""), None);
    }

    #[test]
    fn account_counts_keep_only_well_formed_pairs() {
        assert_eq!(
            known_value_list("omo.connected_account_count", "openai:2,custom:10_plus").as_deref(),
            Some("openai:2,custom:10_plus")
        );
        for raw in [
            "openai",
            "openai:-1",
            "openai:2:3",
            "openai:1e9",
            "openai'; DROP TABLE x;--:1",
            "/home/u/.config:1",
        ] {
            assert_eq!(
                known_value_list("omo.connected_account_count", raw),
                None,
                "{raw}"
            );
        }
    }

    #[test]
    fn session_started_drops_unknown_provider_kinds_from_the_wire_list() {
        let out = project_otlp_event(
            "session_started",
            &props(json!({
                "providers": "openai,zz-unknown",
                "connected_account_count": "zz-unknown:3"
            })),
        );
        assert_eq!(out["omo.providers"], "openai");
        assert!(!out.contains_key("omo.connected_account_count"));
    }
}
