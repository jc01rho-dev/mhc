//! Port of senpi packages/coding-agent/src/core/auth-credential-values.ts.
//!
//! auth.json is trusted user configuration: an api-key `key` (flat or `accounts[i].key`) may be a
//! configuration reference that resolves per use against the auth.json that declares it. Credentials are
//! handled as raw JSON here because the typed `ApiKeyCredential.key` is a string: a reference must be
//! resolved before the credential is decoded.

use std::collections::HashMap;
use std::path::Path;

use maho_ai::auth::pool::slots::{PooledCredential, project_slot};
use maho_ai::auth::types::Credential;
use maho_ai::utils::config_reference::{is_config_reference, parse_config_reference};
use maho_ai::utils::config_reference_error::{ConfigReferenceError, ConfigReferenceReason};
use serde_json::Value;

use crate::config_reference_file::{ConfigReferenceFileReader, ConfigReferenceReadError};
use crate::config_reference_resolver::{
    ConfigReferenceContext, ConfigValue, resolve_config_reference,
    resolve_config_reference_with_reader,
};
use crate::resolve_config_value::{is_config_value_configured, resolve_config_value};

fn assert_key_shape(value: &Value, field: &str) -> Result<(), ConfigReferenceError> {
    if value.is_object() && !is_config_reference(value) {
        return Err(ConfigReferenceError::new(
            field,
            value.clone(),
            ConfigReferenceReason::Malformed,
        ));
    }
    Ok(())
}

/// Every flat and pooled `key` object must be exactly a reference shape.
pub fn assert_credential_references(
    provider_id: &str,
    credential: &Value,
) -> Result<(), ConfigReferenceError> {
    if credential.get("type").and_then(Value::as_str) == Some("api_key")
        && let Some(key) = credential.get("key")
    {
        assert_key_shape(key, &format!("{provider_id}.key"))?;
    }
    for (index, account) in credential
        .get("accounts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        if let Some(key) = account.get("key") {
            assert_key_shape(key, &format!("{provider_id}.accounts.{index}.key"))?;
        }
    }
    Ok(())
}

/// Whether an api-key `key` value is acceptable on load: absent, a string, or a reference.
pub fn is_valid_stored_key(key: Option<&Value>) -> bool {
    match key {
        None | Some(Value::String(_)) => true,
        Some(other) => is_config_reference(other),
    }
}

fn credential_env(credential: &Value) -> Option<HashMap<String, String>> {
    let env = credential.get("env")?.as_object()?;
    Some(
        env.iter()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
            .collect(),
    )
}

/// Why the stored key of `credential` has no value when its command ran into the deadline.
pub(crate) fn stored_key_timeout(credential: &Value) -> Option<String> {
    let key = credential.get("key")?.as_str()?;
    if !crate::resolve_config_value::is_command_config_value(key) {
        return None;
    }
    let env = credential_env(credential);
    crate::resolve_config_command::command_timeout_report(key, env.as_ref())
        .map(|report| format!("Failed to resolve the stored API key from shell command: {report}"))
}

/// What a status answer needs from a stored credential: whether it carries a usable key, and the env
/// a configured key resolves against (senpi#9465).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredStatusCredential {
    pub has_key: bool,
    pub env: Option<HashMap<String, String>>,
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

async fn resolve_stored_reference_with_reader(
    reference: &Value,
    field: &str,
    auth_path: Option<&str>,
    env: Option<HashMap<String, String>>,
    read_file: Option<&ConfigReferenceFileReader>,
) -> Result<String, ConfigReferenceReadError> {
    let Some(parsed) = parse_config_reference(reference) else {
        return Err(ConfigReferenceReadError::Reference(
            ConfigReferenceError::new(field, reference.clone(), ConfigReferenceReason::Malformed),
        ));
    };
    let value = ConfigValue::Reference {
        reference: parsed,
        origin: None,
    };
    let context = auth_path.map(|path| ConfigReferenceContext {
        origin: path.to_owned(),
        base_dir: Path::new(path).parent().map(Path::to_path_buf),
        authority: "trusted".into(),
        field: field.to_owned(),
        env: None,
    });
    let env = env.map(|overlay| {
        let mut merged: HashMap<String, String> = maho_support::env_vars().collect();
        merged.extend(overlay);
        merged
    });
    resolve_config_reference_with_reader(&value, context.as_ref(), env.as_ref(), read_file).await
}

