use serde::{Deserialize, Serialize};

pub const JS_ISOLATION_ENVIRONMENT_FLAG: &str = "SENPI_CODEMODE_JS_ISOLATION";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JsIsolation {
    #[default]
    Worker,
    Process,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IsolationSettings {
    pub js: JsIsolation,
}

/// `jsCells` (senpi#7381). Both are off by default, so the kernel, its globals and the default eval prompt stay as
/// they were.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JsCellsSettings {
    /// Run JS cells written in TypeScript with their types erased; the prompt says so.
    pub typescript: bool,
    /// Install the `scope()` helper for `await using` cleanup; the prompt documents it.
    pub scope: bool,
}

/// The environment wins over the file, the file over the host default; an unknown value is ignored.
///
/// senpi#7901: an engine that withholds engine-only names always runs the kernel in its own process. A
/// worker or inline kernel shares the engine's process, whose launch environment (`/proc/self/environ`)
/// still holds the names whatever its environment view says, so model code in a cell could read them.
pub fn resolve_js_isolation(
    settings: &super::settings::CodemodeSettings,
    env: &super::settings::Environment,
) -> JsIsolation {
    resolve_js_isolation_with(
        settings,
        env,
        maho_process_env::env_scrub::engine_only_env_is_active(),
    )
}

/// [`resolve_js_isolation`] with the host's engine-only flag made explicit (`JsIsolationHost.engineOnlyEnv`
/// in senpi), so a test needs no process-global state.
pub fn resolve_js_isolation_with(
    settings: &super::settings::CodemodeSettings,
    env: &super::settings::Environment,
    engine_only_env: bool,
) -> JsIsolation {
    if engine_only_env {
        return JsIsolation::Process;
    }
    match env.get(JS_ISOLATION_ENVIRONMENT_FLAG).map(String::as_str) {
        Some("worker") => JsIsolation::Worker,
        Some("process") => JsIsolation::Process,
        _ => settings.isolation.js,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker_settings() -> super::super::settings::CodemodeSettings {
        super::super::settings::CodemodeSettings {
            isolation: IsolationSettings {
                js: JsIsolation::Worker,
            },
            ..Default::default()
        }
    }

    /// senpi test `senpi-codemode/test/engine-only-env.test.ts` "forces process isolation over a worker
    /// setting and a worker env flag" (senpi#7901): an engine that withholds engine-only names always runs the
    /// kernel in its own process, whatever `isolation.js` and `SENPI_CODEMODE_JS_ISOLATION` say.
    #[test]
    fn a_launch_declared_list_forces_process_isolation() {
        let env: super::super::settings::Environment = [(
            JS_ISOLATION_ENVIRONMENT_FLAG.to_owned(),
            "worker".to_owned(),
        )]
        .into_iter()
        .collect();
        let settings = worker_settings();
        assert_eq!(
            resolve_js_isolation_with(&settings, &env, true),
            JsIsolation::Process
        );
        assert_eq!(
            resolve_js_isolation_with(&settings, &env, false),
            JsIsolation::Worker,
            "without a launch-declared list the worker setting stands"
        );
        // The environment still wins over the file when no list is set (upstream's ordering is untouched).
        let process_env: super::super::settings::Environment = [(
            JS_ISOLATION_ENVIRONMENT_FLAG.to_owned(),
            "process".to_owned(),
        )]
        .into_iter()
        .collect();
        assert_eq!(
            resolve_js_isolation_with(&settings, &process_env, false),
            JsIsolation::Process
        );
    }
}
