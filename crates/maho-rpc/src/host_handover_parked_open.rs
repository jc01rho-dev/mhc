//! The bridge between a handoff-parked session and the host's one open implementation (senpi
//! `modes/rpc/host-handover-parked-open.ts`, senpi#3368). A park records the client's `open_session` choices from
//! the session's launch profile; the successor reopens it by replaying exactly those choices as an
//! `open_session`, so the reopened session gets everything any client's open gets: validation, the host-context
//! merge, its kind registered with the event writer, its binding, and the drain's settle wake-up.
use crate::host_handover_parked::HandoverParkedEntry;
use crate::host_handover_parked::ParkedModel;
use crate::session_registry::RpcSessionLaunchProfile;
use serde_json::{Map, Value, json};

const THINKING_LEVELS: [&str; 8] = [
    "off",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "persistent",
];

/// Launch choices a caller knows beyond the profile (`promptSurface`, `browserEngine`, `retryFallback`); a value
/// here overrides the profile's own, an absent one falls back to it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParkedLaunchExtras {
    pub prompt_surface: Option<String>,
    pub browser_engine: Option<String>,
    pub retry_fallback: Option<Value>,
}

/// The session fields `parkedEntryFromProfile` reads off the live session.
#[derive(Debug, Clone, Default)]
pub struct ParkedSession<'a> {
    pub session_path: &'a str,
    pub durable_session_id: Option<&'a str>,
    pub context_overlay: Option<&'a Value>,
}

fn kind_name(kind: maho_ext_api::SessionKind) -> &'static str {
    match kind {
        maho_ext_api::SessionKind::Interactive => "interactive",
        maho_ext_api::SessionKind::Worker => "worker",
    }
}

/// The park record of a retained session. `host_context_keys` are the context keys THIS host merged in on
/// open: they describe this generation and are stripped, so the successor merges its own.
pub fn parked_entry_from_profile(
    session: &ParkedSession<'_>,
    profile: Option<&RpcSessionLaunchProfile>,
    extras: &ParkedLaunchExtras,
    host_context_keys: &[&str],
) -> HandoverParkedEntry {
    let client_context = profile
        .and_then(|profile| profile.session_context.as_ref())
        .map(|context| {
            context
                .iter()
                .filter(|(key, _)| !host_context_keys.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                .collect::<Map<String, Value>>()
        });
    let runtime = profile.map(|profile| &profile.runtime);
    HandoverParkedEntry {
        session_path: session.session_path.to_owned(),
        durable_session_id: session.durable_session_id.map(str::to_owned),
        retain_on_disconnect: true,
        context_overlay: session.context_overlay.cloned(),
        live: None,
        // `profile?.cwd`: the profile's cwd is a required string, so it is present whenever a profile is.
        cwd: runtime.map(|runtime| runtime.cwd.clone()),
        model: runtime
            .and_then(|runtime| runtime.creation_model.as_ref())
            .map(|(provider, model_id)| ParkedModel {
                provider: provider.clone(),
                model_id: model_id.clone(),
            }),
        thinking_level: runtime.and_then(|runtime| runtime.initial_thinking_level.clone()),
        permission_preset: runtime.and_then(|runtime| runtime.permission_preset.clone()),
        prompt_surface: extras
            .prompt_surface
            .clone()
            .or_else(|| profile.and_then(|profile| profile.prompt_surface.clone())),
        browser_engine: extras
            .browser_engine
            .clone()
            .or_else(|| profile.and_then(|profile| profile.browser_engine.clone())),
        session_kind: profile
            .and_then(|profile| profile.session_kind)
            .map(|kind| kind_name(kind).to_owned()),
        session_context: client_context
            .filter(|context| !context.is_empty())
            .map(Value::Object),
        auto_title: runtime.and_then(|runtime| runtime.auto_title),
        retry_fallback: extras
            .retry_fallback
            .clone()
            .or_else(|| profile.and_then(|profile| profile.retry_fallback.clone())),
        session_env: profile.and_then(|profile| profile.session_env.clone()),
        telemetry_consent: profile.and_then(|profile| profile.telemetry_consent),
        persona: profile.and_then(|profile| profile.persona.clone()),
        parked_by: None,
        designated_answerer: profile
            .and_then(|profile| profile.designated_answerer)
            .filter(|designated| *designated),
    }
}

/// The launch choices a live session runs under (senpi#7380 `liveChoices`): its model, its thinking level and the
/// permission preset it was moved to since its open (`set_permission_preset`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveLaunchChoices {
    pub model: Option<ParkedModel>,
    pub thinking_level: Option<String>,
    pub permission_preset: Option<String>,
}

