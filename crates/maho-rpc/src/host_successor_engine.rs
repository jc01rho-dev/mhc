//! The engine a handoff's successor runs, read from the binary itself before it is spawned (senpi
//! `host-successor-engine.ts`, senpi#7044).
//!
//! A requester used to state its OWN build as the successor's engine, but what it spawns is whatever its launch names:
//! the install on disk now (an upgrade or a rollback may have replaced it since this process started), or, in an idle
//! handover, the runtime of the CLI that asked. So the launch is asked first, with the report-only supervisor argv
//! (`REPORT_ENGINE_FLAG` in `host_lifecycle_launch`): the program prints the engine it runs, the same
//! `{ text, ordinal }` it would answer `get_protocol_info` with, and starts nothing. A binary that cannot answer (one
//! from before the flag exits 2, a broken install, a timeout) leaves the engine unknown, and an unknown engine is never
//! ordered: the handoff is refused like an older one unless the operator allows the downgrade.
use maho_core::engine_build_identity::EngineBuildIdentity;
use serde_json::Value;
use std::collections::HashMap;

/// A bound on the report: a binary that boots its CLI preamble first still answers well inside it.
const REPORT_TIMEOUT_MS: u64 = 15_000;
/// More output than one identity line is not an answer.
const REPORT_MAX_BYTES: usize = 4_096;

/// The engine the binary `launch` starts reports for itself, or `None` when it gives no usable answer.
pub async fn read_successor_engine(
    launch: impl Fn(&[String]) -> std::io::Result<crate::host_launch::HostLaunch>,
    env: &HashMap<String, Option<String>>,
) -> Option<EngineBuildIdentity> {
    read_successor_engine_within(launch, env, REPORT_TIMEOUT_MS).await
}

pub(crate) async fn read_successor_engine_within(
    launch: impl Fn(&[String]) -> std::io::Result<crate::host_launch::HostLaunch>,
    env: &HashMap<String, Option<String>>,
    timeout_ms: u64,
) -> Option<EngineBuildIdentity> {
    let launched = launch(&[crate::host_lifecycle_launch::REPORT_ENGINE_FLAG.to_owned()]).ok()?;
    let mut command = tokio::process::Command::new(&launched.command);
    command
        .args(&launched.args)
        .env_clear()
        .envs(report_environment(env))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let collected = tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), async {
        use tokio::io::AsyncReadExt;
        let mut output = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let size = stdout.read(&mut chunk).await.ok()?;
            if size == 0 {
                break;
            }
            output.extend_from_slice(&chunk[..size]);
            if output.len() > REPORT_MAX_BYTES {
                return None;
            }
        }
        let status = child.wait().await.ok()?;
        Some((output, status.success()))
    })
    .await;
    let (output, success) = match collected {
        Ok(Some((output, success))) => (output, success),
        _ => {
            let _ = child.kill().await;
            return None;
        }
    };
    if !success {
        return None;
    }
    parse_report(&String::from_utf8_lossy(&output))
}

/// The last line of the report, parsed as the wire engine `{ text, ordinal }`.
fn parse_report(output: &str) -> Option<EngineBuildIdentity> {
    let line = output.trim().lines().next_back()?;
    if line.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(line).ok()?;
    crate::host_handoff_admission::parse_wire_engine(Some(&parsed))
        .ok()
        .flatten()
}

/// This process's environment with the successor's overrides applied; `None` removes a name.
fn report_environment(env: &HashMap<String, Option<String>>) -> HashMap<String, String> {
    let mut merged: HashMap<String, String> = maho_support::env_vars().collect();
    for (name, value) in env {
        match value {
            Some(value) => {
                merged.insert(name.clone(), value.clone());
            }
            None => {
                merged.remove(name);
            }
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_successor_report_parses_only_a_complete_wire_engine() {
        assert!(parse_report("").is_none());
        assert!(parse_report("not json").is_none());
        let engine = parse_report("{\"text\":\"1.2.0\",\"ordinal\":[2026,12,1,0,0]}")
            .expect("a complete report is an engine");
        assert_eq!(engine.text, "1.2.0");
        assert_eq!(engine.ordinal, [2026, 12, 1, 0, 0]);
        assert!(
            parse_report("{\"text\":\"1.2.0\",\"ordinal\":[2026,12,1]}").is_none(),
            "a short ordinal is not an engine"
        );
    }
}
