use maho_codemode::completion::handler::{CompletionError, CompletionRequest, CompletionTier};
use maho_ext_api::ExtensionContext;

struct CompletionCancellation(maho_ai::utils::abort::AbortController);
impl Drop for CompletionCancellation {
    fn drop(&mut self) {
        self.0.abort(None);
    }
}

pub async fn complete(
    request: CompletionRequest,
    context: ExtensionContext,
) -> Result<serde_json::Value, CompletionError> {
    if context
        .signal
        .as_ref()
        .is_some_and(|signal| signal.is_aborted())
    {
        return Err(CompletionError("completion() request aborted.".into()));
    }
    if let Some(error) = context
        .session_manager
        .extension_context_actions()
        .map(|actions| actions.assert_active())
        .transpose()
        .err()
    {
        return Err(CompletionError(error.message));
    }
    let request = maho_codemode::completion::handler::normalize_request(request);
    let tier =
        maho_codemode::completion::handler::resolve_completion_tier(request.model.as_deref())?;
    let model = match tier {
        CompletionTier::Default => context.model.clone(),
        CompletionTier::Smol | CompletionTier::Slow => {
            let mut selected: Option<maho_ai::types::Model> = None;
            for model in context.model_registry.get_available() {
                let cost = model.cost.input + model.cost.output;
                if selected.as_ref().is_none_or(|current| match tier {
                    CompletionTier::Smol => cost < current.cost.input + current.cost.output,
                    CompletionTier::Slow => cost > current.cost.input + current.cost.output,
                    CompletionTier::Default => false,
                }) {
                    selected = Some(model);
                }
            }
            selected
        }
    }
    .ok_or_else(|| CompletionError("completion() has no model/credentials".into()))?;
    let resolution = context.model_registry.get_api_key_and_headers(&model);
    let auth = if let Some(signal) = &context.signal {
        tokio::select! {
            biased;
            () = signal.cancelled() => return Err(CompletionError("completion() request aborted.".into())),
            result = resolution => result,
        }
    } else { resolution.await }
        .map_err(|error| CompletionError(format!("completion() has no model/credentials: {}", error.message)))?;
    let api_key = auth
        .auth
        .api_key
        .ok_or_else(|| CompletionError("completion() has no model/credentials".into()))?;
    let mut request_model = model.clone();
    if let Some(id) = auth.upstream_model_id {
        request_model.id = id;
    }
    if let Some(url) = auth.auth.base_url {
        request_model.base_url = url;
    }
    request_model.service_tier = auth.service_tier.or(request_model.service_tier);
    let prompt = request.schema.as_ref().map_or_else(
        || request.prompt.clone(),
        |schema| {
            maho_codemode::bridges::schema_injection::inject_schema_instruction(
                &request.prompt,
                schema,
            )
        },
    );
    // A completion is a provider request of this session like any other: it passes the session's
    // before_provider_request and header handlers, so a handler that refuses a provider stops it here too (senpi#8465).
    let preparation = if context
        .session_manager
        .extension_context_actions()
        .is_some()
    {
        Some(
            context
                .prepare_provider_request(Vec::new())
                .await
                .map_err(|error| CompletionError(error.message))?,
        )
    } else {
        None
    };
    // The headers a handler sees: what the runtime will assemble from this model and its auth.
    let mut given_headers: maho_ai::types::ProviderHeaders = request_model
        .headers
        .iter()
        .flatten()
        .map(|(name, value)| (name.clone(), Some(value.clone())))
        .collect();
    for (name, value) in auth.auth.headers.iter().flatten() {
        given_headers.retain(|given, _| !given.eq_ignore_ascii_case(name));
        given_headers.insert(name.clone(), value.clone());
    }
    let transformed_headers = match preparation.as_ref() {
        Some(preparation) => Some(
            (preparation.transform_headers)(given_headers.clone())
                .await
                .map_err(|error| CompletionError(error.message))?,
        ),
        None => None,
    };
    // The runtime merges the provider's own headers back in, so one a handler removed would return
    // (senpi#9535): its final header stage applies the handler's result again. A header the handler never saw
    // stays as the runtime assembled it.
    let mut transforms = maho_ai::models::ModelsRequestTransforms::default();
    if let Some(final_headers) = transformed_headers.clone() {
        transforms.transform_headers = Some(std::sync::Arc::new(
            move |mut assembled: maho_ai::types::ProviderHeaders| {
                assembled.retain(|name, _| {
                    !given_headers
                        .keys()
                        .chain(final_headers.keys())
                        .any(|decided| decided.eq_ignore_ascii_case(name))
                });
                assembled.extend(final_headers.clone());
                Box::pin(async move { assembled })
                    as maho_ai::types::BoxFuture<'static, maho_ai::types::ProviderHeaders>
            },
        ));
    }
    let headers = transformed_headers.or(auth.auth.headers);
    let payload_transform = preparation.map(|preparation| preparation.transform_payload);
    let controller = maho_ai::utils::abort::AbortController::new();
    let _cancellation = CompletionCancellation(controller.clone());
    if context
        .signal
        .as_ref()
        .is_some_and(|signal| signal.is_aborted())
    {
        return Err(CompletionError("completion() request aborted.".into()));
    }
    let mut options = maho_ai::types::SimpleStreamOptions {
        stream: maho_ai::types::StreamOptions {
            request: maho_ai::types::ProviderRequestOptions {
                api_key: Some(api_key),
                headers,
                env: auth.env,
                signal: Some(controller.signal()),
                // senpi#9535: the session's cwd, as its own turns send it, for subprocess-backed providers.
                cwd: Some(context.cwd.to_string_lossy().into_owned()),
                ..Default::default()
            },
            extra_body: auth.extra_body,
            ..Default::default()
        },
        service_tier: auth.service_tier,
        ..Default::default()
    };
    if let Some(transform) = payload_transform {
        options.stream.request.async_on_payload =
            Some(std::sync::Arc::new(move |payload, model, _| {
                let transform = std::sync::Arc::clone(&transform);
                Box::pin(async move {
                    transform(payload, Some(model))
                        .await
                        .map(Some)
                        .map_err(|error| error.message)
                })
            }));
    }
    let stream = context
        .model_registry
        .stream_simple_with_transforms(
            &request_model,
            &maho_ai::types::Context {
                active_tool_names: None,
                system_prompt: Some(
                    request
                        .system
                        .unwrap_or_else(|| "You are a helpful assistant.".into()),
                ),
                messages: vec![maho_ai::types::Message::User(maho_ai::types::UserMessage {
                    content: maho_ai::types::UserContent::Blocks(vec![
                        maho_ai::types::ContentBlock::text(prompt),
                    ]),
                    timestamp: maho_ai::utils::diagnostics::now_ms(),
                    client_message_id: None,
                    client_turn_id: None,
                    details: None,
                    prompt_cache_breakpoint: None,
                })],
                tools: None,
            },
            Some(options),
            transforms,
        )
        .map_err(|error| CompletionError(error.message))?;
    let result = if let Some(signal) = context.signal {
        tokio::select! {
            biased;
            () = signal.cancelled() => { controller.abort(None); return Err(CompletionError("completion() request aborted.".into())); }
            result = stream.result() => result,
        }
    } else {
        stream.result().await
    };
    let message = result.map_err(|error| CompletionError(error.to_string()))?;
    maho_codemode::completion::handler::format_completion(
        &message,
        &model.provider,
        &model.id,
        request.schema.is_some(),
    )
}
