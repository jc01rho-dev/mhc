//! Port of senpi `packages/coding-agent/src/core/untrusted-project-skills.ts` (senpi#8324).
//!
//! Which parts of a project skill an untrusted project may not bring: a skill that can run code or
//! widen tools needs the person's trust; a skill that is only instruction text loads anyway, like
//! the project's context files.

use std::path::Path;

use crate::diagnostics::{ResourceDiagnostic, ResourceDiagnosticType};

/// One project skill held back from an untrusted project, with the reasons it is not text-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrustedSkill {
    pub path: String,
    pub reasons: Vec<String>,
}

/// Frontmatter keys that start a server, name a hook, or grant tools or permissions.
const CODE_OR_PERMISSION_KEYS: [&str; 6] = [
    "mcp",
    "hooks",
    "allowed-tools",
    "allowedTools",
    "permission",
    "permissions",
];
/// Files a skill folder may hold and still be only text.
const TEXT_EXTENSIONS: [&str; 4] = ["md", "mdx", "markdown", "txt"];
/// The ignore files skill discovery itself reads (senpi#5060).
const IGNORE_FILES: [&str; 3] = [".gitignore", ".ignore", ".fdignore"];

fn is_text_name(name: &str) -> bool {
    if IGNORE_FILES.contains(&name) {
        return true;
    }
    Path::new(name)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_lowercase)
        .is_some_and(|extension| TEXT_EXTENSIONS.contains(&extension.as_str()))
}

/// `firstNonTextFile`: why `dir` (under `root`) is not only instruction text, from its first offending entry in
/// Node `readdirSync` order: a symlink (it can point anywhere, so nothing proves it is text), the `mcp.json`
/// sidecar, or another bundled file. `None` when everything is text.
fn first_non_text_file(dir: &Path, root: &Path) -> std::io::Result<Option<String>> {
    for entry in crate::utils::read_dir_sorted(dir)? {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .map(|stripped| stripped.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string_lossy().into_owned())
            .replace('\\', "/");
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Ok(Some(format!("symlink {relative}")));
        }
        if file_type.is_dir() {
            if let Some(found) = first_non_text_file(&path, root)? {
                return Ok(Some(found));
            }
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_text_name(&name) {
            continue;
        }
        return Ok(Some(if relative == "mcp.json" {
            relative
        } else {
            format!("bundled file {relative}")
        }));
    }
    Ok(None)
}

/// `untrustedProjectSkillBlockers`: why `skillFile` (a discovered SKILL.md, or a root markdown
/// skill) may not load from an untrusted project; empty when it is plain instruction text. A file
/// or folder that cannot be read counts as a reason, never as text.
pub fn untrusted_project_skill_blockers(skill_file: &str) -> Vec<String> {
    let mut reasons: Vec<String> = Vec::new();
    let content = match std::fs::read_to_string(skill_file) {
        Ok(content) => content,
        Err(_) => return vec!["unreadable skill file".to_owned()],
    };
    let frontmatter = match crate::frontmatter::parse_frontmatter(&content) {
        Ok(parsed) => parsed.frontmatter,
        Err(_) => return vec!["unreadable skill file".to_owned()],
    };
    for key in CODE_OR_PERMISSION_KEYS {
        // Upstream tests `frontmatter[key] !== undefined`: naming the key is enough, even with an
        // empty value (`mcp:` alone parses to null).
        if frontmatter.get(key).is_some() {
            reasons.push(format!("{key} frontmatter"));
        }
    }
    // Only a SKILL.md owns its folder; a root markdown skill shares the skills folder with its
    // siblings.
    let skill_path = Path::new(skill_file);
    if skill_path.file_name() != Some(std::ffi::OsStr::new("SKILL.md")) {
        return reasons;
    }
    let Some(dir) = skill_path.parent() else {
        reasons.push("unreadable skill folder".to_owned());
        return reasons;
    };
    match first_non_text_file(dir, dir) {
        Ok(Some(reason)) => reasons.push(reason),
        Ok(None) => {}
        Err(_) => reasons.push("unreadable skill folder".to_owned()),
    }
    reasons
}

