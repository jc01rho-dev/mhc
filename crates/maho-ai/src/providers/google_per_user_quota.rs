//! Port of senpi packages/ai/src/providers/google-per-user-quota.ts.

use std::sync::Arc;

use crate::auth::helpers::lazy_oauth;
use crate::auth::oauth::google_per_user_quota::{
    GooglePerUserQuotaClient, GooglePerUserQuotaOAuthOptions,
};
use crate::auth::oauth::transport::default_transport;
use crate::auth::secret_store::SecretStore;
use crate::auth::types::ProviderAuth;
use crate::models::{CreateProviderOptions, ModelsError, Provider, ProviderApi, create_provider};
use crate::providers::builtin_api_streams;
use crate::providers::google_per_user_quota_models::{
    GOOGLE_PER_USER_QUOTA_BASE_URL, google_per_user_quota_models,
};

pub struct GooglePerUserQuotaProviderOptions {
    pub client: GooglePerUserQuotaClient,
    pub secret_store: Arc<dyn SecretStore>,
    pub user_agent: String,
}

pub fn google_per_user_quota_provider(
    options: GooglePerUserQuotaProviderOptions,
) -> Result<Arc<dyn Provider>, ModelsError> {
    let oauth_options = GooglePerUserQuotaOAuthOptions {
        client: options.client,
        secret_store: options.secret_store,
        authorize_url: None,
        token_url: None,
        transport: default_transport(),
    };
    let oauth = lazy_oauth(
        "Google AI Ultra plan",
        true,
        Some("Sign in with Google (AI Ultra plan)".to_owned()),
        move || {
            let options = oauth_options.clone();
            Box::pin(crate::auth::oauth::load::load_google_per_user_quota_oauth(
                options,
            ))
        },
    )
    .with_revocation();
    create_provider(CreateProviderOptions {
        id: "google-per-user-quota".to_owned(),
        name: Some("Google AI Ultra plan".to_owned()),
        base_url: Some(GOOGLE_PER_USER_QUOTA_BASE_URL.to_owned()),
        headers: None,
        auth: Some(ProviderAuth {
            api_key: None,
            oauth: Some(Arc::new(oauth)),
        }),
        models: google_per_user_quota_models(&options.user_agent),
        fetch_models: None,
        restore_models: None,
        filter_models: None,
        api: ProviderApi::Single(builtin_api_streams("google-interactions")),
        images: indexmap::IndexMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemorySecrets(Mutex<HashMap<String, String>>);

    #[async_trait::async_trait]
    impl SecretStore for MemorySecrets {
        async fn get(&self, name: &str) -> anyhow::Result<Option<String>> {
            Ok(self.0.lock().unwrap().get(name).cloned())
        }

        async fn set(&self, name: &str, value: &str) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert(name.to_owned(), value.to_owned());
            Ok(())
        }

        async fn delete(&self, name: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().remove(name);
            Ok(())
        }
    }

    #[test]
    fn provider_is_opt_in_and_uses_the_hosts_user_agent() {
        assert!(!crate::providers::all::get_builtin_providers().contains(&"google-per-user-quota"));
        let provider = google_per_user_quota_provider(GooglePerUserQuotaProviderOptions {
            client: GooglePerUserQuotaClient {
                client_id: "test-client".to_owned(),
                client_secret: "test-secret".to_owned(),
            },
            secret_store: Arc::new(MemorySecrets::default()),
            user_agent: "example/1".to_owned(),
        })
        .unwrap();
        assert_eq!(provider.id(), "google-per-user-quota");
        let oauth = provider.auth().unwrap().oauth.as_ref().unwrap();
        assert!(oauth.is_subscription());
        assert!(oauth.has_revoke());
        for model in provider.get_models() {
            assert_eq!(model.api, "google-interactions");
            assert_eq!(
                model
                    .headers
                    .as_ref()
                    .and_then(|headers| headers.get("User-Agent")),
                Some(&"example/1".to_owned())
            );
        }
    }
}
