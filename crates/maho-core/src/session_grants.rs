//! A session grant policy (`open_session.persona.grants`, senpi `core/session-grants.ts`, senpi#7944): an
//! IAM-style session policy. Absent, the session is unrestricted; present, only the listed grants hold. The
//! engine enforces `context.files`, `skills`, `prompt_templates` and `extensions.prompt`; every other
//! well-formed name passes through to the session's extensions (`ctx.session.grants`), which define and
//! enforce their own (`memory.read`, `files.write`, `secrets.use`, ...).
use std::collections::BTreeSet;

/// AGENTS.md / CLAUDE.md from the agent dir, the global path, home and the cwd's ancestors, and nested ones on reads.
pub const GRANT_CONTEXT_FILES: &str = "context.files";
pub const GRANT_SKILLS: &str = "skills";
pub const GRANT_PROMPT_TEMPLATES: &str = "prompt_templates";
/// Extension system-prompt text; without it only handlers registered `{ policySafe: true }` change the prompt.
pub const GRANT_EXTENSIONS_PROMPT: &str = "extensions.prompt";
/// Enforced by the memory extension (omo's memory component), not the engine.
pub const GRANT_MEMORY_READ: &str = "memory.read";
pub const GRANT_MEMORY_WRITE: &str = "memory.write";

const MAX_SESSION_GRANTS: usize = 256;
const MAX_GRANT_NAME_LENGTH: usize = 256;

/// Detail for a malformed `persona.grants`, or `None` when it is absent or well formed.
pub fn session_grants_error(value: Option<&serde_json::Value>) -> Option<String> {
    let value = value?;
    let shape = || {
        format!(
            "persona.grants must be a list of non-empty grant names of at most {MAX_GRANT_NAME_LENGTH} characters, without surrounding whitespace or control characters."
        )
    };
    let Some(names) = value.as_array() else {
        return Some(shape());
    };
    if !names.iter().all(|name| {
        name.as_str().is_some_and(|name| {
            !name.is_empty()
                && name.chars().count() <= MAX_GRANT_NAME_LENGTH
                && name.trim() == name
                && !name.chars().any(char::is_control)
        })
    }) {
        return Some(shape());
    }
    if names.len() > MAX_SESSION_GRANTS {
        return Some(format!(
            "persona.grants allows at most {MAX_SESSION_GRANTS} names."
        ));
    }
    None
}

/// The policy a session runs under: `None` is unrestricted. Any gateway form passes verbatim
/// (`chat.respond@room:abc`, `files.write:/srv`); a padded name would match no check an extension makes,
/// so it is refused, never trimmed.
pub fn session_grant_set(grants: Option<&[String]>) -> Option<BTreeSet<String>> {
    grants.map(|names| names.iter().cloned().collect())
}

/// Whether `grant` holds under `grants` (an unrestricted session holds every grant).
pub fn grant_holds(grants: Option<&BTreeSet<String>>, grant: &str) -> bool {
    grants.is_none_or(|held| held.contains(grant))
}

/// The resource-loader withholding a policy-governed session is built with: without `context.files` no
/// context file is read; without `skills` / `prompt_templates` none is listed, whatever path supplied it
/// (settings, the host's own `--skill` / `--prompt-template` flags, an extension's `resources_discover`).
/// Empty for an unrestricted session. Applied last over the host's own inputs (senpi `grantedResourceLoaderOptions`).
pub fn apply_grants_to_inputs(
    inputs: &mut crate::resource_loader::ResourceLoaderInputs,
    grants: Option<&[String]>,
) {
    let held = session_grant_set(grants);
    if !grant_holds(held.as_ref(), GRANT_CONTEXT_FILES) {
        inputs.no_context_files = true;
    }
    if !grant_holds(held.as_ref(), GRANT_SKILLS) {
        inputs.no_skills = true;
    }
    if !grant_holds(held.as_ref(), GRANT_PROMPT_TEMPLATES) {
        inputs.no_prompt_templates = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn valid_grants_pass_and_malformed_ones_are_refused() {
        assert_eq!(session_grants_error(None), None);
        assert_eq!(
            session_grants_error(Some(&json!(["context.files", "files.write:/srv"]))),
            None
        );
        assert!(session_grants_error(Some(&json!("context.files"))).is_some());
        assert!(session_grants_error(Some(&json!([" padded"]))).is_some());
        assert!(session_grants_error(Some(&json!(["trailing "]))).is_some());
        assert!(session_grants_error(Some(&json!([""]))).is_some());
        assert!(session_grants_error(Some(&json!(["a\u{1}b"]))).is_some());
        assert!(session_grants_error(Some(&json!([42]))).is_some());
        let too_many: Vec<String> = (0..257).map(|i| format!("g{i}")).collect();
        assert!(session_grants_error(Some(&json!(too_many))).is_some());
        let too_long = "x".repeat(257);
        assert!(session_grants_error(Some(&json!([too_long]))).is_some());
    }

    #[test]
    fn unrestricted_holds_everything_and_present_holds_only_listed() {
        assert!(grant_holds(None, GRANT_SKILLS));
        let held = session_grant_set(Some(&["skills".to_owned()]));
        assert!(grant_holds(held.as_ref(), GRANT_SKILLS));
        assert!(!grant_holds(held.as_ref(), GRANT_CONTEXT_FILES));
        let empty = session_grant_set(Some(&[]));
        assert!(!grant_holds(empty.as_ref(), GRANT_SKILLS));
    }

    #[test]
    fn grants_withhold_context_skills_and_prompt_templates_only() {
        let mut inputs = crate::resource_loader::ResourceLoaderInputs::default();
        apply_grants_to_inputs(&mut inputs, Some(&["skills".to_owned()]));
        assert!(inputs.no_context_files);
        assert!(!inputs.no_skills);
        assert!(inputs.no_prompt_templates);
        let mut open = crate::resource_loader::ResourceLoaderInputs::default();
        apply_grants_to_inputs(&mut open, None);
        assert!(!open.no_context_files && !open.no_skills && !open.no_prompt_templates);
    }
}
