//! Agent resolution against the host model registry (`agents/resolve-agent.ts`,
//! `agents/agent-model-registry.ts`).

use std::collections::BTreeSet;
use std::sync::Arc;

use omo_config_core::{MODELS_DISTRIBUTION_ROUND_ROBIN, ModelDistributor};

use super::builtin::{agent_fallback_chain, builtin_agent};
use super::types::{AgentDefinition, AgentModelEntry, agent_model_candidates};
use crate::category::ModelSelectionSource;
use crate::delegate_adapter::{
    DelegateFallbackEntry, DelegateModelResolutionInput, DelegateModelResolutionResult,
    resolve_model_for_delegate_task, warm_cache_deps,
};
use crate::host::{
    ParsedModel, SenpiModelRegistry, parse_available_models, parse_model, parse_registry_model,
};
use crate::model_chain::{
    BuildModelChainOptions, ChainRungCandidateOptions, RuntimeModelChain,
    build_runtime_model_chain, chain_rung_candidates,
};
use crate::model_exclusion::without_kept_out_models;
use crate::state::{ResolvedModelRecord, ResolvedModelSource};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveAgentOptions {
    pub model_override: Option<String>,
    /// `omoConfig.exclude_models`: the registry is filtered through it before any candidate is read.
    pub exclude_models: Option<Vec<String>>,
    pub omo_config: Option<serde_json::Value>,
    /// The spawn planner's distributor (omo #11905); unset for reads, which never advance it.
    pub distribute_models: Option<Arc<ModelDistributor>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentExecutionMode {
    InProcess,
    Process,
}

/// The persona fields a resolved agent carries into its child spec.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentPersona {
    pub agent_type: String,
    pub instructions: Option<String>,
    /// Literal allow rules only (no wildcards, no command-scoped patterns).
    pub tool_allowlist: Option<Vec<String>>,
    /// The definition's `disallowed_tools`, carried through to the child's tool exclusion.
    pub tool_denylist: Option<Vec<String>>,
    pub agent_execution_mode: Option<AgentExecutionMode>,
    pub allowed_subagents: Option<Vec<String>>,
    pub max_depth: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedAgent {
    pub agent: String,
    pub model: String,
    /// `User` when the model came from omo.json (the agent's own model/models, a user category it
    /// runs through) or a call-site pin (omo #14025).
    pub model_source: ModelSelectionSource,
    pub requested_model: Option<ResolvedModelRecord>,
    pub fallback_models: Option<Vec<ResolvedModelRecord>>,
    pub resolved_model: Option<ResolvedModelRecord>,
    pub available_agents: Vec<String>,
    pub persona: AgentPersona,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentResolutionResult {
    Resolved(Box<ResolvedAgent>),
    NotFound {
        agent: String,
        available_agents: Vec<String>,
    },
    ModelUnavailable {
        agent: String,
        attempted_model: Option<String>,
        available_agents: Vec<String>,
        /// The builtin chain this machine could not serve, and the chain providers it has not
        /// connected: carried so the spawn refusal can name every model instead of one "attempted" id.
        attempted_chain: Option<Vec<DelegateFallbackEntry>>,
        missing_providers: Option<Vec<String>>,
    },
}

fn find_exact_agent_model(
    candidate: &str,
    registry: &dyn SenpiModelRegistry,
) -> Option<ParsedModel> {
    let expected = parse_model(candidate)?;
    let found = registry.find(&expected.provider, &expected.model_id)?;
    let parsed = parse_registry_model(&found, Some(&expected))?;
    Some(ParsedModel {
        provider: parsed.provider,
        model_id: parsed.model_id,
    })
}

/// Resolves `name` from `agents`: an override wins outright; otherwise every configured candidate
/// is gated on the auth-filtered available set (so keyless catalog entries fall through), then
/// the builtin fallback chain takes over.
pub fn resolve_agent(
    name: &str,
    agents: &[(String, AgentDefinition)],
    registry: Option<&dyn SenpiModelRegistry>,
    options: &ResolveAgentOptions,
) -> AgentResolutionResult {
    // `exclude_models` filters the registry before any candidate is read, so an excluded model never
    // resolves even when the machine holds credentials for it.
    let excluded = options
        .exclude_models
        .clone()
        .or_else(|| {
            options
                .omo_config
                .as_ref()
                .and_then(crate::category::exclude_model_patterns)
        })
        .unwrap_or_default();
    let block_fable = options.omo_config.as_ref().map_or_else(
        maho_ai::model_execution_gate::fable_blocked,
        maho_ai::model_execution_gate::fable_blocked_in,
    );
    let filtered;
    let registry = match registry {
        Some(inner) if !excluded.is_empty() || block_fable => {
            filtered = without_kept_out_models(inner, excluded, block_fable);
            Some(&filtered as &dyn SenpiModelRegistry)
        }
        other => other,
    };
    let config = options
        .omo_config
        .clone()
        .unwrap_or_else(|| serde_json::json!({}));
    let mut available_agents: Vec<String> = agents
        .iter()
        .filter(|(_, definition)| definition.disable != Some(true))
        .map(|(agent_name, _)| agent_name.clone())
        .collect();
    available_agents.sort();
    let definition = agents
        .iter()
        .find(|(agent_name, _)| agent_name == name)
        .map(|(_, definition)| definition)
        .filter(|definition| definition.disable != Some(true));
    let Some(definition) = definition else {
        return AgentResolutionResult::NotFound {
            agent: name.to_string(),
            available_agents,
        };
    };

    let persona = agent_persona(name, definition);
    if let Some(model) = &options.model_override {
        return AgentResolutionResult::Resolved(Box::new(ResolvedAgent {
            agent: name.to_string(),
            model: model.clone(),
            model_source: ModelSelectionSource::User,
            requested_model: None,
            fallback_models: None,
            resolved_model: None,
            available_agents,
            persona,
        }));
    }

    let fallback_chain = agent_fallback_chain(name);
    let Some(registry) = registry else {
        let attempted_model = definition
            .model
            .clone()
            .or_else(|| {
                definition
                    .models
                    .as_ref()
                    .and_then(|models| models.first())
                    .map(|entry| entry.model().to_string())
            })
            .or_else(|| {
                let head = fallback_chain?.first()?;
                let provider = head.providers.first()?;
                Some(format!("{provider}/{}", head.model))
            });
        return AgentResolutionResult::ModelUnavailable {
            agent: name.to_string(),
            attempted_model,
            available_agents,
            attempted_chain: fallback_chain.map(<[DelegateFallbackEntry]>::to_vec),
            missing_providers: None,
        };
    };

    let available_models: Option<BTreeSet<String>> = registry
        .get_available()
        .ok()
        .and_then(|models| parse_available_models(&models))
        .map(|models| models.into_iter().collect());
    let resolve = |found: ParsedModel,
                   model_source: ModelSelectionSource,
                   variant: Option<String>,
                   reasoning_effort: Option<String>,
                   chain: RuntimeModelChain,
                   available_agents: Vec<String>| {
        let mut record =
            ResolvedModelRecord::new(ResolvedModelSource::Agent, &found.provider, &found.model_id);
        record.reasoning = reasoning_effort.clone().or_else(|| variant.clone());
        record.variant = variant;
        record.reasoning_effort = reasoning_effort;
        AgentResolutionResult::Resolved(Box::new(ResolvedAgent {
            agent: name.to_string(),
            model: record.display.clone(),
            model_source,
            requested_model: chain.requested_model,
            fallback_models: chain.fallback_models,
            resolved_model: Some(record),
            available_agents,
            persona: persona.clone(),
        }))
    };

    let mut attempted_model = None;
    let entries: Option<&[AgentModelEntry]> = definition.models.as_deref();
    let has_models = entries.is_some_and(|entries| !entries.is_empty());
    let distribution = definition.models_distribution.as_deref();
    // A round-robin agent rotates over `models` alone: its single `model` is no candidate then.
    let primary = if has_models && distribution == Some(MODELS_DISTRIBUTION_ROUND_ROBIN) {
        None
    } else {
        definition.model.as_deref()
    };
    let configured_models = agent_model_candidates(
        primary,
        entries,
        definition.variant.as_deref(),
        definition.reasoning_effort.as_deref(),
    );
    let direct_models = match &options.distribute_models {
        Some(distributor) if has_models => {
            distributor.distribute(&format!("agent:{name}"), &configured_models, distribution)
        }
        _ => configured_models,
    };
    // A builtin agent still on its own builtin model/models is omo's; an omo.json override or an
    // omo.json-only agent is the user's.
    let direct_source = match builtin_agent(name) {
        Some(builtin)
            if definition.model == builtin.model && definition.models == builtin.models =>
        {
            ModelSelectionSource::Builtin
        }
        _ => ModelSelectionSource::User,
    };
    for candidate in &direct_models {
        attempted_model = Some(candidate.model.clone());
        let Some(found) = find_exact_agent_model(&candidate.model, registry) else {
            continue;
        };
        if let Some(available) = &available_models
            && !available.contains(&format!("{}/{}", found.provider, found.model_id))
        {
            continue;
        }
        let chain = build_runtime_model_chain(&BuildModelChainOptions {
            candidates: direct_models.clone(),
            selected_model: &candidate.model,
            available_models: available_models.as_ref(),
            source: ResolvedModelSource::Agent,
        });
        return resolve(
            found,
            direct_source,
            candidate.variant.clone(),
            candidate.reasoning_effort.clone(),
            chain,
            available_agents,
        );
    }

    for category in definition.categories.iter().flatten() {
        if let Ok(crate::category::CategoryResolutionResult::Resolved {
            spec,
            model_selection,
            ..
        }) = crate::category::resolve_category(
            category,
            &config,
            registry,
            &crate::category::ResolveCategoryOptions {
                distribute_models: options.distribute_models.clone(),
            },
        ) {
            let found = ParsedModel {
                provider: spec.provider.clone(),
                model_id: spec.model_id.clone(),
            };
            let variant = definition.variant.clone().or(spec.variant.clone());
            let reasoning = definition
                .reasoning_effort
                .clone()
                .or(spec.reasoning_effort.clone());
            return resolve(
                found,
                model_selection.source,
                variant,
                reasoning,
                RuntimeModelChain {
                    requested_model: spec.requested_model.clone(),
                    fallback_models: spec.fallback_models.clone(),
                },
                available_agents,
            );
        }
    }

    if let (Some(available), Some(chain)) = (&available_models, fallback_chain)
        && let Some(DelegateModelResolutionResult::Resolved(resolution)) =
            resolve_model_for_delegate_task(
                &DelegateModelResolutionInput {
                    fallback_chain: Some(chain.to_vec()),
                    available_models: available.iter().cloned().collect(),
                    ..Default::default()
                },
                &warm_cache_deps(),
            )
    {
        attempted_model = Some(resolution.model.clone());
        if let Some(found) = find_exact_agent_model(&resolution.model, registry) {
            let runtime_chain = build_runtime_model_chain(&BuildModelChainOptions {
                candidates: chain_rung_candidates(&ChainRungCandidateOptions {
                    chain,
                    selected_model: &resolution.model,
                    selected_rung_entry: resolution.fallback_entry.as_ref(),
                    available_models: available,
                }),
                selected_model: &resolution.model,
                available_models: Some(available),
                source: ResolvedModelSource::Agent,
            });
            // Configured tuning wins over the rung's own variant.
            return resolve(
                found,
                ModelSelectionSource::Builtin,
                definition.variant.clone().or(resolution.variant),
                definition.reasoning_effort.clone(),
                runtime_chain,
                available_agents,
            );
        }
    }

    let (attempted_chain, missing_providers) = match (fallback_chain, &available_models) {
        (Some(chain), Some(available)) => (
            Some(chain.to_vec()),
            Some(crate::category::missing_chain_providers(
                chain,
                &available.iter().cloned().collect::<Vec<_>>(),
            )),
        ),
        _ => (None, None),
    };
    AgentResolutionResult::ModelUnavailable {
        agent: name.to_string(),
        attempted_model,
        available_agents,
        attempted_chain,
        missing_providers,
    }
}

fn compose_persona_instructions(definition: &AgentDefinition) -> Option<String> {
    let prompt = definition.prompt.as_ref()?;
    match definition.prompt_append.as_deref() {
        Some(append) if !append.is_empty() => Some(format!("{prompt}\n{append}")),
        _ => Some(prompt.clone()),
    }
}

fn agent_persona(name: &str, definition: &AgentDefinition) -> AgentPersona {
    AgentPersona {
        agent_type: name.to_string(),
        instructions: compose_persona_instructions(definition),
        tool_allowlist: definition.tools.as_ref().map(|rules| {
            rules
                .iter()
                .filter(|rule| {
                    rule.allow && !rule.pattern.contains(' ') && !rule.pattern.contains('*')
                })
                .map(|rule| rule.pattern.clone())
                .collect()
        }),
        tool_denylist: definition.disallowed_tools.clone(),
        agent_execution_mode: match definition.execution_mode.as_deref() {
            Some("in-process") => Some(AgentExecutionMode::InProcess),
            Some("process") => Some(AgentExecutionMode::Process),
            Some(_) | None => None,
        },
        allowed_subagents: definition.allowed_subagents.clone(),
        max_depth: definition.max_depth,
    }
}