impl LiveLaunchChoices {
    /// An in-process session's choices, read off its runtime.
    pub fn from_runtime(runtime: &maho_core::agent_session_runtime::AgentSessionRuntime) -> Self {
        let model = runtime.session().model();
        Self {
            model: (!model.provider.is_empty() && !model.id.is_empty()).then(|| ParkedModel {
                provider: model.provider.clone(),
                model_id: model.id.clone(),
            }),
            thinking_level: Some(runtime.session().thinking_level().as_str().to_owned()),
            permission_preset: runtime
                .launch_profile()
                .and_then(|profile| profile.permission_preset.clone()),
        }
    }

    /// A worker session's choices, read off its last snapshot's state; its preset is the profile's.
    pub fn from_state(state: &Value, permission_preset: Option<String>) -> Self {
        let model = state.get("model");
        let field = |key: &str| {
            model
                .and_then(|model| model.get(key))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        Self {
            model: field("provider")
                .zip(field("id"))
                .map(|(provider, model_id)| ParkedModel { provider, model_id }),
            thinking_level: state
                .get("thinkingLevel")
                .and_then(Value::as_str)
                .map(str::to_owned),
            permission_preset,
        }
    }
}

/// `entry` with every launch choice it lacks taken from the live session; a live preset wins over the profile's
/// (senpi#7380 `completeParkedEntry`).
pub fn complete_parked_entry(
    mut entry: HandoverParkedEntry,
    live: Option<&LiveLaunchChoices>,
) -> HandoverParkedEntry {
    if let Some(live) = live {
        if entry.model.is_none() {
            entry.model = live.model.clone();
        }
        if entry.thinking_level.is_none() {
            entry.thinking_level = live.thinking_level.clone();
        }
        if live.permission_preset.is_some() {
            entry.permission_preset = live.permission_preset.clone();
        }
    }
    entry
}

/// What the completed park record still lacks (senpi#7380 `missingLaunchChoices`): judged on the entry AFTER
/// completion, because a live session that could not name its model or thinking level supplies neither, and the
/// record then lacks them just the same.
pub fn missing_launch_choices(entry: &HandoverParkedEntry) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if entry.model.is_none() {
        missing.push("model");
    }
    if entry.thinking_level.is_none() {
        missing.push("thinkingLevel");
    }
    missing
}

/// A client's `open_session` of a parked path takes the park record's model, thinking level and permission preset
/// wherever the request names none; a choice the request names wins (senpi#7380 `withParkedChoices`).
pub fn with_parked_choices(command: &mut Value, parks: &[HandoverParkedEntry]) {
    let Some(session_path) = command.get("sessionPath").and_then(Value::as_str) else {
        return;
    };
    let key = crate::session_path_key::canonical_session_path(std::path::Path::new(session_path));
    let Some(entry) = parks.iter().find(|candidate| {
        crate::session_path_key::canonical_session_path(std::path::Path::new(
            &candidate.session_path,
        )) == key
    }) else {
        return;
    };
    let recorded = parked_open_command(entry);
    let absent = |command: &Value, key: &str| command.get(key).is_none_or(Value::is_null);
    if absent(&*command, "provider")
        && absent(&*command, "modelId")
        && recorded.get("provider").is_some()
    {
        command["provider"] = recorded["provider"].clone();
        command["modelId"] = recorded["modelId"].clone();
    }
    for key in ["thinkingLevel", "permissionPreset"] {
        if absent(&*command, key)
            && let Some(value) = recorded.get(key)
        {
            command[key] = value.clone();
        }
    }
}

