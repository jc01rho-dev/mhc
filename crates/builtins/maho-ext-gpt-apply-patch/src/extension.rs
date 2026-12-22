use crate::types::ApplyPatchWireMode;
pub use maho_ai::apply_patch_wire::{get_apply_patch_wire_mode, is_openai_gpt_model};
use serde_json::Value;
pub fn without_apply_patch(names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|name| name.as_str() != "apply_patch")
        .cloned()
        .collect()
}
pub fn replace_edit_tools_with_apply_patch(names: &[String]) -> Vec<String> {
    let insert = names
        .iter()
        .position(|name| matches!(name.as_str(), "write" | "edit" | "apply_patch"));
    let mut filtered: Vec<_> = names
        .iter()
        .filter(|name| !matches!(name.as_str(), "write" | "edit" | "apply_patch"))
        .cloned()
        .collect();
    if let Some(index) = insert {
        filtered.insert(index.min(filtered.len()), "apply_patch".into());
    }
    filtered
}
pub fn has_apply_patch_failures(details: &Value) -> bool {
    details
        .get("result")
        .and_then(|result| result.get("failures"))
        .and_then(Value::as_array)
        .is_some_and(|failures| !failures.is_empty())
}
/// The session record that keeps the edit-family tools a GPT swap replaced across a reload or resume.
pub const EDIT_TOOL_SWAP_ENTRY: &str = "gpt-apply-patch:edit-tool-swap";

/// The fold's `'static` address keys its state in the session's history memo (upstream: the exported
/// reducer object). Nothing is read from it; it exists to be stable, and it is not a zero-sized type so
/// the linker cannot fold its address onto another static's.
pub struct EditToolSwapFold {
    pub identity: u8,
}
pub static EDIT_TOOL_SWAP_FOLD: EditToolSwapFold = EditToolSwapFold { identity: 0 };

pub fn edit_tool_swap_key() -> usize {
    std::ptr::from_ref(&EDIT_TOOL_SWAP_FOLD) as usize
}

/// `swappedTools`: an empty or malformed later swap clears the previous one, but a swap on a sibling
/// has no effect.
pub fn edit_tool_swap_initial() -> Value {
    serde_json::json!([])
}

