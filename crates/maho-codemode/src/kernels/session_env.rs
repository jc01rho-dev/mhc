use std::collections::HashMap;

pub const SESSION_ENVIRONMENT_KEYS: [&str; 9] = [
    "PI_SESSION_ID",
    "PI_SESSION_FILE",
    "PI_SESSION_CWD",
    "PI_GOAL_STORE_FILE",
    "PI_PROVIDER",
    "PI_MODEL",
    "PI_REASONING_LEVEL",
    "OMO_BROWSER_ENGINE",
    "SENPI_KERNEL_BASH",
];

/// The [`SESSION_ENVIRONMENT_KEYS`] that belong to the selected model rather than the session.
pub const MODEL_ENVIRONMENT_KEYS: [&str; 3] = ["PI_PROVIDER", "PI_MODEL", "PI_REASONING_LEVEL"];

pub type SessionEnvironment = HashMap<String, String>;

pub struct SessionEnvironmentSource<'a> {
    pub cwd: &'a str,
    pub goal_store_file: Option<&'a str>,
    pub session_id: &'a str,
    pub session_file: Option<&'a str>,
    pub model: Option<(&'a str, &'a str)>,
    pub thinking_level: Option<&'a str>,
    pub browser_engine: Option<&'a str>,
}

/// The model keys of the session environment: `PI_PROVIDER` and `PI_MODEL` from `model`
/// (`(provider, id)`) and `PI_REASONING_LEVEL` when a non-empty level is set. These belong to the
/// selected model, not the lifetime of the kernel.
pub fn model_environment_from(
    model: Option<(&str, &str)>,
    thinking_level: Option<&str>,
) -> SessionEnvironment {
    let mut env = SessionEnvironment::new();
    if let Some((provider, id)) = model {
        env.insert("PI_PROVIDER".into(), provider.into());
        env.insert("PI_MODEL".into(), id.into());
    }
    if let Some(level) = thinking_level.filter(|level| !level.is_empty()) {
        env.insert("PI_REASONING_LEVEL".into(), level.into());
    }
    env
}

pub fn session_environment_from(source: &SessionEnvironmentSource<'_>) -> SessionEnvironment {
    let mut env = SessionEnvironment::from([
        ("PI_SESSION_ID".into(), source.session_id.into()),
        ("PI_SESSION_CWD".into(), source.cwd.into()),
    ]);
    for (key, value) in [
        ("PI_GOAL_STORE_FILE", source.goal_store_file),
        ("PI_SESSION_FILE", source.session_file),
        ("OMO_BROWSER_ENGINE", source.browser_engine),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            env.insert(key.into(), value.into());
        }
    }
    env.extend(model_environment_from(source.model, source.thinking_level));
    env
}

pub fn apply_session_environment(
    base: &SessionEnvironment,
    session: Option<&SessionEnvironment>,
) -> SessionEnvironment {
    let mut merged = base.clone();
    for key in SESSION_ENVIRONMENT_KEYS {
        merged.remove(key);
    }
    if let Some(session) = session {
        merged.extend(session.clone());
    }
    merged
}

/// The `PI_REASONING_LEVEL` value of a thinking level.
pub fn thinking_level_name(level: maho_ext_api::ThinkingLevel) -> &'static str {
    match level {
        maho_ext_api::ThinkingLevel::Minimal => "minimal",
        maho_ext_api::ThinkingLevel::Low => "low",
        maho_ext_api::ThinkingLevel::Medium => "medium",
        maho_ext_api::ThinkingLevel::High => "high",
        maho_ext_api::ThinkingLevel::Xhigh => "xhigh",
        maho_ext_api::ThinkingLevel::Max => "max",
        maho_ext_api::ThinkingLevel::Persistent => "persistent",
    }
}

/// [`model_environment_from`] read from the live context.
pub fn model_environment_from_context(
    context: &dyn maho_ext_api::ToolContext,
) -> SessionEnvironment {
    model_environment_from(
        context
            .model()
            .map(|model| (model.provider.as_str(), model.id.as_str())),
        context.thinking_level().map(thinking_level_name),
    )
}

