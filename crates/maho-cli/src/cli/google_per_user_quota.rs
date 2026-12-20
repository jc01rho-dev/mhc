//! Port of senpi packages/coding-agent/src/core/extensions/builtin/google-per-user-quota/index.ts.
//!
//! Google per-user quota provider (Google AI Ultra plan), off by default (senpi#8485).
//!
//! senpi ships no Google client: Google approves each app's own "Desktop app" client. The
//! provider is registered only when the host app turns it on and supplies its client, through
//! the brand-prefixed environment (`<PREFIX>GOOGLE_PER_USER_QUOTA=1`, `..._CLIENT_ID`,
//! `..._CLIENT_SECRET`). Otherwise nothing is registered or listed. Model requests carry
//! `<product>/<version>` of the running brand as their User-Agent, or the exact value of
//! `..._USER_AGENT` when the host app sets it.

use std::collections::HashMap;
use std::sync::Arc;

use maho_ai::auth::secret_store::SecretStore;
use maho_ai::providers::google_per_user_quota::{
    GooglePerUserQuotaClient, GooglePerUserQuotaProviderOptions, google_per_user_quota_provider,
};
use maho_core::brand;
use maho_ext_api::{Extension, ExtensionApi};

use super::keyring_secret_store::{create_keyring_secret_store, os_keyring_backend};

/// Product token and version Google identifies the app by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GooglePerUserQuotaIdentity {
    pub product: String,
    pub version: String,
}

pub struct GooglePerUserQuotaRegistration {
    pub env: HashMap<String, String>,
    pub identity: GooglePerUserQuotaIdentity,
    pub secret_store: Arc<dyn SecretStore>,
}

