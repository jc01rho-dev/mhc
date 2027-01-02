use maho_ext_api::{GRANT_CONTEXT_FILES, GRANT_EXTENSIONS_PROMPT, GRANT_SKILLS, grant_holds};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const MCP_DESCRIPTION_LENGTH_VARIABLE: &str = "CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH";
/// Claude Code's own ceiling for a tool loaded through its tool search; its default prompt cap is 4096.
pub const MCP_DESCRIPTION_LENGTH: &str = "16384";
/// Account-level `claude.ai` MCP connectors inject their schemas into every request unless disabled.
pub const CLAUDEAI_MCP_SERVERS_VARIABLE: &str = "ENABLE_CLAUDEAI_MCP_SERVERS";

/// Inline Claude Code settings: the lane's native auto-compact flag (the same `senpi owns compaction` value the inline
/// options carried before) plus the `claude.ai` account connector opt-out, so a connector change also changes the
/// resident config fingerprint.
pub fn claude_code_inline_settings(
    senpi_owns_compaction: bool,
    claude_ai_connectors_enabled: bool,
) -> Map<String, Value> {
    let mut settings = Map::new();
    settings.insert("autoCompactEnabled".into(), json!(senpi_owns_compaction));
    if !claude_ai_connectors_enabled {
        settings.insert("disableClaudeAiConnectors".into(), json!(true));
    }
    settings
}

pub fn claude_code_query_environment(
    model: &Value,
    senpi_owns_compaction: bool,
    host_environment: &BTreeMap<String, String>,
    claude_ai_connectors_enabled: bool,
) -> Map<String, Value> {
    let mut environment = Map::new();
    if !host_environment.contains_key(MCP_DESCRIPTION_LENGTH_VARIABLE) {
        environment.insert(
            MCP_DESCRIPTION_LENGTH_VARIABLE.into(),
            json!(MCP_DESCRIPTION_LENGTH),
        );
    }
    if !claude_ai_connectors_enabled {
        environment.insert(CLAUDEAI_MCP_SERVERS_VARIABLE.into(), json!("false"));
    }
    if senpi_owns_compaction {
        let window = crate::context_window::planned_context_window_now(
            model["id"].as_str().unwrap_or_default(),
            model["contextWindow"].as_u64().unwrap_or(0),
        );
        environment.insert("CLAUDE_CODE_TOTAL_TOKENS_REMINDER".into(), json!("off"));
        // The variable carries the window plus the output reserve Claude Code holds back from it, so Claude Code refuses
        // a request only past the window compaction plans against, not 23k below it (senpi#6303).
        let max_context_tokens =
            crate::context_window::claude_code_max_context_tokens(window, None);
        environment.insert(
            "CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(),
            json!(max_context_tokens.to_string()),
        );
        environment.insert("DISABLE_COMPACT".into(), json!("1"));
    }
    if let Some(base_url) = model["baseUrl"]
        .as_str()
        .filter(|url| !url.is_empty() && *url != crate::api_id::CLAUDE_SDK_OAUTH_API_ID)
    {
        environment.insert("ANTHROPIC_BASE_URL".into(), json!(base_url));
    }
    environment
}

