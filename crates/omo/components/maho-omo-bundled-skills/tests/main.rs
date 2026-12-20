//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[path = "all_skills_check.rs"]
pub mod all_skills_check;
#[path = "contributed_skill.rs"]
pub mod contributed_skill;
#[path = "override_dir.rs"]
pub mod override_dir;
#[path = "resources_discover.rs"]
pub mod resources_discover;
#[path = "skill_reference.rs"]
pub mod skill_reference;

// Helpers several test modules share, declared once so each file compiles once.
#[path = "support/mod.rs"]
pub mod support;
