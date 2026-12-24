use std::sync::{Arc, Mutex};

#[tokio::test]
async fn configured_completion_callback_consumes_native_sdk_context() {
    let dir = tempfile::tempdir().expect("isolated SDK");
    let cwd = dir.path().to_string_lossy().into_owned();
    // senpi test/suite/harness.ts:124-175: an API-registry faux stream with the provider registered over it
    // and a configured key; a native faux base would resolve its own `{ auth: {} }` (faux.ts:798) instead.
    let provider = maho_ai::compat::register_faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            api: Some("codemode-services-faux".into()),
            tokens_per_second: Some(0.0),
            models: Some(
                ["first", "second"]
                    .map(|id| maho_ai::providers::faux::FauxModelDefinition {
                        id: id.into(),
                        cost: Some(maho_ai::types::ModelCost {
                            input: 1.0,
                            output: 2.0,
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .to_vec(),
            ),
            ..Default::default()
        },
    )
    .expect("registered faux API");
    provider.set_responses(
        (0..3)
            .map(|_| {
                maho_ai::providers::faux::faux_assistant_message(
                    "native completion",
                    Default::default(),
                )
                .into()
            })
            .collect(),
    );
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    runtime
        .register_provider(
            "faux",
            maho_core::provider_composer::ProviderConfigInput {
                config: maho_core::model_config_schema::ModelsJsonProvider {
                    api_key: Some("fixture-key".into()),
                    api: Some(provider.api.clone()),
                    base_url: Some(provider.models[0].base_url.clone()),
                    models: Some(
                        provider
                            .models
                            .iter()
                            .map(|model| maho_core::model_config_schema::ModelsJsonModel {
                                id: model.id.clone(),
                                name: Some(model.name.clone()),
                                reasoning: Some(model.reasoning),
                                input: Some(model.input.clone()),
                                cost: Some(model.cost.clone()),
                                context_window: Some(model.context_window as f64),
                                max_tokens: Some(model.max_tokens as f64),
                                ..Default::default()
                            })
                            .collect(),
                    ),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("configured provider");
    let captured = Arc::new(Mutex::new(None));
    let observed = captured.clone();
    let factory = maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: "completion-context".into(),
        source_info: Default::default(),
        factory: Arc::new(move |api| {
            let observed = observed.clone();
            api.on(
                maho_ext_api::EventKind::SessionStart,
                Arc::new(move |_, context| {
                    *observed.lock().expect("context") = Some(context.clone());
                    Box::pin(async { Ok(maho_ext_api::EventResult::None) })
                }),
            );
            Box::pin(async { Ok(()) })
        }),
    };
    let model = runtime.get_model("faux", "second").expect("model");
    let session = maho_core::sdk::create_agent_session(maho_core::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(dir.path().join("agent").to_string_lossy().into_owned()),
        model: Some(model.clone()),
        model_runtime: Some(runtime),
        extension_factories: vec![factory],
        tools: Some(Vec::new()),
        session_manager: Some(maho_core::session_manager::SessionManager::in_memory(
            &cwd, None, None,
        )),
        ..Default::default()
    })
    .await
    .expect("native SDK")
    .session;
    let context = captured
        .lock()
        .expect("context")
        .take()
        .expect("registered context");
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut results = Vec::new();
        for tier in [None, Some("smol"), Some("slow")] {
            results.push(
                maho_cli::cli::codemode_services::complete(
                    maho_codemode::completion::handler::CompletionRequest {
                        prompt: "fixture".into(),
                        model: tier.map(str::to_owned),
                        system: None,
                        schema: None,
                        opts: None,
                    },
                    context.clone(),
                )
                .await?,
            );
        }
        let mut aborted_context = context.clone();
        let signal = maho_ext_api::AbortSignal::default();
        signal.abort();
        aborted_context.signal = Some(signal);
        assert!(
            maho_cli::cli::codemode_services::complete(
                maho_codemode::completion::handler::CompletionRequest {
                    prompt: "aborted fixture".into(),
                    model: None,
                    system: None,
                    schema: None,
                    opts: None
                },
                aborted_context
            )
            .await
            .is_err()
        );
        Ok::<_, maho_codemode::completion::handler::CompletionError>(results)
    })
    .await;
    session.dispose().await;
    let result = result
        .expect("bounded completion")
        .expect("configured completion");
    assert_eq!(result[0]["text"], "native completion");
    assert_eq!(
        result[0]["details"]["model"],
        format!("{}/{}", model.provider, model.id)
    );
    for response in &result[1..] {
        assert_eq!(response["text"], "native completion");
        assert_eq!(
            response["details"]["model"], "faux/first",
            "cost ties retain registry order"
        );
    }
}

type SentRequests = Arc<
    Mutex<
        Vec<(
            String,
            Option<std::collections::BTreeMap<String, Option<String>>>,
            Option<String>,
        )>,
    >,
>;

/// A provider API whose stream runs the request's payload hook before it sends, like the real
/// adapters, and records what it would have sent.
struct HookedApi {
    sent: SentRequests,
}
impl maho_ai::types::ProviderStreams for HookedApi {
    fn stream(
        &self,
        model: &maho_ai::types::Model,
        context: &maho_ai::types::Context,
        options: Option<maho_ai::types::StreamOptions>,
    ) -> maho_ai::utils::event_stream::AssistantMessageEventStream {
        self.stream_simple(
            model,
            context,
            options.map(|stream| maho_ai::types::SimpleStreamOptions {
                stream,
                ..Default::default()
            }),
        )
    }
    fn stream_simple(
        &self,
        model: &maho_ai::types::Model,
        _context: &maho_ai::types::Context,
        options: Option<maho_ai::types::SimpleStreamOptions>,
    ) -> maho_ai::utils::event_stream::AssistantMessageEventStream {
        let sent = self.sent.clone();
        let model = model.clone();
        let options = options.unwrap_or_default();
        let stream = maho_ai::utils::event_stream::create_assistant_message_event_stream();
        let sink = stream.clone();
        tokio::spawn(async move {
            let payload = serde_json::json!({"model": model.id});
            if let Err(error) = options
                .stream
                .request
                .apply_payload_hook(&payload, &model, None)
                .await
            {
                sink.fail(maho_ai::utils::event_stream::StreamError::new(error));
                return;
            }
            sent.lock().expect("sent requests").push((
                model.id.clone(),
                options.stream.request.headers.clone(),
                options.stream.request.cwd.clone(),
            ));
            let message = maho_ai::providers::faux::faux_assistant_message(
                "answered by the provider",
                Default::default(),
            );
            sink.push(maho_ai::types::AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: message.clone(),
            });
            sink.end(Some(message));
        });
        stream
    }
}

