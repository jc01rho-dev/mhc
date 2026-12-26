//! OS-backed storage for Google per-user quota OAuth credentials.
//!
//! Names are mapped to a fixed service plus a domain-separated SHA-256 identifier, so callers
//! cannot inject backend attributes or paths. Secrets travel only over child stdin/stdout.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use maho_ai::auth::secret_store::SecretStore;
use sha2::{Digest, Sha256};

#[cfg(any(target_os = "linux", target_os = "macos"))]
const SERVICE: &str = "maho-google-per-user-quota";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

/// Creates the host's native secret-store adapter.
pub fn google_secret_store() -> Arc<dyn SecretStore> {
    Arc::new(OsGoogleSecretStore)
}

struct OsGoogleSecretStore;

fn item_name(name: &str) -> String {
    format!(
        "google-quota-{:x}",
        Sha256::digest(
            [
                b"maho.google-per-user-quota.v1\0".as_slice(),
                name.as_bytes()
            ]
            .concat()
        )
    )
}

fn failure() -> anyhow::Error {
    anyhow::anyhow!("Google per-user quota OS secret store is unavailable")
}

#[derive(Clone, Copy)]
enum Operation<'a> {
    Get(&'a str),
    Set(&'a str, &'a str),
    Delete(&'a str),
}

async fn perform(operation: Operation<'_>) -> anyhow::Result<Option<String>> {
    let name = match operation {
        Operation::Get(name) | Operation::Set(name, _) | Operation::Delete(name) => item_name(name),
    };
    #[cfg(target_os = "linux")]
    {
        linux(operation, &name).await
    }
    #[cfg(target_os = "macos")]
    {
        macos(operation, &name).await
    }
    #[cfg(target_os = "windows")]
    {
        windows(operation, &name).await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (operation, name);
        Err(anyhow::anyhow!(
            "Google per-user quota OS secret store is unsupported on this platform"
        ))
    }
}

async fn wait(mut command: tokio::process::Command) -> anyhow::Result<std::process::Output> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn().map_err(|_| failure())?;
    let output = tokio::time::timeout(COMMAND_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| failure())?
        .map_err(|_| failure())?;
    Ok(output)
}

async fn write_input(
    mut command: tokio::process::Command,
    input: &[u8],
) -> anyhow::Result<std::process::Output> {
    use tokio::io::AsyncWriteExt;

    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failure())?;
    tokio::time::timeout(COMMAND_TIMEOUT, async {
        let mut stdin = child.stdin.take().ok_or_else(failure)?;
        stdin.write_all(input).await.map_err(|_| failure())?;
        drop(stdin);
        child.wait_with_output().await.map_err(|_| failure())
    })
    .await
    .map_err(|_| failure())?
}

#[cfg(target_os = "linux")]
async fn linux(operation: Operation<'_>, name: &str) -> anyhow::Result<Option<String>> {
    let mut command = tokio::process::Command::new("secret-tool");
    match operation {
        Operation::Get(_) => {
            command.args(["lookup", "service", SERVICE, "name", name]);
            let output = wait(command).await?;
            if output.status.success() {
                let encoded = String::from_utf8(output.stdout).map_err(|_| failure())?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded.trim_end_matches('\n'))
                    .map_err(|_| failure())?;
                Ok(Some(String::from_utf8(bytes).map_err(|_| failure())?))
            } else if output.status.code() == Some(1) && output.stderr.is_empty() {
                Ok(None)
            } else {
                Err(failure())
            }
        }
        Operation::Set(_, value) => {
            command.args([
                "store",
                "--label=Google per-user quota",
                "service",
                SERVICE,
                "name",
                name,
            ]);
            let encoded = base64::engine::general_purpose::STANDARD.encode(value.as_bytes());
            let output = write_input(command, encoded.as_bytes()).await?;
            if output.status.success() {
                Ok(None)
            } else {
                Err(failure())
            }
        }
        Operation::Delete(_) => {
            command.args(["clear", "service", SERVICE, "name", name]);
            let output = wait(command).await?;
            if output.status.success()
                || (output.status.code() == Some(1) && output.stderr.is_empty())
            {
                Ok(None)
            } else {
                Err(failure())
            }
        }
    }
}

