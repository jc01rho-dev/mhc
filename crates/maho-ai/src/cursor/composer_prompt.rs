//! Port of senpi packages/ai/src/cursor/composer-prompt.ts.

use std::sync::LazyLock;

use regex::Regex;

/**
 * Operating prefix for every Cursor-routed model.
 *
 * Cursor's server drives a fixed set of native tools (read, ls, grep, write,
 * delete, shell, the todo list) over the exec channel, and the client answers
 * those calls with its own tools of the same job. Every other client tool is
 * advertised as an MCP tool. Any model served there, whether Composer or a
 * resold Claude/GPT/Kimi model, therefore sees tool names that differ from the
 * ones the host prompt names, and without a map it calls names from Cursor's
 * own harness or names this client does not expose (senpi#3624). The tool map
 * is built per request from the tools actually advertised, so it can never name
 * a tool the session lacks.
 */
const CURSOR_CLIENT_INTRO: &str = "You are running in this client, not in Cursor.";
const CURSOR_FOREIGN_TOOLS_RULE: &str = "Tool names from other harnesses are unavailable here.";

/// Host tool name -> the Cursor-native tool that serves it through the exec bridge.
const CURSOR_NATIVE_STAND_INS: &[(&str, &str)] = &[
    ("read", "read"),
    ("ls", "ls"),
    ("grep", "grep"),
    ("write", "write"),
    ("delete", "delete"),
    ("bash", "shell"),
    ("todo", "todo list"),
];

/// Local tools Cursor already drives natively over the exec channel, so
/// advertising them again as MCP tools would give the model two ways to call
/// the same thing.
pub const CURSOR_NATIVE_TOOL_NAMES: &[&str] =
    &["read", "ls", "grep", "write", "delete", "bash", "todo"];

/// MCP server identifier every forwarded host tool is published under.
pub const CURSOR_MCP_PROVIDER_IDENTIFIER: &str = "pi-agent";

fn cursor_native_stand_in(name: &str) -> Option<&'static str> {
    CURSOR_NATIVE_STAND_INS
        .iter()
        .find(|(host_name, _)| *host_name == name)
        .map(|(_, native_name)| *native_name)
}

/// The tool map for one request: native stand-ins first, then the forwarded MCP tools by exact name.
fn build_cursor_tool_map_prompt(tool_names: &[&str]) -> String {
    let native_lines: Vec<String> = tool_names
        .iter()
        .filter_map(|name| {
            cursor_native_stand_in(name)
                .map(|native_name| format!("- {name} -> your built-in {native_name} tool"))
        })
        .collect();
    let mcp_names: Vec<&str> = tool_names
        .iter()
        .copied()
        .filter(|name| !CURSOR_NATIVE_TOOL_NAMES.contains(name))
        .collect();
    let mut sections = vec![format!(
        "{CURSOR_CLIENT_INTRO} {CURSOR_FOREIGN_TOOLS_RULE} Call only the tools named below."
    )];
    if !native_lines.is_empty() {
        sections.push(format!(
            "Your built-in tools serve this client's tools of the same job. When an instruction names the tool on the left, call the built-in tool on the right:\n{}",
            native_lines.join("\n")
        ));
    }
    if !mcp_names.is_empty() {
        sections.push(format!(
            "This client's other tools are MCP tools from the \"{CURSOR_MCP_PROVIDER_IDENTIFIER}\" server. Call them by these exact names: {}.",
            mcp_names.join(", ")
        ));
    }
    sections.join("\n\n")
}

/// The system blob that leads a Cursor request, or `None` when there is
/// nothing to add. Composer keeps its operating rules after the tool map; with
/// no advertised tools it falls back to its static tool line.
pub fn build_cursor_operating_prefix(
    model_id: Option<&str>,
    tool_names: &[&str],
) -> Option<String> {
    let composer = model_id.is_some_and(is_cursor_composer_model);
    if tool_names.is_empty() {
        return if composer {
            Some(CURSOR_COMPOSER_PROMPT.to_owned())
        } else {
            None
        };
    }
    let tool_map = build_cursor_tool_map_prompt(tool_names);
    Some(if composer {
        format!("{tool_map}\n\n{CURSOR_COMPOSER_OPERATING_RULES}")
    } else {
        tool_map
    })
}

