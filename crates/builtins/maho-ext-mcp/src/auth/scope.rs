//! Port of senpi `packages/coding-agent/src/core/extensions/builtin/mcp/auth/scope.ts` (senpi#7855, audit
//! D-09/D-10).

use serde_json::Value;

/// The inputs one authorization request may draw its `scope` from.
#[derive(Debug, Clone, Default)]
pub struct AuthorizationScopeInput<'a> {
    /// Scopes a step-up challenge granted or demanded: the union joins the configured scopes.
    pub step_up_scope: Option<&'a [String]>,
    /// The `scope` a protected-resource challenge named.
    pub challenge_scope: Option<&'a str>,
    /// The `oauth.scopes` an operator configured.
    pub configured_scopes: Option<&'a [String]>,
    /// `scopes_supported` of the protected resource metadata.
    pub scopes_supported: Option<&'a [String]>,
    /// `scopes_supported` of the authorization server metadata.
    pub authorization_server_scopes: Option<Vec<String>>,
    /// The client declares the `refresh_token` grant (every interactive sign-in does).
    pub refresh_token_grant: bool,
}

/// Space-separated union of scope strings, first occurrence first; `None` when empty (senpi `scopeUnion`).
pub fn scope_union(scopes: &[Option<Vec<String>>]) -> Option<String> {
    let mut seen: Vec<&str> = Vec::new();
    for scope in scopes.iter().flatten() {
        for entry in scope {
            for part in entry.split_whitespace() {
                if !part.is_empty() && !seen.contains(&part) {
                    seen.push(part);
                }
            }
        }
    }
    (!seen.is_empty()).then(|| seen.join(" "))
}

fn split_scopes(scope: Option<&str>) -> Option<Vec<String>> {
    scope.map(|scope| vec![scope.to_owned()])
}

/// senpi `selectAuthorizationScope`: the `scope` parameter one authorization request sends, following the MCP
/// authorization spec (Resource Parameter, Scope Selection, Step-Up Authorization). `None` sends no `scope`.
pub fn select_authorization_scope(input: &AuthorizationScopeInput<'_>) -> Option<String> {
    with_offline_access(requested_scope(input), input)
}

fn requested_scope(input: &AuthorizationScopeInput<'_>) -> Option<String> {
    let step_up = input.step_up_scope.filter(|scope| !scope.is_empty());
    let configured = input.configured_scopes.map(<[String]>::to_vec);
    if let Some(step_up) = step_up {
        return scope_union(&[
            Some(step_up.to_vec()),
            input
                .challenge_scope
                .and_then(|scope| split_scopes(Some(scope))),
            configured,
        ]);
    }
    // An explicit `oauth.scopes` is always requested and replaces the server's `scopes_supported` default.
    if let Some(challenge) = input.challenge_scope.filter(|scope| !scope.is_empty()) {
        return scope_union(&[split_scopes(Some(challenge)), configured]);
    }
    configured
        .or_else(|| input.scopes_supported.map(<[String]>::to_vec))
        .and_then(|scopes| scope_union(&[Some(scopes)]))
}

/// MCP spec 2026-07-28 Refresh Tokens (MAY): without `offline_access` OpenID Connect style servers issue no
/// refresh token. Only added to a scope that is being sent, and only when the authorization server lists it.
fn with_offline_access(
    scope: Option<String>,
    input: &AuthorizationScopeInput<'_>,
) -> Option<String> {
    let scope = scope?;
    if !input.refresh_token_grant {
        return Some(scope);
    }
    let offered = input
        .authorization_server_scopes
        .as_ref()
        .is_some_and(|scopes| scopes.iter().any(|scope| scope == "offline_access"));
    if !offered {
        return Some(scope);
    }
    scope_union(&[Some(vec![scope]), Some(vec!["offline_access".to_owned()])])
}

