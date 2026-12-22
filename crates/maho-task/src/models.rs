//! Model choice for a delegated task: an explicit model, a configured category or the agent's own
//! models, resolved with `maho_model_select::resolve_delegate_model` (spec model-selection §5.4).
use crate::agents::AgentDefinition;
use maho_config::allowed_providers::{
    allowed_providers, allowed_providers_refusal, is_provider_allowed,
};
use maho_model_select::{
    DelegateChoice, DelegateInput, normalize_reasoning, parse_variant, resolve_delegate_model,
};
use serde_json::Value;

/// Thinking levels the child CLI accepts (`--thinking`).
pub const THINKING_LEVELS: &[&str] = &[
    "off",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "persistent",
];

/// What the caller asked for.
#[derive(Clone, Debug, Default)]
pub struct ModelRequest<'a> {
    pub explicit_model: Option<&'a str>,
    pub category: Option<&'a str>,
}

/// Inputs that do not come from the call.
#[derive(Clone, Debug, Default)]
pub struct ModelContext<'a> {
    /// The harness configuration view (`maho_config::load_native(..).view`).
    pub view: Option<&'a Value>,
    /// `provider/id` of every model with usable credentials (empty = unknown).
    pub available: &'a [String],
    /// `provider/id` of the delegating session's model.
    pub parent_model: Option<&'a str>,
}

/// The model a child runs on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelChoice {
    /// `provider/id` (or a bare id); `None` lets the child use its own default.
    pub model: Option<String>,
    pub thinking: Option<String>,
    /// Text appended to the child's system prompt (category `prompt_append`).
    pub prompt_append: Option<String>,
    /// Tools the category disables (`tools: { name: false }`).
    pub disabled_tools: Vec<String>,
    /// How the model was chosen (`explicit`, `category:<name>`, `agent`, `fallback`, `parent`).
    pub source: String,
    /// The candidates a first run may be re-routed to when its provider cannot authenticate
    /// (task.md Delta D4); `None` for an explicit or parent-only choice.
    pub fallback: Option<FallbackPlan>,
}

/// The inputs of a category's or agent's model choice, kept so a first run that fails with a
/// credential failure can be resolved again without the failing provider (task.md Delta D4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FallbackPlan {
    /// The category's or agent's model references, in order.
    pub models: Vec<String>,
    /// The parent session's model (the last candidate).
    pub parent_model: Option<String>,
    /// `provider/id` of every model with usable credentials.
    pub available: Vec<String>,
    /// Reasoning level configured for the choice.
    pub reasoning: Option<String>,
    /// Reasoning a designated model carries itself, `(model, level)`: a category `models` or
    /// `fallback_models` entry's own `reasoning`. A fallback onto that model runs at its own
    /// level (omo #12182).
    pub rung_reasoning: Vec<(String, String)>,
}

impl FallbackPlan {
    /// The reasoning `model` carries itself.
    fn reasoning_of(&self, model: &str) -> Option<&str> {
        reasoning_in(&self.rung_reasoning, model)
    }
}

/// The reasoning `model` carries itself in a `(model, level)` list.
fn reasoning_in<'a>(rungs: &'a [(String, String)], model: &str) -> Option<&'a str> {
    rungs
        .iter()
        .find(|(candidate, _)| candidate == model)
        .map(|(_, level)| level.as_str())
}

/// The provider part of `provider/id` (`None` for a bare id).
fn provider_part(model: &str) -> Option<&str> {
    crate::credentials::split_model(model).map(|(provider, _)| provider)
}

/// Resolves `plan` again without the candidates on a `dropped_providers` provider and the
/// `dropped_models` themselves (same rules as [`choose_model`]). The parent session's model is a
/// candidate only `with_parent` (a credential failure, task.md Delta D4); a refusal scoped to one
/// model walks the designated chain alone (omo #11355). `(model, thinking)` or `None` when no
/// candidate remains; the thinking is the chosen model's own reasoning when it carries one.
pub fn resolve_without(
    plan: &FallbackPlan,
    dropped_providers: &[String],
    dropped_models: &[String],
    with_parent: bool,
) -> Option<(String, Option<String>)> {
    resolve_without_allowed(plan, dropped_providers, dropped_models, with_parent, None)
}

