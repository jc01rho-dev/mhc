use std::collections::BTreeMap;

fn is_claude_oauth_token_name(name: &str) -> bool {
    // Windows environment names are case-insensitive, so every named comparison below folds ASCII case.
    name.eq_ignore_ascii_case("CLAUDE_CODE_OAUTH_TOKEN")
        || name
            .get(.."CLAUDE_CODE_OAUTH_TOKEN_".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("CLAUDE_CODE_OAUTH_TOKEN_"))
            && name["CLAUDE_CODE_OAUTH_TOKEN_".len()..]
                .bytes()
                .all(|byte| byte.is_ascii_digit())
            && name.len() > "CLAUDE_CODE_OAUTH_TOKEN_".len()
}

pub fn has_request_oauth_token(request: Option<&BTreeMap<String, String>>) -> bool {
    request.is_some_and(|request| {
        request
            .iter()
            .any(|(name, value)| is_claude_oauth_token_name(name) && !value.is_empty())
    })
}

pub fn merge_request_auth_environment(
    host: &BTreeMap<String, String>,
    request: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let mut environment = host.clone();
    if let Some(request) = request
        && request.keys().any(|name| is_claude_oauth_token_name(name))
    {
        environment.retain(|name, _| !is_claude_oauth_token_name(name));
        for (name, value) in request
            .iter()
            .filter(|(name, _)| is_claude_oauth_token_name(name))
        {
            environment.insert(name.clone(), value.clone());
        }
    }
    environment
}