pub fn session_environment_from_context(
    context: &dyn maho_ext_api::ToolContext,
) -> SessionEnvironment {
    let cwd = context.cwd().to_string_lossy();
    let goal = context.goal_store_file().map(|path| path.to_string_lossy());
    let session = context.session_manager();
    let file = session.session_file().map(|path| path.to_string_lossy());
    let thinking = context.thinking_level().map(thinking_level_name);
    session_environment_from(&SessionEnvironmentSource {
        cwd: &cwd,
        goal_store_file: goal.as_deref(),
        session_id: session.session_id(),
        session_file: file.as_deref(),
        model: context
            .model()
            .map(|model| (model.provider.as_str(), model.id.as_str())),
        thinking_level: thinking,
        browser_engine: context.browser_engine(),
    })
}

/// Session environment with the kernel shell entry (senpi#3989) merged in: on win32 the bash
/// tool's Git Bash goes first on PATH when promotable and is named in `SENPI_KERNEL_BASH`.
/// The fork bundles no bun directory into kernel PATHs today, so the bundled-bun step upstream
/// carries is the identity here.
///
/// `windows` lets a test host force the win32 gate (the production caller passes `None`,
/// which resolves to the compile-time target); off win32 the entry stays empty and the
/// worker's `applySessionEnvironment` deletes any inherited `SENPI_KERNEL_BASH`.
pub fn session_environment_from_extension_context(
    context: &maho_ext_api::ExtensionContext,
) -> Result<SessionEnvironment, maho_ext_api::ExtensionFailure> {
    session_environment_from_extension_context_opts(context, None, None)
}

/// [`session_environment_from_extension_context`] with the shell-entry gates overridable.
pub fn session_environment_from_extension_context_opts(
    context: &maho_ext_api::ExtensionContext,
    windows: Option<bool>,
    is_file: Option<&(dyn Fn(&str) -> bool + Send + Sync)>,
) -> Result<SessionEnvironment, maho_ext_api::ExtensionFailure> {
    let mut env = session_environment_from_context(context);
    let process_env: HashMap<String, String> =
        maho_ext_api::process_env::vars().into_iter().collect();
    // senpi: a kernel is a shell the agent spawns, so it runs under the kill-guard layer of this session's own
    // agent dir; a layer that cannot be resolved for that dir refuses the environment here rather than starting
    // the kernel unguarded (senpi#7311). The kernel's base environment is the session's shell environment, so
    // the overlay starts from it, not from the nine session variables above.
    let shell_base: std::collections::BTreeMap<String, String> = process_env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let kill_guard = context.get_kill_guard_session_env(&shell_base)?;
    let kill_guard: HashMap<String, String> = kill_guard.into_iter().collect();
    let shell_entry = crate::kernels::kernel_path_env::kernel_shell_env(
        &crate::kernels::kernel_path_env::KernelShellEnvOptions {
            read_shell_path: Some(&|| {
                crate::kernels::kernel_path_env::session_shell_path_from_context(context)
            }),
            env: Some(&kill_guard),
            is_file,
            windows,
        },
    );
    env.extend(shell_entry);
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_environment_carries_only_the_model_keys_that_are_set() {
        assert_eq!(
            model_environment_from(Some(("beta", "next")), Some("high")),
            SessionEnvironment::from([
                ("PI_PROVIDER".into(), "beta".into()),
                ("PI_MODEL".into(), "next".into()),
                ("PI_REASONING_LEVEL".into(), "high".into()),
            ])
        );
        assert_eq!(
            model_environment_from(Some(("gamma", "next")), Some("")),
            SessionEnvironment::from([
                ("PI_PROVIDER".into(), "gamma".into()),
                ("PI_MODEL".into(), "next".into()),
            ])
        );
        assert_eq!(
            model_environment_from(None, None),
            SessionEnvironment::new()
        );
        for key in model_environment_from(Some(("p", "m")), Some("low")).keys() {
            assert!(MODEL_ENVIRONMENT_KEYS.contains(&key.as_str()), "{key}");
        }
    }

    #[test]
    fn thinking_level_names_match_the_bash_tool_values() {
        assert_eq!(
            [
                maho_ext_api::ThinkingLevel::Minimal,
                maho_ext_api::ThinkingLevel::Low,
                maho_ext_api::ThinkingLevel::Medium,
                maho_ext_api::ThinkingLevel::High,
                maho_ext_api::ThinkingLevel::Xhigh,
                maho_ext_api::ThinkingLevel::Max,
                maho_ext_api::ThinkingLevel::Persistent,
            ]
            .map(thinking_level_name),
            [
                "minimal",
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "persistent",
            ]
        );
    }
}