/// Cursor Composer operating rules.
///
/// Composer 2 and 2.5 are Cursor's continued pretraining plus large-scale
/// agentic RL on top of Moonshot's Kimi K2.5 checkpoint, and Cursor trains them
/// inside essentially the same agent harness it serves them from
/// (arXiv:2603.24477; cursor.com/blog/composer-2-5). The policy is therefore
/// shaped around Cursor's own tool surface, and Cursor reports that a model
/// given an unfamiliar tool or edit format still works but spends more reasoning
/// tokens and makes more mistakes.
///
/// Driving Composer through this client is exactly that off-distribution case,
/// so the prefix supplies only what the host prompt cannot know: which tools
/// this wire surface actually exposes, and the operating rules for the habits
/// Cursor documents as trained-in. Everything the host prompt already covers
/// (verification depth, output style, commit policy) is deliberately absent:
/// K2-family models follow instructions strictly enough that restating an
/// existing rule buys nothing and dilutes the rules that are new.
///
/// The wording is positive and procedural rather than a stack of prohibitions.
/// A prohibition invites this family to spend reasoning deciding whether the
/// current case is the prohibited one, while a named tool and a terminal
/// condition install the behavior directly.
const CURSOR_COMPOSER_OPERATING_RULES: &str = "Reach for repository files through the native tools: read for file contents, ls for directory entries, grep for content and filename search, write to create or modify, delete to remove, diagnostics for a file's current errors. These carry line anchors and result metadata that shell output does not.\n\nKeep shell for terminal work: tests, builds, package scripts, git, and process control. Put only the command in the command string.\n\nTool arguments are the schema object the tool declares. Keep explanation and markdown in your message text, where it belongs.\n\nRead a file before you edit it, and read it again after any write before relying on its contents. Copy line anchors from the most recent tool output rather than computing or adjusting them; when an anchor is rejected, re-read and use the anchors that come back.\n\nRun independent searches and reads together in one batch. Keep dependent steps in sequence, and let a step that needs the previous result wait for it.\n\nA task is finished when the requested behavior is in place and you have watched it work: the relevant test, build, or command run, and its output read. Until you have that, keep going. If something remains unproven or broken, say which part and why.\n\nWhen asked a question, answer it from the code and stop there. Edit when a change was requested or when a fix is confirmed.";

/// The port of the TS `CURSOR_COMPOSER_PROMPT` export.
pub const CURSOR_COMPOSER_PROMPT: &str = "You are running in this client, not in Cursor. Your tools on this surface are read, ls, grep, write, delete, diagnostics, and shell. Tool names from other harnesses are unavailable here.\n\nReach for repository files through the native tools: read for file contents, ls for directory entries, grep for content and filename search, write to create or modify, delete to remove, diagnostics for a file's current errors. These carry line anchors and result metadata that shell output does not.\n\nKeep shell for terminal work: tests, builds, package scripts, git, and process control. Put only the command in the command string.\n\nTool arguments are the schema object the tool declares. Keep explanation and markdown in your message text, where it belongs.\n\nRead a file before you edit it, and read it again after any write before relying on its contents. Copy line anchors from the most recent tool output rather than computing or adjusting them; when an anchor is rejected, re-read and use the anchors that come back.\n\nRun independent searches and reads together in one batch. Keep dependent steps in sequence, and let a step that needs the previous result wait for it.\n\nA task is finished when the requested behavior is in place and you have watched it work: the relevant test, build, or command run, and its output read. Until you have that, keep going. If something remains unproven or broken, say which part and why.\n\nWhen asked a question, answer it from the code and stop there. Edit when a change was requested or when a fix is confirmed.";

/// Composer ids on this provider, e.g. `composer-2.5`, `composer-2.6-thinking-max`,
/// `composer-2.6-lite-medium-fast`. The match is name-based and version-agnostic because the
/// trained-in harness habits belong to the family rather than to any one release, and Cursor
/// serves ids ahead of its public docs.
///
/// Cursor also resells first-party Kimi models (`kimi-k2.7-code`, `kimi-k3-*`). Those are
/// ordinary hosted models rather than Cursor-harness-trained policies, so keying on the Composer
/// name keeps them out.
fn composer_model_id_pattern() -> &'static Regex {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|[/:._-])composer(?:[/:._-]|\d|$)")
            .unwrap_or_else(|error| panic!("static composer pattern: {error}"))
    });
    &PATTERN
}

