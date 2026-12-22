//! Port of senpi packages/ai/src/auth/secret-store.ts.

use async_trait::async_trait;

#[async_trait]
pub trait SecretStore: Send + Sync {
    async fn get(&self, name: &str) -> anyhow::Result<Option<String>>;
    async fn set(&self, name: &str, value: &str) -> anyhow::Result<()>;
    async fn delete(&self, name: &str) -> anyhow::Result<()>;
}
