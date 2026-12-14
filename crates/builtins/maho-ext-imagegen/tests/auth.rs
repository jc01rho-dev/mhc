use maho_ai::model::Model;
use maho_ext_imagegen::auth::*;
use std::collections::BTreeMap;
struct Registry {
    stored: bool,
    models: Vec<Model>,
    keys: BTreeMap<String, String>,
}
impl ImageGenAuthRegistry for Registry {
    fn stored_openai_is_api_key(&self) -> bool {
        self.stored
    }
    fn get_all(&self) -> Vec<Model> {
        self.models.clone()
    }
    fn get_provider_auth(&self, provider: &str) -> AuthFuture<'_> {
        let key = self.keys.get(provider).cloned();
        Box::pin(async move {
            Ok(key.map(|key| Credentials {
                api_key: Some(key),
                headers: BTreeMap::from([
                    ("kept".into(), Some(" value ".into())),
                    ("empty".into(), Some(" ".into())),
                    ("null".into(), None),
                ]),
                base_url: None,
            }))
        })
    }
    fn get_api_key_and_headers<'a>(&'a self, model: &'a Model) -> AuthFuture<'a> {
        self.get_provider_auth(&model.provider)
    }
}
fn model(provider: &str, id: &str) -> Model {
    serde_json::from_value(serde_json::json!({"provider":provider,"id":id,"name":id,"api":"openai-responses","baseUrl":" https://gateway.example/v1 ","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":4096,"maxTokens":1024})).expect("model")
}
#[tokio::test]
async fn source_auth_priority_headers_and_placeholder_matrix() {
    for (stored, pin, openai, expected, provenance) in [
        (true, None, "synthetic-store", Some("openai"), "store"),
        (
            false,
            Some("z-gateway"),
            "synthetic-store",
            Some("z-gateway"),
            "provider-config",
        ),
        (
            false,
            Some("missing"),
            "synthetic-store",
            Some("a-openai"),
            "provider-config",
        ),
        (
            true,
            None,
            "SK-SENTINEL-DO-NOT-LOG-2",
            Some("a-openai"),
            "provider-config",
        ),
    ] {
        let registry = Registry {
            stored,
            models: vec![
                model("z-gateway", "b"),
                model("a-openai", "b"),
                model("a-openai", "a"),
            ],
            keys: BTreeMap::from([
                ("openai".into(), openai.into()),
                ("z-gateway".into(), "synthetic-z".into()),
                ("a-openai".into(), "synthetic-a".into()),
            ]),
        };
        let env = pin
            .map(|pin| BTreeMap::from([("PI_IMAGE_GEN_PROVIDER".into(), pin.into())]))
            .unwrap_or_default();
        let ImageGenAuthResolution::Configured {
            provider_id,
            provenance: actual,
            headers,
            ..
        } = resolve_image_gen_auth(&registry, &env).await
        else {
            panic!("expected auth")
        };
        assert_eq!(provider_id.as_deref(), expected);
        assert_eq!(actual, provenance);
        assert_eq!(headers, BTreeMap::from([("kept".into(), " value ".into())]));
    }
}
#[tokio::test]
async fn environment_is_last_resort_and_sentinel_is_not_auth() {
    let registry = Registry {
        stored: false,
        models: Vec::new(),
        keys: BTreeMap::new(),
    };
    for key in ["", " ", "sk-sentinel-do-not-log-2"] {
        assert!(matches!(
            resolve_image_gen_auth(
                &registry,
                &BTreeMap::from([("OPENAI_API_KEY".into(), key.into())])
            )
            .await,
            ImageGenAuthResolution::None { .. }
        ));
    }
    assert!(
        matches!(resolve_image_gen_auth(&registry,&BTreeMap::from([("OPENAI_API_KEY".into()," synthetic-env ".into())])).await,ImageGenAuthResolution::Configured {api_key,provider_id:None,provenance:"env",..} if api_key=="synthetic-env")
    );
}