/// Like [`resolve_without`], additionally holding every candidate (and the parent fallback) to a
/// live `task.allowedProviders` list when `allowed` is `Some` (omo #16403). Variant suffixes on
/// configured rungs (e.g. `a/one:high`) are stripped when comparing against `dropped_models` so
/// refusing the resolved base model advances past that rung.
pub fn resolve_without_allowed(
    plan: &FallbackPlan,
    dropped_providers: &[String],
    dropped_models: &[String],
    with_parent: bool,
    allowed: Option<&[String]>,
) -> Option<(String, Option<String>)> {
    let normalized_dropped: Vec<String> = dropped_models
        .iter()
        .map(|model| parse_variant(model).0)
        .collect();
    let keep = |model: &String| {
        let base = parse_variant(model).0;
        provider_part(&base).is_none_or(|p| !dropped_providers.iter().any(|d| d == p))
            && !normalized_dropped.contains(&base)
            && allowed.is_none_or(|list| is_provider_allowed(&base, Some(list)))
    };
    let mut models: Vec<String> = plan.models.iter().filter(|m| keep(m)).cloned().collect();
    let parent = plan.parent_model.clone().filter(|m| with_parent && keep(m));
    if models.is_empty() && parent.is_none() {
        return None;
    }
    if let Some(parent) = &parent
        && !models.is_empty()
        && !models.contains(parent)
    {
        models.push(parent.clone());
    }
    let mut models = models.into_iter();
    let input = DelegateInput {
        user_model: models.next(),
        user_fallbacks: models.collect(),
        available: plan.available.clone(),
        system_default: parent.clone(),
        has_model_cache: !plan.available.is_empty(),
        ..DelegateInput::default()
    };
    match resolve_delegate_model(&input) {
        DelegateChoice::Resolved(resolved) if keep(&resolved.model) => {
            let thinking = thinking_of(plan.reasoning_of(&resolved.model))
                .or(thinking_of(resolved.variant.as_deref()))
                .or(thinking_of(plan.reasoning.as_deref()));
            Some((resolved.model, thinking))
        }
        DelegateChoice::Resolved(_) => None,
        DelegateChoice::Deferred | DelegateChoice::None => parent.map(|model| {
            let thinking =
                thinking_of(plan.reasoning_of(&model)).or(thinking_of(plan.reasoning.as_deref()));
            (model, thinking)
        }),
    }
}

/// Names of the configured, enabled categories.
pub fn category_names(view: Option<&Value>) -> Vec<String> {
    view.and_then(|view| view.get("categories"))
        .and_then(Value::as_object)
        .map(|categories| {
            categories
                .iter()
                .filter(|(_, fields)| fields.get("disable") != Some(&Value::Bool(true)))
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// A configured category's description, for the tool description.
pub fn category_description(view: Option<&Value>, name: &str) -> Option<String> {
    view?
        .get("categories")?
        .get(name)?
        .get("description")?
        .as_str()
        .map(str::to_owned)
}

fn thinking_of(value: Option<&str>) -> Option<String> {
    let level = normalize_reasoning(value?)?;
    THINKING_LEVELS.contains(&level.as_str()).then_some(level)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => vec![text.trim().to_owned()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("model").and_then(Value::as_str))
            })
            .map(|text| text.trim().to_owned())
            .collect(),
        _ => Vec::new(),
    }
    .into_iter()
    .filter(|text| !text.is_empty())
    .collect()
}

/// Mapping of one category definition (§5.4): `models` first entry + rest, else `model` +
/// `fallback_models`. Reasoning comes from the selected entry ([`entry_reasonings`]), then the
/// category's `reasoning`, then legacy `reasoningEffort`/`variant`.
fn category_input(fields: &Value) -> (Option<String>, Vec<String>) {
    let entries = fields.get("models").and_then(Value::as_array);
    if let Some(entries) = entries.filter(|entries| !entries.is_empty()) {
        let models = string_list(Some(&Value::Array(entries.clone())));
        let mut models = models.into_iter();
        return (models.next(), models.collect());
    }
    (
        fields
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned),
        string_list(fields.get("fallback_models")),
    )
}

/// `(model, reasoning)` of every entry of a category definition that carries its own `reasoning`
/// (the `models` entries, else the `fallback_models` entries).
fn entry_reasonings(fields: &Value) -> Vec<(String, String)> {
    let entries = fields
        .get("models")
        .and_then(Value::as_array)
        .filter(|entries| !entries.is_empty())
        .or_else(|| fields.get("fallback_models").and_then(Value::as_array));
    entries
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let model = entry.get("model")?.as_str()?.trim();
            let level = entry.get("reasoning")?.as_str()?;
            (!model.is_empty()).then(|| (model.to_owned(), level.to_owned()))
        })
        .collect()
}