pub fn is_cursor_composer_model(model_id: &str) -> bool {
    composer_model_id_pattern().is_match(model_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composes_the_composer_prompt_from_the_intro_and_operating_rules() {
        let (head, tail) = CURSOR_COMPOSER_PROMPT
            .split_once("\n\n")
            .expect("composer prompt has two paragraphs");
        assert_eq!(
            head,
            format!(
                "{CURSOR_CLIENT_INTRO} Your tools on this surface are read, ls, grep, write, delete, diagnostics, and shell. {CURSOR_FOREIGN_TOOLS_RULE}"
            )
        );
        assert_eq!(tail, CURSOR_COMPOSER_OPERATING_RULES);
    }

    #[test]
    fn builds_the_tool_map_from_the_advertised_tools() {
        let map =
            build_cursor_tool_map_prompt(&["read", "bash", "grep", "todo", "edit", "eval", "task"]);
        let lines: Vec<&str> = map.split('\n').collect();
        for (host, native) in [
            ("read", "read"),
            ("bash", "shell"),
            ("grep", "grep"),
            ("todo", "todo list"),
        ] {
            let line = lines
                .iter()
                .find(|line| line.starts_with(&format!("- {host} ")))
                .unwrap_or_else(|| panic!("missing stand-in line for {host}"));
            assert!(line.contains(native), "{line}");
        }
        for absent in ["ls", "write", "delete"] {
            assert!(
                !lines
                    .iter()
                    .any(|line| line.starts_with(&format!("- {absent} ")))
            );
        }
        for name in ["edit", "eval", "task"] {
            assert!(map.contains(name), "{map}");
        }
        assert!(map.contains(CURSOR_MCP_PROVIDER_IDENTIFIER));
    }

    #[test]
    fn operating_prefix_depends_on_the_model_and_the_advertised_tools() {
        assert_eq!(build_cursor_operating_prefix(None, &[]), None);
        assert_eq!(
            build_cursor_operating_prefix(Some("claude-4.5-sonnet"), &[]),
            None
        );
        assert_eq!(
            build_cursor_operating_prefix(Some("composer-2.6"), &[]),
            Some(CURSOR_COMPOSER_PROMPT.to_owned())
        );
        let plain = build_cursor_operating_prefix(Some("claude-4.5-sonnet"), &["read", "edit"])
            .expect("tool map");
        assert!(!plain.contains(CURSOR_COMPOSER_OPERATING_RULES));
        let composer = build_cursor_operating_prefix(Some("composer-2.6"), &["read", "edit"])
            .expect("tool map");
        assert!(composer.ends_with(CURSOR_COMPOSER_OPERATING_RULES));
        assert!(composer.starts_with(&plain));
    }

    #[derive(serde::Deserialize)]
    struct CatalogEntry {
        id: String,
    }

    fn catalog_ids() -> Vec<String> {
        let entries: Vec<CatalogEntry> = serde_json::from_str(include_str!(
            "../../tests/fixtures/cursor-usable-models-20260818.json"
        ))
        .expect("fixture");
        entries.into_iter().map(|entry| entry.id).collect()
    }

    #[test]
    fn matches_every_composer_id_the_live_catalog_capture_serves() {
        let composer_ids: Vec<String> = catalog_ids()
            .into_iter()
            .filter(|id| id.to_lowercase().contains("composer"))
            .collect();
        assert!(!composer_ids.is_empty());
        let unmatched: Vec<String> = composer_ids
            .into_iter()
            .filter(|id| !is_cursor_composer_model(id))
            .collect();
        assert_eq!(unmatched, Vec::<String>::new());
    }

    #[test]
    fn leaves_every_non_composer_catalog_id_alone() {
        let matched: Vec<String> = catalog_ids()
            .into_iter()
            .filter(|id| !id.to_lowercase().contains("composer"))
            .filter(|id| is_cursor_composer_model(id))
            .collect();
        assert_eq!(matched, Vec::<String>::new());
    }

    #[test]
    fn keeps_cursors_resold_first_party_kimi_models_out_of_the_composer_family() {
        for id in ["kimi-k2.7-code", "kimi-k3-high", "kimi-k3-low"] {
            assert!(
                !is_cursor_composer_model(id),
                "{id} must not be treated as composer"
            );
        }
    }

    #[test]
    fn matches_provider_qualified_and_future_composer_ids() {
        for id in [
            "cursor/composer-2.5",
            "composer-3",
            "composer-2.7-thinking-max",
        ] {
            assert!(
                is_cursor_composer_model(id),
                "{id} must be treated as composer"
            );
        }
    }
}
