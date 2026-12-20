//! Port of `omo-senpi/src/components/bundled-skills/skill-reference.ts`.
//!
//! A model-visible pointer names the built-in skill instead of spelling out the install path, so
//! its bytes do not depend on where the build was installed. A disabled or shadowed skill cannot
//! resolve by name, so those keep the bundled file path.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::contributed_skill::{
    HostCommandInfo, read_disabled_skills, resolve_bundled_skill_provenance,
};

/// The bundled-name-or-path reference resolved once per dispatch: the disabled set is read once,
/// and a shadowed or disabled name cannot select the bundled file.
pub struct BundledSkillReference<'a> {
    root: &'a Path,
    disabled: BTreeSet<String>,
    commands: Option<&'a [HostCommandInfo]>,
}

impl BundledSkillReference<'_> {
    pub fn reference(&self, name: &str) -> String {
        let path = self.root.join(name).join("SKILL.md");
        if self.disabled.contains(name)
            || resolve_bundled_skill_provenance(self.commands, name, &path).shadowed
        {
            path.to_string_lossy().into_owned()
        } else {
            format!("the built-in `{name}` skill")
        }
    }
}

/// Resolve once per dispatch; a shadowed or disabled name cannot select the bundled file.
pub fn bundled_skill_reference<'a>(
    root: &'a Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    commands: Option<&'a [HostCommandInfo]>,
) -> BundledSkillReference<'a> {
    BundledSkillReference {
        root,
        disabled: read_disabled_skills(cwd, env),
        commands,
    }
}