fn enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Register the provider only when the flag is on and the host app's client is configured.
pub fn register_google_per_user_quota(
    api: &mut ExtensionApi,
    registration: GooglePerUserQuotaRegistration,
) {
    let GooglePerUserQuotaRegistration {
        env,
        identity,
        secret_store,
    } = registration;
    if !enabled(brand::env_value("GOOGLE_PER_USER_QUOTA", &env).as_deref()) {
        return;
    }
    let env_value = |suffix: &str| {
        brand::env_value(suffix, &env)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let Some(client_id) = env_value("GOOGLE_PER_USER_QUOTA_CLIENT_ID") else {
        return;
    };
    let Some(client_secret) = env_value("GOOGLE_PER_USER_QUOTA_CLIENT_SECRET") else {
        return;
    };
    let user_agent = env_value("GOOGLE_PER_USER_QUOTA_USER_AGENT")
        .unwrap_or_else(|| format!("{}/{}", identity.product, identity.version));
    let provider = match google_per_user_quota_provider(GooglePerUserQuotaProviderOptions {
        client: GooglePerUserQuotaClient {
            client_id,
            client_secret,
        },
        secret_store,
        user_agent,
    }) {
        Ok(provider) => provider,
        Err(error) => std::panic::panic_any(maho_ext_api::ExtensionFailure::new(error.to_string())),
    };
    if let Err(error) = api.register_native_provider(provider) {
        std::panic::panic_any(error);
    }
}

/// `googlePerUserQuotaExtension`: the process environment and the platform keyring.
#[derive(Clone, Copy, Default)]
pub struct GooglePerUserQuotaExtension;

impl Extension for GooglePerUserQuotaExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let profile = brand::brand_profile();
        let version = profile.display_version.clone().unwrap_or_else(|| {
            option_env!("MHC_BUILD_VERSION")
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .to_owned()
        });
        register_google_per_user_quota(
            api,
            GooglePerUserQuotaRegistration {
                env: maho_core::config::current_env(),
                identity: GooglePerUserQuotaIdentity {
                    product: profile.user_agent.clone(),
                    version,
                },
                secret_store: create_keyring_secret_store(&profile.name, os_keyring_backend()),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::models::Provider;
    use maho_ext_api::{
        EventBus, ExtensionProviderActions, ExtensionRuntime, ExtensionSessionProfile,
        LoadedExtension, ProviderRegistration, SourceInfo,
    };
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    fn identity() -> GooglePerUserQuotaIdentity {
        GooglePerUserQuotaIdentity {
            product: "omo".to_owned(),
            version: "5.1.2".to_owned(),
        }
    }

    fn client_env() -> HashMap<String, String> {
        HashMap::from([
            (
                "SENPI_GOOGLE_PER_USER_QUOTA_CLIENT_ID".to_owned(),
                "fake-client-id.example.invalid".to_owned(),
            ),
            (
                "SENPI_GOOGLE_PER_USER_QUOTA_CLIENT_SECRET".to_owned(),
                "fake-client-secret".to_owned(),
            ),
        ])
    }

    fn flag_on(env: &mut HashMap<String, String>) {
        env.insert("SENPI_GOOGLE_PER_USER_QUOTA".to_owned(), "1".to_owned());
    }

    struct RecordingProviderActions {
        registered: Mutex<Vec<ProviderRegistration>>,
    }

    impl ExtensionProviderActions for RecordingProviderActions {
        fn register_provider(
            &self,
            registration: ProviderRegistration,
            _extension_path: &str,
        ) -> Result<(), maho_ext_api::ExtensionFailure> {
            self.registered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(registration);
            Ok(())
        }

        fn unregister_provider(
            &self,
            _name: &str,
            _extension_path: &str,
        ) -> Result<(), maho_ext_api::ExtensionFailure> {
            Ok(())
        }
    }

    fn record_registrations(env: HashMap<String, String>) -> Vec<Arc<dyn Provider>> {
        let mut api = ExtensionApi::new(
            LoadedExtension::new(
                "google-per-user-quota",
                std::env::temp_dir(),
                SourceInfo::default(),
            ),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        register_google_per_user_quota(
            &mut api,
            GooglePerUserQuotaRegistration {
                env,
                identity: identity(),
                secret_store: create_keyring_secret_store("test", None),
            },
        );
        let actions = Arc::new(RecordingProviderActions {
            registered: Mutex::new(Vec::new()),
        });
        api.runtime
            .bind_providers(actions.clone())
            .expect("bind providers");
        let registered = actions
            .registered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registered
            .iter()
            .filter_map(|registration| match registration {
                ProviderRegistration::Native(provider) => Some(provider.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn registers_nothing_when_the_flag_or_client_is_missing() {
        let mut off = client_env();
        off.insert("SENPI_GOOGLE_PER_USER_QUOTA".to_owned(), "0".to_owned());
        let mut no_client = HashMap::new();
        flag_on(&mut no_client);
        let mut missing_secret = HashMap::from([(
            "SENPI_GOOGLE_PER_USER_QUOTA_CLIENT_ID".to_owned(),
            "x".to_owned(),
        )]);
        flag_on(&mut missing_secret);
        for env in [client_env(), off, no_client, missing_secret] {
            assert!(record_registrations(env).is_empty());
        }
    }

    #[test]
    fn registers_the_provider_with_the_host_apps_product_version_user_agent() {
        let mut env = client_env();
        flag_on(&mut env);
        let providers = record_registrations(env);
        assert_eq!(providers.len(), 1);
        let provider = &providers[0];
        assert_eq!(provider.id(), "google-per-user-quota");
        let oauth = provider
            .auth()
            .and_then(|auth| auth.oauth.as_ref())
            .expect("oauth auth");
        assert_eq!(oauth.name(), "Google AI Ultra plan");
        assert!(oauth.is_subscription());
        for model in provider.get_models() {
            assert_eq!(
                model.headers,
                Some(BTreeMap::from([(
                    "User-Agent".to_owned(),
                    "omo/5.1.2".to_owned()
                )])),
                "{}",
                model.id
            );
        }
    }

    #[test]
    fn lets_the_host_app_set_the_exact_user_agent() {
        let mut env = client_env();
        flag_on(&mut env);
        env.insert(
            "SENPI_GOOGLE_PER_USER_QUOTA_USER_AGENT".to_owned(),
            "omo/5.1.101".to_owned(),
        );
        let providers = record_registrations(env);
        assert_eq!(providers.len(), 1);
        for model in providers[0].get_models() {
            assert_eq!(
                model.headers,
                Some(BTreeMap::from([(
                    "User-Agent".to_owned(),
                    "omo/5.1.101".to_owned()
                )])),
                "{}",
                model.id
            );
        }
    }
}
