//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[path = "compaction_estimate.rs"]
mod compaction_estimate;
#[path = "compaction_suite.rs"]
mod compaction_suite;
#[path = "context_selection.rs"]
mod context_selection;
#[path = "error_settle_wake_hold.rs"]
mod error_settle_wake_hold;
#[path = "extension_lock_release.rs"]
mod extension_lock_release;
#[path = "keyword_paint_arm_parity.rs"]
mod keyword_paint_arm_parity;
#[path = "kill_guard_check_and_shims.rs"]
mod kill_guard_check_and_shims;
#[path = "kill_guard_judge.rs"]
mod kill_guard_judge;
#[path = "kill_guard_runtime_delivery.rs"]
mod kill_guard_runtime_delivery;
#[path = "provider_request_refusal.rs"]
mod provider_request_refusal;
#[path = "reopen_and_auth.rs"]
mod reopen_and_auth;
#[path = "sdk_accounts.rs"]
mod sdk_accounts;
#[path = "sdk_async_hook_contract.rs"]
mod sdk_async_hook_contract;
#[path = "sdk_async_wire.rs"]
mod sdk_async_wire;
#[path = "sdk_base_tool_context.rs"]
mod sdk_base_tool_context;
#[path = "sdk_builtin_dispatch.rs"]
mod sdk_builtin_dispatch;
#[path = "sdk_custom_tools.rs"]
mod sdk_custom_tools;
#[path = "sdk_extension_resources.rs"]
mod sdk_extension_resources;
#[path = "sdk_filesystem_policy.rs"]
mod sdk_filesystem_policy;
#[path = "sdk_minimal_resources.rs"]
mod sdk_minimal_resources;
#[path = "sdk_model_auth.rs"]
mod sdk_model_auth;
#[path = "sdk_native_renderers.rs"]
mod sdk_native_renderers;
#[path = "sdk_permission_admission.rs"]
mod sdk_permission_admission;
#[path = "sdk_prompt_selection.rs"]
mod sdk_prompt_selection;
#[path = "sdk_recommended_models.rs"]
mod sdk_recommended_models;
#[path = "sdk_resume_thinking.rs"]
mod sdk_resume_thinking;
#[path = "sdk_rpc_options.rs"]
mod sdk_rpc_options;
#[path = "sdk_services.rs"]
mod sdk_services;
#[path = "sdk_tool_selection.rs"]
mod sdk_tool_selection;
#[path = "sdk_tool_updates.rs"]
mod sdk_tool_updates;
#[path = "session_affinity_key.rs"]
mod session_affinity_key;
#[path = "session_brief_pin.rs"]
mod session_brief_pin;
#[path = "session_grants.rs"]
mod session_grants;
#[path = "session_qa.rs"]
mod session_qa;
#[path = "session_repository_identity.rs"]
mod session_repository_identity;
#[path = "session_states.rs"]
mod session_states;
#[path = "tool_barrier_read_only.rs"]
mod tool_barrier_read_only;