/// `untrustedProjectSkillDiagnostics`: one warning per project skill held back because the project
/// is not trusted, saying why and how to load it.
pub fn untrusted_project_skill_diagnostics(skills: &[UntrustedSkill]) -> Vec<ResourceDiagnostic> {
    skills
        .iter()
        .map(|UntrustedSkill { path, reasons }| {
            let display = if Path::new(path).file_name()
                == Some(std::ffi::OsStr::new("SKILL.md"))
            {
                Path::new(path)
                    .parent()
                    .map(|parent| parent.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.clone())
            } else {
                path.clone()
            };
            ResourceDiagnostic {
                category: Some("skill-untrusted".to_owned()),
                diagnostic_type: ResourceDiagnosticType::Warning,
                kind: None,
                hint: None,
                message: format!(
                    "Skill not loaded: {display} can run code or widen tools ({}) and this project is not trusted. Trust the project with /trust and restart (or start with --approve) to load it.",
                    reasons.join(", ")
                ),
                path: Some(path.clone()),
                collision: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(path, content).expect("write");
    }

    fn skill(dir: &Path, name: &str, frontmatter: &str, files: &[(&str, &str)]) -> PathBuf {
        let file = dir.join(name).join("SKILL.md");
        write(
            &file,
            &format!("---\nname: {name}\ndescription: fixture\n{frontmatter}---\nbody\n"),
        );
        for (relative, text) in files {
            write(&dir.join(name).join(relative), text);
        }
        file
    }

    #[test]
    fn plain_instruction_text_has_no_blockers() {
        let dir = crate::test_support::isolated_tempdir();
        let file = skill(
            dir.path().join("skills").as_path(),
            "plain",
            "",
            &[("reference/notes.md", "more text")],
        );
        assert!(untrusted_project_skill_blockers(&file.to_string_lossy()).is_empty());
    }

    #[test]
    fn a_bundled_script_blocks_with_its_relative_path() {
        let dir = crate::test_support::isolated_tempdir();
        let file = skill(
            dir.path().join("skills").as_path(),
            "scripted",
            "",
            &[("scripts/run.sh", "echo hi\n")],
        );
        assert_eq!(
            untrusted_project_skill_blockers(&file.to_string_lossy()),
            vec!["bundled file scripts/run.sh".to_owned()]
        );
    }

    #[test]
    fn an_mcp_json_sidecar_blocks_as_mcp_json() {
        let dir = crate::test_support::isolated_tempdir();
        let file = skill(
            dir.path().join("skills").as_path(),
            "sidecar",
            "",
            &[("mcp.json", "{}")],
        );
        assert_eq!(
            untrusted_project_skill_blockers(&file.to_string_lossy()),
            vec!["mcp.json".to_owned()]
        );
    }

    #[test]
    fn code_or_permission_frontmatter_keys_block_even_when_empty() {
        let dir = crate::test_support::isolated_tempdir();
        let root = dir.path().join("skills");
        let mcp = skill(&root, "mcp", "mcp:\n", &[]);
        assert_eq!(
            untrusted_project_skill_blockers(&mcp.to_string_lossy()),
            vec!["mcp frontmatter".to_owned()]
        );
        let tools = skill(&root, "tools", "allowed-tools: Bash\n", &[]);
        assert_eq!(
            untrusted_project_skill_blockers(&tools.to_string_lossy()),
            vec!["allowed-tools frontmatter".to_owned()]
        );
        let permission = skill(&root, "perm", "permission:\n  bash: allow\n", &[]);
        assert_eq!(
            untrusted_project_skill_blockers(&permission.to_string_lossy()),
            vec!["permission frontmatter".to_owned()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_entry_blocks_as_a_symlink() {
        let dir = crate::test_support::isolated_tempdir();
        let file = skill(dir.path().join("skills").as_path(), "linked", "", &[]);
        let target = dir.path().join("elsewhere");
        std::fs::create_dir_all(&target).expect("target");
        std::os::unix::fs::symlink(&target, file.parent().expect("skill dir").join("refs.md"))
            .expect("symlink");
        assert_eq!(
            untrusted_project_skill_blockers(&file.to_string_lossy()),
            vec!["symlink refs.md".to_owned()]
        );
    }

    #[test]
    fn a_missing_skill_file_is_unreadable() {
        let dir = crate::test_support::isolated_tempdir();
        let missing = dir.path().join("gone").join("SKILL.md");
        assert_eq!(
            untrusted_project_skill_blockers(&missing.to_string_lossy()),
            vec!["unreadable skill file".to_owned()]
        );
    }

    #[test]
    fn diagnostics_name_the_skill_folder_and_how_to_trust() {
        let dir = crate::test_support::isolated_tempdir();
        let file = skill(
            dir.path().join("skills").as_path(),
            "scripted",
            "",
            &[("scripts/run.sh", "echo hi\n")],
        );
        let path = file.to_string_lossy().into_owned();
        let diagnostics = untrusted_project_skill_diagnostics(&[UntrustedSkill {
            path: path.clone(),
            reasons: vec!["bundled file scripts/run.sh".to_owned()],
        }]);
        assert_eq!(diagnostics.len(), 1);
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.category.as_deref(), Some("skill-untrusted"));
        assert_eq!(diagnostic.path.as_deref(), Some(path.as_str()));
        assert!(diagnostic.message.contains("bundled file scripts/run.sh"));
        assert!(diagnostic.message.contains("/trust"));
    }
}
