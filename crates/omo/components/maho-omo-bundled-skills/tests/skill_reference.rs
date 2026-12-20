use crate::support;

use std::collections::BTreeMap;
use std::path::Path;

use maho_omo_bundled_skills::{HostCommandInfo, bundled_skill_reference};

fn skill_command(name: &str, owner_path: Option<&Path>) -> HostCommandInfo {
    HostCommandInfo {
        name: format!("skill:{name}"),
        description: Some("loaded".to_owned()),
        source: "skill".to_owned(),
        source_info_path: owner_path.map(|path| path.to_string_lossy().into_owned()),
    }
}

fn reference(
    root: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    commands: Option<&[HostCommandInfo]>,
    name: &str,
) -> String {
    bundled_skill_reference(root, home, env, commands).reference(name)
}

#[test]
fn given_no_listing_entry_and_no_denylist_when_the_reference_is_built_then_it_names_the_built_in_skill()
 {
    let root = tempfile::tempdir().expect("temp");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let env = support::env_for_home(&home);
    let skills = root.path().join("skills");

    assert_eq!(
        reference(&skills, &home, &env, None, "ulw-plan"),
        "the built-in `ulw-plan` skill"
    );
}

#[test]
fn given_a_disabled_skill_when_the_reference_is_built_then_it_falls_back_to_the_bundled_path() {
    let root = tempfile::tempdir().expect("temp");
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join(".omo")).expect("config dir");
    std::fs::write(
        home.join(".omo/omo.jsonc"),
        "{\"disabled_skills\":[\"ulw-plan\"]}",
    )
    .expect("config");
    let env = support::env_for_home(&home);
    let skills = root.path().join("skills");

    assert_eq!(
        reference(&skills, &home, &env, None, "ulw-plan"),
        skills
            .join("ulw-plan")
            .join("SKILL.md")
            .to_string_lossy()
            .into_owned()
    );
}

#[test]
fn given_a_shadowing_listing_entry_when_the_reference_is_built_then_it_falls_back_to_the_bundled_path()
 {
    let root = tempfile::tempdir().expect("temp");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let env = support::env_for_home(&home);
    let skills = root.path().join("skills");
    let commands = [skill_command(
        "ulw-plan",
        Some(Path::new("/home/me/.omo/skills/ulw-plan/SKILL.md")),
    )];

    assert_eq!(
        reference(&skills, &home, &env, Some(commands.as_slice()), "ulw-plan"),
        skills
            .join("ulw-plan")
            .join("SKILL.md")
            .to_string_lossy()
            .into_owned()
    );
}

#[test]
fn given_the_listing_resolves_the_bundled_copy_when_the_reference_is_built_then_it_names_the_built_in_skill()
 {
    let root = tempfile::tempdir().expect("temp");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let env = support::env_for_home(&home);
    let skills = root.path().join("skills");
    let builtin = skills.join("ulw-plan").join("SKILL.md");
    std::fs::create_dir_all(builtin.parent().expect("parent")).expect("skill dir");
    std::fs::write(&builtin, "---\nname: ulw-plan\n---\n").expect("skill file");
    let commands = [skill_command("ulw-plan", Some(&builtin))];

    assert_eq!(
        reference(&skills, &home, &env, Some(commands.as_slice()), "ulw-plan"),
        "the built-in `ulw-plan` skill"
    );
}
