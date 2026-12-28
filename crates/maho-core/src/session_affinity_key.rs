//! Port of senpi packages/coding-agent/src/core/session-affinity-key.ts.

use std::path::Path;

use maho_ai::types::{Model, StreamOptions};
use serde_json::Value;

use crate::credential_pool::state_store::hmac_sha256_hex;
use crate::install_salt::install_salt;

const SALT_FILE: &str = "session-affinity-salt";

fn session_affinity_key(session_id: &str, agent_dir: &Path) -> String {
    hmac_sha256_hex(
        &hex::encode(install_salt(agent_dir, SALT_FILE)),
        &format!("session-affinity\0{session_id}"),
    )
}

fn claude_code_user_id(key: &str) -> String {
    format!(
        "user_{key}_account__session_{}-{}-{}-{}-{}",
        &key[..8],
        &key[8..12],
        &key[12..16],
        &key[16..20],
        &key[20..32]
    )
}

/// senpi `sessionAffinityStreamOptions`, merged into `options` in place: pins an Anthropic Messages
/// session to one upstream account behind a multi-account gateway (senpi#2553) with
/// `metadata.user_id` in the shape Claude Code sends, and the session-affinity header where the
/// model's compat sends one. Both carry an HMAC of the session id under a per-install salt, so the
/// gateway sees a stable key per session and never the session id or any account or user identity.
/// Request metadata sits outside the prompt-cache key, so the cached prefix bytes are unchanged. A
/// caller-supplied `metadata.user_id` wins.
pub fn apply_session_affinity(
    model: &Model,
    options: &mut StreamOptions,
    enabled: bool,
    agent_dir: &Path,
) {
    if !enabled || model.api != "anthropic-messages" {
        return;
    }
    if model
        .compat
        .as_ref()
        .and_then(|compat| compat.0.get("sendSessionAffinityHeaders"))
        == Some(&Value::Bool(false))
    {
        return;
    }
    let Some(session_id) = options
        .request
        .affinity_session_id
        .as_deref()
        .or(options.session_id.as_deref())
        .filter(|session_id| !session_id.is_empty())
    else {
        return;
    };
    let key = session_affinity_key(session_id, agent_dir);
    let metadata = options.metadata.get_or_insert_with(Default::default);
    if !metadata.get("user_id").is_some_and(Value::is_string) {
        metadata.insert("user_id".into(), claude_code_user_id(&key).into());
    }
    options.session_affinity_key = Some(key);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn anthropic_model() -> Model {
        let mut model = maho_ai::models_generated::get_builtin_provider_models("anthropic")
            .expect("models")[0]
            .clone();
        model.api = "anthropic-messages".into();
        model.compat = None;
        model
    }

    fn options(session_id: &str) -> StreamOptions {
        StreamOptions {
            session_id: Some(session_id.to_owned()),
            ..Default::default()
        }
    }

    #[test]
    fn key_is_the_salted_hmac_of_the_session_id() {
        let dir = tempfile::tempdir().expect("agent dir");
        std::fs::write(dir.path().join(SALT_FILE), [0u8; 32]).expect("salt");
        let mut options = options("session-1");
        apply_session_affinity(&anthropic_model(), &mut options, true, dir.path());
        // HMAC-SHA256(key=32 zero bytes, message="session-affinity\0session-1").
        let key = "acf399f50115dd65cc11e5ff3d3684bc5b90c86e80f9458a001aa4606051f9e2";
        assert_eq!(options.session_affinity_key.as_deref(), Some(key));
        assert_eq!(
            options.metadata.expect("metadata")["user_id"],
            "user_acf399f50115dd65cc11e5ff3d3684bc5b90c86e80f9458a001aa4606051f9e2_account__session_acf399f5-0115-dd65-cc11-e5ff3d3684bc"
        );
    }

    #[test]
    fn affinity_session_id_names_the_session_when_a_request_runs_under_another_id() {
        let dir = tempfile::tempdir().expect("agent dir");
        let mut turn = options("session-1");
        apply_session_affinity(&anthropic_model(), &mut turn, true, dir.path());
        let mut summary = options("isolated-summary");
        summary.request.affinity_session_id = Some("session-1".into());
        apply_session_affinity(&anthropic_model(), &mut summary, true, dir.path());
        assert!(turn.session_affinity_key.is_some());
        assert_eq!(turn.session_affinity_key, summary.session_affinity_key);
        assert_eq!(turn.metadata, summary.metadata);
    }

    #[test]
    fn caller_metadata_is_kept_and_its_user_id_wins() {
        let dir = tempfile::tempdir().expect("agent dir");
        let mut named = options("session-1");
        named.metadata = json!({"user_id":"caller","trace":1}).as_object().cloned();
        apply_session_affinity(&anthropic_model(), &mut named, true, dir.path());
        assert!(named.session_affinity_key.is_some());
        assert_eq!(
            Value::from(named.metadata.expect("metadata")),
            json!({"user_id":"caller","trace":1})
        );

        let mut unnamed = options("session-1");
        unnamed.metadata = json!({"trace":1}).as_object().cloned();
        apply_session_affinity(&anthropic_model(), &mut unnamed, true, dir.path());
        let metadata = unnamed.metadata.expect("metadata");
        assert_eq!(metadata["trace"], 1);
        assert!(metadata["user_id"].is_string());
    }

    #[test]
    fn no_key_is_added_when_disabled_or_unsupported() {
        let dir = tempfile::tempdir().expect("agent dir");
        let model = anthropic_model();
        let mut other_api = model.clone();
        other_api.api = "openai-responses".into();
        let mut opted_out = model.clone();
        opted_out.compat = Some(maho_ai::model::ModelCompat(
            json!({"sendSessionAffinityHeaders":false})
                .as_object()
                .expect("compat")
                .clone(),
        ));
        for (model, session_id, enabled) in [
            (&model, "session-1", false),
            (&model, "", true),
            (&other_api, "session-1", true),
            (&opted_out, "session-1", true),
        ] {
            let mut options = options(session_id);
            apply_session_affinity(model, &mut options, enabled, dir.path());
            assert_eq!(options.session_affinity_key, None);
            assert_eq!(options.metadata, None);
        }
        assert!(!dir.path().join(SALT_FILE).exists());
    }
}
