//! Native Rust port of upstream `packages/omo-senpi/src/components/github-cli-reminder` at omo
//! v5.1.188 (`c51872786ef640cf78891a02993d959c366bd72d`).
//!
//! One upstream file per module: `detect.ts` → [`detect`], `index.ts` → [`index`].
//! `index.test.ts` is carried into `tests/index.rs`.

pub mod detect;
pub mod index;

pub use detect::{
    GENERAL_GUIDANCE, GithubSdkGuidanceData, github_sdk_guidance_data, line_runs_gh,
    tool_call_runs_gh,
};
pub use index::{
    GITHUB_CLI_REMINDER_CONFIG_KEY, GITHUB_CLI_REMINDER_TYPE, GithubCliReminderComponent,
    GithubCliReminderComponentOptions, LoadEnabled, default_load_enabled,
};