/// Agent model references usable here: `@role` selectors (an oh-my-pi convention) are skipped.
fn usable(models: &[String]) -> Vec<String> {
    models
        .iter()
        .filter(|model| !model.starts_with('@'))
        .cloned()
        .collect()
}

/// Chooses the model, thinking level and category extras for one task.
///
/// Models matching `exclude_models` are never chosen. Under `task.allowedProviders` (omo #16403)
/// the chosen model and every fallback candidate are on a listed provider; an unlisted explicit
/// model, a chain with no listed model and an empty list are refused.
///
/// # Errors
/// An unknown or disabled category (the message lists the configured ones), or no model allowed
/// by `task.allowedProviders`.
pub fn choose_model(
    agent: &AgentDefinition,
    request: &ModelRequest<'_>,
    context: &ModelContext<'_>,
) -> Result<ModelChoice, String> {
    let Some(allowed) = allowed_providers(context.view) else {
        return choose_within(agent, request, context, None);
    };
    let listed = Some(allowed.as_slice());
    let choice = choose_within(agent, request, context, listed)?;
    match choice.model.as_deref() {
        Some(model) if is_provider_allowed(model, listed) => Ok(choice),
        Some(model) => Err(allowed_providers_refusal(model, &allowed)),
        None => {
            // Nothing listed is left: name the route the child would otherwise have taken.
            let route = choose_within(agent, request, context, None)
                .ok()
                .and_then(|choice| choice.model)
                .filter(|model| !is_provider_allowed(model, listed))
                .unwrap_or_default();
            Err(allowed_providers_refusal(&route, &allowed))
        }
    }
}