/// `scopes_supported` of a metadata document, when it lists any.
pub fn scopes_supported(metadata: &Value) -> Option<Vec<String>> {
    let scopes: Vec<String> = metadata
        .get("scopes_supported")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    (!scopes.is_empty()).then_some(scopes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes(list: &[&str]) -> Vec<String> {
        list.iter().map(|scope| (*scope).to_owned()).collect()
    }

    /// senpi test/mcp/auth-scope.test.ts table, one case per row.
    #[test]
    fn the_requested_scope_follows_the_spec_selection_rules() {
        // A step-up joins the granted, challenged and configured scopes.
        let step_up = scopes(&["s"]);
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                step_up_scope: Some(&step_up),
                challenge_scope: Some("c"),
                configured_scopes: Some(&scopes(&["b"])),
                ..Default::default()
            })
            .as_deref(),
            Some("s c b")
        );
        // A challenge scope alone is sent.
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                challenge_scope: Some("c"),
                scopes_supported: Some(&scopes(&["a"])),
                ..Default::default()
            })
            .as_deref(),
            Some("c")
        );
        // No step-up: `scopes_supported` is the default.
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                scopes_supported: Some(&scopes(&["a", "b"])),
                ..Default::default()
            })
            .as_deref(),
            Some("a b")
        );
        // Nothing to request sends no scope.
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput::default()),
            None
        );
        // An empty step-up is no step-up.
        let empty: Vec<String> = Vec::new();
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                step_up_scope: Some(&empty),
                scopes_supported: Some(&scopes(&["a"])),
                ..Default::default()
            })
            .as_deref(),
            Some("a")
        );
    }

    /// senpi D-09: an explicit `oauth.scopes` replaces `scopes_supported` and joins a challenge scope.
    #[test]
    fn configured_scopes_replace_the_server_default_and_join_a_challenge() {
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                configured_scopes: Some(&scopes(&["b"])),
                scopes_supported: Some(&scopes(&["a"])),
                ..Default::default()
            })
            .as_deref(),
            Some("b")
        );
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                challenge_scope: Some("c"),
                configured_scopes: Some(&scopes(&["b"])),
                scopes_supported: Some(&scopes(&["a"])),
                ..Default::default()
            })
            .as_deref(),
            Some("c b")
        );
    }

    /// senpi D-10: `offline_access` is appended only when the authorization server offers it, only to a scope
    /// that is already being sent, and only when the client asks for the `refresh_token` grant.
    #[test]
    fn offline_access_needs_the_server_offer_the_grant_and_a_scope_to_join() {
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                scopes_supported: Some(&scopes(&["mcp"])),
                authorization_server_scopes: Some(scopes(&["openid", "offline_access"])),
                refresh_token_grant: true,
                ..Default::default()
            })
            .as_deref(),
            Some("mcp offline_access")
        );
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                scopes_supported: Some(&scopes(&["mcp"])),
                authorization_server_scopes: Some(scopes(&["mcp"])),
                refresh_token_grant: true,
                ..Default::default()
            })
            .as_deref(),
            Some("mcp")
        );
        // Never the only scope sent.
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                authorization_server_scopes: Some(scopes(&["offline_access"])),
                refresh_token_grant: true,
                ..Default::default()
            }),
            None
        );
        // The grant is required.
        assert_eq!(
            select_authorization_scope(&AuthorizationScopeInput {
                scopes_supported: Some(&scopes(&["mcp"])),
                authorization_server_scopes: Some(scopes(&["offline_access"])),
                ..Default::default()
            })
            .as_deref(),
            Some("mcp")
        );
    }

    #[test]
    fn a_metadata_document_lists_its_supported_scopes() {
        assert_eq!(
            scopes_supported(
                &serde_json::json!({"scopes_supported": ["openid", "offline_access"]})
            ),
            Some(scopes(&["openid", "offline_access"]))
        );
        assert_eq!(scopes_supported(&serde_json::json!({})), None);
        assert_eq!(
            scopes_supported(&serde_json::json!({"scopes_supported": []})),
            None
        );
    }
}
