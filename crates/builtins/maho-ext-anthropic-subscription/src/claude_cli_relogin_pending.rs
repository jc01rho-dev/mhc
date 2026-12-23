use std::path::{Path, PathBuf};

/// A re-login publishes its fresh slot before its connection test and keeps the account's previous dir as the
/// target a cancel or failure rolls back to, so until the re-login commits or rolls back, no slot references
/// that dir. This marker in the dir names the re-login's process: while that process lives, retiring duplicate
/// dirs (senpi#5600) in any process leaves the dir alone. A marker whose process is gone protects nothing, so a
/// dir a crashed re-login left behind is still retired.
const MARKER: &str = ".senpi-relogin-pending.json";

fn marker_path(agent_dir: &Path, dir_id: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::claude_cli_account_dir::account_dir_for(agent_dir, dir_id)?.join(MARKER))
}

async fn write_marker(path: &Path, body: &str) -> std::io::Result<()> {
    tokio::fs::write(path, body).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    }
    Ok(())
}

async fn dir_exists(path: &Path) -> std::io::Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Written before the re-login publishes the slot that stops referencing `dir_id`. A slot can name a dir that
/// was never created (a legacy sign-in retired by `anthropic-legacy-sign-out` mints a fresh `dir_id` without a
/// dir): nothing on disk can then be retired, so no marker is needed and the re-login goes on. Only that case is
/// tolerated; any other failure to write the marker fails the re-login, because the dir it protects exists.
pub async fn mark_relogin_pending(agent_dir: &Path, dir_id: &str) -> anyhow::Result<()> {
    let account_dir = crate::claude_cli_account_dir::account_dir_for(agent_dir, dir_id)?;
    let path = account_dir.join(MARKER);
    let body = serde_json::json!({"pid": std::process::id()}).to_string();
    if let Err(error) = write_marker(&path, &body).await {
        if error.kind() == std::io::ErrorKind::NotFound && !dir_exists(&account_dir).await? {
            return Ok(());
        }
        return Err(error.into());
    }
    Ok(())
}

/// Removed only after the slot that references `dir_id` again is written, or once the dir is no longer needed.
pub async fn clear_relogin_pending(agent_dir: &Path, dir_id: &str) -> anyhow::Result<()> {
    let path = marker_path(agent_dir, dir_id)?;
    match tokio::fs::remove_file(&path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn process_alive(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
        Ok(()) | Err(nix::errno::Errno::EPERM) => true,
        Err(_) => false,
    }
}

/// No liveness probe here: a marker a crashed re-login left keeps its dir until that account signs in again.
#[cfg(not(unix))]
fn process_alive(pid: i64) -> bool {
    let _ = pid;
    true
}

/// True while a live re-login may still roll back to `dir_id`; a marker that cannot be read keeps the dir too.
pub async fn relogin_pending(agent_dir: &Path, dir_id: &str) -> bool {
    let Ok(path) = marker_path(agent_dir, dir_id) else {
        return true;
    };
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) => return error.kind() != std::io::ErrorKind::NotFound,
    };
    let pid = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|value| value.get("pid").and_then(serde_json::Value::as_i64));
    match pid {
        Some(pid) => process_alive(pid),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR_ID: &str = "0123456789abcdef0123456789abcdef";

    fn account_dir(agent: &Path) -> PathBuf {
        crate::claude_cli_account_dir::account_dir_for(agent, DIR_ID).expect("account dir")
    }

    #[tokio::test]
    async fn a_live_markers_dir_is_pending_until_its_marker_is_cleared() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path();
        std::fs::create_dir_all(account_dir(agent)).expect("account dir");
        assert!(!relogin_pending(agent, DIR_ID).await);

        mark_relogin_pending(agent, DIR_ID).await.expect("mark");
        assert!(relogin_pending(agent, DIR_ID).await);

        clear_relogin_pending(agent, DIR_ID).await.expect("clear");
        assert!(!relogin_pending(agent, DIR_ID).await);
        clear_relogin_pending(agent, DIR_ID)
            .await
            .expect("clearing an absent marker succeeds");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_marker_naming_an_ended_process_protects_nothing() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path();
        std::fs::create_dir_all(account_dir(agent)).expect("account dir");
        let mut child = std::process::Command::new("true").spawn().expect("child");
        let ended_pid = child.id();
        child.wait().expect("child ends");
        std::fs::write(
            account_dir(agent).join(MARKER),
            format!("{{\"pid\":{ended_pid}}}"),
        )
        .expect("marker");
        assert!(!relogin_pending(agent, DIR_ID).await);
    }

    #[tokio::test]
    async fn an_unreadable_or_malformed_marker_keeps_the_dir() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path();
        std::fs::create_dir_all(account_dir(agent)).expect("account dir");
        for body in ["not json", "{\"pid\":\"123\"}", "{}"] {
            std::fs::write(account_dir(agent).join(MARKER), body).expect("marker");
            assert!(relogin_pending(agent, DIR_ID).await, "{body}");
        }
    }

    #[tokio::test]
    async fn a_never_created_dir_needs_no_marker_and_the_login_goes_on() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path();
        mark_relogin_pending(agent, DIR_ID)
            .await
            .expect("never-created dir tolerates the missing marker");
        assert!(!account_dir(agent).exists());
        assert!(!relogin_pending(agent, DIR_ID).await);
    }

    #[tokio::test]
    async fn a_write_failure_on_an_existing_dir_fails_the_mark() {
        let temp = tempfile::tempdir().expect("temp");
        let agent = temp.path();
        std::fs::create_dir_all(account_dir(agent)).expect("account dir");
        std::fs::create_dir(account_dir(agent).join(MARKER)).expect("marker path blocked by a dir");
        assert!(mark_relogin_pending(agent, DIR_ID).await.is_err());
        assert!(relogin_pending(agent, DIR_ID).await);
    }
}