/// senpi `inspectStoredCredential`: a stored credential for a status answer, resolving its key reference
/// with `read_file` and running no key command.
pub async fn inspect_stored_credential(
    credential: Option<&Value>,
    provider_id: &str,
    auth_path: Option<&str>,
    read_file: &ConfigReferenceFileReader,
) -> Result<Option<StoredStatusCredential>, ConfigReferenceReadError> {
    let Some(credential) = credential else {
        return Ok(None);
    };
    let env = credential_env(credential);
    if credential.get("type").and_then(Value::as_str) != Some("api_key") {
        let has_key = credential.get("type").and_then(Value::as_str) == Some("oauth")
            || credential.get("key").is_some_and(json_truthy);
        return Ok(Some(StoredStatusCredential { has_key, env }));
    }
    // A request reads a key whose variable is not set as no key at all.
    let Some(key) = credential.get("key") else {
        return Ok(Some(StoredStatusCredential {
            has_key: false,
            env,
        }));
    };
    match key {
        Value::String(text) => {
            if !is_config_value_configured(text, env.as_ref()) {
                return Ok(Some(StoredStatusCredential {
                    has_key: false,
                    env,
                }));
            }
            Ok(Some(StoredStatusCredential {
                has_key: !text.is_empty(),
                env,
            }))
        }
        Value::Object(_) => {
            let field = format!("{provider_id}.key");
            assert_key_shape(key, &field).map_err(ConfigReferenceReadError::Reference)?;
            if !is_config_reference(key) {
                return Ok(Some(StoredStatusCredential {
                    has_key: json_truthy(key),
                    env,
                }));
            }
            let resolved = resolve_stored_reference_with_reader(
                key,
                &field,
                auth_path,
                env.clone(),
                Some(read_file),
            )
            .await?;
            Ok(Some(StoredStatusCredential {
                has_key: !resolved.is_empty(),
                env,
            }))
        }
        other => Ok(Some(StoredStatusCredential {
            has_key: json_truthy(other),
            env,
        })),
    }
}

/// auth.json is trusted user configuration, so a reference resolves against the file that declares it.
fn resolve_stored_reference(
    reference: &Value,
    field: &str,
    auth_path: Option<&str>,
    env: Option<HashMap<String, String>>,
) -> Result<String, ConfigReferenceError> {
    let Some(parsed) = parse_config_reference(reference) else {
        return Err(ConfigReferenceError::new(
            field,
            reference.clone(),
            ConfigReferenceReason::Malformed,
        ));
    };
    let value = ConfigValue::Reference {
        reference: parsed,
        origin: None,
    };
    let context = auth_path.map(|path| ConfigReferenceContext {
        origin: path.to_owned(),
        base_dir: Path::new(path).parent().map(Path::to_path_buf),
        authority: "trusted".into(),
        field: field.to_owned(),
        env: None,
    });
    // `{ ...process.env, ...credential.env }` when the credential carries env, else the process env.
    let env = env.map(|overlay| {
        let mut merged: HashMap<String, String> = maho_support::env_vars().collect();
        merged.extend(overlay);
        merged
    });
    resolve_config_reference(&value, context.as_ref(), env.as_ref())
}

