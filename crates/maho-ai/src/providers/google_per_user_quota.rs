//! Port of senpi packages/ai/src/providers/google-per-user-quota.ts.
//!
//! Google per-user quota provider (Google AI Ultra plan). Not part of the builtin providers:
//! Google approves each app's client separately, so a host app registers this provider itself
//! with its own client.

use indexmap::IndexMap;
use std::sync::Arc;

use crate::api::google_interactions_lazy::google_interactions_api;
use crate::auth::helpers::lazy_oauth;
use crate::auth::oauth::google_per_user_quota::{
    GooglePerUserQuotaEndpoints, GooglePerUserQuotaOAuthOptions,
};
use crate::auth::oauth::load::load_google_per_user_quota_oauth;
use crate::auth::secret_store::SecretStore;
use crate::auth::types::ProviderAuth;
use crate::models::{CreateProviderOptions, Provider, ProviderApi, create_provider};
use crate::providers::google_per_user_quota_models::{
    GOOGLE_PER_USER_QUOTA_BASE_URL, google_per_user_quota_models,
};

pub use crate::auth::oauth::google_per_user_quota::GooglePerUserQuotaClient;

pub const GOOGLE_PER_USER_QUOTA_PROVIDER_ID: &str = "google-per-user-quota";

#[derive(Clone)]
pub struct GooglePerUserQuotaProviderOptions {
    /// The host app's own Google "Desktop app" client, approved by Google; senpi ships none.
    pub client: GooglePerUserQuotaClient,
    /// OS keyring backing for the tokens and the DPoP key.
    pub secret_store: Arc<dyn SecretStore>,
    /// `<product>/<version>` of the host app, sent on every model request.
    pub user_agent: String,
}

pub fn google_per_user_quota_provider(
    options: GooglePerUserQuotaProviderOptions,
) -> Result<Arc<dyn Provider>, crate::models::ModelsError> {
    let flow_options = GooglePerUserQuotaOAuthOptions {
        client: options.client,
        secret_store: options.secret_store,
        endpoints: GooglePerUserQuotaEndpoints::default(),
        now: None,
    };
    let oauth = lazy_oauth(
        "Google AI Ultra plan",
        true,
        Some("Sign in with Google (AI Ultra plan)".to_owned()),
        {
            let flow_options = flow_options.clone();
            move || Box::pin(load_google_per_user_quota_oauth(flow_options.clone()))
        },
    )
    .with_revocation();
    create_provider(CreateProviderOptions {
        id: GOOGLE_PER_USER_QUOTA_PROVIDER_ID.to_owned(),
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
        images: IndexMap::new(),
        api: ProviderApi::ByApi(IndexMap::from_iter([(
            "google-interactions".to_owned(),
            google_interactions_api(),
        )])),
    })
}
