//! `manager/task-route.ts`: the route a started task child runs on (`omo#10378`).
//!
//! Shown when the task starts rather than only in its result: the provider, the model, the
//! reasoning effort, and the gateway (the host of the provider's endpoint) when the live registry
//! knows it.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state::ResolvedModelRecord;

/// The resolved route a started task child runs on (`TaskRoute`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRoute {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
}

/// The host a provider's model is served from, from the live registry; `None` when not known.
pub type ResolveRouteGateway = Arc<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;

pub fn task_route(
    resolved: Option<&ResolvedModelRecord>,
    resolve_gateway: Option<&ResolveRouteGateway>,
) -> Option<TaskRoute> {
    let resolved = resolved?;
    let effort = resolved
        .reasoning
        .clone()
        .or_else(|| resolved.reasoning_effort.clone())
        .or_else(|| resolved.variant.clone());
    let gateway = resolve_gateway.and_then(|lookup| lookup(&resolved.provider, &resolved.model_id));
    Some(TaskRoute {
        provider: resolved.provider.clone(),
        model: resolved.model_id.clone(),
        effort,
        gateway,
    })
}

/// The endpoint host of a registry model (its `baseUrl` / `base_url`), for [`ResolveRouteGateway`].
pub fn endpoint_host(model: &Value) -> Option<String> {
    let object = model.as_object()?;
    let base_url = object
        .get("baseUrl")
        .or_else(|| object.get("base_url"))
        .and_then(Value::as_str)?;
    parse_url_host(base_url)
}

fn parse_url_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let mut scheme_chars = scheme.chars();
    let first = scheme_chars.next()?;
    if !first.is_ascii_alphabetic()
        || !scheme_chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return None;
    }
    let scheme_lower = scheme.to_ascii_lowercase();
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let hostport = authority
        .rsplit_once('@')
        .map_or(authority, |(_, after)| after);
    if hostport.is_empty()
        || hostport
            .chars()
            .any(|ch| ch.is_ascii_whitespace() || ch.is_ascii_control())
    {
        return None;
    }
    let (host, port) = if hostport.starts_with('[') {
        let close = hostport.find(']')?;
        let ipv6 = &hostport[..=close];
        if ipv6.len() <= 2 {
            return None;
        }
        let remainder = &hostport[close + 1..];
        let port = if remainder.is_empty() {
            None
        } else if let Some(port_str) = remainder.strip_prefix(':') {
            if port_str.is_empty() {
                None
            } else {
                Some(port_str.parse::<u16>().ok()?)
            }
        } else {
            return None;
        };
        (ipv6.to_ascii_lowercase(), port)
    } else {
        let (host, port) = match hostport.rsplit_once(':') {
            Some((host, port_str)) if !host.contains(':') => {
                let port = if port_str.is_empty() {
                    None
                } else {
                    Some(port_str.parse::<u16>().ok()?)
                };
                (host, port)
            }
            Some(_) => return None,
            None => (hostport, None),
        };
        if host.is_empty()
            || host.chars().any(|ch| {
                matches!(
                    ch,
                    '/' | '?' | '#' | '@' | '\\' | '<' | '>' | '"' | '`' | '{' | '}'
                )
            })
        {
            return None;
        }
        (host.to_ascii_lowercase(), port)
    };
    let is_default_port = matches!(
        (scheme_lower.as_str(), port),
        ("http" | "ws", Some(80)) | ("https" | "wss", Some(443))
    );
    match port {
        Some(port) if !is_default_port => Some(format!("{host}:{port}")),
        _ => Some(host),
    }
}

#[cfg(test)]
#[path = "task_route_tests.rs"]
mod tests;
