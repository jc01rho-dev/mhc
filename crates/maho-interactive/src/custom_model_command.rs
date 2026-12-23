use maho_ai::model::Model;
use maho_core::custom_model::{CustomModelOptions, CustomModelSelection, resolve_custom_model};
use maho_core::model_resolver::DEFAULT_MODEL_PER_PROVIDER;
use maho_core::virtual_models::is_virtual_model;

const USAGE: &str =
    "Use /model --custom provider/id[:effort] [--context-window tokens] for this session only.";
const MAX_SAFE_CONTEXT_WINDOW: u64 = 9_007_199_254_740_991;

/// Only an explicit request can create an unlisted ID. Never resolve it by substring or across
/// providers (senpi#8700).
pub fn custom_model_command(
    argument: &str,
    scoped_restricted: bool,
    models: &[Model],
) -> Option<Result<CustomModelSelection, String>> {
    let mut tokens = argument.split_whitespace();
    let flag = tokens.next()?;
    if flag != "--custom" {
        return None;
    }
    let reference = tokens.next();
    let option = tokens.next();
    let value = tokens.next();
    let has_extra = tokens.next().is_some();

    let Some(reference) = reference else {
        return Some(Err(USAGE.to_owned()));
    };
    let Some((provider_raw, id)) = reference.split_once('/') else {
        return Some(Err(USAGE.to_owned()));
    };
    if provider_raw.is_empty() || has_extra || option.is_some_and(|opt| opt != "--context-window") {
        return Some(Err(USAGE.to_owned()));
    }
    if id.is_empty()
        || id.starts_with(':')
        || id.split('/').any(str::is_empty)
        || id.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Some(Err(USAGE.to_owned()));
    }
    let context_window = if option.is_some() {
        let valid = value.and_then(|raw| {
            if raw.is_empty()
                || raw.starts_with('0')
                || !raw.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            raw.parse::<u64>()
                .ok()
                .filter(|&tokens| tokens <= MAX_SAFE_CONTEXT_WINDOW)
        });
        let Some(tokens) = valid else {
            return Some(Err(
                "The context window must be a positive whole number of tokens.".to_owned(),
            ));
        };
        Some(tokens)
    } else {
        None
    };
    if scoped_restricted {
        return Some(Err(
            "Custom IDs are unavailable while the model list is restricted.".to_owned(),
        ));
    }
    let provider = provider_raw.to_ascii_lowercase();
    let candidates: Vec<Model> = models
        .iter()
        .filter(|model| {
            model.provider.as_str().eq_ignore_ascii_case(&provider) && !is_virtual_model(&model.api)
        })
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Some(Err(format!(
            "No configured models for provider \"{provider}\". Check /model or /login."
        )));
    }
    let default_id = DEFAULT_MODEL_PER_PROVIDER
        .iter()
        .find(|(candidate_provider, _)| *candidate_provider == candidates[0].provider.as_str())
        .map(|(_, default_id)| *default_id);
    resolve_custom_model(
        &candidates,
        id,
        CustomModelOptions {
            default_id,
            cli_thinking: None,
            context_window,
        },
    )
    .map(Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::ModelThinkingLevel;

    fn sample_models() -> Vec<Model> {
        let mut base = maho_ai::providers::all::get_builtin_models("openai").remove(0);
        base.provider = "sampleproxy".into();
        base.id = "Team/base".into();
        base.name = "Team/base".into();
        base.context_window = 272_000;
        base.reasoning = false;

        let mut extended = base.clone();
        extended.id = "Team/new-extended".into();
        extended.name = "Team/new-extended".into();
        extended.context_window = 800_000;

        let mut tagged = base.clone();
        tagged.id = "Team/tag:high".into();
        tagged.name = "Team/tag:high".into();
        tagged.context_window = 300_000;

        vec![base, extended, tagged]
    }

    #[test]
    fn non_custom_argument_returns_none() {
        assert!(custom_model_command("sampleproxy/Team/new", false, &sample_models()).is_none());
    }

    #[test]
    fn restricted_model_list_rejects_custom_id() {
        let err = custom_model_command(
            "--custom sampleproxy/Team/new:medium",
            true,
            &sample_models(),
        )
        .expect("handled")
        .unwrap_err();
        assert_eq!(
            err,
            "Custom IDs are unavailable while the model list is restricted."
        );
    }

    #[test]
    fn rejects_invalid_context_window_counts() {
        let models = sample_models();
        for bad in ["0", "-2", "1.5", "272K", "9007199254740992", ""] {
            let arg = if bad.is_empty() {
                "--custom sampleproxy/Team/new --context-window".to_owned()
            } else {
                format!("--custom sampleproxy/Team/new --context-window {bad}")
            };
            let err = custom_model_command(&arg, false, &models)
                .expect("handled")
                .unwrap_err();
            assert_eq!(
                err, "The context window must be a positive whole number of tokens.",
                "input={bad}"
            );
        }
    }

    #[test]
    fn rejects_invalid_custom_selection_shapes_and_unknown_provider() {
        let models = sample_models();
        for bad in [
            "--custom",
            "--custom Team",
            "--custom sampleproxy/",
            "--custom /Team",
            "--custom sampleproxy/:high",
            "--custom sampleproxy/Team//new",
            "--custom sampleproxy/Team/new --default",
            "--custom sampleproxy/Team/new --context-window 200000 extra",
        ] {
            let err = custom_model_command(bad, false, &models)
                .expect("handled")
                .unwrap_err();
            assert_eq!(err, USAGE, "input={bad}");
        }
        let unknown = custom_model_command("--custom sampl/Team/new", false, &models)
            .expect("handled")
            .unwrap_err();
        assert_eq!(
            unknown,
            "No configured models for provider \"sampl\". Check /model or /login."
        );
    }

    #[test]
    fn selects_unlisted_id_with_effort_and_optional_context_window() {
        let models = sample_models();
        let inferred = custom_model_command("--custom sampleproxy/Team/new:high", false, &models)
            .expect("handled")
            .expect("selection");
        assert_eq!(inferred.model.id, "Team/new");
        assert_eq!(inferred.model.context_window, 272_000);
        assert!(inferred.model.reasoning);
        assert_eq!(inferred.thinking_level, Some(ModelThinkingLevel::High));
        assert!(inferred.window_inferred);

        let overridden = custom_model_command(
            "--custom sampleproxy/Team/new:high --context-window 450000",
            false,
            &models,
        )
        .expect("handled")
        .expect("selection");
        assert_eq!(overridden.model.context_window, 450_000);
        assert!(!overridden.window_inferred);
    }

    #[test]
    fn preserves_listed_literal_id_ending_in_effort_suffix() {
        let models = sample_models();
        let listed = custom_model_command("--custom sampleproxy/Team/tag:high", false, &models)
            .expect("handled")
            .expect("selection");
        assert_eq!(listed.model.id, "Team/tag:high");
        assert_eq!(listed.model.context_window, 300_000);
        assert_eq!(listed.thinking_level, None);
        assert!(!listed.window_inferred);
        assert_eq!(listed.warning, None);
    }
}
