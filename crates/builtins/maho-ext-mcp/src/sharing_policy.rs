use crate::config_schema::{McpServerConfig, McpSharingScope, Transport};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// sharing-policy.ts `mcpSharingScope`: the narrowest scope the declaration allows. A session input wins even
/// when another input names a common directory.
pub fn mcp_sharing_scope(config: &McpServerConfig, cwd: Option<&str>) -> McpSharingScope {
    if config.transport == Some(Transport::Http) {
        return McpSharingScope::Host;
    }
    let session_keys =
        regex::Regex::new(r"(?i)session").unwrap_or_else(|error| panic!("constant regex: {error}"));
    let session_template = regex::Regex::new(r"(?i)\$\{[^}]*session[^}]*\}")
        .unwrap_or_else(|error| panic!("constant regex: {error}"));
    let cwd_keys = regex::Regex::new(r"(?i)(?:cwd|^PWD$|^OLDPWD$)")
        .unwrap_or_else(|error| panic!("constant regex: {error}"));
    let cwd_template = regex::Regex::new(r"(?i)\$\{[^}]*(?:cwd|PWD)[^}]*\}")
        .unwrap_or_else(|error| panic!("constant regex: {error}"));
    // A reference slot holds no string to inspect (upstream: `typeof value === "string"`).
    let reference = |field: String| config.references.contains_key(&field);
    let args = config
        .args
        .iter()
        .flatten()
        .enumerate()
        .filter(|(index, _)| !reference(format!("args.{index}")))
        .map(|(_, value)| value.as_str());
    let env_values = config
        .env
        .iter()
        .flat_map(|env| env.iter())
        .filter(|(key, _)| !reference(format!("env.{key}")))
        .map(|(_, value)| value.as_str());
    let values = config
        .command
        .iter()
        .map(String::as_str)
        .chain(args)
        .chain(env_values)
        .collect::<Vec<_>>();
    let headers = config
        .headers
        .iter()
        .flat_map(|headers| headers.iter())
        .filter(|(key, _)| !reference(format!("headers.{key}")))
        .map(|(_, value)| value.as_str());
    let client_secret = config
        .oauth
        .as_ref()
        .and_then(|oauth| oauth.client_secret.as_deref())
        .filter(|_| !reference("oauth.clientSecret".into()));
    let inputs = values
        .iter()
        .copied()
        .chain(config.cwd.as_deref())
        .chain(headers)
        .chain(client_secret)
        .collect::<Vec<_>>();
    // Structured references lose their variable names when a connection generation resolves them.
    let reference_names = config
        .references
        .values()
        .flat_map(maho_core::resolve_config_value::get_config_value_env_var_names_of)
        .collect::<Vec<_>>();
    let env_keys = config
        .env
        .iter()
        .flat_map(|env| env.keys())
        .map(String::as_str)
        .collect::<Vec<_>>();
    if config.sharing_scope == McpSharingScope::Session
        || env_keys.iter().any(|key| session_keys.is_match(key))
        || reference_names.iter().any(|key| session_keys.is_match(key))
        || inputs.iter().any(|value| session_template.is_match(value))
    {
        return McpSharingScope::Session;
    }
    if config.sharing_scope == McpSharingScope::Directory
        || env_keys.iter().any(|key| cwd_keys.is_match(key))
        || reference_names.iter().any(|key| cwd_keys.is_match(key))
        || inputs.iter().any(|value| cwd_template.is_match(value))
        || cwd.is_some_and(|cwd| values.iter().any(|value| value.contains(cwd)))
    {
        return McpSharingScope::Directory;
    }
    McpSharingScope::Host
}
/// `Host < Directory < Session`: the narrower scope wins, so inheriting a provenance scope can only
/// narrow the target (senpi e1f59f0cd0 "preserve the narrowest sharing scope").
pub fn inherit_mcp_sharing_scope(source: &McpServerConfig, target: &mut McpServerConfig) {
    let scope = mcp_sharing_scope(source, None);
    target.sharing_scope = match (target.sharing_scope, scope) {
        (McpSharingScope::Session, _) | (_, McpSharingScope::Session) => McpSharingScope::Session,
        (McpSharingScope::Directory, _) | (_, McpSharingScope::Directory) => {
            McpSharingScope::Directory
        }
        (McpSharingScope::Host, McpSharingScope::Host) => McpSharingScope::Host,
    };
}
pub fn shareable(config: &McpServerConfig, cwd: Option<&str>) -> bool {
    mcp_sharing_scope(config, cwd) == McpSharingScope::Host
}
fn stable_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let collator = icu_collator::Collator::try_new(Default::default(), Default::default())
                .expect("compiled collation data is available");
            let mut keys = map.keys().collect::<Vec<_>>();
            keys.sort_by(|left, right| collator.compare(left, right));
            format!(
                "{{{}}}",
                keys.into_iter()
                    .map(|key| format!("{}:{}", json!(key), stable_json(&map[key])))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(stable_json).collect::<Vec<_>>().join(",")
        ),
        _ => value.to_string(),
    }
}
/// Transport identity excludes per-owner exposure and idle/keep-alive policy. `credential_identity` is the
/// connection's `mcpCredentialIdentity` (always keyed, `null` when unknown); a project skill server's authority
/// (read from `config.project_authority`, upstream `options.projectPolicy`) adds its declaration, policy and
/// skill-authority digests.
pub fn shared_mcp_key(
    name: &str,
    config: &McpServerConfig,
    env: Option<&BTreeMap<String, String>>,
    credential_identity: Option<&str>,
    agent_dir: &str,
    process_cwd: &str,
) -> String {
    shared_mcp_key_for_worker(
        name,
        config,
        env,
        credential_identity,
        agent_dir,
        process_cwd,
        None,
    )
}
/// [`shared_mcp_key`] for a worker session that pools a directory-bound server: `worker_cwd` keeps workers of
/// different directories apart (sharing-policy.ts `workerCwd`).
pub fn shared_mcp_key_for_worker(
    name: &str,
    config: &McpServerConfig,
    env: Option<&BTreeMap<String, String>>,
    credential_identity: Option<&str>,
    agent_dir: &str,
    process_cwd: &str,
    worker_cwd: Option<&str>,
) -> String {
    let stdio = config.transport == Some(Transport::Stdio);
    let mut merged = env.cloned().unwrap_or_default();
    merged.extend(config.env.clone().unwrap_or_default());
    let bearer = config.bearer_token_env.as_ref().and_then(|name| {
        env.and_then(|env| env.get(name))
            .cloned()
            .or_else(|| std::env::var(name).ok())
    });
    let identity = json!({"agentDir":agent_dir,"name":name,"type":config.transport,"url":if stdio {None}else{config.url.as_ref()},
        "command":if stdio {config.command.as_ref()}else{None},"args":if stdio {config.args.as_ref()}else{None},
        "cwd":if stdio {Some(config.cwd.as_deref().unwrap_or(process_cwd))}else{None},"env":if stdio {Some(merged)}else{None},
        "headers":config.headers,"auth":config.auth,"oauth":config.oauth,"bearer":bearer,"connectTimeoutMs":config.connect_timeout_ms,"logLevel":config.log_level,
        "protocol":config.protocol.unwrap_or_default(),"credentialIdentity":credential_identity,"workerCwd":worker_cwd});
    let mut identity = identity;
    if config.skill_sse {
        identity["type"] = "sse".into();
    }
    // The pooled catalog uses the creating owner's deadline, not the calling lease's.
    if config.skill_timeout_explicit {
        identity["skillRequestTimeoutMs"] = json!(config.request_timeout_ms);
    }
    if let (Some(authority), Some(identity)) = (
        crate::project_skill_policy::get_project_mcp_authority(config),
        identity.as_object_mut(),
    ) {
        identity.insert("declarationDigest".into(), json!(authority.identity));
        identity.insert("policyDigest".into(), json!(authority.policy_digest));
        identity.insert(
            "skillAuthorityDigest".into(),
            json!(authority.provenance_digest),
        );
    }
    format!("{:x}", Sha256::digest(stable_json(&identity)))
}
