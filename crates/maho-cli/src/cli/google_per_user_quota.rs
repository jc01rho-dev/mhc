//! Port of senpi core/extensions/builtin/google-per-user-quota/index.ts.

use std::collections::HashMap;
use std::sync::Arc;

use maho_ai::auth::oauth::google_per_user_quota::GooglePerUserQuotaClient;
use maho_ai::auth::secret_store::SecretStore;
use maho_ai::providers::google_per_user_quota::{
    GooglePerUserQuotaProviderOptions, google_per_user_quota_provider,
};
use maho_ext_api::{Extension, ExtensionApi};

fn registration(
    env: &HashMap<String, String>,
    user_agent: &str,
    secrets: Arc<dyn SecretStore>,
) -> Option<GooglePerUserQuotaProviderOptions> {
    let get = |name| maho_core::brand::env_value(name, env);
    let enabled = get("GOOGLE_PER_USER_QUOTA")?;
    if !matches!(
        enabled.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    ) {
        return None;
    }
    let client_id = get("GOOGLE_PER_USER_QUOTA_CLIENT_ID")?;
    let client_secret = get("GOOGLE_PER_USER_QUOTA_CLIENT_SECRET")?;
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        return None;
    }
    let user_agent = get("GOOGLE_PER_USER_QUOTA_USER_AGENT")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| user_agent.to_owned());
    Some(GooglePerUserQuotaProviderOptions {
        client: GooglePerUserQuotaClient {
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
        },
        secret_store: secrets,
        user_agent,
    })
}

pub struct GooglePerUserQuota;

impl Extension for GooglePerUserQuota {
    fn register(&self, api: &mut ExtensionApi) {
        let env = maho_support::env_vars().collect();
        let brand = maho_core::config::brand();
        let version =
            maho_core::config::display_version(maho_core::engine_build_identity::engine_version());
        let user_agent = format!("{}/{version}", brand.user_agent);
        let Some(options) = registration(
            &env,
            &user_agent,
            super::google_per_user_quota_store::google_secret_store(),
        ) else {
            return;
        };
        let provider = google_per_user_quota_provider(options)
            .unwrap_or_else(|error| std::panic::panic_any(error));
        if let Err(error) = api.register_native_provider(provider) {
            std::panic::panic_any(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct UnavailableSecrets;

    #[async_trait::async_trait]
    impl SecretStore for UnavailableSecrets {
        async fn get(&self, _name: &str) -> anyhow::Result<Option<String>> {
            anyhow::bail!("unavailable")
        }
        async fn set(&self, _name: &str, _value: &str) -> anyhow::Result<()> {
            anyhow::bail!("unavailable")
        }
        async fn delete(&self, _name: &str) -> anyhow::Result<()> {
            anyhow::bail!("unavailable")
        }
    }

    fn env_name(suffix: &str) -> String {
        maho_core::brand::brand_env_names(suffix, Some(&maho_core::config::brand()))[0].clone()
    }

    #[test]
    fn registration_requires_opt_in_and_nonempty_host_client() {
        let secrets: Arc<dyn SecretStore> = Arc::new(UnavailableSecrets);
        let mut env = HashMap::new();
        env.insert(env_name("GOOGLE_PER_USER_QUOTA_CLIENT_ID"), "id".into());
        env.insert(
            env_name("GOOGLE_PER_USER_QUOTA_CLIENT_SECRET"),
            "secret".into(),
        );
        assert!(registration(&env, "default/1", secrets.clone()).is_none());
        env.insert(env_name("GOOGLE_PER_USER_QUOTA"), " yes ".into());
        assert!(registration(&env, "default/1", secrets.clone()).is_some());
        env.insert(env_name("GOOGLE_PER_USER_QUOTA_CLIENT_SECRET"), "  ".into());
        assert!(registration(&env, "default/1", secrets).is_none());
    }

    #[test]
    fn host_user_agent_override_reaches_provider_models() {
        let env = HashMap::from([
            (env_name("GOOGLE_PER_USER_QUOTA"), "1".to_owned()),
            (env_name("GOOGLE_PER_USER_QUOTA_CLIENT_ID"), "id".to_owned()),
            (
                env_name("GOOGLE_PER_USER_QUOTA_CLIENT_SECRET"),
                "secret".to_owned(),
            ),
            (
                env_name("GOOGLE_PER_USER_QUOTA_USER_AGENT"),
                " custom/2 ".to_owned(),
            ),
        ]);
        let options = registration(&env, "default/1", Arc::new(UnavailableSecrets)).unwrap();
        let provider = google_per_user_quota_provider(options).unwrap();
        let models = provider.get_models();
        assert!(!models.is_empty());
        for model in models {
            assert_eq!(
                model
                    .headers
                    .as_ref()
                    .and_then(|headers| headers.get("User-Agent")),
                Some(&"custom/2".to_owned())
            );
        }
    }
}
