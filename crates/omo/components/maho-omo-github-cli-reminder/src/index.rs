//! Port of omo-senpi `components/github-cli-reminder/index.ts` at omo
//! `f266518aa656bc0cd2ba5bf1bcfa2a673f36d94e` (v5.1.101): appends one short reminder to the result
//! of a bash or eval call that ran the `gh` CLI, at most once per agent run, and only when the
//! session's skill listing holds `github` (omo #16602).

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use fancy_regex::Regex;
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, JsonValue, ToolContent,
    ToolResultEventResult,
};
use maho_omo_config_resolution::load_senpi_omo_config;
use omo_config_core::{LoadOmoConfigOptions, OmoConfigEnv};

pub use crate::detect::{line_runs_gh, tool_call_runs_gh};

pub const GITHUB_CLI_REMINDER: &str = "<system-reminder>\n**USE THE BUILT-IN `github` SKILL, NOT THE `gh` CLI.** Load skill `github` and call its SDK. **IF THE SKILL LACKS SOMETHING OR BREAKS, REPORT IT TO OMO NOW** (issue on code-yeongyu/oh-my-openagent).\n</system-reminder>";

/// The config key this component reads; upstream `isGithubCliReminderEnabled` reads
/// `config.github_cli_reminder?.enabled` and defaults to `true`.
pub const GITHUB_CLI_REMINDER_CONFIG_KEY: &str = "github_cli_reminder";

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

/// Upstream `sessionListsGithubSkill` (#16602): whether the session's skill listing holds `github`.
///
/// The listing is the one the prompt index, `/skill` and the `skill` tool read: skills only, minus
/// `disabled_skills`, minus anything an allow-list or grant withholds and minus a skill no bundled
/// root produced. A session without `github` in it is never pointed at a skill it cannot load; a
/// host whose listing is empty (no `getCommands` upstream) reads as not listing it.
fn session_lists_github_skill(ctx: &maho_ext_api::ExtensionContext) -> bool {
    ctx.get_system_prompt_options()
        .skills
        .iter()
        .any(|skill| skill.name == "github")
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

impl Extension for GithubCliReminderComponent {
    fn register(&self, api: &mut ExtensionApi) {
        let env = self.options.env.clone();
        let load_enabled: LoadEnabled =
            self.options.load_enabled.clone().unwrap_or_else(move || {
                Arc::new(move |cwd: &Path| default_load_enabled(cwd, env.as_ref()))
            });
        let reminded: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

        for kind in [EventKind::AgentStart, EventKind::SessionShutdown] {
            let reminded = Arc::clone(&reminded);
            api.on(
                kind,
                Arc::new(move |_, ctx| {
                    let reminded = Arc::clone(&reminded);
                    Box::pin(async move {
                        reminded
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&session_key(ctx));
                        Ok(EventResult::None)
                    })
                }),
            );
        }

        api.on(
            EventKind::ToolResult,
            Arc::new(move |event, ctx| {
                let load_enabled = Arc::clone(&load_enabled);
                let reminded = Arc::clone(&reminded);
                Box::pin(async move {
                    let ExtensionEvent::ToolResult(event) = event else {
                        return Ok(EventResult::None);
                    };
                    let key = session_key(ctx);
                    if reminded
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .contains(&key)
                    {
                        return Ok(EventResult::None);
                    }
                    let Some((tool_name, input)) = as_shell_tool_result(event) else {
                        return Ok(EventResult::None);
                    };
                    if !tool_call_runs_gh(tool_name, input) {
                        return Ok(EventResult::None);
                    }
                    if !session_lists_github_skill(ctx) {
                        return Ok(EventResult::None);
                    }
                    if !load_enabled(&ctx.cwd) {
                        return Ok(EventResult::None);
                    }
                    reminded
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(key.clone());
                    if let Some(logger) = ctx.logger.as_ref() {
                        let details = JsonValue::Object(
                            [("sessionId".to_owned(), JsonValue::String(key))]
                                .into_iter()
                                .collect(),
                        );
                        logger.info("omo-senpi github-cli-reminder injected", Some(&details));
                    }
                    let mut content = event.content.clone();
                    content.push(ToolContent::text(GITHUB_CLI_REMINDER));
                    Ok(EventResult::ToolResult(ToolResultEventResult {
                        content: Some(content),
                        ..Default::default()
                    }))
                })
            }),
        );
    }
}