/// Claude Code's bare mode (`claude --bare` sets it): Claude Code then authenticates only with `ANTHROPIC_API_KEY` or an
/// `apiKeyHelper` and never reads the OAuth login, so an inherited value silently takes the subscription away from
/// every lane (senpi#5132). Matched case-insensitively because Windows environment names are.
pub fn without_bare_mode(parent: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    parent
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("CLAUDE_CODE_SIMPLE"))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// The ambient lane's child environment: the host's own Claude Code setup (its login, `CLAUDE_CODE_OAUTH_TOKEN`, the
/// Bedrock/Vertex/Foundry switches) minus the SENPI_* namespace and the host's API and gateway auth (an API-key
/// descriptor and the gateway switch included). Claude Code prefers an `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`
/// over the claude.ai login, so a stale host key billed the key on every subscription turn (senpi#1195). A host
/// gateway URL and its headers go with them: kept without their credential, the gateway would receive the claude.ai
/// bearer, and a gateway switch kept without its URL and token would route the turn nowhere (senpi#8135).
pub fn strip_ambient_auth_environment(
    parent: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    parent
        .iter()
        .filter(|(name, _)| {
            !name
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("SENPI_"))
                && ![
                    "ANTHROPIC_API_KEY",
                    "ANTHROPIC_AUTH_TOKEN",
                    "ANTHROPIC_BASE_URL",
                    "ANTHROPIC_CUSTOM_HEADERS",
                    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
                    "CLAUDE_CODE_USE_GATEWAY",
                ]
                .iter()
                .any(|stripped| name.eq_ignore_ascii_case(stripped))
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// The names the managed lanes strip from the host: every host login, API key, gateway and cloud switch,
/// bare mode and the `SENPI_*` namespace. Matched case-insensitively because Windows environment names are.
pub(crate) fn is_managed_auth_name(name: &str) -> bool {
    is_claude_oauth_token_name(name)
        || name
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("SENPI_"))
        || [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_FOUNDRY",
            "CLAUDE_CODE_USE_GATEWAY",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_SIMPLE",
        ]
        .iter()
        .any(|stripped| name.eq_ignore_ascii_case(stripped))
}

/// The managed lanes' child environment: the ambient strip, minus every host login and cloud switch as well.
pub fn strip_managed_auth_environment(
    parent: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    parent
        .iter()
        .filter(|(name, _)| !is_managed_auth_name(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn environment(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(name, value)| (String::from(*name), String::from(*value)))
            .collect()
    }
    #[test]
    fn only_exact_token_namespace_counts() {
        for name in [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_0",
            "CLAUDE_CODE_OAUTH_TOKEN_02",
        ] {
            assert!(has_request_oauth_token(Some(&environment(&[(
                name,
                "synthetic"
            )]))));
            assert!(!has_request_oauth_token(Some(&environment(&[(name, "")]))));
        }
        for name in [
            "CLAUDE_CODE_OAUTH_TOKEN_",
            "CLAUDE_CODE_OAUTH_TOKEN_2x",
            "CLAUDE_CODE_OAUTH_TOKEN_٢",
            "PATH",
        ] {
            assert!(!has_request_oauth_token(Some(&environment(&[(
                name,
                "synthetic"
            )]))));
        }
        assert!(!has_request_oauth_token(None));
    }
    #[test]
    fn request_cannot_inject_process_controls() {
        let host = environment(&[("PATH", "/usr/bin")]);
        let request = environment(&[
            ("CLAUDE_CODE_OAUTH_TOKEN", "synthetic"),
            ("PATH", "/request"),
            ("NODE_OPTIONS", "--require=hook"),
            ("CLAUDE_CONFIG_DIR", "/request"),
        ]);
        assert_eq!(
            merge_request_auth_environment(&host, Some(&request)),
            environment(&[
                ("PATH", "/usr/bin"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "synthetic")
            ])
        );
    }
    #[test]
    fn request_replaces_entire_host_token_namespace() {
        let host = environment(&[
            ("PATH", "/usr/bin"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "host"),
            ("CLAUDE_CODE_OAUTH_TOKEN_2", "host-two"),
        ]);
        assert_eq!(
            merge_request_auth_environment(
                &host,
                Some(&environment(&[("CLAUDE_CODE_OAUTH_TOKEN_1", "request")]))
            ),
            environment(&[
                ("PATH", "/usr/bin"),
                ("CLAUDE_CODE_OAUTH_TOKEN_1", "request")
            ])
        );
    }
    #[test]
    fn empty_request_token_still_replaces_host_tokens() {
        let host = environment(&[("CLAUDE_CODE_OAUTH_TOKEN_2", "host")]);
        assert_eq!(
            merge_request_auth_environment(
                &host,
                Some(&environment(&[("CLAUDE_CODE_OAUTH_TOKEN", "")]))
            ),
            environment(&[("CLAUDE_CODE_OAUTH_TOKEN", "")])
        );
    }
    #[test]
    fn absent_request_tokens_preserve_host_without_mutation() {
        let host = environment(&[("CLAUDE_CODE_OAUTH_TOKEN", "host")]);
        assert_eq!(merge_request_auth_environment(&host, None), host);
        assert_eq!(
            merge_request_auth_environment(&host, Some(&environment(&[("PATH", "/request")]))),
            host
        );
    }
    /// senpi#1195, senpi#5132: the ambient lane never hands Claude Code the host's API or gateway auth, and no lane
    /// keeps bare mode, which would drop the OAuth login.
    #[test]
    fn ambient_lane_strips_host_api_auth_and_every_lane_clears_bare_mode() {
        let parent = environment(&[
            ("PATH", "/usr/bin"),
            ("ANTHROPIC_API_KEY", "host"),
            ("ANTHROPIC_AUTH_TOKEN", "host"),
            ("ANTHROPIC_BASE_URL", "https://gateway"),
            ("ANTHROPIC_CUSTOM_HEADERS", "x: y"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "host-login"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("CLAUDE_CODE_Simple", "1"),
            ("SENPI_PRIVATE", "marker"),
        ]);
        assert_eq!(
            strip_ambient_auth_environment(&parent),
            environment(&[
                ("PATH", "/usr/bin"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "host-login"),
                ("CLAUDE_CODE_USE_BEDROCK", "1"),
                ("CLAUDE_CODE_Simple", "1"),
            ])
        );
        assert_eq!(
            without_bare_mode(&parent)
                .keys()
                .filter(|name| name.to_uppercase() == "CLAUDE_CODE_SIMPLE")
                .count(),
            0
        );
        assert!(!strip_managed_auth_environment(&parent).contains_key("CLAUDE_CODE_Simple"));
    }
    /// Windows environment names are case-insensitive: lowercase spellings of the host key and gateway
    /// auth must not survive into the ambient child environment.
    #[test]
    fn ambient_strip_catches_lowercase_spellings_of_host_auth() {
        let parent = environment(&[
            ("anthropic_api_key", "host"),
            ("Anthropic_Base_Url", "https://gateway"),
            ("senpi_token", "marker"),
            ("claude_code_oauth_token", "login"),
            ("PATH", "/usr/bin"),
        ]);
        assert_eq!(
            strip_ambient_auth_environment(&parent),
            environment(&[("claude_code_oauth_token", "login"), ("PATH", "/usr/bin")])
        );
        assert_eq!(
            strip_managed_auth_environment(&parent),
            environment(&[("PATH", "/usr/bin")])
        );
    }
    /// Host API and gateway auth the ambient lane never hands Claude Code; the inherited API-key descriptor and the
    /// gateway switch belong to it (senpi#8135 review).
    fn ambient_host_auth() -> Vec<(&'static str, &'static str)> {
        vec![
            ("ANTHROPIC_API_KEY", "dummy-api-key"),
            ("ANTHROPIC_AUTH_TOKEN", "dummy-auth-token"),
            ("ANTHROPIC_BASE_URL", "https://gateway.invalid"),
            ("ANTHROPIC_CUSTOM_HEADERS", "x-gateway-key: dummy-header"),
            ("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR", "3"),
            ("CLAUDE_CODE_USE_GATEWAY", "1"),
            ("SENPI_SEED", "dummy-seed"),
        ]
    }
    const AMBIENT_KEPT: [(&str, &str); 6] = [
        ("PATH", "/usr/bin"),
        ("CLAUDE_CODE_OAUTH_TOKEN", "dummy-oauth"),
        ("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "4"),
        ("CLAUDE_CODE_USE_BEDROCK", "1"),
        ("CLAUDE_CODE_USE_VERTEX", "1"),
        ("CLAUDE_CODE_USE_FOUNDRY", "1"),
    ];
    #[test]
    fn ambient_strip_drops_the_api_key_descriptor_and_the_gateway_switch() {
        let mut parent = environment(&AMBIENT_KEPT);
        parent.extend(environment(&ambient_host_auth()));
        assert_eq!(
            strip_ambient_auth_environment(&parent),
            environment(&AMBIENT_KEPT)
        );
    }
    /// Windows environment names are case-insensitive: Claude Code reads `anthropic_api_key` as `ANTHROPIC_API_KEY`
    /// there, so every differently cased host auth name and `SENPI_*` name is dropped too (senpi#8135).
    #[test]
    fn ambient_strip_drops_differently_cased_host_auth_and_senpi_names() {
        let mut parent = environment(&AMBIENT_KEPT);
        for (index, (name, value)) in ambient_host_auth().into_iter().enumerate() {
            let cased = if index % 2 == 0 {
                name.to_lowercase()
            } else {
                format!("{}{}", &name[..1], name[1..].to_lowercase())
            };
            parent.insert(cased, value.to_owned());
        }
        assert_eq!(
            strip_ambient_auth_environment(&parent),
            environment(&AMBIENT_KEPT)
        );
    }
    #[test]
    fn managed_strip_drops_differently_cased_logins_and_cloud_switches() {
        let parent = environment(&[
            ("PATH", "/usr/bin"),
            ("claude_code_oauth_token", "dummy-oauth"),
            ("Claude_Code_OAuth_Token_2", "dummy-oauth-2"),
            ("claude_code_use_bedrock", "1"),
            ("Anthropic_Api_Key", "dummy-api-key"),
        ]);
        assert_eq!(
            strip_managed_auth_environment(&parent),
            environment(&[("PATH", "/usr/bin")])
        );
    }
    #[test]
    fn request_token_replaces_differently_cased_host_tokens() {
        let host = environment(&[
            ("PATH", "/usr/bin"),
            ("claude_code_oauth_token", "host-oauth"),
        ]);
        assert_eq!(
            merge_request_auth_environment(
                &host,
                Some(&environment(&[(
                    "CLAUDE_CODE_OAUTH_TOKEN",
                    "request-oauth"
                )]))
            ),
            environment(&[
                ("PATH", "/usr/bin"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "request-oauth")
            ])
        );
    }
    #[test]
    fn managed_lane_strips_all_auth_and_senpi_markers() {
        let mut parent = environment(&[
            ("PATH", "/usr/bin"),
            ("CLAUDE_CODE_OAUTH_TOKEN_suffix", "keep"),
            ("OMO_MARKER", "keep"),
        ]);
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_12",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_FOUNDRY",
            "CLAUDE_CODE_USE_GATEWAY",
            "CLAUDE_CODE_USE_VERTEX",
            "SENPI_PRIVATE",
        ] {
            parent.insert(name.into(), "synthetic".into());
        }
        assert_eq!(
            strip_managed_auth_environment(&parent),
            environment(&[
                ("PATH", "/usr/bin"),
                ("CLAUDE_CODE_OAUTH_TOKEN_suffix", "keep"),
                ("OMO_MARKER", "keep")
            ])
        );
    }
}
