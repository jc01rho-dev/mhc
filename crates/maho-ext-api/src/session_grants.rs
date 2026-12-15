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
