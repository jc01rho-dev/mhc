//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[path = "all_skills_check.rs"]
pub mod all_skills_check;
#[path = "contributed_skill.rs"]
pub mod contributed_skill;
#[path = "debugging_skill_dap_adapter_args.rs"]
pub mod debugging_skill_dap_adapter_args;
#[path = "frontend_detect_hover_layout_shift.rs"]
pub mod frontend_detect_hover_layout_shift;
#[path = "frontend_taste_skill_workflow.rs"]
pub mod frontend_taste_skill_workflow;
#[path = "github_skill_merge_guard.rs"]
pub mod github_skill_merge_guard;
#[path = "github_skill_pr_attach.rs"]
pub mod github_skill_pr_attach;
#[path = "github_skill_repo_collaborators.rs"]
pub mod github_skill_repo_collaborators;
#[path = "github_skill_repo_view.rs"]
pub mod github_skill_repo_view;
#[path = "github_skill_run_logs.rs"]
pub mod github_skill_run_logs;
#[path = "junk_detector_delay_rules.rs"]
pub mod junk_detector_delay_rules;
#[path = "omo_relay_sdk_bind_eval.rs"]
pub mod omo_relay_sdk_bind_eval;
#[path = "omo_relay_sdk_threads.rs"]
pub mod omo_relay_sdk_threads;
#[path = "override_dir.rs"]
pub mod override_dir;
#[path = "programming_scaffolders.rs"]
pub mod programming_scaffolders;
#[path = "programming_skill_no_excuse_oversized.rs"]
pub mod programming_skill_no_excuse_oversized;
#[path = "resources_discover.rs"]
pub mod resources_discover;
#[path = "skill_reference.rs"]
pub mod skill_reference;
#[path = "ultimate_browsing_engine.rs"]
pub mod ultimate_browsing_engine;

// Helpers several test modules share, declared once so each file compiles once.
#[path = "support/mod.rs"]
pub mod support;