pub fn edit_tool_swap_projection(entry: &Value) -> Option<Value> {
    if entry["type"] != "custom" || entry["customType"] != EDIT_TOOL_SWAP_ENTRY {
        return None;
    }
    Some(Value::Array(
        entry["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|name| matches!(*name, "write" | "edit"))
            .map(|name| Value::String(name.to_owned()))
            .collect(),
    ))
}

pub fn edit_tool_swap_apply(state: &mut Value, fact: Value) {
    *state = fact;
}

pub fn edit_tool_swap_add(state: &mut Value, entry: &Value) {
    if let Some(fact) = edit_tool_swap_projection(entry) {
        edit_tool_swap_apply(state, fact);
    }
}

/// Registers the branch fold so the session's initial load restores the current branch's swap.
pub fn register_history_load_folds() {
    maho_ext_host::history_load_folds::fold_branch_at_load_json(
        edit_tool_swap_key(),
        edit_tool_swap_initial,
        edit_tool_swap_add,
        edit_tool_swap_projection,
        edit_tool_swap_apply,
    );
}
/// The edit tools the current branch's latest swap record names; only `write` and `edit` can be restored.
pub fn restored_edit_swap(branch: &[maho_ext_api::SessionEntry]) -> Vec<String> {
    branch
        .iter()
        .rev()
        .find(|entry| {
            entry.kind == "custom"
                && entry.data.get("customType").and_then(Value::as_str)
                    == Some(EDIT_TOOL_SWAP_ENTRY)
        })
        .and_then(|entry| entry.data.get("data"))
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| matches!(*name, "write" | "edit"))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
/// The session surface a model switch changes the tool selection through.
pub trait ToolsetHost {
    fn active_tools(&self) -> Result<Vec<String>, maho_ext_api::ExtensionFailure>;
    /// `respect_default_tools`: the host applies its tool-selection policy, so a built-in tool outside the session's
    /// default selection is not enabled (senpi `setActiveTools(names, { respectDefaultTools: true })`).
    fn activate(
        &mut self,
        names: Vec<String>,
        respect_default_tools: bool,
    ) -> Result<(), maho_ext_api::ExtensionFailure>;
    fn record_swap(&mut self, replaced: &[String]) -> Result<(), maho_ext_api::ExtensionFailure>;
}
impl ToolsetHost for maho_ext_api::ExtensionApi {
    fn active_tools(&self) -> Result<Vec<String>, maho_ext_api::ExtensionFailure> {
        self.get_active_tools()
    }
    fn activate(
        &mut self,
        names: Vec<String>,
        respect_default_tools: bool,
    ) -> Result<(), maho_ext_api::ExtensionFailure> {
        self.set_active_tools_with_options(
            names,
            maho_ext_api::SetActiveToolsOptions {
                respect_default_tools,
            },
        )
    }
    fn record_swap(&mut self, replaced: &[String]) -> Result<(), maho_ext_api::ExtensionFailure> {
        self.append_entry(EDIT_TOOL_SWAP_ENTRY, Some(serde_json::json!(replaced)))
    }
}
/// Applies a model switch to the tool selection. In a GPT mode the host is first asked to activate `apply_patch`;
/// when it does not (the host blocks it), `edit` and `write` stay available. A host error reaches the caller with
/// the swap record unchanged. A change to the replaced tools is recorded so a reload or resume can restore them.
pub fn sync_toolset(
    mode: ApplyPatchWireMode,
    current: &[String],
    registered: &[String],
    removed_edit_tools: &mut Vec<String>,
    host: &mut dyn ToolsetHost,
) -> Result<(), maho_ext_api::ExtensionFailure> {
    if mode != ApplyPatchWireMode::None
        && current
            .iter()
            .any(|name| matches!(name.as_str(), "write" | "edit"))
        && !current.iter().any(|name| name == "apply_patch")
    {
        let mut requested = current.to_vec();
        requested.push("apply_patch".into());
        host.activate(requested, true)?;
        if !host
            .active_tools()?
            .iter()
            .any(|name| name == "apply_patch")
        {
            return Ok(());
        }
    }
    let swapped_before = removed_edit_tools.clone();
    if let Some(names) = sync_tool_names(mode, current, registered, removed_edit_tools) {
        // Restoring tools after leaving GPT is an activation no person asked for; the swap itself is not.
        host.activate(names, mode == ApplyPatchWireMode::None)?;
    }
    if *removed_edit_tools != swapped_before {
        host.record_swap(removed_edit_tools)?;
    }
    Ok(())
}
pub fn register_failure_hook(api: &mut maho_ext_api::ExtensionApi) {
    api.on_with_options(
        maho_ext_api::EventKind::ToolResult,
        std::sync::Arc::new(|event, _context| {
            Box::pin(async move { Ok(failure_hook_result(event)) })
        }),
        maho_ext_api::ExtensionHandlerOptions {
            tools: Some(&["apply_patch"]),
            ..Default::default()
        },
    );
}
fn failure_hook_result(event: &maho_ext_api::ExtensionEvent) -> maho_ext_api::EventResult {
    match event {
        maho_ext_api::ExtensionEvent::ToolResult(event)
            if event.tool_name == "apply_patch"
                && !event.is_error
                && event.details.as_ref().is_some_and(has_apply_patch_failures) =>
        {
            maho_ext_api::EventResult::ToolResult(maho_ext_api::ToolResultEventResult {
                is_error: Some(true),
                ..Default::default()
            })
        }
        _ => maho_ext_api::EventResult::None,
    }
}
pub fn sync_tool_names(
    mode: ApplyPatchWireMode,
    current: &[String],
    registered: &[String],
    removed_edit_tools: &mut Vec<String>,
) -> Option<Vec<String>> {
    if mode != ApplyPatchWireMode::None {
        let active: Vec<_> = current
            .iter()
            .filter(|name| matches!(name.as_str(), "write" | "edit"))
            .cloned()
            .collect();
        for name in active {
            if !removed_edit_tools.contains(&name) {
                removed_edit_tools.push(name);
            }
        }
        return Some(replace_edit_tools_with_apply_patch(current));
    }
    let replaced = std::mem::take(removed_edit_tools);
    // Nothing was swapped in, so the current selection is the person's own: restore only after a swap.
    if !current.iter().any(|name| name == "apply_patch") {
        return None;
    }
    let mut restored = without_apply_patch(current);
    restored.extend(
        replaced
            .iter()
            .filter(|name| registered.contains(name))
            .cloned(),
    );
    let mut unique = Vec::new();
    for name in restored {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    Some(unique)
}

#[derive(Default)]
pub struct ApplyPatchExtension;

impl maho_ext_api::Extension for ApplyPatchExtension {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        register_apply_patch_extension(api);
    }
}

fn register_native_tool(
    api: &mut maho_ext_api::ExtensionApi,
    mode: ApplyPatchWireMode,
) -> Result<(), maho_ext_api::ExtensionFailure> {
    let definition = crate::tool::create_apply_patch_tool_variant(mode);
    let execute = definition.execute.clone();
    api.register_tool_with_renderers(definition.clone(), crate::render::renderers())?;
    let scope = api.runtime.registration_scope();
    let mut executor_api = maho_ext_api::ExtensionApi::new(
        api.registered.clone(),
        api.profile.clone(),
        api.events.clone(),
        scope.clone(),
    );
    executor_api.register_tool_with_extension_context_and_renderers(
        definition,
        std::sync::Arc::new(move |id, params, _, update, context| {
            let execute = execute.clone();
            Box::pin(async move {
                let on_update = update.map(|update| {
                    std::sync::Arc::new(move |result: maho_ext_api::ToolResult| {
                        update(maho_ext_api::AgentToolResult {
                            content: result
                                .content
                                .into_iter()
                                .filter_map(|part| match part {
                                    maho_ext_api::ToolContent::Text { text, .. } => {
                                        Some(maho_ext_api::ContentBlock::text(text))
                                    }
                                    maho_ext_api::ToolContent::Image { .. }
                                    | maho_ext_api::ToolContent::Audio { .. }
                                    | maho_ext_api::ToolContent::Video { .. } => None,
                                })
                                .collect(),
                            details: result.details.unwrap_or(Value::Null),
                            ..maho_ext_api::AgentToolResult::text("")
                        });
                        Ok(())
                    }) as maho_tools::definition::ToolUpdateCallback
                });
                let result = execute(maho_ext_api::ToolCall {
                    id,
                    params,
                    signal: context.signal.clone().unwrap_or_default(),
                    context: Some(context),
                    on_update,
                })
                .await
                .map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?;
                let details = result.details.unwrap_or(Value::Null);
                let is_error = has_apply_patch_failures(&details);
                Ok(maho_ext_api::AgentToolResult {
                    content: result
                        .content
                        .into_iter()
                        .filter_map(|part| match part {
                            maho_ext_api::ToolContent::Text { text, .. } => {
                                Some(maho_ext_api::ContentBlock::text(text))
                            }
                            maho_ext_api::ToolContent::Image { .. }
                            | maho_ext_api::ToolContent::Audio { .. }
                            | maho_ext_api::ToolContent::Video { .. } => None,
                        })
                        .collect(),
                    details,
                    is_error: Some(is_error),
                    ..maho_ext_api::AgentToolResult::text("")
                })
            })
        }),
        crate::render::renderers(),
    )?;
    scope.commit_registration()
}

pub fn register_apply_patch_extension(api: &mut maho_ext_api::ExtensionApi) {
    use maho_ext_api::{EventKind, EventResult, ExtensionApi, ExtensionEvent};
    use std::sync::{Arc, Mutex};
    if let Err(error) = register_native_tool(api, ApplyPatchWireMode::Freeform) {
        std::panic::panic_any(error);
    }
    register_failure_hook(api);
    let live = Arc::new(Mutex::new(ExtensionApi::new(
        api.registered.clone(),
        api.profile.clone(),
        api.events.clone(),
        api.runtime.clone(),
    )));
    let state = Arc::new(Mutex::new((
        ApplyPatchWireMode::Freeform,
        ApplyPatchWireMode::None,
        Vec::new(),
    )));
    let runtime = api.runtime.clone();
    let lazy_state = state.clone();
    api.register_lazy_tool_activator(Arc::new(move |name| {
        if name != "apply_patch"
            || lazy_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .1
                == ApplyPatchWireMode::None
        {
            return false;
        }
        let Ok(actions) = runtime.session_actions() else {
            return false;
        };
        let Ok(mut names) = actions.get_active_tools() else {
            return false;
        };
        if names.iter().any(|name| name == "apply_patch") {
            return false;
        }
        names.push("apply_patch".into());
        let options = maho_ext_api::SetActiveToolsOptions {
            respect_default_tools: true,
        };
        if actions
            .set_active_tools_with_options(names, options)
            .is_err()
        {
            return false;
        }
        actions
            .get_active_tools()
            .is_ok_and(|active| active.iter().any(|name| name == "apply_patch"))
    }));
    for kind in [EventKind::SessionStart, EventKind::ModelSelect] {
        let live = live.clone();
        let state = state.clone();
        api.on(
            kind,
            Arc::new(move |event, context| {
                let live = live.clone();
                let state = state.clone();
                Box::pin(async move {
                    let model = match event {
                        ExtensionEvent::ModelSelect(event) => Some(&event.model),
                        _ => context.model.as_ref(),
                    };
                    let mode = get_apply_patch_wire_mode(
                        model.map(|model| (model.api.as_str(), model.id.as_str())),
                    );
                    let mut api = live
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut state = state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.1 = mode;
                    if kind == EventKind::SessionStart {
                        state.2 =
                            context
                                .session_manager
                                .get_leaf_id()
                                .map_or_else(Vec::new, |tip| {
                                    let folded =
                                        context.session_manager.reduce_branch_history_memoized(
                                            edit_tool_swap_key(),
                                            &tip,
                                            edit_tool_swap_initial,
                                            edit_tool_swap_add,
                                        );
                                    folded
                                        .as_array()
                                        .map(|items| {
                                            items
                                                .iter()
                                                .filter_map(Value::as_str)
                                                .map(str::to_owned)
                                                .collect()
                                        })
                                        .unwrap_or_default()
                                });
                    }
                    let current = api.get_active_tools()?;
                    if mode != ApplyPatchWireMode::None && state.0 != mode {
                        register_native_tool(&mut api, mode)?;
                        state.0 = mode;
                    }
                    let registered = if mode == ApplyPatchWireMode::None && !state.2.is_empty() {
                        api.get_all_tools()?
                            .into_iter()
                            .map(|tool| tool.name)
                            .collect()
                    } else {
                        Vec::new()
                    };
                    sync_toolset(mode, &current, &registered, &mut state.2, &mut *api)?;
                    Ok(EventResult::None)
                })
            }),
        );
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_failure_hook_only_marks_nonerror_patch_failures() {
        for (name, is_error, failures, expected) in [
            ("apply_patch", false, true, true),
            ("apply_patch", true, true, false),
            ("other", false, true, false),
            ("apply_patch", false, false, false),
        ] {
            let event = maho_ext_api::ExtensionEvent::ToolResult(maho_ext_api::ToolResultEvent {
                tool_call_id: "test".into(),
                parent_tool_call_id: None,
                tool_name: name.into(),
                input: Value::Null,
                content: vec![],
                details: Some(
                    serde_json::json!({"result":{"failures":if failures {vec![Value::Null]} else {vec![]}}}),
                ),
                is_error,
                usage: None,
            });
            match failure_hook_result(&event) {
                maho_ext_api::EventResult::ToolResult(result) => {
                    assert!(expected);
                    assert_eq!(result.is_error, Some(true));
                    assert!(result.content.is_none());
                    assert!(result.details.is_none());
                }
                maho_ext_api::EventResult::None => assert!(!expected),
                _ => panic!("unexpected hook result"),
            }
        }
    }
    #[test]
    fn model_switch_restores_only_registered_edit_tools() {
        let current = ["read", "write", "edit"].map(String::from);
        let mut removed = vec![];
        let patched = sync_tool_names(
            ApplyPatchWireMode::Freeform,
            &current,
            &current,
            &mut removed,
        )
        .unwrap();
        assert_eq!(patched, ["read", "apply_patch"]);
        let restored = sync_tool_names(
            ApplyPatchWireMode::None,
            &patched,
            &["read".into(), "edit".into()],
            &mut removed,
        )
        .unwrap();
        assert_eq!(restored, ["read", "edit"]);
        assert!(removed.is_empty());
    }
    struct FakeHost {
        active: Vec<String>,
        allows_apply_patch: bool,
        fails: bool,
        activations: Vec<Vec<String>>,
        respected: Vec<bool>,
        records: Vec<Vec<String>>,
    }
    impl FakeHost {
        fn new(active: &[&str], allows_apply_patch: bool) -> Self {
            Self {
                active: active.iter().map(|name| (*name).to_owned()).collect(),
                allows_apply_patch,
                fails: false,
                activations: Vec::new(),
                respected: Vec::new(),
                records: Vec::new(),
            }
        }
    }
    impl ToolsetHost for FakeHost {
        fn active_tools(&self) -> Result<Vec<String>, maho_ext_api::ExtensionFailure> {
            Ok(self.active.clone())
        }
        fn activate(
            &mut self,
            names: Vec<String>,
            respect_default_tools: bool,
        ) -> Result<(), maho_ext_api::ExtensionFailure> {
            if self.fails {
                return Err(maho_ext_api::ExtensionFailure::new("host refused"));
            }
            self.respected.push(respect_default_tools);
            self.activations.push(names.clone());
            self.active = names
                .into_iter()
                .filter(|name| self.allows_apply_patch || name != "apply_patch")
                .collect();
            Ok(())
        }
        fn record_swap(
            &mut self,
            replaced: &[String],
        ) -> Result<(), maho_ext_api::ExtensionFailure> {
            self.records.push(replaced.to_vec());
            Ok(())
        }
    }
    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|name| (*name).to_owned()).collect()
    }
    #[test]
    fn a_blocked_apply_patch_keeps_edit_and_write_available() {
        let current = names(&["read", "edit", "write"]);
        let mut host = FakeHost::new(&["read", "edit", "write"], false);
        let mut removed = Vec::new();
        sync_toolset(
            ApplyPatchWireMode::Freeform,
            &current,
            &current,
            &mut removed,
            &mut host,
        )
        .unwrap();
        assert_eq!(host.active, ["read", "edit", "write"]);
        assert_eq!(host.activations.len(), 1);
        assert!(removed.is_empty());
        assert!(host.records.is_empty());
    }
    #[test]
    fn an_allowed_swap_replaces_edit_tools_and_records_them() {
        let current = names(&["read", "edit", "write"]);
        let mut host = FakeHost::new(&["read", "edit", "write"], true);
        let mut removed = Vec::new();
        sync_toolset(
            ApplyPatchWireMode::Freeform,
            &current,
            &current,
            &mut removed,
            &mut host,
        )
        .unwrap();
        assert_eq!(
            host.activations[0],
            ["read", "edit", "write", "apply_patch"]
        );
        assert_eq!(host.active, ["read", "apply_patch"]);
        assert_eq!(removed, ["edit", "write"]);
        assert_eq!(host.records, [["edit", "write"]]);
        assert_eq!(host.respected, [true, false]);
    }
    #[test]
    fn leaving_gpt_restores_the_recorded_tools_and_clears_the_record() {
        let current = names(&["read", "apply_patch"]);
        let mut host = FakeHost::new(&["read", "apply_patch"], true);
        let mut removed = names(&["edit"]);
        sync_toolset(
            ApplyPatchWireMode::None,
            &current,
            &names(&["read", "edit"]),
            &mut removed,
            &mut host,
        )
        .unwrap();
        assert_eq!(host.active, ["read", "edit"]);
        assert!(removed.is_empty());
        assert_eq!(host.records, [Vec::<String>::new()]);
        assert_eq!(host.respected, [true]);
    }
    #[test]
    fn a_host_error_reaches_the_caller_and_leaves_the_record_alone() {
        let current = names(&["read", "edit"]);
        let mut host = FakeHost::new(&["read", "edit"], true);
        host.fails = true;
        let mut removed = Vec::new();
        let error = sync_toolset(
            ApplyPatchWireMode::Freeform,
            &current,
            &current,
            &mut removed,
            &mut host,
        )
        .unwrap_err();
        assert_eq!(error.message, "host refused");
        assert!(removed.is_empty());
        assert!(host.records.is_empty());
    }
    #[test]
    fn a_swap_that_replaced_nothing_leaves_the_persons_selection_alone() {
        let mut removed = vec!["edit".to_owned()];
        assert_eq!(
            sync_tool_names(
                ApplyPatchWireMode::None,
                &["read".into()],
                &["edit".into()],
                &mut removed,
            ),
            None
        );
        assert!(removed.is_empty());
    }
    #[test]
    fn a_second_swap_keeps_the_tools_the_first_one_replaced() {
        let mut removed = vec!["write".to_owned()];
        let names = sync_tool_names(
            ApplyPatchWireMode::Freeform,
            &["read".into(), "edit".into()],
            &[],
            &mut removed,
        )
        .unwrap();
        assert_eq!(names, ["read", "apply_patch"]);
        assert_eq!(removed, ["write", "edit"]);
    }
    #[test]
    fn the_latest_swap_record_of_the_branch_names_the_replaced_tools() {
        let record = |names: serde_json::Value| maho_ext_api::SessionEntry {
            id: "entry".into(),
            parent_id: None,
            timestamp: String::new(),
            kind: "custom".into(),
            data: serde_json::json!({"customType": EDIT_TOOL_SWAP_ENTRY, "data": names}),
        };
        let branch = [
            record(serde_json::json!(["write"])),
            record(serde_json::json!(["edit", "bash", 7])),
        ];
        assert_eq!(restored_edit_swap(&branch), ["edit"]);
        assert!(restored_edit_swap(&[]).is_empty());
    }
    #[test]
    fn the_swap_fold_takes_the_latest_record_and_honors_a_malformed_replacement() {
        let mut state = edit_tool_swap_initial();
        edit_tool_swap_add(
            &mut state,
            &serde_json::json!({"type":"custom","customType":EDIT_TOOL_SWAP_ENTRY,"data":["edit"]}),
        );
        edit_tool_swap_add(
            &mut state,
            &serde_json::json!({"type":"custom","customType":EDIT_TOOL_SWAP_ENTRY,"data":["write","bash",7]}),
        );
        assert_eq!(state, serde_json::json!(["write"]));
        edit_tool_swap_add(
            &mut state,
            &serde_json::json!({"type":"custom","customType":EDIT_TOOL_SWAP_ENTRY,"data":"invalid"}),
        );
        assert_eq!(state, serde_json::json!([]));
        edit_tool_swap_add(
            &mut state,
            &serde_json::json!({"type":"custom","customType":"other","data":["edit"]}),
        );
        assert_eq!(state, serde_json::json!([]));
    }
    #[test]
    fn no_mode_no_removed_tools_leaves_active_list_untouched() {
        assert_eq!(
            sync_tool_names(ApplyPatchWireMode::None, &["read".into()], &[], &mut vec![]),
            None
        );
    }
    #[test]
    fn gateway_gpt_ids_use_api_gate() {
        for id in [
            "codex/gpt-6-astra",
            "global.openai.gpt-6-astra",
            "gateway:GPT_6_ASTRA",
            "gpt5",
        ] {
            assert_eq!(
                get_apply_patch_wire_mode(Some(("openai-responses", id))),
                ApplyPatchWireMode::Freeform
            );
            assert_eq!(
                get_apply_patch_wire_mode(Some(("openai-completions", id))),
                ApplyPatchWireMode::Json
            );
        }
    }
    #[test]
    fn false_gpt_substrings_are_rejected() {
        for id in ["xgpt-5.6-proxy", "deepseek-v3-gptq", "gpt"] {
            assert_eq!(
                get_apply_patch_wire_mode(Some(("openai-responses", id))),
                ApplyPatchWireMode::None
            );
        }
        assert!(!is_openai_gpt_model(Some(("anthropic-messages", "gpt-5"))));
    }
    #[test]
    fn replacement_preserves_first_edit_position() {
        let names = ["read", "write", "bash", "edit", "apply_patch"].map(String::from);
        assert_eq!(
            replace_edit_tools_with_apply_patch(&names),
            ["read", "apply_patch", "bash"]
        );
        assert_eq!(
            replace_edit_tools_with_apply_patch(&["read".into()]),
            ["read"]
        );
    }
    #[test]
    fn malformed_failures_do_not_claim_partial_application() {
        assert!(!has_apply_patch_failures(
            &serde_json::json!({"result":{"failures":true}})
        ));
        assert!(has_apply_patch_failures(
            &serde_json::json!({"result":{"failures":[{}]}})
        ));
    }
}
