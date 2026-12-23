//! Port of omo-senpi `components/bundled-skills` at latest `v5.1.79`.
//!
//! One upstream source file per Rust module, names and order preserved:
//! `index.ts` -> [`index`], `contributed-skill.ts` -> [`contributed_skill`],
//! `override.ts` -> [`override_dir`] (`override` is a reserved word).

pub mod contributed_skill;
pub mod index;
pub mod override_dir;
pub mod skill_reference;

pub use contributed_skill::{
    BundledSkillProvenance, ContributedSkill, DEFAULT_OPT_IN_SKILLS, ENABLE_EVAL_INTEGRITY_ENV,
    ENABLED_SKILLS_ENV, HARNESS, HostCommandInfo, HostCommands, MAHO_ENABLE_EVAL_INTEGRITY_ENV,
    MAHO_ENABLED_SKILLS_ENV, ResolveContributedSkillOptions, host_command_info,
    host_commands_from_runtime, is_opt_in_skill_enabled, read_disabled_skills, read_discover_cwd,
    resolve_bundled_skill_provenance, resolve_contributed_skill,
};
pub use index::{
    BUNDLED_SKILLS_COMPONENT_NAME, BUNDLED_SKILLS_ROOT_ENV, BundledSkillsComponent,
    BundledSkillsComponentOptions, resolve_bundled_skills_dir, resolve_bundled_skills_dir_from,
    resolve_bundled_skills_dir_logged,
};
pub use override_dir::{BUNDLED_SKILLS_OVERRIDE_ENV, resolve_bundled_skills_override};
pub use skill_reference::{BundledSkillReference, bundled_skill_reference};