/// senpi `resolveStoredCredential`: the flat key of an api-key credential resolves (reference, command or
/// template); other credentials pass through. The returned JSON decodes as a typed `Credential`.
pub async fn resolve_stored_credential(
    credential: Value,
    provider_id: &str,
    auth_path: Option<&str>,
) -> Result<Value, ConfigReferenceError> {
    if credential.get("type").and_then(Value::as_str) != Some("api_key") {
        return Ok(credential);
    }
    assert_credential_references(provider_id, &credential)?;
    let Some(key) = credential.get("key").cloned() else {
        return Ok(credential);
    };
    let mut credential = credential;
    let env = credential_env(&credential);
    match key {
        Value::String(text) => match resolve_config_value(&text, env.as_ref()).await {
            Some(resolved) => credential["key"] = Value::String(resolved),
            None => {
                if let Some(object) = credential.as_object_mut() {
                    object.remove("key");
                }
            }
        },
        reference => {
            let resolved = resolve_stored_reference(
                &reference,
                &format!("{provider_id}.key"),
                auth_path,
                env,
            )?;
            credential["key"] = Value::String(resolved);
        }
    }
    Ok(credential)
}

/// senpi `resolveReadOnlyCredential`: like `resolve_stored_credential`, except a string key resolves only
/// when it is not a command (a read-only store never runs commands it did not already run).
pub async fn resolve_read_only_credential(
    credential: Value,
    provider_id: &str,
    auth_path: &str,
) -> Result<Value, ConfigReferenceError> {
    let is_api_key = credential.get("type").and_then(Value::as_str) == Some("api_key");
    match credential.get("key") {
        Some(key) if is_api_key && is_config_reference(key) => {
            let key = key.clone();
            let env = credential_env(&credential);
            let resolved = resolve_stored_reference(
                &key,
                &format!("{provider_id}.key"),
                Some(auth_path),
                env,
            )?;
            let mut credential = credential;
            credential["key"] = Value::String(resolved);
            Ok(credential)
        }
        Some(Value::String(key))
            if is_api_key
                && !key.is_empty()
                && !crate::resolve_config_value::is_command_config_value(key) =>
        {
            let env = credential_env(&credential);
            let resolved = resolve_config_value(key, env.as_ref()).await;
            let mut credential = credential;
            match resolved {
                Some(resolved) => credential["key"] = Value::String(resolved),
                None => {
                    if let Some(object) = credential.as_object_mut() {
                        object.remove("key");
                    }
                }
            }
            Ok(credential)
        }
        _ => Ok(credential),
    }
}

fn decode(credential: Value) -> Result<Credential, anyhow::Error> {
    serde_json::from_value(credential)
        .map_err(|error| anyhow::Error::msg(format!("Invalid auth.json credential: {error}")))
}

