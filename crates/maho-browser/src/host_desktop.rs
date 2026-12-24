//! The user's switch for the `desktop` backend on the host desktop.
//!
//! It is off until the user runs `/computer on`. `/computer stop` latches until
//! `/computer resume`. Only the slash command changes it: no tool can.
use std::sync::atomic::{AtomicBool, Ordering};

/// Message of a host desktop action refused while computer use is off.
pub const HOST_DESKTOP_OFF: &str =
    "The host desktop needs computer use: ask the user to run /computer on, or start a sandbox.";
/// Message of a host desktop action refused because the user stopped computer input.
pub const USER_STOPPED: &str = "The user stopped computer input. Only the user can lift the stop (with /computer resume); wait for them instead of retrying or working around it.";
/// Argument hint of `/computer`.
pub const SUBCOMMANDS: &str = "on|off|status|stop|resume";

/// Whether host desktop actions are allowed. Shared by the tool session and the
/// `/computer` command, so a stop does not wait for a running action.
#[derive(Debug, Default)]
pub struct HostDesktop {
    on: AtomicBool,
    stopped: AtomicBool,
}

impl HostDesktop {
    /// Refuses unless computer use is on and not stopped.
    pub fn guard(&self) -> Result<(), String> {
        if self.stopped.load(Ordering::SeqCst) {
            Err(USER_STOPPED.into())
        } else if self.on.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(HOST_DESKTOP_OFF.into())
        }
    }

    /// Runs `/computer <args>` and returns the reply for the user.
    pub fn command(&self, args: &str) -> String {
        match args.trim().to_ascii_lowercase().as_str() {
            "on" => self.on.store(true, Ordering::SeqCst),
            "off" => self.on.store(false, Ordering::SeqCst),
            "stop" => self.stopped.store(true, Ordering::SeqCst),
            "resume" => self.stopped.store(false, Ordering::SeqCst),
            "" | "status" => {}
            _ => return format!("Usage: /computer {SUBCOMMANDS}"),
        }
        format!(
            "Host desktop control is {}{}.",
            if self.on.load(Ordering::SeqCst) {
                "on"
            } else {
                "off"
            },
            if self.stopped.load(Ordering::SeqCst) {
                "; input is stopped until /computer resume"
            } else {
                ""
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_unknown_arguments_answer_without_changing_the_switch() {
        let switch = HostDesktop::default();
        // Every state the switch can be in: off, on, on and stopped, off and stopped
        for (change, reply, guard) in [
            (
                None,
                "Host desktop control is off.",
                Err(HOST_DESKTOP_OFF.to_owned()),
            ),
            (Some("on"), "Host desktop control is on.", Ok(())),
            (
                Some("stop"),
                "Host desktop control is on; input is stopped until /computer resume.",
                Err(USER_STOPPED.to_owned()),
            ),
            (
                Some("off"),
                "Host desktop control is off; input is stopped until /computer resume.",
                Err(USER_STOPPED.to_owned()),
            ),
        ] {
            if let Some(change) = change {
                switch.command(change);
            }
            for args in ["", "status"] {
                assert_eq!(switch.command(args), reply, "{change:?} then {args:?}");
                assert_eq!(switch.guard(), guard, "{change:?} then {args:?}");
            }
            assert_eq!(
                switch.command("enable"),
                format!("Usage: /computer {SUBCOMMANDS}"),
                "{change:?}"
            );
            assert_eq!(switch.guard(), guard, "{change:?} then an unknown argument");
            assert_eq!(switch.command("status"), reply, "{change:?}");
        }
    }
}
