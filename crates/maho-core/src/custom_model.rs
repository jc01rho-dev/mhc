use maho_ai::model::Model;
use maho_ai::types::ModelThinkingLevel;

#[derive(Clone, Debug, PartialEq)]
pub struct CustomModelSelection {
    pub model: Model,
    pub thinking_level: Option<ModelThinkingLevel>,
    pub warning: Option<String>,
    /// True when `context_window` was inherited from a provider's base model rather than listed
    /// or supplied explicitly.
    pub window_inferred: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CustomModelOptions<'a> {
    pub default_id: Option<&'a str>,
    pub cli_thinking: Option<ModelThinkingLevel>,
    pub context_window: Option<u64>,
}

/// A provider's own catalog is the only source of defaults for an unlisted ID (senpi#8700).
pub fn resolve_custom_model(
    candidates: &[Model],
    pattern: &str,
    options: CustomModelOptions<'_>,
) -> Option<CustomModelSelection> {
    let exact = candidates.iter().find(|model| model.id == pattern);
    let (id, thinking_level) = if exact.is_none()
        && options.cli_thinking.is_none()
        && let Some((prefix, suffix)) = pattern.rsplit_once(':')
        && !prefix.is_empty()
        && let Some(level) = ModelThinkingLevel::parse(suffix)
    {
        (prefix, Some(level))
    } else {
        (pattern, None)
    };
    let listed = exact.or_else(|| candidates.iter().find(|model| model.id == id));
    if let Some(listed) = listed {
        let mut model = listed.clone();
        if let Some(context_window) = options.context_window {
            model.context_window = context_window;
        }
        return Some(CustomModelSelection {
            model,
            thinking_level,
            warning: None,
            window_inferred: false,
        });
    }

    let base = options
        .default_id
        .and_then(|default_id| candidates.iter().find(|model| model.id == default_id))
        .or_else(|| candidates.first())?;
    let requested = options.cli_thinking.or(thinking_level);
    let mut model = base.clone();
    model.id = id.to_owned();
    model.name = id.to_owned();
    // A listed alias's wire ID belongs to that alias, never to the newly requested model.
    model.upstream_model_id = None;
    if requested.is_some_and(|level| level != ModelThinkingLevel::Off) {
        model.reasoning = true;
    }
    if let Some(context_window) = options.context_window {
        model.context_window = context_window;
    }
    let window_inferred = options.context_window.is_none();
    let estimate = if window_inferred {
        format!(
            " Context window estimated at {} tokens from {}. Set contextWindow for this ID in models.json to override it.",
            model.context_window, base.id
        )
    } else {
        String::new()
    };
    let warning = format!(
        "Model \"{id}\" not found for provider \"{}\". Using custom model id.{estimate}",
        base.provider
    );
    Some(CustomModelSelection {
        model,
        thinking_level,
        warning: Some(warning),
        window_inferred,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_model(provider: &str, id: &str, context_window: u64, reasoning: bool) -> Model {
        let mut model = maho_ai::providers::all::get_builtin_models("openai").remove(0);
        model.provider = provider.into();
        model.id = id.into();
        model.name = id.into();
        model.context_window = context_window;
        model.reasoning = reasoning;
        model.upstream_model_id = Some("wire-alias".into());
        model
    }

    #[test]
    fn unlisted_id_inherits_default_clears_upstream_id_and_marks_inferred_window() {
        let candidates = vec![
            sample_model("sampleproxy", "Team/base", 272_000, false),
            sample_model("sampleproxy", "Team/new-extended", 800_000, true),
        ];
        let selection = resolve_custom_model(
            &candidates,
            "Team/gpt-6.3-astra:medium",
            CustomModelOptions::default(),
        )
        .expect("custom selection");
        assert_eq!(selection.model.id, "Team/gpt-6.3-astra");
        assert_eq!(selection.model.name, "Team/gpt-6.3-astra");
        assert_eq!(selection.model.upstream_model_id, None);
        assert!(selection.model.reasoning);
        assert_eq!(selection.model.context_window, 272_000);
        assert_eq!(selection.thinking_level, Some(ModelThinkingLevel::Medium));
        assert!(selection.window_inferred);
        let warning = selection.warning.expect("warning");
        assert!(warning.contains("272000"));
        assert!(warning.contains("contextWindow"));
    }

    #[test]
    fn explicit_context_window_clears_inferred_marker_and_estimate_warning() {
        let candidates = vec![sample_model("sampleproxy", "Team/base", 272_000, false)];
        let selection = resolve_custom_model(
            &candidates,
            "Team/new:high",
            CustomModelOptions {
                context_window: Some(450_000),
                ..Default::default()
            },
        )
        .expect("custom selection");
        assert_eq!(selection.model.context_window, 450_000);
        assert!(!selection.window_inferred);
        assert_eq!(selection.thinking_level, Some(ModelThinkingLevel::High));
        let warning = selection.warning.expect("warning");
        assert!(!warning.contains("estimated"));
    }

    #[test]
    fn preserves_listed_literal_id_ending_in_recognized_effort() {
        let candidates = vec![
            sample_model("sampleproxy", "Team/base", 272_000, false),
            sample_model("sampleproxy", "Team/tag:high", 300_000, false),
        ];
        let selection =
            resolve_custom_model(&candidates, "Team/tag:high", CustomModelOptions::default())
                .expect("listed selection");
        assert_eq!(selection.model.id, "Team/tag:high");
        assert_eq!(selection.model.context_window, 300_000);
        assert_eq!(selection.thinking_level, None);
        assert!(!selection.window_inferred);
        assert_eq!(selection.warning, None);
    }

    #[test]
    fn prefers_default_id_when_present_in_candidates() {
        let candidates = vec![
            sample_model("sampleproxy", "first", 100_000, false),
            sample_model("sampleproxy", "preferred", 250_000, false),
        ];
        let selection = resolve_custom_model(
            &candidates,
            "unlisted",
            CustomModelOptions {
                default_id: Some("preferred"),
                ..Default::default()
            },
        )
        .expect("custom selection");
        assert_eq!(selection.model.context_window, 250_000);
        assert!(selection.warning.expect("warning").contains("preferred"));
    }
}