/// senpi `resolveStoredSlot`: a slot-scoped read resolves only the selected slot's reference, never the flat
/// key or a sibling. A flat credential is its one `default` slot, read exactly as `read_flat` reads it.
pub async fn resolve_stored_slot<F, Fut>(
    credential: Option<Value>,
    provider_id: &str,
    slot_name: &str,
    auth_path: Option<&str>,
    read_flat: F,
) -> Result<Option<Credential>, anyhow::Error>
where
    F: FnOnce(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value, ConfigReferenceError>>,
{
    let Some(credential) = credential else {
        return Ok(None);
    };
    assert_credential_references(provider_id, &credential).map_err(anyhow::Error::new)?;
    let accounts: Vec<Value> = credential
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if accounts.is_empty() {
        let flat = read_flat(credential).await.map_err(anyhow::Error::new)?;
        let pooled = PooledCredential::from(decode(flat)?);
        return Ok(project_slot(Some(&pooled), slot_name));
    }
    let index = accounts
        .iter()
        .position(|account| account.get("name").and_then(Value::as_str) == Some(slot_name));
    // Resolve only the selected slot's reference; siblings stay unread (and are dropped from the copy so the
    // typed pool can decode it).
    let mut copy = credential.clone();
    if let Some(object) = copy.as_object_mut() {
        if object.get("key").is_some_and(Value::is_object) {
            object.remove("key");
        }
        let selected: Vec<Value> = accounts
            .iter()
            .enumerate()
            .filter(|(position, account)| {
                Some(*position) == index || !account.get("key").is_some_and(Value::is_object)
            })
            .map(|(_, account)| account.clone())
            .collect();
        object.insert("accounts".into(), Value::Array(selected));
    }
    if let Some(index) = index
        && let Some(reference) = accounts[index].get("key").filter(|key| key.is_object())
    {
        let env = accounts[index]
            .get("env")
            .and_then(Value::as_object)
            .map(|env| {
                env.iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|value| (key.clone(), value.to_owned()))
                    })
                    .collect()
            })
            .or_else(|| credential_env(&credential));
        let resolved = resolve_stored_reference(
            reference,
            &format!("{provider_id}.accounts.{index}.key"),
            auth_path,
            env,
        )
        .map_err(anyhow::Error::new)?;
        if let Some(account) = copy
            .get_mut("accounts")
            .and_then(Value::as_array_mut)
            .and_then(|accounts| {
                accounts
                    .iter_mut()
                    .find(|account| account.get("name").and_then(Value::as_str) == Some(slot_name))
            })
        {
            account["key"] = Value::String(resolved);
        }
    }
    let pooled = PooledCredential::from(decode(copy)?);
    Ok(project_slot(Some(&pooled), slot_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_reference_file::{OwnedFileReference, file_reference_value};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    /// senpi test/suite/regressions/3858-reference-auth.test.ts.
    #[tokio::test]
    async fn a_flat_env_reference_key_resolves_per_use() {
        let env_name = "MAHO_AUTH_REFERENCE_TEST_KEY";
        let credential = json!({"type": "api_key", "key": {"$env": env_name}, "env": {env_name: "from-credential-env"}});
        let resolved = resolve_stored_credential(credential, "p", Some("/cfg/auth.json"))
            .await
            .expect("resolved");
        assert_eq!(resolved["key"], "from-credential-env");
    }

    #[tokio::test]
    async fn malformed_key_objects_are_refused() {
        let credential = json!({"type": "api_key", "key": {"$cmd": "cat"}});
        let error = resolve_stored_credential(credential, "p", None)
            .await
            .expect_err("malformed");
        assert_eq!(error.reason, ConfigReferenceReason::Malformed);
        assert_eq!(error.field, "p.key");
        assert!(!is_valid_stored_key(Some(&json!({"$cmd": "cat"}))));
        assert!(is_valid_stored_key(Some(&json!({"$env": "X"}))));
    }

    #[tokio::test]
    async fn a_slot_read_resolves_only_the_selected_slot() {
        let credential = json!({
            "type": "api_key",
            "accounts": [
                {"name": "work", "key": {"$env": "MAHO_SLOT_WORK"}, "env": {"MAHO_SLOT_WORK": "work-key"}},
                {"name": "home", "key": {"$env": "MAHO_SLOT_UNSET_SIBLING"}}
            ]
        });
        let read = resolve_stored_slot(
            Some(credential),
            "p",
            "work",
            Some("/cfg/auth.json"),
            |flat| async move { Ok(flat) },
        )
        .await
        .expect("slot read");
        let Some(Credential::ApiKey(projected)) = read else {
            panic!("api key slot")
        };
        assert_eq!(projected.key.as_deref(), Some("work-key"));
    }

    /// Refuses with the field and file it was asked to read, as the production readers do.
    fn reader(
        outcome: Result<&'static str, ConfigReferenceReason>,
    ) -> (
        ConfigReferenceFileReader,
        Arc<Mutex<Option<OwnedFileReference>>>,
    ) {
        let seen = Arc::new(Mutex::new(None));
        let seen_for_read = seen.clone();
        let read: ConfigReferenceFileReader = Arc::new(move |input: OwnedFileReference| {
            *seen_for_read.lock().expect("seen lock") = Some(input.clone());
            let outcome = match outcome {
                Ok(text) => Ok(text.to_owned()),
                Err(reason) => Err(ConfigReferenceReadError::Reference(
                    ConfigReferenceError::new(
                        input.field,
                        file_reference_value(&input.file),
                        reason,
                    ),
                )),
            };
            Box::pin(async move { outcome })
        });
        (read, seen)
    }

    #[tokio::test]
    async fn status_inspection_keeps_env_and_reports_an_unset_string_key_as_missing() {
        let (read, seen) = reader(Ok("unused"));
        let unset = json!({
            "type": "api_key",
            "key": "$MAHO_STATUS_UNSET_KEY",
            "env": { "MAHO_STATUS_UNSET_KEY": "" }
        });
        let inspected = inspect_stored_credential(Some(&unset), "p", Some("/cfg/auth.json"), &read)
            .await
            .expect("inspect")
            .expect("credential");
        assert!(!inspected.has_key);
        assert_eq!(
            inspected
                .env
                .as_ref()
                .and_then(|env| env.get("MAHO_STATUS_UNSET_KEY"))
                .map(String::as_str),
            Some("")
        );
        assert!(
            seen.lock().expect("seen lock").is_none(),
            "a string key never reads a file"
        );

        let literal = json!({"type": "api_key", "key": "literal", "env": {"X": "y"}});
        let inspected = inspect_stored_credential(Some(&literal), "p", None, &read)
            .await
            .expect("inspect")
            .expect("credential");
        assert!(inspected.has_key);
        assert_eq!(
            inspected
                .env
                .as_ref()
                .and_then(|env| env.get("X"))
                .map(String::as_str),
            Some("y")
        );
    }

    #[tokio::test]
    async fn status_inspection_reads_a_file_reference_and_reports_its_reason() {
        let (read, seen) = reader(Ok("from-file"));
        let credential = json!({"type": "api_key", "key": {"$file": "key.txt"}});
        let inspected =
            inspect_stored_credential(Some(&credential), "p", Some("/cfg/auth.json"), &read)
                .await
                .expect("inspect")
                .expect("credential");
        assert!(inspected.has_key);
        let input = seen.lock().expect("seen lock").clone().expect("read input");
        assert_eq!(input.field, "p.key");
        assert_eq!(input.file, "key.txt");
        assert_eq!(input.base_dir.as_path(), Path::new("/cfg"));

        let (missing_read, _) = reader(Err(ConfigReferenceReason::Missing));
        let error = inspect_stored_credential(
            Some(&credential),
            "p",
            Some("/cfg/auth.json"),
            &missing_read,
        )
        .await
        .expect_err("missing");
        match error {
            ConfigReferenceReadError::Reference(error) => {
                assert_eq!(error.field, "p.key");
                assert_eq!(error.reference, json!({ "$file": "key.txt" }));
                assert_eq!(error.reason, ConfigReferenceReason::Missing);
            }
            other => panic!("expected reference refusal, got {other:?}"),
        }

        let malformed = json!({"type": "api_key", "key": {"$cmd": "cat"}});
        let error = inspect_stored_credential(Some(&malformed), "p", None, &read)
            .await
            .expect_err("malformed");
        match error {
            ConfigReferenceReadError::Reference(error) => {
                assert_eq!(error.field, "p.key");
                assert_eq!(error.reason, ConfigReferenceReason::Malformed);
            }
            other => panic!("expected malformed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn status_inspection_accepts_oauth_and_missing_credentials() {
        let (read, _) = reader(Ok("unused"));
        assert!(
            inspect_stored_credential(None, "p", None, &read)
                .await
                .expect("inspect")
                .is_none()
        );
        let oauth = json!({"type": "oauth", "access": "token", "refresh": "refresh"});
        let inspected = inspect_stored_credential(Some(&oauth), "p", None, &read)
            .await
            .expect("inspect")
            .expect("credential");
        assert!(inspected.has_key);
        let empty = json!({"type": "api_key"});
        let inspected = inspect_stored_credential(Some(&empty), "p", None, &read)
            .await
            .expect("inspect")
            .expect("credential");
        assert!(!inspected.has_key);
    }
}