struct HookHarness {
    context: maho_ext_api::ExtensionContext,
    sent: SentRequests,
    seen: Arc<Mutex<Vec<String>>>,
    provider: String,
    session: maho_core::agent_session::AgentSession,
    _dir: tempfile::TempDir,
}

async fn hooked_session(tag: &str, refuse: bool) -> HookHarness {
    hooked_session_with_provider_header(tag, refuse, false).await
}

/// `remove_provider_header`: the provider's own config carries `x-provider`, and a `before_provider_headers`
/// handler removes it, as senpi#9535's regression covers.
async fn hooked_session_with_provider_header(
    tag: &str,
    refuse: bool,
    remove_provider_header: bool,
) -> HookHarness {
    let dir = tempfile::tempdir().expect("isolated SDK");
    let cwd = dir.path().to_string_lossy().into_owned();
    let api = format!("codemode-hook-api-{tag}");
    let provider = format!("faux-{tag}");
    let sent = Arc::new(Mutex::new(Vec::new()));
    let streams = Arc::new(HookedApi { sent: sent.clone() });
    maho_ai::api_registry::register_api_provider_with_options(
        &api,
        streams.clone(),
        Some("codemode-hook-fixture"),
        maho_ai::api_registry::RegisterApiProviderOptions {
            survives_clear: true,
        },
    )
    .expect("registered test api");
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    runtime
        .register_provider(
            &provider,
            maho_core::provider_composer::ProviderConfigInput {
                config: maho_core::model_config_schema::ModelsJsonProvider {
                    api_key: Some(maho_core::config_reference_resolver::ConfigValue::String(
                        "fixture-key".into(),
                    )),
                    api: Some(api),
                    base_url: Some("https://example.invalid/v1".into()),
                    headers: remove_provider_header.then(|| {
                        std::collections::BTreeMap::from(
                            [("x-provider", "configured"), ("x-keep", "stay")].map(
                                |(name, value)| {
                                    (
                                        name.to_owned(),
                                        maho_core::config_reference_resolver::ConfigValue::String(
                                            value.into(),
                                        ),
                                    )
                                },
                            ),
                        )
                    }),
                    models: Some(vec![maho_core::model_config_schema::ModelsJsonModel {
                        id: "second".into(),
                        name: Some("second".into()),
                        reasoning: Some(false),
                        input: Some(vec![maho_ai::types::InputModality::Text]),
                        cost: Some(maho_ai::types::ModelCost {
                            input: 1.0,
                            output: 2.0,
                            ..Default::default()
                        }),
                        context_window: Some(128_000.0),
                        max_tokens: Some(4_096.0),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("configured provider");
    let mut model = runtime.get_model(&provider, "second").expect("model");
    if remove_provider_header {
        model.headers = Some([("x-model".to_owned(), "own".to_owned())].into());
    }
    let captured = Arc::new(Mutex::new(None));
    let observed = captured.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_handler = seen.clone();
    let factory = maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: format!("codemode-provider-refusal-{tag}"),
        source_info: Default::default(),
        factory: Arc::new(move |api| {
            let observed = observed.clone();
            let seen = seen_handler.clone();
            api.on(
                maho_ext_api::EventKind::SessionStart,
                Arc::new(move |_, context| {
                    *observed.lock().expect("context") = Some(context.clone());
                    Box::pin(async { Ok(maho_ext_api::EventResult::None) })
                }),
            );
            api.on(
                maho_ext_api::EventKind::BeforeProviderRequest,
                Arc::new(move |event, _| {
                    let seen = seen.clone();
                    Box::pin(async move {
                        let maho_ext_api::ExtensionEvent::BeforeProviderRequest { model, .. } =
                            event
                        else {
                            panic!("payload event");
                        };
                        seen.lock().expect("seen models").push(
                            model
                                .as_ref()
                                .map(|model| format!("{}/{}", model.provider, model.id))
                                .unwrap_or_default(),
                        );
                        if refuse {
                            return Err(maho_ext_api::ExtensionFailure::from(
                                maho_ext_api::ProviderRequestRefusedError::new(
                                    "provider not allowed",
                                ),
                            ));
                        }
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
            api.on(
                maho_ext_api::EventKind::BeforeProviderHeaders,
                Arc::new(move |event, _| {
                    Box::pin(async move {
                        let maho_ext_api::ExtensionEvent::BeforeProviderHeaders { headers } = event
                        else {
                            panic!("headers event");
                        };
                        if remove_provider_header {
                            assert_eq!(
                                headers.remove("x-provider"),
                                Some(Some("configured".into())),
                                "the handler sees the provider's header"
                            );
                        }
                        headers.insert("x-prepared".into(), Some("1".into()));
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
            Box::pin(async { Ok(()) })
        }),
    };
    let session = maho_core::sdk::create_agent_session(maho_core::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(dir.path().join("agent").to_string_lossy().into_owned()),
        model: Some(model),
        model_runtime: Some(runtime),
        extension_factories: vec![factory],
        tools: Some(Vec::new()),
        session_manager: Some(maho_core::session_manager::SessionManager::in_memory(
            &cwd, None, None,
        )),
        ..Default::default()
    })
    .await
    .expect("native SDK")
    .session;
    let context = captured
        .lock()
        .expect("context")
        .take()
        .expect("registered context");
    HookHarness {
        context,
        sent,
        seen,
        provider,
        session,
        _dir: dir,
    }
}

fn completion_request() -> maho_codemode::completion::handler::CompletionRequest {
    maho_codemode::completion::handler::CompletionRequest {
        prompt: "hi".into(),
        model: None,
        system: None,
        schema: None,
        opts: None,
    }
}

// senpi#8465 (omo#16403 LEAD read F1): completion() from an eval cell is a provider request like any other, so it
// passes the session's before_provider_request handlers, and a handler that refuses it stops it.
#[tokio::test]
async fn completion_refusal_stops_the_request_and_sees_its_model() {
    let harness = hooked_session("refusal", true).await;
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        maho_cli::cli::codemode_services::complete(completion_request(), harness.context.clone()),
    )
    .await
    .expect("bounded completion")
    .expect_err("the refusal stops the request");
    assert!(error.0.contains("provider not allowed"), "{}", error.0);
    assert_eq!(
        harness.seen.lock().expect("seen models").as_slice(),
        [format!("{}/second", harness.provider)]
    );
    assert!(
        harness.sent.lock().expect("sent requests").is_empty(),
        "a refused request never reaches the provider"
    );
    harness.session.dispose().await;
}

#[tokio::test]
async fn completion_request_headers_pass_the_session_header_transform() {
    let harness = hooked_session("headers", false).await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        maho_cli::cli::codemode_services::complete(completion_request(), harness.context.clone()),
    )
    .await
    .expect("bounded completion")
    .expect("completion completes");
    assert_eq!(result["text"], "answered by the provider");
    let sent = harness.sent.lock().expect("sent requests").clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "second");
    assert_eq!(
        sent[0]
            .1
            .as_ref()
            .and_then(|headers| headers.get("x-prepared"))
            .and_then(|value| value.as_deref()),
        Some("1")
    );
    assert_eq!(
        harness.seen.lock().expect("seen models").as_slice(),
        [format!("{}/second", harness.provider)]
    );
    harness.session.dispose().await;
}

// senpi#9535: the runtime merges the provider's own headers back in, so completion() hands it the header map
// its `before_provider_headers` handler produced as the runtime's last header stage.
#[tokio::test]
async fn completion_does_not_restore_a_header_the_session_transform_removed() {
    let harness = hooked_session_with_provider_header("removed-header", false, true).await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        maho_cli::cli::codemode_services::complete(completion_request(), harness.context.clone()),
    )
    .await
    .expect("bounded completion")
    .expect("completion completes");
    assert_eq!(result["text"], "answered by the provider");
    let sent = harness.sent.lock().expect("sent requests").clone();
    assert_eq!(sent.len(), 1);
    let headers = sent[0].1.clone().expect("headers recorded");
    assert_eq!(
        headers.get("x-prepared").and_then(|value| value.as_deref()),
        Some("1")
    );
    assert_eq!(
        headers.get("x-provider"),
        None,
        "a removed header must not return from the provider config: {headers:?}"
    );
    for (name, value) in [("x-keep", "stay"), ("x-model", "own")] {
        assert_eq!(
            headers.get(name).and_then(|value| value.as_deref()),
            Some(value),
            "a header the handler left alone stays: {headers:?}"
        );
    }
    harness.session.dispose().await;
}

// senpi#9535: completion() sends the session's cwd, as the session's own turns do, for subprocess-backed providers.
#[tokio::test]
async fn completion_sends_the_session_cwd() {
    let harness = hooked_session("cwd", false).await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        maho_cli::cli::codemode_services::complete(completion_request(), harness.context.clone()),
    )
    .await
    .expect("bounded completion")
    .expect("completion completes");
    assert_eq!(result["text"], "answered by the provider");
    let sent = harness.sent.lock().expect("sent requests").clone();
    assert_eq!(sent.len(), 1);
    let expected = harness.context.cwd.to_string_lossy().into_owned();
    assert_eq!(sent[0].2.as_deref(), Some(expected.as_str()));
    harness.session.dispose().await;
}
