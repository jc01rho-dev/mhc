use maho_codemode::completion::handler::*;
use serde_json::json;

#[test]
fn opts_override_only_typed_strings_and_present_schema() {
    let request = normalize_request(CompletionRequest {
        prompt: "p".into(),
        model: Some("default".into()),
        system: Some("base".into()),
        schema: None,
        opts: Some(json!({"model":"slow","system":false,"schema":null})),
    });
    assert_eq!(request.model.as_deref(), Some("slow"));
    assert_eq!(request.system.as_deref(), Some("base"));
    assert_eq!(request.schema, Some(json!(null)));
}
#[test]
fn tier_validation() {
    assert_eq!(
        resolve_completion_tier(None).unwrap(),
        CompletionTier::Default
    );
    assert_eq!(
        resolve_completion_tier(Some("smol")).unwrap(),
        CompletionTier::Smol
    );
    assert_eq!(
        resolve_completion_tier(Some("slow")).unwrap(),
        CompletionTier::Slow
    );
    assert!(resolve_completion_tier(Some("provider/model")).is_err());
}

#[test]
fn tier_cost_selection_preserves_registry_ties_and_current_default() {
    let model = |id: &str, input: f64, output: f64| {
        serde_json::from_value::<maho_ai::model::Model>(json!({"id":id,"name":id,"api":"openai-responses","provider":"openai","baseUrl":"https://example.invalid","reasoning":false,"input":["text"],"cost":{"input":input,"output":output,"cacheRead":0,"cacheWrite":0},"contextWindow":1000,"maxTokens":100})).expect("valid model")
    };
    let current = model("current", 20.0, 20.0);
    let available = vec![
        model("first", 1.0, 2.0),
        model("tied", 2.0, 1.0),
        model("expensive", 4.0, 5.0),
    ];
    assert_eq!(
        resolve_requested_model(CompletionTier::Default, Some(&current), &available, &[])
            .unwrap()
            .id,
        "current"
    );
    assert_eq!(
        resolve_requested_model(CompletionTier::Smol, None, &available, &[])
            .unwrap()
            .id,
        "first"
    );
    assert_eq!(
        resolve_requested_model(CompletionTier::Slow, None, &available, &[])
            .unwrap()
            .id,
        "expensive"
    );
    assert!(resolve_requested_model(CompletionTier::Slow, None, &[], &[]).is_err());
}

fn priced_model(id: &str, cost: f64) -> maho_ai::model::Model {
    serde_json::from_value::<maho_ai::model::Model>(json!({"id":id,"name":id,"api":"openai-responses","provider":"openai","baseUrl":"https://example.invalid","reasoning":false,"input":["text"],"cost":{"input":cost,"output":cost,"cacheRead":0,"cacheWrite":0},"contextWindow":1000,"maxTokens":100})).expect("valid model")
}

fn scoped(model: &maho_ai::model::Model) -> maho_ext_api::ScopedModel {
    maho_ext_api::ScopedModel {
        model: model.clone(),
        thinking_level: None,
        service_tier: None,
    }
}

// senpi#8620: a session narrowed with --models or enabledModels keeps completion()'s tiers inside its scope.
#[test]
fn smol_and_slow_tiers_stay_inside_the_session_scope() {
    let cheap = priced_model("cheap-model", 0.1);
    let middle = priced_model("middle-model", 1.0);
    let expensive = priced_model("expensive-model", 10.0);
    // Scoped but absent from `available`, so it carries no credentials.
    let keyless = priced_model("keyless-model", 0.01);
    let available = [expensive.clone(), cheap.clone(), middle.clone()];

    let pick = |tier: CompletionTier, scope: &[maho_ext_api::ScopedModel]| {
        resolve_requested_model(tier, None, &available, scope)
            .unwrap()
            .id
    };
    let no_scope: &[maho_ext_api::ScopedModel] = &[];
    assert_eq!(pick(CompletionTier::Smol, no_scope), "cheap-model");
    assert_eq!(pick(CompletionTier::Slow, no_scope), "expensive-model");
    assert_eq!(
        pick(CompletionTier::Smol, &[scoped(&middle), scoped(&expensive)]),
        "middle-model"
    );
    assert_eq!(
        pick(CompletionTier::Slow, &[scoped(&cheap), scoped(&middle)]),
        "middle-model"
    );
    assert_eq!(
        pick(
            CompletionTier::Smol,
            &[scoped(&keyless), scoped(&expensive)]
        ),
        "expensive-model"
    );
}

#[test]
fn a_scoped_model_without_credentials_is_never_picked() {
    let expensive = priced_model("expensive-model", 10.0);
    let keyless = priced_model("keyless-model", 0.01);
    let available = [expensive.clone()];
    let scope = [scoped(&keyless), scoped(&expensive)];

    for tier in [CompletionTier::Smol, CompletionTier::Slow] {
        assert_eq!(
            resolve_requested_model(tier, None, &available, &scope)
                .unwrap()
                .id,
            "expensive-model"
        );
    }
}

#[test]
fn empty_usable_set_names_the_scope_in_the_error() {
    let keyless = priced_model("keyless-model", 0.01);
    let scope = [scoped(&keyless)];

    for tier in [CompletionTier::Smol, CompletionTier::Slow] {
        let scoped_error = resolve_requested_model(tier, None, &[], &scope).unwrap_err();
        let unscoped_error = resolve_requested_model(tier, None, &[], &[]).unwrap_err();
        assert!(scoped_error.0.contains("scope"), "{scoped_error}");
        assert!(!unscoped_error.0.contains("scope"), "{unscoped_error}");
    }
}

fn message(text: &str) -> maho_ai::types::AssistantMessage {
    use maho_ai::types::*;
    AssistantMessage {
        credential_served_recently: None,
        timing: None,
        failure_source: None,
        thinking_level: None,
        provider_diagnostic: None,
        content: vec![ContentBlock::text(text)],
        api: "fake-api".into(),
        provider: "fake".into(),
        model: "test".into(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        diagnostics: None,
        prompt_cache_breakpoint: None,
        prompt_cache_diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        stop_details: None,
        deferred: None,
        error_message: None,
        error_cause: None,
        abort_source: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 0,
    }
}

#[test]
fn plain_completion_joins_text_and_reports_selected_model() {
    let mut response = message("first");
    response
        .content
        .push(maho_ai::types::ContentBlock::text("second"));
    assert_eq!(
        format_completion(&response, "provider", "chosen", false).unwrap(),
        json!({"text":"first\nsecond","details":{"model":"provider/chosen","structured":false}})
    );
}

#[test]
fn structured_json_and_parse_error_are_values() {
    assert_eq!(
        format_completion(&message("null"), "p", "m", true).unwrap()["value"],
        json!(null)
    );
    assert!(
        format_completion(&message("not json"), "p", "m", true).unwrap()["value"]["parseError"]
            .is_string()
    );
}

#[test]
fn error_abort_and_empty_output_fail() {
    let mut response = message("ignored");
    response.stop_reason = maho_ai::types::StopReason::Error;
    response.error_message = Some("provider rejected".into());
    assert_eq!(
        format_completion(&response, "p", "m", false).unwrap_err().0,
        "provider rejected"
    );
    response.stop_reason = maho_ai::types::StopReason::Aborted;
    assert!(format_completion(&response, "p", "m", false).is_err());
    assert!(format_completion(&message(""), "p", "m", false).is_err());
}