#[tokio::test]
async fn invalid_routes_never_borrow_credentials_from_another_model() {
    for invalid in ["base", "api", "key"] {
        let mut broken = model("a-openai", "a");
        if invalid == "base" {
            broken.base_url.clear();
        }
        if invalid == "api" {
            broken.api = "anthropic-messages".into();
        }
        let registry = Registry {
            stored: false,
            models: vec![broken, model("fallback", "b")],
            keys: BTreeMap::from([
                (
                    "a-openai".into(),
                    if invalid == "key" {
                        " ".into()
                    } else {
                        "synthetic-broken".into()
                    },
                ),
                ("fallback".into(), "synthetic-fallback".into()),
            ]),
        };
        let env = BTreeMap::from([
            ("PI_IMAGE_GEN_PROVIDER".into(), "a-openai".into()),
            ("OPENAI_API_KEY".into(), "synthetic-env".into()),
        ]);
        assert!(
            matches!(resolve_image_gen_auth(&registry,&env).await,ImageGenAuthResolution::Configured {provider_id:Some(provider),api_key,..} if provider=="fallback" && api_key=="synthetic-fallback")
        );
    }
}

struct HeadersOnlyRegistry;
impl ImageGenAuthRegistry for HeadersOnlyRegistry {
    fn stored_openai_is_api_key(&self) -> bool {
        true
    }
    fn get_all(&self) -> Vec<Model> {
        vec![model("headers-only", "a"), model("keyed", "a")]
    }
    fn get_provider_auth(&self, _: &str) -> AuthFuture<'_> {
        Box::pin(async { Err("synthetic unavailable".into()) })
    }
    fn get_api_key_and_headers<'a>(&'a self, model: &'a Model) -> AuthFuture<'a> {
        Box::pin(async move {
            Ok(Some(Credentials {
                api_key: (model.provider == "keyed").then(|| "synthetic-key".into()),
                headers: BTreeMap::from([("X-Route".into(), Some("route".into()))]),
                base_url: None,
            }))
        })
    }
}
#[tokio::test]
async fn headers_only_pin_falls_through_without_synthesizing_authorization() {
    let env = BTreeMap::from([("PI_IMAGE_GEN_PROVIDER".into(), "headers-only".into())]);
    let ImageGenAuthResolution::Configured {
        provider_id,
        headers,
        ..
    } = resolve_image_gen_auth(&HeadersOnlyRegistry, &env).await
    else {
        panic!("keyed gateway")
    };
    assert_eq!(provider_id.as_deref(), Some("keyed"));
    assert_eq!(
        headers,
        BTreeMap::from([("X-Route".into(), "route".into())])
    );
}

fn session_gateway() -> Model {
    serde_json::from_value(serde_json::json!({"provider":"my-gateway","id":"gpt-image-1","name":"gpt-image-1","api":"openai-responses","baseUrl":"https://gateway.example.test/v1","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":4096,"maxTokens":1024})).expect("gateway model")
}
fn session_call(provider: &str, session_id: &str) -> (String, Option<String>) {
    (provider.to_owned(), Some(session_id.to_owned()))
}

/// Records each gateway auth resolution as (provider, `Some(session id)` for the session-scoped
/// call or `None` for the session-less one).
#[derive(Default)]
struct SessionRegistry(std::sync::Mutex<Vec<(String, Option<String>)>>);
impl SessionRegistry {
    fn record(&self, model: &Model, session_id: Option<&str>) -> AuthFuture<'_> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((model.provider.clone(), session_id.map(str::to_owned)));
        Box::pin(async {
            Ok(Some(Credentials {
                api_key: Some("gateway-key".into()),
                headers: BTreeMap::new(),
                base_url: None,
            }))
        })
    }
}
impl ImageGenAuthRegistry for SessionRegistry {
    fn stored_openai_is_api_key(&self) -> bool {
        false
    }
    fn get_all(&self) -> Vec<Model> {
        vec![session_gateway()]
    }
    fn get_provider_auth(&self, _: &str) -> AuthFuture<'_> {
        Box::pin(async { Ok(None) })
    }
    fn get_api_key_and_headers<'a>(&'a self, model: &'a Model) -> AuthFuture<'a> {
        self.record(model, None)
    }
    fn get_api_key_and_headers_for_session<'a>(
        &'a self,
        model: &'a Model,
        session_id: &'a str,
    ) -> AuthFuture<'a> {
        self.record(model, Some(session_id))
    }
}