#[cfg(target_os = "macos")]
async fn macos(operation: Operation<'_>, name: &str) -> anyhow::Result<Option<String>> {
    let mut command = tokio::process::Command::new("security");
    match operation {
        Operation::Get(_) => {
            command.args(["find-generic-password", "-s", SERVICE, "-a", name, "-w"]);
            let output = wait(command).await?;
            if output.status.success() {
                let encoded = String::from_utf8(output.stdout).map_err(|_| failure())?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded.trim())
                    .map_err(|_| failure())?;
                Ok(Some(String::from_utf8(bytes).map_err(|_| failure())?))
            } else if output.status.code() == Some(44) {
                Ok(None)
            } else {
                Err(failure())
            }
        }
        Operation::Set(_, value) => {
            let encoded = base64::engine::general_purpose::STANDARD.encode(value.as_bytes());
            let quoted = format!("\"{encoded}\"");
            let script = format!("add-generic-password -U -s {SERVICE} -a {name} -w {quoted}\n");
            command.arg("-i");
            let output = write_input(command, script.as_bytes()).await?;
            if output.status.success() {
                Ok(None)
            } else {
                Err(failure())
            }
        }
        Operation::Delete(_) => {
            command.args(["delete-generic-password", "-s", SERVICE, "-a", name]);
            let output = wait(command).await?;
            if output.status.success() || output.status.code() == Some(44) {
                Ok(None)
            } else {
                Err(failure())
            }
        }
    }
}

#[cfg(target_os = "windows")]
async fn windows(operation: Operation<'_>, name: &str) -> anyhow::Result<Option<String>> {
    let root = std::env::var_os("LOCALAPPDATA").ok_or_else(failure)?;
    let path = std::path::PathBuf::from(root)
        .join("Maho")
        .join("GoogleQuota")
        .join(format!("{name}.bin"));
    let literal = format!("'{}'", path.to_string_lossy().replace('\'', "''"));
    let prelude = "$ErrorActionPreference='Stop'; Add-Type -AssemblyName System.Security; ";
    let script = match operation {
        Operation::Get(_) => format!(
            "{prelude}if (-not [IO.File]::Exists({literal})) {{ exit 3 }}; $e=[IO.File]::ReadAllBytes({literal}); $b=[Security.Cryptography.ProtectedData]::Unprotect($e,$null,'CurrentUser'); [Console]::Out.Write([Convert]::ToBase64String($b))"
        ),
        Operation::Set(_, _) => format!(
            "{prelude}$s=[Console]::In.ReadToEnd(); $b=[Convert]::FromBase64String($s); $e=[Security.Cryptography.ProtectedData]::Protect($b,$null,'CurrentUser'); [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName({literal})) | Out-Null; [IO.File]::WriteAllBytes({literal},$e)"
        ),
        Operation::Delete(_) => {
            format!("{prelude}if ([IO.File]::Exists({literal})) {{ [IO.File]::Delete({literal}) }}")
        }
    };
    let mut command = tokio::process::Command::new("powershell.exe");
    command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    command.stdout(Stdio::piped());
    if let Operation::Set(_, value) = operation {
        let encoded = base64::engine::general_purpose::STANDARD.encode(value.as_bytes());
        let output = write_input(command, encoded.as_bytes()).await?;
        return if output.status.success() {
            Ok(None)
        } else {
            Err(failure())
        };
    }
    let output = wait(command).await?;
    match operation {
        Operation::Get(_) if output.status.code() == Some(3) => Ok(None),
        Operation::Get(_) if output.status.success() => {
            let encoded = String::from_utf8(output.stdout).map_err(|_| failure())?;
            let bytes =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded.trim())
                    .map_err(|_| failure())?;
            Ok(Some(String::from_utf8(bytes).map_err(|_| failure())?))
        }
        Operation::Delete(_) if output.status.success() => Ok(None),
        Operation::Set(_, _) => Ok(None),
        _ => Err(failure()),
    }
}

#[async_trait]
impl SecretStore for OsGoogleSecretStore {
    async fn get(&self, name: &str) -> anyhow::Result<Option<String>> {
        perform(Operation::Get(name)).await
    }
    async fn set(&self, name: &str, value: &str) -> anyhow::Result<()> {
        perform(Operation::Set(name, value)).await.map(|_| ())
    }
    async fn delete(&self, name: &str) -> anyhow::Result<()> {
        perform(Operation::Delete(name)).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_mapping_is_deterministic_and_cannot_embed_untrusted_names() {
        assert_eq!(
            item_name("account-key"),
            "google-quota-efb4c454a93b5f3e6e6c302e681b59e01fd8df6b9cd1f025bf5ac8c459e0e859"
        );
        assert_eq!(
            item_name("../token \"x\"\nline"),
            "google-quota-a5550251ac806b2140df848b712f4565e75e6c447fec22bcc9c9acd06abb48f0"
        );
        assert_ne!(item_name("account-key"), item_name("another name"));
        assert!(
            item_name("../token \"x\"\nline")
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_input_delivers_complete_secret_through_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("received");
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("cat > \"$1\"").arg("sh").arg(&path);
        let input = b"line1\nline2 \"q\" \\";
        let result = write_input(command, input).await.unwrap();
        assert!(result.status.success());
        assert_eq!(std::fs::read(path).unwrap(), input);
    }
}
