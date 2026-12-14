//! A session grant policy (`open_session.persona.grants`, senpi `core/session-grants.ts`, senpi#7944): an
//! IAM-style session policy. Absent, the session is unrestricted; present, only the listed grants hold. The
//! engine enforces `context.files`, `skills`, `prompt_templates` and `extensions.prompt`; every other
//! well-formed name passes through to the session's extensions (`ctx.session.grants`), which define and
//! enforce their own (`memory.read`, `files.write`, `secrets.use`, ...).
pub use maho_ext_api::session_grants::{
    GRANT_CONTEXT_FILES, GRANT_EXTENSIONS_PROMPT, GRANT_MEMORY_READ, GRANT_MEMORY_WRITE,
    GRANT_PROMPT_TEMPLATES, GRANT_SKILLS, grant_holds, session_grant_set,
};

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

/// The resource-loader withholding a policy-governed session is built with (senpi `grantedResourceLoaderOptions`):
/// without `context.files` no context file is read; without `skills` / `prompt_templates` the loader discovers
/// none. Each flag follows its own grant and only ever turns on, so the host's own inputs stay in force; the
/// session applies this over them on every store of its inputs. A skill or template an explicit path or
/// `resources_discover` supplies is withheld where the session takes resources in
/// (`AgentSession::set_prompt_resources_with_diagnostics`), not by these flags.
pub fn apply_grants_to_inputs(
    inputs: &mut crate::resource_loader::ResourceLoaderInputs,
    held: Option<&std::collections::BTreeSet<String>>,
) {
    if !grant_holds(held, GRANT_CONTEXT_FILES) {
        inputs.no_context_files = true;
    }
    if !grant_holds(held, GRANT_SKILLS) {
        inputs.no_skills = true;
    }
    if !grant_holds(held, GRANT_PROMPT_TEMPLATES) {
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

    // senpi#7944 review HIGH 1: each flag follows its own grant, whatever else the policy holds.
    #[test]
    fn grants_withhold_context_skills_and_prompt_templates_only() {
        let withheld = |grants: Option<&[&str]>| {
            let names: Option<Vec<String>> =
                grants.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
            let mut inputs = crate::resource_loader::ResourceLoaderInputs::default();
            apply_grants_to_inputs(&mut inputs, session_grant_set(names.as_deref()).as_ref());
            (
                inputs.no_context_files,
                inputs.no_skills,
                inputs.no_prompt_templates,
            )
        };
        assert_eq!(withheld(None), (false, false, false));
        assert_eq!(withheld(Some(&[])), (true, true, true));
        assert_eq!(withheld(Some(&["context.files"])), (false, true, true));
        assert_eq!(withheld(Some(&["skills"])), (true, false, true));
        assert_eq!(withheld(Some(&["prompt_templates"])), (true, true, false));
        assert_eq!(
            withheld(Some(&["context.files", "skills", "prompt_templates"])),
            (false, false, false)
        );
        // The inputs the host brought stay in force: a policy only adds withholding.
        let mut inputs = crate::resource_loader::ResourceLoaderInputs {
            no_skills: true,
            ..Default::default()
        };
        let held = session_grant_set(Some(&["skills".to_owned()]));
        apply_grants_to_inputs(&mut inputs, held.as_ref());
        assert!(inputs.no_skills);
    }
}
