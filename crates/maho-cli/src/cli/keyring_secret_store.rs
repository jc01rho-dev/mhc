//! Port of senpi packages/coding-agent/src/core/keyring-secret-store.ts.
//!
//! OS keyring backing for the `SecretStore` seam: the macOS Keychain through `security` and
//! Linux libsecret through `secret-tool`. Without that backend, writes are refused, never
//! redirected to a file (senpi#8485).

use async_trait::async_trait;
use maho_ai::auth::secret_store::SecretStore;
use std::sync::Arc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use tokio::process::Command;

/// The OS keyring surface this store uses.
#[async_trait]
pub trait KeyringBackend: Send + Sync {
    async fn get(&self, service: &str, name: &str) -> anyhow::Result<Option<String>>;
    async fn set(&self, service: &str, name: &str, value: &str) -> anyhow::Result<()>;
    async fn delete(&self, service: &str, name: &str) -> anyhow::Result<()>;
}

/// The platform keyring backend when this host has one; `None` otherwise.
pub fn os_keyring_backend() -> Option<Arc<dyn KeyringBackend>> {
    #[cfg(target_os = "macos")]
    {
        Some(Arc::new(MacOsKeychain))
    }
    #[cfg(target_os = "linux")]
    {
        Some(Arc::new(SecretToolKeyring))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

struct KeyringSecretStore {
    service: String,
    backend: Option<Arc<dyn KeyringBackend>>,
}

#[async_trait]
impl SecretStore for KeyringSecretStore {
    async fn get(&self, name: &str) -> anyhow::Result<Option<String>> {
        match &self.backend {
            Some(backend) => backend.get(&self.service, name).await,
            None => Ok(None),
        }
    }

    async fn set(&self, name: &str, value: &str) -> anyhow::Result<()> {
        let Some(backend) = &self.backend else {
            anyhow::bail!(
                "No OS keyring is available: this host cannot keep this sign-in in the keyring."
            );
        };
        backend.set(&self.service, name, value).await
    }

    async fn delete(&self, name: &str) -> anyhow::Result<()> {
        if let Some(backend) = &self.backend {
            backend.delete(&self.service, name).await?;
        }
        Ok(())
    }
}

/// A `SecretStore` holding every value as one keyring item of `service`. `backend` is required so
/// that a caller (or a test) never reaches the real keyring by omission.
pub fn create_keyring_secret_store(
    service: &str,
    backend: Option<Arc<dyn KeyringBackend>>,
) -> Arc<dyn SecretStore> {
    Arc::new(KeyringSecretStore {
        service: service.to_owned(),
        backend,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn command_failure(what: &str, output: &std::process::Output) -> anyhow::Error {
    anyhow::anyhow!(
        "{what} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

#[cfg(target_os = "macos")]
struct MacOsKeychain;

#[cfg(target_os = "macos")]
fn keychain_item_missing(output: &std::process::Output) -> bool {
    output.status.code() == Some(44)
        || String::from_utf8_lossy(&output.stderr)
            .to_ascii_lowercase()
            .contains("could not be found")
}

#[cfg(target_os = "macos")]
async fn run_security(args: &[&str]) -> anyhow::Result<std::process::Output> {
    Command::new("security")
        .args(args.iter().copied())
        .output()
        .await
        .map_err(|error| {
            anyhow::anyhow!("security {}: {error}", args.first().copied().unwrap_or(""))
        })
}

#[cfg(target_os = "macos")]
#[async_trait]
impl KeyringBackend for MacOsKeychain {
    async fn get(&self, service: &str, name: &str) -> anyhow::Result<Option<String>> {
        let output =
            run_security(&["find-generic-password", "-s", service, "-a", name, "-w"]).await?;
        if output.status.success() {
            let value = String::from_utf8_lossy(&output.stdout);
            return Ok(Some(value.trim_end_matches(['\r', '\n']).to_owned()));
        }
        if keychain_item_missing(&output) {
            return Ok(None);
        }
        Err(command_failure("security find-generic-password", &output))
    }

    async fn set(&self, service: &str, name: &str, value: &str) -> anyhow::Result<()> {
        let output = run_security(&[
            "add-generic-password",
            "-U",
            "-s",
            service,
            "-a",
            name,
            "-w",
            value,
        ])
        .await?;
        if !output.status.success() {
            return Err(command_failure("security add-generic-password", &output));
        }
        Ok(())
    }

    async fn delete(&self, service: &str, name: &str) -> anyhow::Result<()> {
        let output = run_security(&["delete-generic-password", "-s", service, "-a", name]).await?;
        if output.status.success() || keychain_item_missing(&output) {
            return Ok(());
        }
        Err(command_failure("security delete-generic-password", &output))
    }
}

#[cfg(target_os = "linux")]
struct SecretToolKeyring;

#[cfg(target_os = "linux")]
fn secret_tool_missing(output: &std::process::Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    output.stdout.is_empty() && (stderr.is_empty() || stderr.contains("not found"))
}

#[cfg(target_os = "linux")]
#[async_trait]
impl KeyringBackend for SecretToolKeyring {
    async fn get(&self, service: &str, name: &str) -> anyhow::Result<Option<String>> {
        let output = Command::new("secret-tool")
            .args(["lookup", "service", service, "username", name])
            .output()
            .await
            .map_err(|error| anyhow::anyhow!("secret-tool lookup: {error}"))?;
        if output.status.success() {
            let value = String::from_utf8_lossy(&output.stdout);
            let value = value.trim_end_matches(['\r', '\n']);
            return Ok((!value.is_empty()).then(|| value.to_owned()));
        }
        if secret_tool_missing(&output) {
            return Ok(None);
        }
        Err(command_failure("secret-tool lookup", &output))
    }

    async fn set(&self, service: &str, name: &str, value: &str) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut child = Command::new("secret-tool")
            .args([
                "store", "--label", service, "service", service, "username", name,
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| anyhow::anyhow!("secret-tool store: {error}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(value.as_bytes())
                .await
                .map_err(|error| anyhow::anyhow!("secret-tool store stdin: {error}"))?;
        }
        let output = child
            .wait_with_output()
            .await
            .map_err(|error| anyhow::anyhow!("secret-tool store: {error}"))?;
        if !output.status.success() {
            return Err(command_failure("secret-tool store", &output));
        }
        Ok(())
    }

    async fn delete(&self, service: &str, name: &str) -> anyhow::Result<()> {
        let output = Command::new("secret-tool")
            .args(["clear", "service", service, "username", name])
            .output()
            .await
            .map_err(|error| anyhow::anyhow!("secret-tool clear: {error}"))?;
        if output.status.success() || secret_tool_missing(&output) {
            return Ok(());
        }
        Err(command_failure("secret-tool clear", &output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeBackend {
        entries: Mutex<HashMap<String, String>>,
        calls: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl KeyringBackend for FakeBackend {
        async fn get(&self, service: &str, name: &str) -> anyhow::Result<Option<String>> {
            Ok(self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&format!("{service}/{name}"))
                .cloned())
        }

        async fn set(&self, service: &str, name: &str, value: &str) -> anyhow::Result<()> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((service.to_owned(), name.to_owned()));
            self.entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(format!("{service}/{name}"), value.to_owned());
            Ok(())
        }

        async fn delete(&self, service: &str, name: &str) -> anyhow::Result<()> {
            self.entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&format!("{service}/{name}"));
            Ok(())
        }
    }

    #[tokio::test]
    async fn stores_values_under_the_apps_keyring_service() {
        let backend = Arc::new(FakeBackend::default());
        let store = create_keyring_secret_store("omo", Some(backend.clone()));
        assert!(
            store
                .get("google-per-user-quota:a")
                .await
                .expect("get")
                .is_none()
        );
        store
            .set("google-per-user-quota:a", "secret")
            .await
            .expect("set");
        assert_eq!(
            backend
                .calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            [("omo".to_owned(), "google-per-user-quota:a".to_owned())]
        );
        assert_eq!(
            store
                .get("google-per-user-quota:a")
                .await
                .expect("get")
                .as_deref(),
            Some("secret")
        );
        store
            .delete("google-per-user-quota:a")
            .await
            .expect("delete");
        assert!(
            store
                .get("google-per-user-quota:a")
                .await
                .expect("get")
                .is_none()
        );
    }

    #[tokio::test]
    async fn refuses_to_store_without_an_os_keyring() {
        let store = create_keyring_secret_store("omo", None);
        let error = store
            .set("google-per-user-quota:a", "secret")
            .await
            .expect_err("no keyring");
        assert!(error.to_string().to_lowercase().contains("keyring"));
        assert!(
            store
                .get("google-per-user-quota:a")
                .await
                .expect("get")
                .is_none()
        );
    }
}