/// [`choose_model`] with the candidates held to `allowed` (`task.allowedProviders`): an unlisted
/// provider is skipped like one without a login, and an unlisted explicit model is refused.
fn choose_within(
    agent: &AgentDefinition,
    request: &ModelRequest<'_>,
    context: &ModelContext<'_>,
    allowed: Option<&[String]>,
) -> Result<ModelChoice, String> {
    let requested_parent = context.parent_model.filter(|p| !p.trim().is_empty());
    let parent = requested_parent.filter(|p| is_provider_allowed(p, allowed));
    let mut choice = ModelChoice::default();
    let mut input = DelegateInput {
        available: context.available.to_vec(),
        system_default: parent.map(str::to_owned),
        has_model_cache: !context.available.is_empty(),
        ..DelegateInput::default()
    };
    let mut reasoning = None;
    let mut rung_reasoning: Vec<(String, String)> = Vec::new();
    if let Some(model) = request.explicit_model.filter(|m| !m.trim().is_empty()) {
        if let Some(list) = allowed
            && !is_provider_allowed(model, allowed)
        {
            return Err(allowed_providers_refusal(model, list));
        }
        input.user_model = Some(model.trim().to_owned());
        choice.source = "explicit".into();
    } else if let Some(category) = request.category.filter(|c| !c.trim().is_empty()) {
        let category = category.trim();
        let fields = context
            .view
            .and_then(|view| view.get("categories"))
            .and_then(|categories| categories.get(category))
            .filter(|fields| fields.get("disable") != Some(&Value::Bool(true)));
        let Some(fields) = fields else {
            let known = category_names(context.view);
            return Err(if known.is_empty() {
                format!(
                    "Unknown category \"{category}\": no categories are configured (`categories` in omo.jsonc)"
                )
            } else {
                format!(
                    "Unknown category \"{category}\". Configured categories: {}",
                    known.join(", ")
                )
            });
        };
        let (user_model, fallbacks) = category_input(fields);
        let mut models: Vec<String> = user_model.into_iter().chain(fallbacks).collect();
        models.retain(|model| is_provider_allowed(model, allowed));
        let mut models = models.into_iter();
        rung_reasoning = entry_reasonings(fields);
        input.user_model = models.next();
        input.user_fallbacks = models.collect();
        reasoning = fields
            .get("reasoning")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                ["reasoningEffort", "variant"]
                    .iter()
                    .find_map(|key| fields.get(key).and_then(Value::as_str))
                    .map(str::to_owned)
            });
        choice.prompt_append = fields
            .get("prompt_append")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(Value::Object(tools)) = fields.get("tools") {
            choice.disabled_tools = tools
                .iter()
                .filter(|(_, enabled)| **enabled == Value::Bool(false))
                .map(|(name, _)| name.clone())
                .collect();
        }
        choice.source = format!("category:{category}");
    } else {
        let mut models = usable(&agent.models)
            .into_iter()
            .filter(|model| is_provider_allowed(model, allowed));
        input.user_model = models.next();
        input.user_fallbacks = models.collect();
        choice.source = if input.user_model.is_some() {
            "agent".into()
        } else {
            "parent".into()
        };
    }
    // The agent's own level outranks the category's default and every entry's own level
    // (including `:variant` suffixes on non-explicit category/agent rungs): the gate
    // reviewer runs at high (omo e08804d330 gate-reviewer `variant`).
    if agent.thinking_level.is_some() {
        reasoning.clone_from(&agent.thinking_level);
        rung_reasoning.clear();
        if choice.source != "explicit" {
            input.user_model = input.user_model.map(|model| parse_variant(&model).0);
            input.user_fallbacks = input
                .user_fallbacks
                .into_iter()
                .map(|model| parse_variant(&model).0)
                .collect();
        }
    }
    let rerouted = choice.source != "explicit" && input.user_model.is_some();
    if rerouted {
        let models: Vec<String> = input
            .user_model
            .iter()
            .chain(&input.user_fallbacks)
            .cloned()
            .collect();
        // The parent session's model is the last candidate of a category or agent choice.
        if let Some(parent) = parent
            && input.user_model.as_deref() != Some(parent)
            && !input.user_fallbacks.iter().any(|m| m == parent)
        {
            input.user_fallbacks.push(parent.to_owned());
        }
        choice.fallback = Some(FallbackPlan {
            models,
            parent_model: parent.map(str::to_owned),
            available: context.available.to_vec(),
            reasoning: reasoning.clone(),
            rung_reasoning: rung_reasoning.clone(),
        });
    }
    let resolved = resolve_delegate_model(&input);
    match resolved {
        DelegateChoice::Resolved(resolved) => {
            if resolved.from_fallback {
                choice.source = format!("{} (fallback)", choice.source);
            }
            choice.thinking = thinking_of(reasoning_in(&rung_reasoning, &resolved.model))
                .or(thinking_of(resolved.variant.as_deref()))
                .or(thinking_of(reasoning.as_deref()));
            choice.model = Some(resolved.model);
        }
        DelegateChoice::Deferred | DelegateChoice::None => {
            if let Some(parent) = parent {
                choice.model = Some(parent.to_owned());
                choice.thinking = thinking_of(reasoning.as_deref());
                choice.source = "parent".into();
                choice.fallback = None;
            } else if allowed.is_some()
                && let Some(model) = input.user_model.clone()
            {
                // Never fall back to an unlisted parent: the first remaining candidate runs,
                // preserving its configured source, fallback plan, and rung reasoning.
                let (base, variant) = parse_variant(&model);
                choice.thinking = thinking_of(reasoning_in(&rung_reasoning, &base))
                    .or(thinking_of(variant.as_deref()))
                    .or(thinking_of(reasoning.as_deref()));
                choice.model = Some(base);
            } else {
                choice.model = None;
                choice.thinking = thinking_of(reasoning.as_deref());
                choice.source = "parent".into();
                choice.fallback = None;
            }
        }
    }
    Ok(choice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::bundled_agents;
    use serde_json::json;

    fn task_agent() -> AgentDefinition {
        bundled_agents().remove(0)
    }

    #[test]
    fn parent_model_without_preferences() {
        let choice = choose_model(
            &task_agent(),
            &ModelRequest::default(),
            &ModelContext {
                parent_model: Some("p/main"),
                ..ModelContext::default()
            },
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("p/main"));
        assert_eq!(choice.source, "parent");
    }

    #[test]
    fn explicit_model_wins() {
        let choice = choose_model(
            &task_agent(),
            &ModelRequest {
                explicit_model: Some("x/y"),
                category: Some("ignored"),
            },
            &ModelContext::default(),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("x/y"));
        assert_eq!(choice.source, "explicit");
    }

    #[test]
    fn category_models_fallback_and_extras() {
        let view = json!({"categories": {
            "fast": {"models": [{"model": "a/one", "reasoning": "low"}, "b/two"],
                     "prompt_append": "Be quick.", "tools": {"bash": false, "read": true}},
            "off": {"model": "c/three", "disable": true}
        }});
        let available = vec!["b/two".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &ModelRequest {
                category: Some("fast"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                available: &available,
                parent_model: Some("p/main"),
            },
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("b/two"));
        assert_eq!(
            choice.thinking, None,
            "b/two carries no level, and the first entry's is not the category's"
        );
        assert_eq!(choice.prompt_append.as_deref(), Some("Be quick."));
        assert_eq!(choice.disabled_tools, ["bash"]);
        assert_eq!(choice.source, "category:fast (fallback)");
        let error = choose_model(
            &task_agent(),
            &ModelRequest {
                category: Some("off"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                ..ModelContext::default()
            },
        )
        .expect_err("disabled");
        assert!(error.contains("Configured categories: fast"), "{error}");
        assert_eq!(category_names(Some(&view)), ["fast"]);
    }

    /// workflow-dag.md Delta D1 test 1 / task.md Delta D4: the parent model is the last candidate.
    #[test]
    fn parent_model_is_the_last_candidate() {
        let view = json!({"categories": {"c": {"models": ["x/unavailable"]}}});
        let available = vec!["p/main".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &ModelRequest {
                category: Some("c"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                available: &available,
                parent_model: Some("p/main"),
            },
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("p/main"));
        let plan = choice.fallback.expect("plan");
        assert_eq!(plan.models, ["x/unavailable"]);
        assert_eq!(plan.parent_model.as_deref(), Some("p/main"));
        let explicit = choose_model(
            &task_agent(),
            &ModelRequest {
                explicit_model: Some("m/x"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                available: &available,
                parent_model: Some("p/main"),
            },
        )
        .expect("choice");
        assert_eq!(explicit.model.as_deref(), Some("m/x"));
        assert_eq!(explicit.fallback, None);
    }

    /// task.md Delta D4: candidates on a dropped provider are skipped.
    #[test]
    fn resolve_without_dropped_providers() {
        let plan = FallbackPlan {
            models: vec!["a/one".into(), "b/two".into(), "c/three".into()],
            parent_model: None,
            available: vec!["a/one".into(), "b/two".into(), "c/three".into()],
            reasoning: None,
            rung_reasoning: Vec::new(),
        };
        assert_eq!(
            resolve_without(&plan, &["a".into()], &[], true)
                .map(|c| c.0)
                .as_deref(),
            Some("b/two")
        );
        assert_eq!(
            resolve_without(&plan, &["a".into(), "b".into()], &[], true)
                .map(|c| c.0)
                .as_deref(),
            Some("c/three")
        );
        assert_eq!(
            resolve_without(&plan, &["a".into(), "b".into(), "c".into()], &[], true),
            None
        );
        let same = FallbackPlan {
            models: vec!["a/one".into(), "a/two".into()],
            ..plan.clone()
        };
        assert_eq!(resolve_without(&same, &["a".into()], &[], true), None);
        let with_parent = FallbackPlan {
            parent_model: Some("p/main".into()),
            available: vec!["p/main".into()],
            ..same
        };
        assert_eq!(
            resolve_without(&with_parent, &["a".into()], &[], true)
                .map(|c| c.0)
                .as_deref(),
            Some("p/main")
        );
        // A refusal scoped to one model never moves to the parent session's model.
        assert_eq!(
            resolve_without(&with_parent, &["a".into()], &[], false),
            None
        );
    }

    fn by_category<'a>(
        view: &'a Value,
        available: &'a [String],
        parent: Option<&'a str>,
    ) -> ModelContext<'a> {
        ModelContext {
            view: Some(view),
            available,
            parent_model: parent,
        }
    }

    fn category_request() -> ModelRequest<'static> {
        ModelRequest {
            category: Some("c"),
            ..ModelRequest::default()
        }
    }

    /// omo #11355 / #12182: a model-scoped refusal drops that one model, so a same-provider
    /// sibling takes over, and the next rung runs at its own configured reasoning.
    #[test]
    fn fallback_moves_to_the_next_rung_with_its_own_reasoning() {
        let view = json!({"categories": {"c": {
            "models": [
                {"model": "a/one", "reasoning": "high"},
                {"model": "a/two", "reasoning": "low"},
                "b/three"
            ],
            "reasoning": "medium"
        }}});
        let available: Vec<String> = ["a/one", "a/two", "b/three"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, None),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("a/one"));
        assert_eq!(choice.thinking.as_deref(), Some("high"));
        let plan = choice.fallback.expect("plan");
        assert_eq!(
            resolve_without(&plan, &[], &["a/one".into()], false),
            Some(("a/two".into(), Some("low".into())))
        );
        // A rung without its own level keeps the category's default, not the first rung's.
        assert_eq!(
            resolve_without(&plan, &[], &["a/one".into(), "a/two".into()], false),
            Some(("b/three".into(), Some("medium".into())))
        );
        assert_eq!(
            resolve_without(
                &plan,
                &[],
                &["a/one".into(), "a/two".into(), "b/three".into()],
                false
            ),
            None
        );
        // The first choice already runs a rung at its own level when an earlier one is missing.
        let only_two = vec!["a/two".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &only_two, None),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("a/two"));
        assert_eq!(choice.thinking.as_deref(), Some("low"));
    }

    fn agent(name: &str) -> AgentDefinition {
        bundled_agents()
            .into_iter()
            .find(|agent| agent.name == name)
            .expect("bundled agent")
    }

    fn category(name: &str) -> ModelRequest<'_> {
        ModelRequest {
            category: Some(name),
            ..ModelRequest::default()
        }
    }

    /// omo e08804d330: the gate reviewer runs `deep` at its own high level, on the first choice
    /// and on every fallback rung, over the category's and the rungs' own levels. This crate has
    /// no built-in categories, so the configured `deep` category carries upstream's built-in
    /// default level (`medium`) itself.
    #[test]
    fn the_gate_reviewer_runs_deep_at_its_own_level() {
        let view = json!({"categories": {"deep": {
            "models": [{"model": "u/m", "reasoning": "low"}, "v/n"],
            "reasoning": "medium"
        }}});
        let context = ModelContext {
            view: Some(&view),
            available: &[],
            parent_model: Some("p/main"),
        };
        let reviewer = agent("gate-reviewer");
        assert!(!reviewer.read_only);
        let choice = choose_model(&reviewer, &category("deep"), &context).expect("choice");
        assert_eq!(choice.model.as_deref(), Some("u/m"));
        assert_eq!(choice.thinking.as_deref(), Some("high"));
        let plan = choice.fallback.expect("plan");
        assert_eq!(
            resolve_without(&plan, &[], &["u/m".into()], false),
            Some(("v/n".into(), Some("high".into())))
        );
        let worker = choose_model(&task_agent(), &category("deep"), &context).expect("choice");
        assert_eq!(worker.thinking.as_deref(), Some("low"));
        let plan = worker.fallback.expect("plan");
        assert_eq!(
            resolve_without(&plan, &[], &["u/m".into()], false),
            Some(("v/n".into(), Some("medium".into())))
        );
    }

    #[test]
    fn agent_models_skip_role_selectors() {
        let mut agent = task_agent();
        agent.models = vec!["@smol".into(), "m/agent".into()];
        agent.thinking_level = Some("high".into());
        let choice = choose_model(&agent, &ModelRequest::default(), &ModelContext::default())
            .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("m/agent"));
        assert_eq!(choice.thinking.as_deref(), Some("high"));
        assert_eq!(choice.source, "agent");
    }

    /// omo #16403: an unlisted provider is skipped and kept out of the fallback plan.
    #[test]
    fn allowed_providers_filter_the_model_and_every_fallback() {
        let view = json!({
            "categories": {"c": {"models": ["x/a", "y/b", "z/c"]}},
            "task": {"allowedProviders": ["y", "z"]}
        });
        let available: Vec<String> = ["x/a", "y/b", "z/c", "p/main"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("p/main")),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("y/b"));
        let plan = choice.fallback.expect("plan");
        assert_eq!(plan.models, ["y/b", "z/c"]);
        assert_eq!(
            plan.parent_model, None,
            "the unlisted parent is no candidate"
        );
    }

    /// omo #16403: an unlisted explicit model, a chain with nothing listed and an empty list are
    /// refused with the provider, the model and the setting named.
    #[test]
    fn allowed_providers_refuse_what_they_do_not_list() {
        let view = json!({"task": {"allowedProviders": ["y"]}});
        let error = choose_model(
            &task_agent(),
            &ModelRequest {
                explicit_model: Some("x/b"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                ..ModelContext::default()
            },
        )
        .expect_err("unlisted explicit model");
        assert_eq!(
            error,
            allowed_providers_refusal("x/b", &["y".to_owned()]),
            "{error}"
        );
        let mut view = json!({
            "categories": {"c": {"models": ["x/a"]}},
            "task": {"allowedProviders": ["y"]}
        });
        let available = vec!["x/a".to_owned(), "p/main".to_owned()];
        let error = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("p/main")),
        )
        .expect_err("nothing listed");
        assert!(error.contains("task.allowedProviders"), "{error}");
        assert!(error.contains("\"x/a\""), "{error}");
        view["task"] = json!({"allowedProviders": []});
        let error = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("p/main")),
        )
        .expect_err("an empty list allows none");
        assert!(error.contains("no provider"), "{error}");
    }

    #[test]
    fn resolve_without_skips_dropped_model_even_when_rung_carries_variant() {
        let plan = FallbackPlan {
            models: vec!["a/one:high".into(), "b/two".into()],
            parent_model: None,
            available: vec!["a/one".into(), "b/two".into()],
            reasoning: None,
            rung_reasoning: Vec::new(),
        };
        assert_eq!(
            resolve_without(&plan, &[], &["a/one".into()], false),
            Some(("b/two".into(), None))
        );
    }

    #[test]
    fn resolve_without_allowed_skips_unlisted_providers_and_unlisted_parent() {
        let plan = FallbackPlan {
            models: vec!["a/one".into(), "b/two".into(), "c/three".into()],
            parent_model: Some("p/main".into()),
            available: vec![
                "a/one".into(),
                "b/two".into(),
                "c/three".into(),
                "p/main".into(),
            ],
            reasoning: None,
            rung_reasoning: Vec::new(),
        };
        assert_eq!(
            resolve_without_allowed(&plan, &["a".into()], &[], true, Some(&["c".into()])),
            Some(("c/three".into(), None))
        );
        assert_eq!(
            resolve_without_allowed(
                &plan,
                &["a".into(), "c".into()],
                &[],
                true,
                Some(&["c".into()]),
            ),
            None,
            "unlisted parent must not be chosen as fallback"
        );
    }

    #[test]
    fn deferred_allowed_candidate_keeps_source_fallback_and_rung_reasoning() {
        let view = json!({
            "categories": {
                "c": {
                    "models": [
                        {"model": "y/b", "reasoning": "high"},
                        "z/c"
                    ]
                }
            },
            "task": {"allowedProviders": ["y", "z"]}
        });
        // Cache is non-empty but contains neither listed candidate -> Deferred branch.
        let available = vec!["x/a".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("p/main")),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("y/b"));
        assert_eq!(choice.source, "category:c");
        assert_eq!(choice.thinking.as_deref(), Some("high"));
        assert!(
            choice.fallback.is_some(),
            "fallback plan should be preserved for the remaining listed candidate"
        );
    }

    #[test]
    fn agent_thinking_level_outranks_category_variant_suffix_on_initial_and_fallback_but_not_explicit()
     {
        let mut agent = task_agent();
        agent.thinking_level = Some("high".into());
        let view = json!({
            "categories": {
                "c": {"models": ["a/one:low", "b/two:minimal"]}
            }
        });
        let available = vec!["a/one".to_owned(), "b/two".to_owned()];
        let choice = choose_model(
            &agent,
            &ModelRequest {
                category: Some("c"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                available: &available,
                parent_model: Some("p/main"),
            },
        )
        .expect("category choice");
        assert_eq!(choice.model.as_deref(), Some("a/one"));
        assert_eq!(choice.thinking.as_deref(), Some("high"));
        let plan = choice.fallback.as_ref().expect("fallback plan");
        assert_eq!(
            resolve_without(plan, &["a".into()], &[], false),
            Some(("b/two".into(), Some("high".into()))),
            "fallback reroute must keep the agent's thinking level over a rung's :variant suffix"
        );

        let explicit = choose_model(
            &agent,
            &ModelRequest {
                explicit_model: Some("a/one:low"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                available: &available,
                parent_model: Some("p/main"),
            },
        )
        .expect("explicit choice");
        assert_eq!(explicit.model.as_deref(), Some("a/one"));
        assert_eq!(
            explicit.thinking.as_deref(),
            Some("low"),
            "an explicit model's :variant suffix stays honored"
        );
    }
}