/// Upstream `auxiliary-auth-session-slot.test.ts` "image generation resolves a gateway's key for the
/// calling session" (senpi#3924).
#[tokio::test]
async fn image_generation_resolves_a_gateway_key_for_the_calling_session() {
    let registry = SessionRegistry::default();

    assert!(
        matches!(resolve_image_gen_auth_for_session(&registry,&BTreeMap::new(),Some("session-imagegen")).await,ImageGenAuthResolution::Configured {provider_id:Some(provider),api_key,..} if provider=="my-gateway" && api_key=="gateway-key")
    );
    assert_eq!(
        *registry
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        [session_call("my-gateway", "session-imagegen")]
    );
}

/// The host registry seen through an extension context: records each auth resolution as
/// (provider, `Some(session id)` or `None`).
#[derive(Default)]
struct SessionModelRegistry(std::sync::Mutex<Vec<(String, Option<String>)>>);
impl SessionModelRegistry {
    fn record(
        &self,
        model: &Model,
        session_id: Option<&str>,
    ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::ResolvedRequestAuth> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((model.provider.clone(), session_id.map(str::to_owned)));
        Box::pin(async {
            Ok(maho_ext_api::ResolvedRequestAuth {
                ambient: false,
                request_time_auth: false,
                auth: maho_ai::models::ProviderAuthResult {
                    api_key: Some("gateway-key".into()),
                    ..Default::default()
                },
                extra_body: None,
                upstream_model_id: None,
                service_tier: None,
                env: None,
            })
        })
    }
}
impl maho_ext_api::ModelRegistry for SessionModelRegistry {
    fn get_all(&self) -> Vec<Model> {
        vec![session_gateway()]
    }
    fn get_available(&self) -> Vec<Model> {
        self.get_all()
    }
    fn find(&self, _: &str, _: &str) -> Option<Model> {
        None
    }
    fn has_configured_auth(&self, _: &Model) -> bool {
        true
    }
    fn get_api_key_for_provider<'a>(
        &'a self,
        _: &'a str,
    ) -> maho_ext_api::ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
    fn get_stored_credential_type(
        &self,
        _: &str,
    ) -> Result<Option<maho_ai::auth::types::CredentialType>, maho_ext_api::ExtensionFailure> {
        Ok(None)
    }
    fn get_api_key_and_headers<'a>(
        &'a self,
        model: &'a Model,
    ) -> maho_ext_api::ExtensionFuture<'a, maho_ext_api::ResolvedRequestAuth> {
        self.record(model, None)
    }
    fn get_api_key_and_headers_for_session<'a>(
        &'a self,
        model: &'a Model,
        session_id: &'a str,
    ) -> maho_ext_api::ExtensionFuture<'a, maho_ext_api::ResolvedRequestAuth> {
        self.record(model, Some(session_id))
    }
}

/// senpi#3924 (imagegen index.ts / tool.ts, openai-image-gen index.ts): the context resolver used
/// by every builtin call site resolves the gateway's key for the context's own session.
#[tokio::test]
async fn context_auth_resolves_the_gateway_key_for_the_context_session() {
    let _state = crate::support::GlobalStateGuard::acquire(None).await;
    let registry = std::sync::Arc::new(SessionModelRegistry::default());
    let ctx = crate::support::context(std::path::Path::new("/tmp"), registry.clone());

    let resolution = resolve_context_image_gen_auth(&ctx)
        .await
        .expect("context auth");

    assert!(
        matches!(resolution,ImageGenAuthResolution::Configured {provider_id:Some(ref provider),ref api_key,..} if provider=="my-gateway" && api_key=="gateway-key")
    );
    assert_eq!(
        *registry
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        [session_call("my-gateway", "session")]
    );
}
