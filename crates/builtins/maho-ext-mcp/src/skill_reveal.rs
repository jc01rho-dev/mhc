//! Port of senpi `packages/coding-agent/src/core/extensions/builtin/mcp/skill-reveal.ts`.
//!
//! Skills-carry-MCP (senpi todo 37): skills declaring MCP servers (an `mcp.json` sidecar or a `SKILL.md`
//! frontmatter `mcp` block) register lazily with their tools hidden. Loading a skill — its `/skill:<name>`
//! input, or the model reading the skill's own `SKILL.md` — reveals that skill's `includeTools` matches for
//! the rest of the session.
//!
//! Upstream keeps one reveal state per execution scope (brain/hand S16c) in a `WeakMap<object, state>` keyed
//! by `ctx.sessionManager` (or a runtime key when a scope has no session). A runtime serving several scopes
//! keeps one state per scope, so one scope's turn does not replace another's skills and one scope's
//! `/skill:<name>` does not use up another's reveal of the same skill. A `WeakMap` entry dies with its session
//! object; the native port keys the same state by the session id `ctx.session_manager.session_id()` reports and
//! drops it when the session shuts down.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, PoisonError},
};

use maho_ext_api::ExtensionFailure;
use maho_ext_tool_search::service::FeederActivate;

use crate::skills::{
    RegisteredSkillTool, SkillLike, SkillMcpDeclarations, parse_skill_mcp_declarations,
    skill_activation_targets,
};

