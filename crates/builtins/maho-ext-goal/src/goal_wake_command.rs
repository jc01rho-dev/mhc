//! `/goal-wake` command registration (senpi d5c7a6d8b).

use crate::goal_wake::{
    GOAL_WAKE_USAGE, GoalWakeMode, GoalWakeState, ParsedGoalWakeCommand, format_goal_wake_status,
    parse_goal_wake_command,
};
use maho_ext_api::{
    ExtensionApi, ExtensionContext, ExtensionFailure, ExtensionFuture, NotificationType,
};
use std::sync::Arc;

const LANES_ENABLED_NOTICE: &str = "Goal wake mode: lanes (this session). While child lanes are live, periodic Goal monitor turns are paused; lane deliveries still wake the goal. Prompt cache may expire, so the next resume can cost more.";
const DEFAULT_ENABLED_NOTICE: &str = "Goal wake mode: default (this session). Periodic Goal monitor turns follow the configured backstop again.";

pub type SyncGoalWakeMode =
    Arc<dyn for<'a> Fn(&'a ExtensionContext) -> ExtensionFuture<'a, GoalWakeMode> + Send + Sync>;
pub type SetGoalWakeMode = Arc<
    dyn for<'a> Fn(&'a ExtensionContext, GoalWakeMode) -> ExtensionFuture<'a, ()> + Send + Sync,
>;
pub type GoalWakeSnapshot =
    Arc<dyn for<'a> Fn(&'a ExtensionContext) -> ExtensionFuture<'a, GoalWakeState> + Send + Sync>;

pub struct GoalWakeCommandDeps {
    pub sync_mode: SyncGoalWakeMode,
    pub set_mode: SetGoalWakeMode,
    pub snapshot: GoalWakeSnapshot,
}

pub fn register_goal_wake_command(api: &mut ExtensionApi, deps: Arc<GoalWakeCommandDeps>) {
    api.register_command(
        "goal-wake",
        Some("Pause periodic Goal monitor turns while task lanes run (session-scoped)".into()),
        None,
        Arc::new(move |args, ctx| {
            let deps = Arc::clone(&deps);
            Box::pin(async move {
                if let Err(error) = run_goal_wake_command(args, ctx, &deps).await {
                    ctx.ui.notify(&error.message, NotificationType::Error);
                }
                Ok(())
            })
        }),
    );
}

async fn run_goal_wake_command(
    args: &str,
    ctx: &ExtensionContext,
    deps: &GoalWakeCommandDeps,
) -> Result<(), ExtensionFailure> {
    match parse_goal_wake_command(args) {
        ParsedGoalWakeCommand::Help => {
            ctx.ui.notify(GOAL_WAKE_USAGE, NotificationType::Warning);
        }
        ParsedGoalWakeCommand::Show => {
            (deps.sync_mode)(ctx).await?;
            let state = (deps.snapshot)(ctx).await?;
            ctx.ui
                .notify(&format_goal_wake_status(&state), NotificationType::Info);
        }
        ParsedGoalWakeCommand::Set(mode) => {
            let previous = (deps.sync_mode)(ctx).await?;
            if previous == mode {
                let state = (deps.snapshot)(ctx).await?;
                ctx.ui.notify(
                    &format!(
                        "Goal wake mode is already {}.\n{}",
                        mode.as_str(),
                        format_goal_wake_status(&state)
                    ),
                    NotificationType::Info,
                );
                return Ok(());
            }
            (deps.set_mode)(ctx, mode).await?;
            ctx.ui.notify(
                if mode == GoalWakeMode::Lanes {
                    LANES_ENABLED_NOTICE
                } else {
                    DEFAULT_ENABLED_NOTICE
                },
                NotificationType::Info,
            );
        }
    }
    Ok(())
}
