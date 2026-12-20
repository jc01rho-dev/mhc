//! Port of senpi packages/ai/src/auth/secret-store.ts.
//!
//! Secret storage seam for credentials that must not be written to plain files, such as tokens
//! that a provider keeps in the OS keyring. Apps inject an implementation backed by the platform
//! keyring; tests use a fake. Values are opaque strings; names are stable, non-secret keys chosen
//! by the caller.

use async_trait::async_trait;

#[async_trait]
pub trait SecretStore: Send + Sync {
    /// The stored value, or `None` when nothing is stored under `name`.
    async fn get(&self, name: &str) -> anyhow::Result<Option<String>>;
    /// Store or replace a value. Fails when the backend cannot store it; callers must not fall
    /// back to a file.
    async fn set(&self, name: &str, value: &str) -> anyhow::Result<()>;
    /// Remove a value; removing a missing name is not an error.
    async fn delete(&self, name: &str) -> anyhow::Result<()>;
}