/// Upstream `/^\s*\/skill:([A-Za-z0-9._-]+)/`: the skill a submitted input loads, if any.
pub fn skill_invocation_name(text: &str) -> Option<&str> {
    let name = text.trim_start().strip_prefix("/skill:")?;
    let end = name
        .find(|character: char| {
            !(character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
        })
        .unwrap_or(name.len());
    if end == 0 {
        return None;
    }
    Some(&name[..end])
}

/// Upstream `getTierBSearchable` + `activateSkillMcpTools`, published as one snapshot: the session's
/// registered searchable MCP tools plus the registration's activate callback. Upstream reads both off
/// `binding.registration` synchronously; the native service lives behind an async mutex, so registration
/// publishes this snapshot and the reveal hooks read it without ever taking the service lock (an input
/// hook would otherwise queue behind an in-flight attach).
#[derive(Clone)]
pub struct SkillRevealAccess {
    pub searchable: Vec<RegisteredSkillTool>,
    pub activate: FeederActivate,
}

/// The published snapshot, shared between the service (writer, after each registration) and the reveal hooks
/// (readers, lock-free with respect to the service mutex).
pub type SkillRevealHandle = std::sync::Arc<Mutex<Option<SkillRevealAccess>>>;

#[derive(Default)]
struct ScopeState {
    declarations: SkillMcpDeclarations,
    skills: BTreeMap<String, SkillLike>,
    loaded: BTreeSet<String>,
}

/// One turn's skill list and its reveal bookkeeping, per execution scope.
#[derive(Default)]
pub struct McpSkillReveal {
    scopes: Mutex<BTreeMap<String, ScopeState>>,
}

impl McpSkillReveal {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_state<T>(&self, scope: &str, visit: impl FnOnce(&mut ScopeState) -> T) -> T {
        let mut scopes = self.scopes.lock().unwrap_or_else(PoisonError::into_inner);
        visit(scopes.entry(scope.to_owned()).or_default())
    }

    /// Upstream `startTurn`: the scope's turn lists `skills`, whose declarations the caller attaches their
    /// servers from.
    pub async fn start_turn(&self, scope: &str, skills: &[SkillLike]) -> SkillMcpDeclarations {
        let declarations = parse_skill_mcp_declarations(skills).await;
        self.with_state(scope, |state| {
            state.skills = skills
                .iter()
                .map(|skill| (skill.name.clone(), skill.clone()))
                .collect();
            state.declarations = declarations;
            state.declarations.clone()
        })
    }

    /// The skills this scope's turn listed, to recognize a read of a skill's own file. A scope with no state
    /// lists nothing, and the lookup never creates one: upstream `skills()` goes through `stateOf`, but a
    /// lookup that allocated an entry here would leave empty state behind for every id ever asked about.
    pub fn skills(&self, scope: &str) -> Vec<(String, SkillLike)> {
        let scopes = self.scopes.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(state) = scopes.get(scope) else {
            return Vec::new();
        };
        state
            .skills
            .iter()
            .map(|(name, skill)| (name.clone(), skill.clone()))
            .collect()
    }

    /// Drop this scope's state once its session is over (upstream's `WeakMap` entry goes away with the
    /// session object). Without this a long-lived runtime keeps every session's skills and loaded marks, and a
    /// later session that reuses an id would inherit a loaded mark while its own registration hides the tools
    /// again, so the read that should reveal them would reveal nothing.
    pub fn forget_scope(&self, scope: &str) {
        self.scopes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(scope);
    }

    /// How many scopes still hold state, so a test can pin that a finished session leaves none behind.
    pub fn retained_scopes(&self) -> usize {
        self.scopes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Upstream `reveal`: a skill this scope never listed, or already revealed, reveals nothing again.
    /// Returns the registered tool names to activate, empty when the skill matches none; the loaded mark is
    /// taken either way, exactly as upstream takes it before asking for targets.
    pub fn reveal(
        &self,
        scope: &str,
        skill_name: &str,
        registered: &[RegisteredSkillTool],
    ) -> Vec<String> {
        let mut scopes = self.scopes.lock().unwrap_or_else(PoisonError::into_inner);
        // A scope with no state listed nothing, so nothing can be revealed for it; do not allocate one here.
        let Some(state) = scopes.get_mut(scope) else {
            return Vec::new();
        };
        if state.loaded.contains(skill_name) || !state.skills.contains_key(skill_name) {
            return Vec::new();
        }
        state.loaded.insert(skill_name.to_owned());
        skill_activation_targets(&state.declarations, skill_name, registered)
    }
}

/// The skills a `read` call's `path` names, each whose own file is that exact path or one it ends with
/// (upstream `path === skill.filePath || path.endsWith(skill.filePath)`, checked for every listed skill).
/// A skill with no file path never matches: `path.ends_with("")` is true, so an empty path would claim every
/// read in the session and reveal that skill's tools for a file nobody touched.
pub fn revealed_skills_for_read(skills: &[(String, SkillLike)], path: &str) -> Vec<String> {
    skills
        .iter()
        .filter(|(_, skill)| {
            let file_path = skill.file_path.to_string_lossy();
            !file_path.is_empty() && (path == file_path || path.ends_with(&*file_path))
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Upstream's `options.activate(targets)` call, which returns `void`: a refusal is reported, never raised
/// into the tool call the reveal was observing. The bound is the registered `FeederActivate` itself, so the
/// caller passes the shared callback without a coercion.
pub fn activate_targets(
    activate: &(dyn Fn(&[String]) -> Result<(), ExtensionFailure> + Send + Sync),
    targets: &[String],
) {
    if targets.is_empty() {
        return;
    }
    if let Err(error) = activate(targets) {
        maho_ext_api::diagnostic(&format!("MCP skill reveal failed: {}", error.message));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn skill(root: &std::path::Path, name: &str, tools: &str) -> SkillLike {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("create the skill dir");
        let file_path = dir.join("SKILL.md");
        std::fs::write(
            &file_path,
            format!("---\nmcp:\n  fx:\n    command: node\n    includeTools: [{tools}]\n---\nBody"),
        )
        .expect("write SKILL.md");
        SkillLike {
            name: name.into(),
            file_path,
            base_dir: dir,
            ..Default::default()
        }
    }

    fn registered() -> Vec<RegisteredSkillTool> {
        vec![
            RegisteredSkillTool {
                name: "mcp_fx_alpha".into(),
                tool_name: "alpha".into(),
                server: "fx".into(),
            },
            RegisteredSkillTool {
                name: "mcp_fx_beta".into(),
                tool_name: "beta".into(),
                server: "fx".into(),
            },
        ]
    }

    #[tokio::test]
    async fn reveals_a_listed_skills_matching_tools_once() {
        let root = tempfile::tempdir().expect("temp dir");
        let reveal = McpSkillReveal::new();
        let skills = [skill(root.path(), "one", "alpha")];
        reveal.start_turn("scope", &skills).await;

        assert_eq!(
            reveal.reveal("scope", "one", &registered()),
            vec!["mcp_fx_alpha"]
        );
        assert!(
            reveal.reveal("scope", "one", &registered()).is_empty(),
            "a second reveal of the same skill activates nothing again"
        );
    }

    #[tokio::test]
    async fn a_skill_the_turn_never_listed_reveals_nothing() {
        let root = tempfile::tempdir().expect("temp dir");
        let reveal = McpSkillReveal::new();
        reveal
            .start_turn("scope", &[skill(root.path(), "one", "alpha")])
            .await;

        assert!(reveal.reveal("scope", "other", &registered()).is_empty());
    }

    #[tokio::test]
    async fn one_scopes_reveal_does_not_use_up_anothers() {
        let root = tempfile::tempdir().expect("temp dir");
        let reveal = McpSkillReveal::new();
        let skills = [skill(root.path(), "one", "alpha")];
        reveal.start_turn("brain", &skills).await;
        reveal.start_turn("hand", &skills).await;

        assert_eq!(
            reveal.reveal("brain", "one", &registered()),
            vec!["mcp_fx_alpha"]
        );
        assert_eq!(
            reveal.reveal("hand", "one", &registered()),
            vec!["mcp_fx_alpha"],
            "each scope reveals its own listing"
        );
    }

    #[tokio::test]
    async fn a_later_turn_replaces_only_its_own_scopes_skills() {
        let root = tempfile::tempdir().expect("temp dir");
        let reveal = McpSkillReveal::new();
        reveal
            .start_turn("brain", &[skill(root.path(), "one", "alpha")])
            .await;
        reveal
            .start_turn("hand", &[skill(root.path(), "two", "beta")])
            .await;

        assert_eq!(
            reveal
                .skills("brain")
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            vec!["one"]
        );
        assert_eq!(
            reveal
                .skills("hand")
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            vec!["two"]
        );
    }

    #[tokio::test]
    async fn start_turn_returns_the_declarations_it_stored() {
        let root = tempfile::tempdir().expect("temp dir");
        let reveal = McpSkillReveal::new();
        let declarations = reveal
            .start_turn("scope", &[skill(root.path(), "one", "alpha")])
            .await;
        assert_eq!(declarations.servers.keys().collect::<Vec<_>>(), vec!["fx"]);
        assert_eq!(
            declarations.servers["fx"].raw["command"],
            json!("node"),
            "the stored declaration is the skill's own server config"
        );
    }

    #[test]
    fn a_read_of_a_listed_skills_file_names_that_skill() {
        let root = tempfile::tempdir().expect("temp dir");
        let one = skill(root.path(), "one", "alpha");
        let skills = vec![("one".to_owned(), one.clone())];

        assert_eq!(
            revealed_skills_for_read(&skills, &one.file_path.to_string_lossy()),
            vec!["one"]
        );
        assert_eq!(
            revealed_skills_for_read(&skills, &format!("/prefix{}", one.file_path.display())),
            vec!["one"],
            "upstream `path.endsWith(skill.filePath)` recognizes a path that names the same file"
        );
        assert!(revealed_skills_for_read(&skills, "/elsewhere/OTHER.md").is_empty());
    }

    #[test]
    fn a_lookup_does_not_create_scope_state() {
        let reveal = McpSkillReveal::new();
        assert!(reveal.skills("never-seen").is_empty());
        assert!(reveal.reveal("never-seen", "one", &registered()).is_empty());
        assert_eq!(
            reveal.retained_scopes(),
            0,
            "recognizing a read must not leave empty state for a scope that has none"
        );
    }

    #[tokio::test]
    async fn forgetting_a_scope_drops_its_skills_and_loaded_marks() {
        let root = tempfile::tempdir().expect("temp dir");
        let reveal = McpSkillReveal::new();
        let skills = [skill(root.path(), "one", "alpha")];
        reveal.start_turn("scope", &skills).await;
        assert_eq!(
            reveal.reveal("scope", "one", &registered()),
            vec!["mcp_fx_alpha"]
        );
        assert_eq!(reveal.retained_scopes(), 1);

        reveal.forget_scope("scope");
        assert_eq!(
            reveal.retained_scopes(),
            0,
            "a finished session keeps no per-session state"
        );
        assert!(reveal.skills("scope").is_empty());

        let servers = reveal
            .start_turn("scope", &skills)
            .await
            .servers
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(servers, vec!["fx"], "the scope starts over from nothing");
        assert_eq!(
            reveal.reveal("scope", "one", &registered()),
            vec!["mcp_fx_alpha"],
            "a later session that reuses the id reveals the skill its own registration hid again"
        );
    }

    #[test]
    fn a_skill_with_no_file_path_matches_no_read() {
        let root = tempfile::tempdir().expect("temp dir");
        let real = skill(root.path(), "one", "alpha");
        let pathless = SkillLike {
            name: "two".into(),
            file_path: std::path::PathBuf::new(),
            base_dir: root.path().to_path_buf(),
            ..Default::default()
        };
        let skills = vec![
            ("one".to_owned(), real.clone()),
            ("two".to_owned(), pathless),
        ];

        assert!(
            revealed_skills_for_read(&skills, "/tmp/notes.md").is_empty(),
            "a skill with an empty file path must not claim every read in the session"
        );
        assert_eq!(
            revealed_skills_for_read(&skills, &real.file_path.to_string_lossy()),
            vec!["one"],
            "a skill that does have a file path still matches it"
        );
    }

    #[test]
    fn a_skill_invocation_names_the_skill_it_loads() {
        assert_eq!(skill_invocation_name("/skill:deploy now"), Some("deploy"));
        assert_eq!(skill_invocation_name("  /skill:a.b-c_d"), Some("a.b-c_d"));
        assert_eq!(skill_invocation_name("/skill:"), None);
        assert_eq!(skill_invocation_name("/skillx:deploy"), None);
        assert_eq!(skill_invocation_name("use /skill:deploy"), None);
    }

    #[test]
    fn an_activation_failure_is_reported_instead_of_raised() {
        let failed = |_: &[String]| -> Result<(), ExtensionFailure> {
            Err(ExtensionFailure::new("publication rejected"))
        };
        activate_targets(&failed, &["mcp_fx_alpha".into()]);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let ok = |names: &[String]| -> Result<(), ExtensionFailure> {
            calls.fetch_add(names.len(), std::sync::atomic::Ordering::SeqCst);
            Ok(())
        };
        activate_targets(&ok, &["mcp_fx_alpha".into(), "mcp_fx_beta".into()]);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        activate_targets(&ok, &[]);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "no target activates nothing"
        );
    }
}
