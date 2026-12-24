//! Port of omo-senpi `components/github-cli-reminder/index.ts` at omo
//! `c51872786ef640cf78891a02993d959c366bd72d` (v5.1.188): appends a reminder to the result of a
//! bash, powershell or eval call that ran the `gh` CLI, naming the github SDK operation and the
//! SKILL.md-relative import line that replaces it. It fires on every gh call with a typed
//! equivalent and only when the session's skill listing holds `github` at an absolute path.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use fancy_regex::Regex;
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, JsonValue, ToolContent,
    ToolResultEventResult,
};
use maho_omo_config_resolution::load_senpi_omo_config;
use omo_config_core::{LoadOmoConfigOptions, OmoConfigEnv};

use crate::detect::{GENERAL_GUIDANCE, github_sdk_guidance_data};

pub use crate::detect::{line_runs_gh, tool_call_runs_gh};

/// The config key this component reads; upstream `isGithubCliReminderEnabled` reads
/// `config.github_cli_reminder?.enabled` and defaults to `true`.
pub const GITHUB_CLI_REMINDER_CONFIG_KEY: &str = "github_cli_reminder";

const CELL_CALL_PREFIX: &str = "codemode-";

static GH_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^\w.-])gh(?:\.exe)?(?![\w.-])").expect("valid gh word regex")
});

fn is_checked_tool(tool_name: &str) -> bool {
    matches!(tool_name, "bash" | "powershell" | "eval")
}

/// Upstream `GithubCliReminderComponentOptions.loadEnabled`.
pub type LoadEnabled = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

#[derive(Clone, Default)]
pub struct GithubCliReminderComponentOptions {
    pub load_enabled: Option<LoadEnabled>,
    pub env: Option<OmoConfigEnv>,
}

/// Upstream `defaultLoadEnabled`: `isGithubCliReminderEnabled(loadSenpiOmoConfig({ cwd }).config)`.
///
/// The typed `github_cli_reminder` schema key is being added by the config-core track, so while the
/// loader does not know the key it drops it from the merged config. The value is therefore read from
/// the merged config first and from the raw layers second, which keeps `enabled: false` working in
/// both worlds; an absent key keeps the reminder on, the same default upstream takes.
#[must_use]
pub fn default_load_enabled(cwd: &Path, env: Option<&OmoConfigEnv>) -> bool {
    let loaded = load_senpi_omo_config(LoadOmoConfigOptions {
        cwd: Some(cwd.to_string_lossy().into_owned()),
        env: env.cloned(),
        ..Default::default()
    });
    github_cli_reminder_enabled(&loaded.config)
        .or_else(|| {
            loaded
                .loaded
                .layers
                .iter()
                .rev()
                .find_map(|layer| github_cli_reminder_enabled(&layer.config))
        })
        .unwrap_or(true)
}

fn github_cli_reminder_enabled(config: &JsonValue) -> Option<bool> {
    config
        .get(GITHUB_CLI_REMINDER_CONFIG_KEY)
        .and_then(|settings| settings.get("enabled"))
        .and_then(JsonValue::as_bool)
}

#[derive(Clone, Default)]
pub struct GithubCliReminderComponent {
    pub options: GithubCliReminderComponentOptions,
}

impl GithubCliReminderComponent {
    pub fn new(options: GithubCliReminderComponentOptions) -> Self {
        Self { options }
    }

    /// Registers with an explicit settings loader; the component's own default reads the effective
    /// omo config for the session cwd.
    pub fn with_load_enabled(load_enabled: LoadEnabled) -> Self {
        Self::new(GithubCliReminderComponentOptions {
            load_enabled: Some(load_enabled),
            env: None,
        })
    }
}

/// Upstream `sessionListsGithubSkill`: whether the session's skill listing holds `github` with an
/// absolute SKILL.md path. The listing is the one the prompt index, `/skill` and the `skill` tool
/// read: skills only, minus `disabled_skills`, minus anything an allow-list or grant withholds and
/// minus a skill no bundled root produced.
fn github_skill_path(ctx: &maho_ext_api::ExtensionContext) -> Option<String> {
    ctx.get_system_prompt_options()
        .skills
        .iter()
        .find(|skill| skill.name == "github")
        .map(|skill| skill.source_info.path.clone())
        .filter(|path| is_absolute_skill_path(path))
}

