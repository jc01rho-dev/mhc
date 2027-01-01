use crate::fast_mode_inheritance::{ResolveParentServiceTier, inherit_parent_fast_mode};
use crate::model_error_text::{
    AgentUnavailable, agent_model_failure_text, category_model_failure_text,
};
use crate::planner_explicit_pin::{
    ExplicitPinResolution, ResolveDefaultRoute, resolve_gated_explicit_pin,
};
use senpi_task::{
    agents::{
        AgentDefinition, AgentExecutionMode, AgentResolutionResult, ResolveAgentOptions,
        resolve_agent,
    },
    allowed_providers_from_config, allowed_providers_refusal,
    category::{CategoryResolutionResult, ResolveCategoryOptions, resolve_category},
    disallowed_provider,
    host::SenpiModelRegistry,
    is_provider_allowed,
    manager::{
        execution_mode::ExecutionMode,
        types::{ChildPlanner, PlanResolutionCode, PlanResolutionError, ResolvedChildPlan},
    },
    model_chain::ModelDistributor,
    model_exclusion::{blocked_model_refusal, is_excluded_model},
    state::{ResolvedModelRecord, ResolvedModelSource},
    within_allowed_providers_shared,
};
use serde_json::Value;
use std::sync::Arc;

pub type ResolveModelRegistry = Arc<dyn Fn() -> Option<Arc<dyn SenpiModelRegistry>> + Send + Sync>;
/// `omoConfig | (() => OmoConfig)`: the config one plan resolves against, read once per plan.
pub type ResolveOmoConfig = Arc<dyn Fn() -> Value + Send + Sync>;
const NO_REGISTRY_MESSAGE: &str =
    "No senpi model registry is available yet to resolve a task model.";

/// The explicit-model metadata a pin-less fallback would otherwise build by hand.
fn explicit_model_metadata(model: &str) -> Option<ResolvedModelRecord> {
    let parsed = senpi_task::host::parse_model(model)?;
    Some(ResolvedModelRecord::new(
        ResolvedModelSource::Explicit,
        &parsed.provider,
        &parsed.model_id,
    ))
}

