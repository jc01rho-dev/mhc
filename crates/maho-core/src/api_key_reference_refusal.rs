//! Why a request would refuse the config reference that holds a provider's API key (senpi#9465).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use maho_ai::auth::context::default_provider_auth_context;
use maho_ai::utils::config_reference_error::ConfigReferenceReason;
use serde::{Serialize, Serializer};

use crate::auth_credential_values::StoredStatusCredential;
use crate::config_reference_file::{ConfigReferenceFileReader, ConfigReferenceReadError};
use crate::config_reference_resolver::{ConfigValue, resolve_config_reference_with_reader};
use crate::provider_api_key_auth::config_context_env;
use crate::status_reference_reader::create_status_reference_reader;

/// Why a key reference is not usable now: the engine refuses it, or its file did not answer the
/// status check in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyReferenceProblem {
    Reason(ConfigReferenceReason),
    TimedOut,
}

impl KeyReferenceProblem {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reason(reason) => reason.as_str(),
            Self::TimedOut => "timed-out",
        }
    }
}

impl std::fmt::Display for KeyReferenceProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for KeyReferenceProblem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Reads the stored credential for a status answer, with the status file reader.
#[allow(clippy::type_complexity)]
pub type ReadStoredForStatus = Arc<
    dyn Fn(
            ConfigReferenceFileReader,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<Option<StoredStatusCredential>, ConfigReferenceReadError>,
                    > + Send,
            >,
        > + Send
        + Sync,
>;

/// Options for `ModelRuntime::api_key_reference_refusal`.
#[derive(Clone, Default)]
pub struct ApiKeyReferenceOptions {
    /// Read the stored credential from an already-loaded store.
    pub read_stored: Option<ReadStoredForStatus>,
    /// How long to wait for a key file; the status reader's default when absent.
    pub file_wait_ms: Option<u64>,
}

/// Where a request looks for a provider's API key, in its order: the stored credential, a pool, the
/// configured key.
pub struct ApiKeyReferenceSources {
    pub read_stored: ReadStoredForStatus,
    pub configured_key: Option<ConfigValue>,
    pub uses_pool: bool,
    /// How long to wait for the key file; the reader's default when absent.
    pub file_wait_ms: Option<u64>,
}

fn problem_from_read_error(error: ConfigReferenceReadError) -> KeyReferenceProblem {
    match error {
        ConfigReferenceReadError::Reference(error) => KeyReferenceProblem::Reason(error.reason),
        ConfigReferenceReadError::TimedOut { .. } => KeyReferenceProblem::TimedOut,
    }
}

/// Why a request would refuse the config reference that holds a provider's API key; `None` when it
/// would not, or when the key is no reference. A file that does not answer costs a bounded wait, and
/// nothing is kept once its read has ended, so a repaired file counts on the next call.
pub async fn api_key_reference_refusal(
    sources: ApiKeyReferenceSources,
) -> Option<KeyReferenceProblem> {
    let read_file = create_status_reference_reader(sources.file_wait_ms);
    api_key_reference_refusal_with_reader(sources, &read_file).await
}

/// `api_key_reference_refusal` with a status reader supplied by tests.
pub async fn api_key_reference_refusal_with_reader(
    sources: ApiKeyReferenceSources,
    read_file: &ConfigReferenceFileReader,
) -> Option<KeyReferenceProblem> {
    let credential = match (sources.read_stored)(read_file.clone()).await {
        Ok(credential) => credential,
        Err(error) => return Some(problem_from_read_error(error)),
    };
    if credential
        .as_ref()
        .is_some_and(|credential| credential.has_key)
    {
        return None;
    }
    let Some(key) = sources.configured_key else {
        return None;
    };
    if !key.is_reference() || sources.uses_pool {
        return None;
    }
    let stored_env: Option<maho_ai::types::ProviderEnv> = credential
        .and_then(|credential| credential.env)
        .map(|env| env.into_iter().collect());
    let env = config_context_env(
        &[&key],
        &default_provider_auth_context(),
        stored_env.as_ref(),
    )
    .await;
    match resolve_config_reference_with_reader(&key, None, env.as_ref(), Some(read_file)).await {
        Ok(_) => None,
        Err(error) => Some(problem_from_read_error(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_reference_resolver::{
        ConfigReferenceContext, remember_config_reference_origin,
    };
    use maho_ai::utils::config_reference_error::ConfigReferenceError;
    use serde_json::json;

    fn trusted_key(value: serde_json::Value) -> ConfigValue {
        let mut key: ConfigValue = serde_json::from_value(value).expect("reference");
        remember_config_reference_origin(
            &mut key,
            ConfigReferenceContext::trusted("/cfg/models.json", "providers.p.apiKey"),
        );
        key
    }

    fn stored(credential: Option<StoredStatusCredential>) -> ReadStoredForStatus {
        Arc::new(move |_read_file| {
            let credential = credential.clone();
            Box::pin(async move { Ok::<_, ConfigReferenceReadError>(credential) })
        })
    }

    fn stored_error(error: ConfigReferenceReadError) -> ReadStoredForStatus {
        Arc::new(move |_read_file| {
            let error = error.clone();
            Box::pin(async move { Err::<Option<StoredStatusCredential>, _>(error) })
        })
    }

    fn reader_returning(
        outcome: Result<&'static str, ConfigReferenceReadError>,
    ) -> ConfigReferenceFileReader {
        Arc::new(move |_input| {
            let outcome = outcome.clone();
            Box::pin(async move { outcome.map(str::to_owned) })
        })
    }

    #[allow(clippy::type_complexity)]
    fn reader_that_must_not_be_read() -> ConfigReferenceFileReader {
        Arc::new(
            |_input: crate::config_reference_file::OwnedFileReference|
             -> Pin<Box<dyn Future<Output = Result<String, ConfigReferenceReadError>> + Send>> {
                panic!("status reader should not be called")
            },
        )
    }

    #[tokio::test]
    async fn a_stored_key_ends_the_question_before_any_reference_resolves() {
        let sources = ApiKeyReferenceSources {
            read_stored: stored(Some(StoredStatusCredential {
                has_key: true,
                env: None,
            })),
            configured_key: Some(trusted_key(json!({ "$file": "missing.txt" }))),
            uses_pool: false,
            file_wait_ms: Some(1000),
        };
        assert_eq!(
            api_key_reference_refusal_with_reader(sources, &reader_that_must_not_be_read()).await,
            None
        );
    }

    #[tokio::test]
    async fn a_missing_configured_file_names_the_reason_and_a_timeout_stays_a_timeout() {
        let sources = ApiKeyReferenceSources {
            read_stored: stored(None),
            configured_key: Some(trusted_key(json!({ "$file": "missing.txt" }))),
            uses_pool: false,
            file_wait_ms: Some(1000),
        };
        let missing = ConfigReferenceError::new(
            "p.apiKey",
            json!({ "$file": "missing.txt" }),
            ConfigReferenceReason::Missing,
        );
        assert_eq!(
            api_key_reference_refusal_with_reader(
                ApiKeyReferenceSources {
                    read_stored: stored(None),
                    configured_key: Some(trusted_key(json!({ "$file": "missing.txt" }))),
                    uses_pool: false,
                    file_wait_ms: Some(1000),
                },
                &reader_returning(Err(ConfigReferenceReadError::Reference(missing))),
            )
            .await,
            Some(KeyReferenceProblem::Reason(ConfigReferenceReason::Missing))
        );
        assert_eq!(
            api_key_reference_refusal_with_reader(
                sources,
                &reader_returning(Err(ConfigReferenceReadError::TimedOut {
                    field: "p.apiKey".into(),
                })),
            )
            .await,
            Some(KeyReferenceProblem::TimedOut)
        );
    }

    #[tokio::test]
    async fn a_configured_environment_reference_reads_the_stored_credentials_env() {
        let env_name = "MAHO_KEY_REFUSAL_STATUS_TEST_UNSET";
        let sources = ApiKeyReferenceSources {
            read_stored: stored(Some(StoredStatusCredential {
                has_key: false,
                env: Some(std::collections::HashMap::from([(
                    env_name.to_owned(),
                    "from-stored".to_owned(),
                )])),
            })),
            configured_key: Some(trusted_key(json!({ "$env": env_name }))),
            uses_pool: false,
            file_wait_ms: Some(1000),
        };
        assert_eq!(
            api_key_reference_refusal_with_reader(sources, &reader_that_must_not_be_read()).await,
            None
        );

        let missing = ApiKeyReferenceSources {
            read_stored: stored(Some(StoredStatusCredential {
                has_key: false,
                env: None,
            })),
            configured_key: Some(trusted_key(json!({ "$env": env_name }))),
            uses_pool: false,
            file_wait_ms: Some(1000),
        };
        assert_eq!(
            api_key_reference_refusal_with_reader(missing, &reader_that_must_not_be_read()).await,
            Some(KeyReferenceProblem::Reason(ConfigReferenceReason::Unset))
        );
    }

    #[tokio::test]
    async fn a_pool_or_a_string_key_is_never_refused_and_stored_errors_keep_their_reason() {
        let pool = ApiKeyReferenceSources {
            read_stored: stored(None),
            configured_key: Some(trusted_key(json!({ "$file": "missing.txt" }))),
            uses_pool: true,
            file_wait_ms: Some(1000),
        };
        assert_eq!(
            api_key_reference_refusal_with_reader(pool, &reader_that_must_not_be_read()).await,
            None
        );
        let string = ApiKeyReferenceSources {
            read_stored: stored(None),
            configured_key: Some(ConfigValue::String("plain".into())),
            uses_pool: false,
            file_wait_ms: Some(1000),
        };
        assert_eq!(
            api_key_reference_refusal_with_reader(string, &reader_that_must_not_be_read()).await,
            None
        );
        let failed = ApiKeyReferenceSources {
            read_stored: stored_error(ConfigReferenceReadError::TimedOut {
                field: "p.key".into(),
            }),
            configured_key: None,
            uses_pool: false,
            file_wait_ms: Some(1000),
        };
        assert_eq!(
            api_key_reference_refusal_with_reader(failed, &reader_that_must_not_be_read()).await,
            Some(KeyReferenceProblem::TimedOut)
        );
    }

    #[test]
    fn a_problem_serializes_as_the_reason_or_timed_out() {
        assert_eq!(
            serde_json::to_value(KeyReferenceProblem::Reason(
                ConfigReferenceReason::UnsafePermissions
            ))
            .expect("serialize"),
            json!("unsafe-permissions")
        );
        assert_eq!(
            serde_json::to_value(KeyReferenceProblem::TimedOut).expect("serialize"),
            json!("timed-out")
        );
    }
}