/// Absolute on POSIX (`/`), on a Windows drive (`C:\`, `C:/`) or on a UNC share (`\\host`), read
/// from the text so every host knows every form. Upstream accepts `/` only, which leaves Windows
/// without any reminder.
fn is_absolute_skill_path(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with(r"\\")
        || matches!(path.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

/// Upstream `runsInsideCell`: a tool call spawned by an eval cell is covered by the cell's own
/// result, so the inner tool result gets no reminder of its own.
fn runs_inside_cell(tool_call_id: &str) -> bool {
    tool_call_id.starts_with(CELL_CALL_PREFIX)
}

/// Upstream `asShellToolResult`: a `tool_result` of a checked tool whose command or code carries a
/// `gh` word. The tool-name check, the object check and the cheap word prefilter all happen before
/// the shell parser runs.
fn as_shell_tool_result(event: &maho_ext_api::ToolResultEvent) -> Option<(&str, &JsonValue)> {
    let tool_name = event.tool_name.as_str();
    if !is_checked_tool(tool_name) {
        return None;
    }
    if !event.input.is_object() {
        return None;
    }
    if runs_inside_cell(&event.tool_call_id) {
        return None;
    }
    let text = event
        .input
        .get(if tool_name == "eval" {
            "code"
        } else {
            "command"
        })
        .and_then(JsonValue::as_str)?;
    if !GH_WORD.is_match(text).unwrap_or(false) {
        return None;
    }
    Some((tool_name, &event.input))
}

fn session_key(ctx: &maho_ext_api::ExtensionContext) -> String {
    let id = ctx.session_manager.session_id();
    if id.is_empty() {
        "anonymous".to_owned()
    } else {
        id.to_owned()
    }
}

/// Upstream `buildReminder`: the import line points at `scripts/sdk.ts` beside the skill's own
/// SKILL.md, and a group with only general guidance gets no replacement line.
fn build_reminder(skill_path: &str, command: &str, replacements: &[String]) -> String {
    let after_skill_md = skill_path.strip_suffix("SKILL.md").unwrap_or(skill_path);
    let skill_dir = after_skill_md
        .strip_suffix('/')
        .or_else(|| after_skill_md.strip_suffix('\\'))
        .unwrap_or(after_skill_md);
    // A JSON string is a JS string literal, so backslashes and quotes in the path survive.
    let specifier = JsonValue::String(format!("{skill_dir}/scripts/sdk.ts")).to_string();
    let import_line = format!("const {{ client, surface }} = await import({specifier})");
    let replacement = if replacements.first().map(String::as_str) == Some(GENERAL_GUIDANCE) {
        None
    } else {
        Some(replacements.join("; "))
    };
    let mut lines = vec![
        "<system-reminder>".to_owned(),
        format!(
            "**STOP. SWITCH TO THE `github` SKILL SDK RIGHT NOW. RUNNING `gh {command}` WAS A SERIOUS VIOLATION.**"
        ),
    ];
    if let Some(replacement) = replacement {
        lines.push(format!("**REPLACE IT WITH:** `{replacement}`"));
    }
    lines.push(format!("**IMPORT:** `{import_line}` in a js eval cell."));
    lines.push(
        "**IF THE SDK LACKS SOMETHING OR BREAKS, REPORT IT TO OMO NOW** (issue on code-yeongyu/oh-my-openagent)."
            .to_owned(),
    );
    lines.push("</system-reminder>".to_owned());
    lines.join("\n")
}

impl Extension for GithubCliReminderComponent {
    fn register(&self, api: &mut ExtensionApi) {
        let env = self.options.env.clone();
        let load_enabled: LoadEnabled =
            self.options.load_enabled.clone().unwrap_or_else(move || {
                Arc::new(move |cwd: &Path| default_load_enabled(cwd, env.as_ref()))
            });

        api.on(
            EventKind::ToolResult,
            Arc::new(move |event, ctx| {
                let load_enabled = Arc::clone(&load_enabled);
                Box::pin(async move {
                    let ExtensionEvent::ToolResult(event) = event else {
                        return Ok(EventResult::None);
                    };
                    let Some((tool_name, input)) = as_shell_tool_result(event) else {
                        return Ok(EventResult::None);
                    };
                    // Parse first: a call with nothing to say never reads the settings from disk.
                    let Some(data) = github_sdk_guidance_data(tool_name, input) else {
                        return Ok(EventResult::None);
                    };
                    let Some(skill_path) = github_skill_path(ctx) else {
                        return Ok(EventResult::None);
                    };
                    if !load_enabled(&ctx.cwd) {
                        return Ok(EventResult::None);
                    }
                    if let Some(logger) = ctx.logger.as_ref() {
                        let details = JsonValue::Object(
                            [("sessionId".to_owned(), JsonValue::String(session_key(ctx)))]
                                .into_iter()
                                .collect(),
                        );
                        logger.info("omo-senpi github-cli-reminder injected", Some(&details));
                    }
                    let mut content = event.content.clone();
                    content.push(ToolContent::text(build_reminder(
                        &skill_path,
                        &data.command,
                        &data.replacements,
                    )));
                    Ok(EventResult::ToolResult(ToolResultEventResult {
                        content: Some(content),
                        ..Default::default()
                    }))
                })
            }),
        );
    }
}