/// The `open_session` a parked entry replays on the successor, in its wire form.
pub fn parked_open_command(entry: &HandoverParkedEntry) -> Value {
    let thinking_level = entry
        .thinking_level
        .as_deref()
        .filter(|level| THINKING_LEVELS.contains(level));
    if let Some(level) = entry.thinking_level.as_deref()
        && thinking_level.is_none()
    {
        maho_core::output_guard::maho_write_stderr(&format!(
            "senpi rpc successor reopens {} without its unknown thinking level \"{level}\"\n",
            entry.session_path
        ));
    }
    let mut command = Map::new();
    command.insert("type".into(), json!("open_session"));
    command.insert("sessionPath".into(), json!(entry.session_path));
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            command.insert(key.into(), value);
        }
    };
    put("cwd", entry.cwd.as_ref().map(|cwd| json!(cwd)));
    put(
        "durableSessionId",
        entry.durable_session_id.as_ref().map(|id| json!(id)),
    );
    put(
        "provider",
        entry.model.as_ref().map(|model| json!(model.provider)),
    );
    put(
        "modelId",
        entry.model.as_ref().map(|model| json!(model.model_id)),
    );
    put("thinkingLevel", thinking_level.map(|level| json!(level)));
    put(
        "permissionPreset",
        entry.permission_preset.as_ref().map(|preset| json!(preset)),
    );
    put(
        "promptSurface",
        entry.prompt_surface.as_ref().map(|surface| json!(surface)),
    );
    put(
        "browserEngine",
        entry.browser_engine.as_ref().map(|engine| json!(engine)),
    );
    put("kind", entry.session_kind.as_ref().map(|kind| json!(kind)));
    put("context", entry.session_context.clone());
    put("auto_title", entry.auto_title.map(|title| json!(title)));
    put("retryFallback", entry.retry_fallback.clone());
    put("env", entry.session_env.as_ref().map(|env| json!(env)));
    put(
        "telemetry",
        entry.telemetry_consent.map(|consent| {
            serde_json::to_value(maho_core::telemetry_consent::TelemetryDeclaration { consent })
                .unwrap_or_default()
        }),
    );
    put(
        "persona",
        entry.persona.as_ref().map(|persona| json!(persona)),
    );
    put(
        "designatedAnswerer",
        entry
            .designated_answerer
            .map(|designated| json!(designated)),
    );
    command.insert(
        "retain_on_disconnect".into(),
        json!(entry.retain_on_disconnect),
    );
    Value::Object(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn profile() -> RpcSessionLaunchProfile {
        RpcSessionLaunchProfile {
            runtime: maho_core::agent_session_runtime::AgentSessionLaunchProfile {
                cwd: "/work".into(),
                permission_preset: Some("ask".into()),
                creation_model: Some(("anthropic".into(), "m".into())),
                initial_thinking_level: Some("high".into()),
                auto_title: Some(false),
                telemetry_consent: None,
                telemetry_callers: None,
                prompt_size_inventory: None,
            },
            session_path: None,
            durable_session_id: None,
            session_kind: Some(maho_ext_api::SessionKind::Worker),
            session_context: Some(BTreeMap::from([
                ("lane".to_owned(), "l1".to_owned()),
                ("host_instance".to_owned(), "old-host".to_owned()),
                ("host_socket".to_owned(), "/old.sock".to_owned()),
            ])),
            attended: None,
            designated_answerer: None,
            prompt_surface: Some("app".into()),
            browser_engine: Some("builtin".into()),
            retry_fallback: None,
            session_env: None,
            holder_endpoint: None,
            spawned_by: None,
            session_start_reason: None,
            persona: None,
            memory_only: false,
            speculative: false,
            telemetry_consent: None,
            continued: false,
        }
    }

    fn extras() -> ParkedLaunchExtras {
        ParkedLaunchExtras {
            prompt_surface: Some("app".into()),
            browser_engine: Some("builtin".into()),
            retry_fallback: None,
        }
    }

    fn session() -> ParkedSession<'static> {
        ParkedSession {
            session_path: "/s.jsonl",
            durable_session_id: Some("d-1"),
            context_overlay: None,
        }
    }

    const HOST_KEYS: [&str; 2] = ["host_instance", "host_socket"];

    #[test]
    fn records_the_clients_choices_and_strips_this_hosts_own_context_keys() {
        let entry = parked_entry_from_profile(&session(), Some(&profile()), &extras(), &HOST_KEYS);
        assert_eq!(
            serde_json::to_value(&entry).unwrap(),
            json!({
                "sessionPath": "/s.jsonl",
                "durableSessionId": "d-1",
                "retainOnDisconnect": true,
                "cwd": "/work",
                "model": {"provider": "anthropic", "modelId": "m"},
                "thinkingLevel": "high",
                "permissionPreset": "ask",
                "promptSurface": "app",
                "browserEngine": "builtin",
                "sessionKind": "worker",
                "sessionContext": {"lane": "l1"},
                "autoTitle": false,
            })
        );
    }

    #[test]
    fn replays_them_as_the_open_session_a_client_would_send() {
        let entry = parked_entry_from_profile(&session(), Some(&profile()), &extras(), &HOST_KEYS);
        assert_eq!(
            parked_open_command(&entry),
            json!({
                "type": "open_session",
                "sessionPath": "/s.jsonl",
                "cwd": "/work",
                "durableSessionId": "d-1",
                "provider": "anthropic",
                "modelId": "m",
                "thinkingLevel": "high",
                "permissionPreset": "ask",
                "promptSurface": "app",
                "browserEngine": "builtin",
                "kind": "worker",
                "context": {"lane": "l1"},
                "auto_title": false,
                "retain_on_disconnect": true,
            })
        );
    }

    #[test]
    fn drops_a_context_left_with_only_host_owned_keys_and_an_unknown_thinking_level() {
        let mut bare = profile();
        bare.runtime = maho_core::agent_session_runtime::AgentSessionLaunchProfile {
            cwd: "/w".into(),
            initial_thinking_level: Some("turbo".into()),
            ..Default::default()
        };
        bare.session_context = Some(BTreeMap::from([(
            "host_instance".to_owned(),
            "old".to_owned(),
        )]));
        let entry = parked_entry_from_profile(
            &ParkedSession {
                session_path: "/s.jsonl",
                ..Default::default()
            },
            Some(&bare),
            &ParkedLaunchExtras::default(),
            &["host_instance"],
        );
        assert_eq!(entry.session_context, None);
        assert_eq!(parked_open_command(&entry).get("thinkingLevel"), None);
    }

    #[test]
    fn carries_the_contexts_overlay_into_the_entry() {
        let overlay = json!({"task_status": "running"});
        let entry = parked_entry_from_profile(
            &ParkedSession {
                session_path: "/s.jsonl",
                context_overlay: Some(&overlay),
                ..Default::default()
            },
            None,
            &ParkedLaunchExtras::default(),
            &[],
        );
        assert_eq!(entry.context_overlay, Some(overlay));
        assert_eq!(entry.cwd, None);
    }

    // senpi#7380: a session opened without launch choices is parked with the ones it runs under; a live preset (moved
    // to `ask` since the open) wins over the profile's, and a choice the profile names is kept.
    #[test]
    fn a_park_record_carries_the_live_sessions_model_thinking_level_and_preset() {
        let bare = HandoverParkedEntry {
            session_path: "/s.jsonl".into(),
            ..Default::default()
        };
        let live = LiveLaunchChoices::from_state(
            &json!({"model":{"provider":"faux","id":"faux-1"},"thinkingLevel":"medium"}),
            Some("ask".into()),
        );
        let completed = complete_parked_entry(bare.clone(), Some(&live));
        assert_eq!(
            completed.model,
            Some(ParkedModel {
                provider: "faux".into(),
                model_id: "faux-1".into()
            })
        );
        assert_eq!(completed.thinking_level.as_deref(), Some("medium"));
        assert_eq!(completed.permission_preset.as_deref(), Some("ask"));
        assert!(missing_launch_choices(&completed).is_empty());
        let mut named = bare.clone();
        named.model = Some(ParkedModel {
            provider: "anthropic".into(),
            model_id: "m".into(),
        });
        named.thinking_level = Some("high".into());
        named.permission_preset = Some("full-access".into());
        let kept = complete_parked_entry(named, Some(&live));
        assert_eq!(kept.model.map(|model| model.model_id).as_deref(), Some("m"));
        assert_eq!(kept.thinking_level.as_deref(), Some("high"));
        assert_eq!(kept.permission_preset.as_deref(), Some("ask"));
        // A live session that cannot be read leaves what the profile lacks missing: the idle sweep keeps it resident.
        assert_eq!(
            missing_launch_choices(&bare),
            vec!["model", "thinkingLevel"]
        );
        assert_eq!(complete_parked_entry(bare, None).model, None);
    }

    // Review LOW 4: a live snapshot that cannot name its model or thinking level supplies neither, so the
    // completed record is still incomplete.
    #[test]
    fn a_partial_snapshot_leaves_the_record_incomplete() {
        let bare = HandoverParkedEntry {
            session_path: "/s.jsonl".into(),
            ..Default::default()
        };
        let empty = LiveLaunchChoices::from_state(&serde_json::json!({}), None);
        let completed = complete_parked_entry(bare.clone(), Some(&empty));
        assert_eq!(
            missing_launch_choices(&completed),
            vec!["model", "thinkingLevel"]
        );
        let partial =
            LiveLaunchChoices::from_state(&serde_json::json!({"thinkingLevel":"low"}), None);
        let completed = complete_parked_entry(bare.clone(), Some(&partial));
        assert_eq!(missing_launch_choices(&completed), vec!["model"]);
        let named = HandoverParkedEntry {
            model: Some(ParkedModel {
                provider: "faux".into(),
                model_id: "faux-1".into(),
            }),
            thinking_level: Some("low".into()),
            ..bare
        };
        assert!(missing_launch_choices(&named).is_empty());
    }

    // senpi#7380: a client's open of a parked path takes the recorded choices it omits; a choice it names wins.
    #[test]
    fn a_client_open_of_a_parked_path_takes_the_recorded_choices_it_omits() {
        let parks = [HandoverParkedEntry {
            session_path: "/w/s.jsonl".into(),
            model: Some(ParkedModel {
                provider: "faux".into(),
                model_id: "faux-1".into(),
            }),
            thinking_level: Some("low".into()),
            permission_preset: Some("ask".into()),
            ..Default::default()
        }];
        let mut omitted = json!({"type":"open_session","sessionPath":"/w/s.jsonl"});
        with_parked_choices(&mut omitted, &parks);
        assert_eq!(omitted["provider"], "faux");
        assert_eq!(omitted["modelId"], "faux-1");
        assert_eq!(omitted["thinkingLevel"], "low");
        assert_eq!(omitted["permissionPreset"], "ask");
        let mut named = json!({"type":"open_session","sessionPath":"/w/s.jsonl","provider":"anthropic","modelId":"m","permissionPreset":"full-access"});
        with_parked_choices(&mut named, &parks);
        assert_eq!(named["modelId"], "m");
        assert_eq!(named["permissionPreset"], "full-access");
        assert_eq!(named["thinkingLevel"], "low");
        let mut other = json!({"type":"open_session","sessionPath":"/w/other.jsonl"});
        with_parked_choices(&mut other, &parks);
        assert!(other.get("permissionPreset").is_none());
    }

    // senpi#7570: the park records the persona and the reopen replays it; a malformed persona makes no reopenable entry.
    #[test]
    fn the_park_records_the_persona_and_the_reopen_replays_it() {
        let persona = crate::session_persona::SessionPersona {
            append_system_prompt: Some("SYNTHETIC-PERSONA".into()),
            tools: Some(vec!["read".into()]),
            exclude_tools: Some(vec!["write".into()]),
            grants: None,
        };
        let mut with_persona = profile();
        with_persona.persona = Some(persona.clone());
        let entry = parked_entry_from_profile(
            &ParkedSession {
                session_path: "/s.jsonl",
                ..Default::default()
            },
            Some(&with_persona),
            &ParkedLaunchExtras::default(),
            &[],
        );
        let stored = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            crate::host_handover_parked::parse_entry(&stored).and_then(|entry| entry.persona),
            Some(persona.clone())
        );
        assert_eq!(parked_open_command(&entry)["persona"], json!(persona));
        let malformed = json!({"sessionPath":"/tmp/s.jsonl","retainOnDisconnect":true,"persona":{"tools":"read"}});
        assert!(crate::host_handover_parked::parse_entry(&malformed).is_none());
    }
}