/// `omoConfig.exclude_models`: the patterns every resolution path honors.
pub(crate) fn exclude_models(config: &Value) -> Vec<String> {
    config
        .get("exclude_models")
        .and_then(Value::as_array)
        .map(|patterns| {
            patterns
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The `model_unavailable` a refused pin becomes, with the agent's available-target hint attached.
fn pin_failure(
    error: crate::planner_explicit_pin::ExplicitPinError,
    available_agents: &[String],
) -> PlanResolutionError {
    let mut failure = PlanResolutionError::new(
        match error.code {
            crate::planner_explicit_pin::ExplicitPinCode::InvalidTarget => {
                PlanResolutionCode::InvalidTarget
            }
            crate::planner_explicit_pin::ExplicitPinCode::ModelUnavailable => {
                PlanResolutionCode::ModelUnavailable
            }
        },
        error.message,
    );
    failure.available_agents = Some(available_agents.to_vec());
    failure
}

/// `createTaskChildPlanner`: category/agent resolution, explicit-pin exclusion, then fast-mode
/// inheritance. A `-fast` sibling that `exclude_models` keeps out retains the base plan.
pub fn create_task_child_planner(
    config: Value,
    agents: Vec<(String, AgentDefinition)>,
    resolve_registry: ResolveModelRegistry,
) -> ChildPlanner {
    create_task_child_planner_with_tiers(config, agents, resolve_registry, Arc::new(|| None), None)
}

pub fn create_task_child_planner_with_tiers(
    config: Value,
    agents: Vec<(String, AgentDefinition)>,
    resolve_registry: ResolveModelRegistry,
    resolve_parent_service_tier: ResolveParentServiceTier,
    resolve_default_route: Option<ResolveDefaultRoute>,
) -> ChildPlanner {
    create_task_child_planner_live(
        Arc::new(move || config.clone()),
        agents,
        resolve_registry,
        resolve_parent_service_tier,
        resolve_default_route,
    )
}

// Only `false` is a rule: read as an allowlist, `true` would strip every tool the category does not name.
fn category_denial(tools: Option<&Value>) -> Option<Vec<String>> {
    let deny: Vec<String> = tools?
        .as_object()?
        .iter()
        .filter(|(_, enabled)| enabled.as_bool() == Some(false))
        .map(|(name, _)| name.clone())
        .collect();
    (!deny.is_empty()).then_some(deny)
}

fn base_model(model: &str) -> String {
    senpi_task::senpi::split_model_decorators(model.trim(), false).base
}

fn with_allowed_fallbacks(mut plan: ResolvedChildPlan, allowed: &[String]) -> ResolvedChildPlan {
    if let Some(fallbacks) = &mut plan.fallback_models {
        fallbacks.retain(|model| {
            is_provider_allowed(
                &format!("{}/{}", model.provider, model.model_id),
                Some(allowed),
            )
        });
    }
    plan
}

/// [`create_task_child_planner_with_tiers`] over a config read per plan, so a mid-session
/// omo.json(c) edit reaches the next spawn instead of the composition-time snapshot.
pub fn create_task_child_planner_live(
    resolve_config: ResolveOmoConfig,
    agents: Vec<(String, AgentDefinition)>,
    resolve_registry: ResolveModelRegistry,
    resolve_parent_service_tier: ResolveParentServiceTier,
    resolve_default_route: Option<ResolveDefaultRoute>,
) -> ChildPlanner {
    // One distributor per planner, not per resolution or model retry (omo #11905): only a spawn's
    // plan advances a round-robin start.
    let distributor = Arc::new(ModelDistributor::new());
    Arc::new(move |spec| {
        let config = resolve_config();
        let excluded = exclude_models(&config);
        let mut available_agents: Vec<_> = agents
            .iter()
            .filter(|(_, definition)| definition.disable != Some(true))
            .map(|(name, _)| name.clone())
            .collect();
        available_agents.sort();
        let plan_child = |registry_resolver: &ResolveModelRegistry|
         -> Result<(ResolvedChildPlan, bool), Box<PlanResolutionError>> {
            if let Some(name) = &spec.subagent_type {
                let explicit = spec.model.as_deref().filter(|model| !model.is_empty());
                if agents
                    .iter()
                    .any(|(agent, definition)| agent == name && definition.disable == Some(true))
                    && explicit.is_some()
                {
                    let mut error = PlanResolutionError::new(
                        PlanResolutionCode::UnknownTarget,
                        format!("Target \"{name}\" not found."),
                    );
                    error.available_agents = Some(available_agents.clone());
                    return Err(Box::new(error));
                }
                if let Some(pin) = explicit {
                    // An explicit override is parsed ONCE against the live registry and refused typed.
                    let live = registry_resolver();
                    match resolve_gated_explicit_pin(
                        pin,
                        live.as_deref(),
                        resolve_default_route.as_ref(),
                        Some(&excluded),
                        &config,
                    ) {
                        ExplicitPinResolution::Resolved {
                            canonical,
                            metadata,
                            thinking_level,
                        } => {
                            match resolve_agent(
                                name,
                                &agents,
                                None,
                                &ResolveAgentOptions {
                                    model_override: Some(pin.to_string()),
                                    ..ResolveAgentOptions::default()
                                },
                            ) {
                                AgentResolutionResult::Resolved(resolution) => {
                                    let variant = thinking_level
                                        .clone()
                                        .or_else(|| metadata.reasoning.clone());
                                    return Ok((
                                        ResolvedChildPlan {
                                            model: canonical,
                                            requested_model: resolution.requested_model,
                                            fallback_models: resolution.fallback_models,
                                            resolved_model: Some(metadata),
                                            variant,
                                            agent_type: Some(resolution.persona.agent_type),
                                            instructions: resolution.persona.instructions,
                                            tool_allowlist: resolution.persona.tool_allowlist,
                                            agent_execution_mode: resolution
                                                .persona
                                                .agent_execution_mode
                                                .map(|mode| match mode {
                                                    AgentExecutionMode::InProcess => {
                                                        ExecutionMode::InProcess
                                                    }
                                                    AgentExecutionMode::Process => {
                                                        ExecutionMode::Process
                                                    }
                                                }),
                                            allowed_subagents: resolution.persona.allowed_subagents,
                                            max_depth: resolution
                                                .persona
                                                .max_depth
                                                .and_then(|depth| u32::try_from(depth).ok()),
                                            ..ResolvedChildPlan::default()
                                        },
                                        false,
                                    ));
                                }
                                AgentResolutionResult::ModelUnavailable { .. }
                                | AgentResolutionResult::NotFound { .. } => {}
                            }
                        }
                        ExplicitPinResolution::Error(error) => {
                            return Err(Box::new(pin_failure(error, &available_agents)));
                        }
                    }
                }
                let registry = if explicit.is_some() {
                    None
                } else {
                    registry_resolver()
                };
                match resolve_agent(
                    name,
                    &agents,
                    registry.as_deref(),
                    &ResolveAgentOptions {
                        omo_config: Some(config.clone()),
                        model_override: explicit.map(str::to_owned),
                        distribute_models: Some(distributor.clone()),
                        ..ResolveAgentOptions::default()
                    },
                ) {
                    AgentResolutionResult::Resolved(resolution) => {
                        let variant = resolution.resolved_model.as_ref().and_then(|model| {
                            model
                                .reasoning
                                .clone()
                                .or(model.reasoning_effort.clone())
                                .or(model.variant.clone())
                        });
                        let resolved_model = resolution
                            .resolved_model
                            .clone()
                            .or_else(|| explicit.and_then(explicit_model_metadata));
                        return Ok((
                            ResolvedChildPlan {
                                model: resolution.model,
                                requested_model: resolution.requested_model,
                                fallback_models: resolution.fallback_models,
                                resolved_model,
                                variant,
                                agent_type: Some(resolution.persona.agent_type),
                                instructions: resolution.persona.instructions,
                                tool_allowlist: resolution.persona.tool_allowlist,
                                agent_execution_mode: resolution.persona.agent_execution_mode.map(
                                    |mode| match mode {
                                        AgentExecutionMode::InProcess => ExecutionMode::InProcess,
                                        AgentExecutionMode::Process => ExecutionMode::Process,
                                    },
                                ),
                                allowed_subagents: resolution.persona.allowed_subagents,
                                max_depth: resolution
                                    .persona
                                    .max_depth
                                    .and_then(|depth| u32::try_from(depth).ok()),
                                ..ResolvedChildPlan::default()
                            },
                            true,
                        ));
                    }
                    AgentResolutionResult::ModelUnavailable {
                        agent,
                        attempted_model,
                        available_agents,
                        attempted_chain,
                        missing_providers,
                    } => {
                        if registry.is_none() {
                            return Err(Box::new(PlanResolutionError::new(
                                PlanResolutionCode::ModelUnavailable,
                                NO_REGISTRY_MESSAGE,
                            )));
                        }
                        let mut error = PlanResolutionError::new(
                            PlanResolutionCode::ModelUnavailable,
                            agent_model_failure_text(
                                name,
                                AgentUnavailable {
                                    agent: Some(&agent),
                                    attempted_model: attempted_model.as_deref(),
                                    attempted_chain: attempted_chain.as_deref(),
                                    missing_providers: missing_providers.as_deref(),
                                },
                                &agents,
                            ),
                        );
                        error.available_agents = Some(available_agents);
                        error.attempted_chain = attempted_chain;
                        error.missing_providers = missing_providers;
                        return Err(Box::new(error));
                    }
                    AgentResolutionResult::NotFound { .. } => {}
                }
            }
            if let Some(pin) = spec.model.as_deref().filter(|model| !model.is_empty()) {
                let live = registry_resolver();
                // A workpool agent may pin a model on a category: the pin replaces its model, never its denials. As in
                // resolve_category, a retired name means its replacement unless the user configured that very name.
                let pinned_tools = spec.category.as_deref().and_then(|category| {
                    let categories = config.get("categories")?;
                    categories
                        .get(category)
                        .or_else(|| {
                            let canonical =
                                senpi_task::category::canonical_category_name(category);
                            categories.get(canonical.as_str())
                        })
                        .and_then(|entry| entry.get("tools"))
                });
                let tool_denylist = category_denial(pinned_tools);
                return match resolve_gated_explicit_pin(
                    pin,
                    live.as_deref(),
                    resolve_default_route.as_ref(),
                    Some(&excluded),
                    &config,
                ) {
                    ExplicitPinResolution::Resolved {
                        canonical,
                        metadata,
                        thinking_level,
                    } => Ok((
                        ResolvedChildPlan {
                            model: canonical,
                            resolved_model: Some(metadata),
                            variant: thinking_level,
                            tool_denylist,
                            ..ResolvedChildPlan::default()
                        },
                        false,
                    )),
                    ExplicitPinResolution::Error(error) => {
                        Err(Box::new(pin_failure(error, &available_agents)))
                    }
                };
            }
            let Some(category) = spec.category.as_deref().or(spec.subagent_type.as_deref()) else {
                return Err(Box::new(PlanResolutionError::new(
                    PlanResolutionCode::InvalidTarget,
                    "A task requires a category, subagent_type, or model.",
                )));
            };
            let Some(registry) = registry_resolver() else {
                return Err(Box::new(PlanResolutionError::new(
                    PlanResolutionCode::ModelUnavailable,
                    NO_REGISTRY_MESSAGE,
                )));
            };
            let resolution = resolve_category(
                category,
                &config,
                registry.as_ref(),
                &ResolveCategoryOptions {
                    distribute_models: Some(distributor.clone()),
                },
            )
            .map_err(|error| {
                Box::new(PlanResolutionError::new(
                    PlanResolutionCode::ModelUnavailable,
                    error.to_string(),
                ))
            })?;
            match resolution {
                CategoryResolutionResult::Resolved { category, spec, .. } => {
                    let variant = spec
                        .reasoning
                        .clone()
                        .or(spec.reasoning_effort.clone())
                        .or(spec.variant.clone());
                    let mut resolved = ResolvedModelRecord::new(
                        ResolvedModelSource::Category,
                        &spec.provider,
                        &spec.model_id,
                    );
                    resolved.display = spec
                        .display_name
                        .unwrap_or_else(|| format!("{}/{}", spec.provider, spec.model_id));
                    resolved.variant = spec.variant;
                    resolved.reasoning_effort = spec.reasoning_effort;
                    resolved.reasoning = spec.reasoning;
                    Ok((
                        ResolvedChildPlan {
                            model: format!("{}/{}", spec.provider, spec.model_id),
                            requested_model: spec.requested_model,
                            fallback_models: spec.fallback_models,
                            resolved_model: Some(resolved),
                            variant,
                            category: Some(category),
                            tool_denylist: category_denial(spec.tools.as_ref()),
                            prompt_append: spec.prompt_append,
                            ..ResolvedChildPlan::default()
                        },
                        true,
                    ))
                }
                CategoryResolutionResult::Disabled {
                    reason,
                    available_categories,
                    ..
                } => {
                    let mut error =
                        PlanResolutionError::new(PlanResolutionCode::CategoryDisabled, reason);
                    error.available_categories = Some(available_categories);
                    Err(Box::new(error))
                }
                CategoryResolutionResult::NotFound {
                    category: canonical_category,
                    available_categories,
                } => {
                    // A retired alias resolves to its replacement, and the message names that
                    // replacement: the alias is not a settings key (omo 73cf6dd7b7).
                    let mut error = PlanResolutionError::new(
                        PlanResolutionCode::UnknownTarget,
                        format!("Category \"{canonical_category}\" not found."),
                    );
                    error.available_agents = Some(available_agents.clone());
                    error.available_categories = Some(available_categories);
                    Err(Box::new(error))
                }
                CategoryResolutionResult::ModelUnavailable(unavailable) => {
                    let canonical_category = unavailable.category.clone();
                    let mut error = PlanResolutionError::new(
                        PlanResolutionCode::ModelUnavailable,
                        format!(
                            "No available model for category \"{canonical_category}\" (attempted {}).",
                            unavailable.attempted_model.as_deref().unwrap_or("none")
                        ),
                    );
                    error.available_categories = Some(unavailable.available_categories);
                    error.category = Some(canonical_category);
                    error.attempted_chain = unavailable.attempted_chain;
                    error.missing_providers = unavailable.missing_providers;
                    // A chain ends in a typed failure that names each model, so the parent reads the
                    // whole chain and the fix instead of retrying a dead binding. No substitution happens.
                    if let Some(message) =
                        category_model_failure_text(&error, &config, Some(&unavailable.category))
                    {
                        error.message = message;
                    }
                    if let Some(refusal) = unavailable
                        .attempted_model
                        .as_deref()
                        .and_then(|model| blocked_model_refusal(model, &config))
                    {
                        error.message = format!("{} {refusal}", error.message);
                    }
                    Err(Box::new(error))
                }
            }
        };
        let apply_fast = |plan: ResolvedChildPlan, allowed: Option<&[String]>| {
            let live = resolve_registry();
            let fast = inherit_parent_fast_mode(
                plan.clone(),
                live.as_deref(),
                resolve_parent_service_tier().as_deref(),
            );
            let fast_allowed = !is_excluded_model(&fast.model, &excluded)
                && is_provider_allowed(&base_model(&fast.model), allowed);
            if fast_allowed { fast } else { plan }
        };
        if let Some(allowed) = allowed_providers_from_config(&config) {
            let refuse = |model: &str| {
                Err(Box::new(PlanResolutionError::new(
                    PlanResolutionCode::ModelUnavailable,
                    allowed_providers_refusal(model, &allowed),
                )))
            };
            let inner_registry = resolve_registry.clone();
            let allowed_list = allowed.clone();
            let allowed_registry: ResolveModelRegistry = Arc::new(move || {
                let registry = inner_registry()?;
                Some(within_allowed_providers_shared(
                    registry,
                    allowed_list.clone(),
                ))
            });
            let (plan, fast_mode) = match plan_child(&allowed_registry) {
                Ok(resolved) => resolved,
                Err(error) => {
                    if error.code != PlanResolutionCode::ModelUnavailable {
                        return Err(error);
                    }
                    if let Ok((unrestricted, _)) = plan_child(&resolve_registry) {
                        let base = base_model(&unrestricted.model);
                        if !is_provider_allowed(&base, Some(&allowed)) {
                            return refuse(&base);
                        }
                    }
                    return Err(error);
                }
            };
            let base = base_model(&plan.model);
            if disallowed_provider(&base, Some(&allowed)).is_some() {
                return refuse(&base);
            }
            let plan = with_allowed_fallbacks(plan, &allowed);
            return Ok(if fast_mode {
                apply_fast(plan, Some(&allowed))
            } else {
                plan
            });
        }
        let (plan, fast_mode) = plan_child(&resolve_registry)?;
        Ok(if fast_mode {
            apply_fast(plan, None)
        } else {
            plan
        })
    })
}