pub struct QueryOptionsInput<'a> {
    pub model: &'a Value,
    pub context: &'a Value,
    pub stream_options: &'a Value,
    pub settings: &'a crate::settings::ProviderSettings,
    pub lane: crate::auth_lane::TokenInjection,
    pub cwd: &'a std::path::Path,
    pub agent_dir: &'a std::path::Path,
    pub config_directory: &'a str,
    pub tools: Option<&'a [String]>,
    pub executable: Option<&'a str>,
    /// senpi `input.sessionId`: scopes the opaque skill locations the catalog advertises.
    pub session_id: Option<&'a str>,
}
pub fn build_query_configuration(input: QueryOptionsInput<'_>) -> anyhow::Result<Value> {
    crate::session_cwd::require_anthropic_subscription_cwd(Some(input.cwd))?;
    let mode = crate::settings::resolve_prompt_mode(input.settings).mode;
    let grants = session_grants(input.stream_options);
    let prompt = input.context["systemPrompt"].as_str();
    let tool_less = input.stream_options["toolChoice"] == "none";
    let empty_tools = input.context["tools"].as_array().is_none_or(Vec::is_empty);
    let handoff_note =
        (!tool_less && !empty_tools).then(crate::system_prompt::host_tool_handoff_note);
    let system_prompt = match mode.as_str() {
        "preset-append" => {
            let agent_dir_only = input
                .settings
                .values
                .get("contextFiles")
                .and_then(|c| c.get("agentDirOnly"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let append = [
                // Without `context.files` the session's policy appends no AGENTS.md (senpi#7944).
                grant_holds(grants.as_ref(), GRANT_CONTEXT_FILES)
                    .then(|| {
                        crate::prompt_append::arms_with_scope(
                            input.cwd,
                            input.agent_dir,
                            input.config_directory,
                            agent_dir_only,
                            &maho_core::config::home_dir(),
                        )
                    })
                    .flatten(),
                crate::prompt_append::skills_with_session(
                    prompt,
                    &input.agent_dir.join("skills"),
                    &input.cwd.join(input.config_directory).join("skills"),
                    input.session_id,
                ),
                crate::prompt_append::project_rules(prompt).map(str::to_owned),
                handoff_note.clone(),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n");
            let mut preset = json!({"type":"preset","preset":"claude_code"});
            if !append.is_empty() {
                preset["append"] = json!(append);
            }
            preset
        }
        _ => {
            // Every mode that sends the prompt itself also carries the one paragraph that explains the
            // host handoff, when the request offers tools at all.
            let base = if mode == "override" {
                crate::system_prompt::load_override_prompt(
                    input
                        .settings
                        .values
                        .get("systemPromptFile")
                        .and_then(Value::as_str),
                )?
            } else {
                crate::system_prompt::resolve_custom_prompt(prompt)
            };
            let text = match handoff_note {
                Some(note) if base.is_empty() => note,
                Some(note) => format!("{base}\n\n{note}"),
                None => base,
            };
            json!(text)
        }
    };
    // senpi#8850: a session that keeps no transcript leaves no Claude Code session record either.
    let ephemeral = input
        .stream_options
        .get("ephemeralSession")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut options = tool_options(
        input.settings,
        tool_less,
        empty_tools,
        input.tools,
        ephemeral,
    );
    options.extend(thinking_options(
        input.model,
        input.stream_options["reasoning"].as_str(),
        input.stream_options.get("thinkingBudgets"),
    ));
    options.extend(json!({"cwd":input.cwd,"model":crate::context_window::sdk_model_id_now(input.model["id"].as_str().unwrap_or_default(),input.model["contextWindow"].as_u64().unwrap_or(0)),"permissionMode":"dontAsk","includePartialMessages":true,"hooks":crate::tools::host_tool_denial_hooks(),"systemPrompt":system_prompt,"settingSources":setting_sources(input.settings,&mode,input.lane,grants.as_ref())}).as_object().expect("configuration object").clone());
    let senpi_owns_compaction =
        crate::settings::resolve_compaction_owner(input.settings) == "senpi";
    let claude_ai_connectors_enabled =
        crate::settings::resolve_claude_ai_connectors_enabled(input.settings);
    options.insert(
        "settings".into(),
        Value::Object(claude_code_inline_settings(
            senpi_owns_compaction,
            claude_ai_connectors_enabled,
        )),
    );
    options.insert(
        "env".into(),
        Value::Object(claude_code_query_environment(
            input.model,
            senpi_owns_compaction,
            &BTreeMap::new(),
            claude_ai_connectors_enabled,
        )),
    );
    if let Some(executable) = input.executable.filter(|value| !value.is_empty()) {
        options.insert("pathToClaudeCodeExecutable".into(), json!(executable));
    }
    let mut options = Value::Object(options);
    // Claude Code need not name a session that leaves no record: each of its queries is a new session, and naming
    // one sends the whole conversation again (senpi#9755).
    if ephemeral {
        options["env"]["CLAUDE_CODE_DISABLE_TERMINAL_TITLE"] = json!("1");
    }
    disable_auto_memory(&mut options);
    Ok(options)
}
/// senpi `createAttemptMessages`: Claude Code loads auto memory independently of settingSources. Keep its private
/// notes out of every subscription session, after all auth and caller overrides.
pub fn disable_auto_memory(options: &mut Value) {
    if !options["env"].is_object() {
        options["env"] = json!({});
    }
    if let Some(env) = options["env"].as_object_mut() {
        env.retain(|name, _| !name.eq_ignore_ascii_case("CLAUDE_CODE_SIMPLE"));
    }
    options["env"]["CLAUDE_CODE_DISABLE_AUTO_MEMORY"] = json!("1");
    if !options["settings"].is_string() {
        if !options["settings"].is_object() {
            options["settings"] = json!({});
        }
        options["settings"]["autoMemoryEnabled"] = json!(false);
    }
}
/// The session's own policy (senpi#7944) as the stream options carry it; `None` is unrestricted.
fn session_grants(stream_options: &Value) -> Option<BTreeSet<String>> {
    let names = stream_options.get("sessionGrants")?.as_array()?;
    Some(
        names
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    )
}
/// Which of Claude Code's own settings files a query loads. A policy-governed session (senpi#7944) loads none unless
/// it holds `context.files`, `skills` and `extensions.prompt`: Claude Code's setting sources carry its CLAUDE.md files,
/// skills, agents and plugins together.
pub fn setting_sources(
    settings: &crate::settings::ProviderSettings,
    mode: &str,
    lane: crate::auth_lane::TokenInjection,
    grants: Option<&BTreeSet<String>>,
) -> Value {
    if ![GRANT_CONTEXT_FILES, GRANT_SKILLS, GRANT_EXTENSIONS_PROMPT]
        .iter()
        .all(|grant| grant_holds(grants, grant))
    {
        return json!([]);
    }
    let sources = settings
        .values
        .get("settingSources")
        .cloned()
        .unwrap_or_else(|| {
            if mode == "preset-append" && lane == crate::auth_lane::TokenInjection::Ambient {
                json!(["user", "project"])
            } else {
                json!([])
            }
        });
    // senpi `claude-setting-sources.ts` (`query.scope.agentDirOnly ? sources.filter(s => s !== "user") : sources`):
    // with `contextFiles.agentDirOnly` on, the user's own Claude settings never load into the turn.
    let agent_dir_only = settings
        .values
        .get("contextFiles")
        .and_then(|c| c.get("agentDirOnly"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if agent_dir_only && let Some(items) = sources.as_array() {
        return Value::Array(
            items
                .iter()
                .filter(|s| s.as_str() != Some("user"))
                .cloned()
                .collect(),
        );
    }
    sources
}
pub fn tool_options(
    settings: &crate::settings::ProviderSettings,
    tool_less: bool,
    empty_tools: bool,
    tools: Option<&[String]>,
    ephemeral: bool,
) -> Map<String, Value> {
    let mut options = Map::new();
    let selected = if tool_less || empty_tools {
        Vec::new()
    } else {
        tools.map(<[String]>::to_vec).unwrap_or_else(|| {
            ["Read", "Write", "Edit", "Bash", "Grep", "Glob"]
                .map(str::to_owned)
                .to_vec()
        })
    };
    options.insert("tools".into(), json!(selected));
    let append = settings.values.get("appendSystemPrompt") != Some(&Value::Bool(false));
    let strict = tool_less
        || settings
            .values
            .get("strictMcpConfig")
            .and_then(Value::as_bool)
            .unwrap_or(!append);
    if tool_less {
        options.insert("maxTurns".into(), json!(1));
    }
    if ephemeral {
        options.insert("persistSession".into(), json!(false));
    }
    let mut extra_args = serde_json::Map::new();
    if strict {
        extra_args.insert("strict-mcp-config".into(), serde_json::Value::Null);
    }
    if ephemeral {
        extra_args.insert("no-session-persistence".into(), serde_json::Value::Null);
    }
    if !extra_args.is_empty() {
        options.insert("extraArgs".into(), serde_json::Value::Object(extra_args));
    }
    options
}
pub fn thinking_options(
    model: &Value,
    reasoning: Option<&str>,
    budgets: Option<&Value>,
) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(reasoning) = reasoning else {
        return result;
    };
    let id = model["id"].as_str().unwrap_or("").to_lowercase();
    let includes = |markers: &[&str]| markers.iter().any(|marker| id.contains(marker));
    let adaptive = model["compat"]["forceAdaptiveThinking"]
        .as_bool()
        .unwrap_or_else(|| {
            includes(&[
                "opus-4-6",
                "opus-4.6",
                "opus-4-7",
                "opus-4.7",
                "opus-4-8",
                "opus-4.8",
                "opus-5",
                "sonnet-4-6",
                "sonnet-4.6",
                "sonnet-5",
                "fable-5",
                "mythos-5",
            ])
        });
    if adaptive {
        result.insert(
            "thinking".into(),
            json!({"type":"adaptive","display":"summarized"}),
        );
        let mapped = model["thinkingLevelMap"][reasoning]
            .as_str()
            .filter(|level| ["low", "medium", "high", "xhigh", "max"].contains(level));
        let effort = mapped.unwrap_or_else(|| match reasoning {
            "minimal" | "low" => "low",
            "medium" => "medium",
            "high" | "persistent" => "high",
            "xhigh"
                if includes(&[
                    "opus-4-7", "opus-4-8", "opus-5", "sonnet-5", "fable-5", "mythos-5",
                ]) =>
            {
                "xhigh"
            }
            _ => "max",
        });
        result.insert("effort".into(), json!(effort));
    } else {
        let level = if reasoning == "xhigh" || reasoning == "persistent" {
            "high"
        } else {
            reasoning
        };
        let custom = budgets
            .and_then(|value| value[level].as_f64())
            .filter(|value| value.is_finite() && *value > 0.0);
        let default = match level {
            "minimal" => 2048.0,
            "low" => 8192.0,
            "medium" => 16384.0,
            "high" => 31999.0,
            _ => 63999.0,
        };
        result.insert("maxThinkingTokens".into(), json!(custom.unwrap_or(default)));
    }
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn composed_configuration_preserves_full_prompt_and_tool_less_contract() {
        let directory = tempfile::tempdir().expect("dir");
        let settings = crate::settings::load(&json!({}), &Value::Null, &Default::default());
        let model = json!({"id":"claude-opus-5-5"});
        let context = json!({"systemPrompt":" exact prompt\n","tools":[{"name":"read"}]});
        let stream = json!({"toolChoice":"none","reasoning":"high"});
        let options = build_query_configuration(QueryOptionsInput {
            model: &model,
            context: &context,
            stream_options: &stream,
            settings: &settings,
            lane: crate::auth_lane::TokenInjection::OAuthSlots,
            cwd: directory.path(),
            agent_dir: directory.path(),
            config_directory: ".omo",
            tools: None,
            executable: Some("/synthetic/claude"),
            session_id: None,
        })
        .expect("configuration");
        assert_eq!(options["systemPrompt"], " exact prompt\n");
        assert_eq!(options["tools"], json!([]));
        assert_eq!(options["maxTurns"], 1);
        assert_eq!(options["thinking"]["type"], "adaptive");
        assert_eq!(options["settingSources"], json!([]));
        assert_eq!(options["pathToClaudeCodeExecutable"], "/synthetic/claude");
        // options.ts `hooks: HOST_TOOL_DENIAL_HOOKS`: under dontAsk only this hook hands a tool call to the host.
        assert_eq!(options["permissionMode"], "dontAsk");
        assert_eq!(options["hooks"], crate::tools::host_tool_denial_hooks());
    }
    #[test]
    fn senpi_owned_compaction_plans_the_window_and_disables_native_compaction() {
        let directory = tempfile::tempdir().expect("dir");
        let settings = crate::settings::load(&json!({}), &Value::Null, &Default::default());
        let model = json!({"id":"claude-opus-5-5","contextWindow":1000000});
        let build = |settings: &crate::settings::ProviderSettings| {
            build_query_configuration(QueryOptionsInput {
                model: &model,
                context: &json!({}),
                stream_options: &json!({}),
                settings,
                lane: crate::auth_lane::TokenInjection::OAuthSlots,
                cwd: directory.path(),
                agent_dir: directory.path(),
                config_directory: ".omo",
                tools: None,
                executable: None,
                session_id: None,
            })
            .expect("configuration")
        };
        let options = build(&settings);
        assert_eq!(
            options["env"],
            json!({
                "CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH":"16384",
                "ENABLE_CLAUDEAI_MCP_SERVERS":"false",
                "CLAUDE_CODE_TOTAL_TOKENS_REMINDER":"off",
                "CLAUDE_CODE_MAX_CONTEXT_TOKENS":crate::context_window::claude_code_max_context_tokens(1_000_000, None).to_string(),
                "DISABLE_COMPACT":"1",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY":"1"
            })
        );
        assert_eq!(options["model"], "claude-opus-5-5");
        let sdk = crate::settings::load(
            &json!({"anthropicSubscriptionProvider":{"compactionOwner":"sdk"}}),
            &Value::Null,
            &Default::default(),
        );
        assert_eq!(
            build(&sdk)["env"],
            json!({
                "CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH":"16384",
                "ENABLE_CLAUDEAI_MCP_SERVERS":"false",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY":"1"
            })
        );
        // Opting into account connectors drops both the env opt-out and the inline disable.
        let connectors = crate::settings::load(
            &json!({"anthropicSubscriptionProvider":{"compactionOwner":"sdk","claudeAiConnectors":true}}),
            &Value::Null,
            &Default::default(),
        );
        assert_eq!(
            build(&connectors)["env"],
            json!({
                "CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH":"16384",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY":"1"
            })
        );
        assert!(build(&connectors)["settings"]["disableClaudeAiConnectors"].is_null());
        assert_eq!(
            build(&settings)["settings"]["disableClaudeAiConnectors"],
            json!(true)
        );
    }
    #[test]
    fn every_query_disables_claude_code_auto_memory_and_requires_an_absolute_cwd() {
        let directory = tempfile::tempdir().expect("dir");
        let settings = crate::settings::load(&json!({}), &Value::Null, &Default::default());
        let model = json!({"id":"claude-opus-5-5"});
        let context = json!({});
        let stream_options = json!({});
        let input = |cwd| QueryOptionsInput {
            model: &model,
            context: &context,
            stream_options: &stream_options,
            settings: &settings,
            lane: crate::auth_lane::TokenInjection::OAuthSlots,
            cwd,
            agent_dir: directory.path(),
            config_directory: ".omo",
            tools: None,
            executable: None,
            session_id: None,
        };
        let options = build_query_configuration(input(directory.path())).expect("configuration");
        assert_eq!(options["env"]["CLAUDE_CODE_DISABLE_AUTO_MEMORY"], "1");
        assert_eq!(options["settings"]["autoMemoryEnabled"], false);
        assert_eq!(options["settings"]["autoCompactEnabled"], true);
        assert_eq!(
            build_query_configuration(input(std::path::Path::new("relative")))
                .unwrap_err()
                .to_string(),
            crate::session_cwd::ANTHROPIC_SUBSCRIPTION_CWD_ERROR
        );
        let mut string_settings = json!({"settings":"/path/settings.json","env":{"KEEP":"1"}});
        disable_auto_memory(&mut string_settings);
        assert_eq!(string_settings["settings"], "/path/settings.json");
        assert_eq!(
            string_settings["env"],
            json!({"KEEP":"1","CLAUDE_CODE_DISABLE_AUTO_MEMORY":"1"})
        );
    }
    #[test]
    fn adaptive_markers_force_override_and_native_effort_mapping() {
        assert_eq!(
            thinking_options(&json!({"id":"claude-opus-4-6"}), Some("xhigh"), None)["effort"],
            "max"
        );
        assert_eq!(
            thinking_options(&json!({"id":"claude-opus-5-5"}), Some("xhigh"), None)["effort"],
            "xhigh"
        );
        assert_eq!(
            thinking_options(
                &json!({"id":"claude-opus-5-5","thinkingLevelMap":{"high":"low"}}),
                Some("high"),
                None
            )["effort"],
            "low"
        );
        assert_eq!(
            thinking_options(
                &json!({"id":"claude-opus-5-5","compat":{"forceAdaptiveThinking":false}}),
                Some("xhigh"),
                Some(&json!({"high":99}))
            )["maxThinkingTokens"],
            99.0
        );
    }
    #[test]
    fn legacy_budgets_reject_zero_and_no_reasoning_has_no_options() {
        assert!(thinking_options(&json!({"id":"older"}), None, None).is_empty());
        assert_eq!(
            thinking_options(&json!({"id":"older"}), Some("low"), Some(&json!({"low":0})))["maxThinkingTokens"],
            8192.0
        );
    }
    /// What the lane launches for a session under `grants`: its setting sources, and whether the cwd's AGENTS.md is
    /// appended.
    fn launch(grants: Option<&[&str]>, provider: Value) -> (Value, bool) {
        let directory = tempfile::tempdir().expect("dir");
        std::fs::write(
            directory.path().join("AGENTS.md"),
            "CWD-AGENTS-MARKER-7944\n",
        )
        .expect("context file");
        let settings = crate::settings::load(
            &json!({"anthropicSubscriptionProvider": provider}),
            &Value::Null,
            &Default::default(),
        );
        let options = build_query_configuration(QueryOptionsInput {
            model: &json!({"id":"claude-sonnet-4-6","contextWindow":200_000}),
            context: &json!({}),
            stream_options: &json!({"sessionGrants": grants}),
            settings: &settings,
            lane: crate::auth_lane::TokenInjection::Ambient,
            cwd: directory.path(),
            agent_dir: directory.path(),
            config_directory: ".omo",
            tools: None,
            executable: None,
            session_id: None,
        })
        .expect("configuration");
        let appended = options["systemPrompt"]
            .to_string()
            .contains("CWD-AGENTS-MARKER-7944");
        (options["settingSources"].clone(), appended)
    }
    /// Port of `issue-7944-claude-subscription-grants.test.ts`.
    #[test]
    fn a_session_loads_only_the_claude_code_files_its_grants_hold() {
        let preset = || json!({"systemPromptMode":"preset-append"});
        let loaded = json!(["user", "project"]);
        assert_eq!(launch(None, preset()), (loaded.clone(), true));
        assert_eq!(launch(Some(&[]), preset()), (json!([]), false));
        for (grants, appended) in [
            (&["context.files"][..], true),
            (&["skills", "extensions.prompt"][..], false),
            (&["context.files", "extensions.prompt"][..], true),
        ] {
            assert_eq!(
                launch(Some(grants), preset()),
                (json!([]), appended),
                "{grants:?}"
            );
        }
        assert_eq!(
            launch(
                Some(&["context.files", "skills", "extensions.prompt"]),
                preset()
            ),
            (loaded, true)
        );
        // An explicit list is withheld too.
        assert_eq!(
            launch(
                Some(&[]),
                json!({"settingSources":["user","project","local"]})
            )
            .0,
            json!([])
        );
    }
    #[test]
    fn setting_sources_default_matrix_and_explicit_override() {
        use crate::auth_lane::TokenInjection::*;
        let settings = crate::settings::load(&json!({}), &Value::Null, &Default::default());
        for mode in ["full", "override", "preset-append"] {
            for lane in [Ambient, OAuthSlots, ConfigDir] {
                assert_eq!(
                    setting_sources(&settings, mode, lane, None),
                    if mode == "preset-append" && lane == Ambient {
                        json!(["user", "project"])
                    } else {
                        json!([])
                    }
                );
            }
        }
        let settings = crate::settings::load(
            &json!({"anthropicSubscriptionProvider":{"settingSources":["local"]}}),
            &Value::Null,
            &Default::default(),
        );
        assert_eq!(
            setting_sources(&settings, "full", OAuthSlots, None),
            json!(["local"])
        );
    }
    #[test]
    fn agent_dir_only_drops_the_user_setting_source() {
        use crate::auth_lane::TokenInjection::*;
        let explicit = crate::settings::load(
            &json!({"anthropicSubscriptionProvider":{"settingSources":["user","project"]},"contextFiles":{"agentDirOnly":true}}),
            &Value::Null,
            &Default::default(),
        );
        assert_eq!(
            setting_sources(&explicit, "full", OAuthSlots, None),
            json!(["project"]),
            "agentDirOnly removes the user source (claude-setting-sources.ts)"
        );
        let defaulted = crate::settings::load(
            &json!({"contextFiles":{"agentDirOnly":true}}),
            &Value::Null,
            &Default::default(),
        );
        assert_eq!(
            setting_sources(&defaulted, "preset-append", Ambient, None),
            json!(["project"]),
            "the default user+project set also loses user"
        );
        let off = crate::settings::load(
            &json!({"anthropicSubscriptionProvider":{"settingSources":["user","project"]}}),
            &Value::Null,
            &Default::default(),
        );
        assert_eq!(
            setting_sources(&off, "full", OAuthSlots, None),
            json!(["user", "project"]),
            "flag off keeps the user source"
        );
    }

    #[test]
    fn tool_less_forces_strict_and_single_turn_without_exposing_tools() {
        let settings = crate::settings::load(
            &json!({"anthropicSubscriptionProvider":{"strictMcpConfig":false}}),
            &Value::Null,
            &Default::default(),
        );
        let options = tool_options(&settings, true, false, None, false);
        assert_eq!(options["tools"], json!([]));
        assert_eq!(options["maxTurns"], 1);
        assert_eq!(options["extraArgs"], json!({"strict-mcp-config":null}));
        let options = tool_options(&settings, false, true, None, false);
        assert_eq!(options["tools"], json!([]));
        assert!(!options.contains_key("maxTurns"));
        assert!(!options.contains_key("extraArgs"));
    }
    #[test]
    fn ephemeral_sessions_persist_no_claude_code_session_record() {
        let settings = crate::settings::load(&json!({}), &Value::Null, &Default::default());
        let options = tool_options(&settings, true, false, None, true);
        assert_eq!(options["persistSession"], json!(false));
        assert_eq!(
            options["extraArgs"],
            json!({"strict-mcp-config":null,"no-session-persistence":null})
        );
        let durable = tool_options(&settings, true, false, None, false);
        assert!(!durable.contains_key("persistSession"));
        assert_eq!(durable["extraArgs"], json!({"strict-mcp-config":null}));
    }
    #[test]
    fn only_a_session_without_a_record_asks_claude_code_for_no_title() {
        let directory = tempfile::tempdir().expect("directory");
        let settings = crate::settings::load(&json!({}), &Value::Null, &Default::default());
        let title = |stream_options: Value| {
            build_query_configuration(QueryOptionsInput {
                model: &json!({"id":"claude-test","contextWindow":200_000}),
                context: &json!({}),
                stream_options: &stream_options,
                settings: &settings,
                lane: crate::auth_lane::TokenInjection::OAuthSlots,
                cwd: directory.path(),
                agent_dir: directory.path(),
                config_directory: ".omo",
                tools: None,
                executable: None,
                session_id: None,
            })
            .expect("configuration")["env"]["CLAUDE_CODE_DISABLE_TERMINAL_TITLE"]
                .clone()
        };
        assert_eq!(title(json!({"ephemeralSession": true})), "1");
        assert_eq!(title(json!({})), Value::Null);
    }
    #[test]
    fn lifts_claude_code_mcp_description_cap_and_respects_host_override() {
        const CLAUDE_CODE_DEFAULT_MCP_DESCRIPTION_CAP: usize = 4096;
        const LONGEST_SENPI_TOOL_DESCRIPTION: usize = 8120;
        let model = json!({
            "id": "claude-sonnet-4-6",
            "baseUrl": crate::api_id::CLAUDE_SDK_OAUTH_API_ID,
            "contextWindow": 200_000
        });
        for senpi_owns_compaction in [true, false] {
            let env = claude_code_query_environment(
                &model,
                senpi_owns_compaction,
                &BTreeMap::new(),
                false,
            );
            let cap: usize = env[MCP_DESCRIPTION_LENGTH_VARIABLE]
                .as_str()
                .expect("cap string")
                .parse()
                .expect("numeric cap");
            assert!(cap > CLAUDE_CODE_DEFAULT_MCP_DESCRIPTION_CAP);
            assert!(cap >= LONGEST_SENPI_TOOL_DESCRIPTION);
        }
        let host = BTreeMap::from([(
            MCP_DESCRIPTION_LENGTH_VARIABLE.to_owned(),
            "2048".to_owned(),
        )]);
        let env = claude_code_query_environment(&model, true, &host, false);
        assert!(!env.contains_key(MCP_DESCRIPTION_LENGTH_VARIABLE));
    }
}
