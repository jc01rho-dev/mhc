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
