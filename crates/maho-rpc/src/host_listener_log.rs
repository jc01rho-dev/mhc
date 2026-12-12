//! A host listener that fails or closes outside shutdown leaves a process that takes no connection; nothing else in
//! the host would ever say so (senpi `host-listener-log.ts`, oh-my-openagent#14725). Here a listener closes exactly
//! when its accept loop ends on an accept error, so that error is reported as both the failure and the close.

/// The stderr lines a listener loss prints: its failure (when it failed) and its close, or nothing while the host is
/// shutting down. `address` is the listener's printable socket address.
pub fn listener_loss_lines(
    address: &str,
    cause: Option<&dyn std::fmt::Display>,
    shutting_down: bool,
) -> Vec<String> {
    if shutting_down {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if let Some(cause) = cause {
        lines.push(format!("senpi rpc socket listener failed: {cause}"));
    }
    lines.push(format!(
        "senpi rpc socket listener closed: {address} accepts no connection"
    ));
    lines
}

/// Writes [`listener_loss_lines`] to stderr, each line flushed.
pub fn log_listener_loss(
    address: &str,
    cause: Option<&dyn std::fmt::Display>,
    shutting_down: bool,
) {
    for line in listener_loss_lines(address, cause, shutting_down) {
        crate::host_supervisor_log::write_stderr_line(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rpc-host-listener-log.test.ts: a listener closed outside shutdown is reported naming its address; one closed
    /// for the host's own shutdown is not; a listener error outside shutdown is reported before the close.
    #[test]
    fn a_listener_lost_outside_shutdown_is_reported_and_one_closed_for_shutdown_is_not() {
        let closed = listener_loss_lines("/run/host.sock", None, false);
        assert_eq!(closed.len(), 1);
        assert!(closed[0].starts_with("senpi rpc socket listener closed: /run/host.sock"));
        assert!(listener_loss_lines("/run/host.sock", None, true).is_empty());
        let error = std::io::Error::other("EMFILE: too many open files");
        let failed = listener_loss_lines("/run/host.sock", Some(&error), false);
        assert_eq!(failed.len(), 2);
        assert!(failed[0].starts_with("senpi rpc socket listener failed: "));
        assert!(failed[0].contains("EMFILE"));
        assert!(failed[1].starts_with("senpi rpc socket listener closed: "));
        assert!(listener_loss_lines("/run/host.sock", Some(&error), true).is_empty());
    }
}
