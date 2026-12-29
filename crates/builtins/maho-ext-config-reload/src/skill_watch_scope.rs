use maho_core::skill_discovery::{IGNORE_FILE_NAMES, should_skip_skill_walk_directory_name};
use std::path::{Component, Path};

/// Discovery reads the directory containing SKILL.md, but not its children.
pub(crate) fn is_scannable_skill_directory(root: &Path, relative: &Path) -> bool {
    let mut directory = root.to_owned();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return false;
        };
        if should_skip_skill_walk_directory_name(&name.to_string_lossy())
            || directory.join("SKILL.md").is_file()
        {
            return false;
        }
        directory.push(name);
    }
    true
}

pub(crate) fn is_skill_source(root: &Path, relative: &Path) -> bool {
    let (Some(name), Some(parent)) = (relative.file_name(), relative.parent()) else {
        return false;
    };
    if !is_scannable_skill_directory(root, parent) {
        return false;
    }
    let name = name.to_string_lossy();
    name == "SKILL.md"
        || IGNORE_FILE_NAMES
            .iter()
            .any(|ignore| name.eq_ignore_ascii_case(ignore))
        || (parent.as_os_str().is_empty()
            && !name.starts_with('.')
            && name.ends_with(".md")
            && !root.join("SKILL.md").is_file())
}
