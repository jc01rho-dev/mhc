pub use crate::sharing_policy::shareable;
use crate::{connection::ServerConnection, errors::McpError};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
#[derive(Debug, thiserror::Error)]
#[error("Cannot detach an unknown MCP connection owner")]
pub struct HostMcpRegistryError {
    pub code: &'static str,
    pub key: String,
}
#[derive(Debug, thiserror::Error)]
pub enum RegistryDetachError {
    #[error(transparent)]
    Owner(#[from] HostMcpRegistryError),
    #[error(transparent)]
    Connection(#[from] McpError),
}
struct RegistryEntry {
    connection: Arc<ServerConnection>,
    shareable: bool,
    owners: BTreeMap<u64, usize>,
}
#[derive(Default)]
pub struct HostMcpRegistry {
    entries: Mutex<BTreeMap<String, Vec<RegistryEntry>>>,
    shared: Mutex<BTreeMap<String, Arc<crate::shared_connection::SharedMcpConnection>>>,
    /// host-registry.ts `#shutdown`: set once the host itself exits; no lease is admitted after it.
    closing: std::sync::atomic::AtomicBool,
    /// The one drain every [`Self::shutdown`] and later [`Self::detach`] awaits.
    drained: tokio::sync::OnceCell<Result<(), McpError>>,
}
impl HostMcpRegistry {
    /// host-registry.ts `#assertOpen`.
    pub fn ensure_open(&self) -> Result<(), McpError> {
        if self.closing.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(McpError::new(
                crate::errors::McpErrorKind::Connect,
                "The MCP host has shut down",
            ));
        }
        Ok(())
    }
    /// host-registry.ts `dispose(mode)` at host exit (senpi#8654): idle pooled transports outlive the final
    /// session, never the host. Unlike [`Self::dispose`], which a session-owned registry runs on every quit or
    /// reload and keeps using, this closes the registry for good: later attaches fail and detaches await the
    /// one drain.
    pub async fn shutdown(&self) -> Result<(), McpError> {
        self.closing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.drained.get_or_init(|| self.dispose()).await.clone()
    }
    pub fn attach_shared(
        &self,
        key: &str,
        owner: u64,
        factory: impl FnOnce() -> Arc<crate::shared_connection::SharedMcpConnection>,
    ) -> Result<Arc<crate::shared_lease::SharedMcpLease>, McpError> {
        self.attach_shared_with_options(key, owner, None, factory)
    }
    pub fn attach_shared_with_options(
        &self,
        key: &str,
        owner: u64,
        options: Option<crate::shared_connection::SharedLeaseOptions>,
        factory: impl FnOnce() -> Arc<crate::shared_connection::SharedMcpConnection>,
    ) -> Result<Arc<crate::shared_lease::SharedMcpLease>, McpError> {
        let mut shared = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Checked under the map lock shutdown() takes after closing: a lease cannot be inserted into a
        // registry whose drain already emptied the map (a check before the lock left that window open).
        self.ensure_open()?;
        if shared
            .get(key)
            .is_some_and(|connection| connection.is_disposed())
        {
            shared.remove(key);
        }
        let connection = shared.entry(key.into()).or_insert_with(factory);
        connection.attach_with_options(owner, key.into(), options)
    }
    pub fn attach(
        &self,
        key: &str,
        owner: u64,
        factory: impl FnOnce() -> Arc<ServerConnection>,
        can_share: bool,
    ) -> Result<Arc<ServerConnection>, McpError> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Checked under the entries lock shutdown()'s dispose takes after closing, so no owned entry is
        // inserted into an already-drained registry.
        self.ensure_open()?;
        let entries = entries.entry(key.into()).or_default();
        if let Some(entry) = entries
            .iter_mut()
            .find(|entry| entry.owners.contains_key(&owner))
        {
            if let Some(count) = entry.owners.get_mut(&owner) {
                *count += 1;
            }
            return Ok(entry.connection.clone());
        }
        if can_share && let Some(entry) = entries.iter_mut().find(|entry| entry.shareable) {
            entry.owners.insert(owner, 1);
            return Ok(entry.connection.clone());
        }
        let connection = factory();
        entries.push(RegistryEntry {
            connection: connection.clone(),
            shareable: can_share,
            owners: BTreeMap::from([(owner, 1)]),
        });
        Ok(connection)
    }
    /// Upstream `invalidateIdentity`: closes every transport admitted by this project identity now, not
    /// when its final lease goes idle; shared pools also drop their catalog.
    pub async fn invalidate_identity(&self, digest: &str) -> Result<(), McpError> {
        let shared = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|shared| shared.connection.declaration_identity().as_deref() == Some(digest))
            .cloned()
            .collect::<Vec<_>>();
        let owned = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .flatten()
            .filter(|entry| entry.connection.declaration_identity().as_deref() == Some(digest))
            .map(|entry| entry.connection.clone())
            .collect::<Vec<_>>();
        futures::future::try_join_all(shared.iter().map(|shared| shared.invalidate())).await?;
        futures::future::try_join_all(owned.iter().map(|connection| connection.bump_generation()))
            .await?;
        Ok(())
    }
    pub async fn detach(&self, key: &str, owner: u64) -> Result<(), RegistryDetachError> {
        // The host drain already closed every connection this owner leased.
        if self.closing.load(std::sync::atomic::Ordering::SeqCst) {
            self.shutdown().await?;
            return Ok(());
        }
        let connection = {
            let mut all = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let error = || HostMcpRegistryError {
                code: "unknown_owner",
                key: key.into(),
            };
            let entries = all.get_mut(key).ok_or_else(error)?;
            let index = entries
                .iter()
                .position(|entry| entry.owners.contains_key(&owner))
                .ok_or_else(error)?;
            let entry = &mut entries[index];
            if let Some(count) = entry.owners.get_mut(&owner)
                && *count > 1
            {
                *count -= 1;
                return Ok(());
            }
            entry.owners.remove(&owner);
            if !entry.owners.is_empty() {
                return Ok(());
            }
            let connection = entries.remove(index).connection;
            if entries.is_empty() {
                all.remove(key);
            }
            connection
        };
        connection.dispose().await?;
        Ok(())
    }
    pub fn for_each_owner(&self, key: &str) -> Vec<u64> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .into_iter()
            .flatten()
            .flat_map(|entry| entry.owners.keys().copied())
            .collect()
    }
    /// host-registry.ts `dispose`: every owned connection and every shared connection closes at
    /// once (`Promise.all`), so a quit waits for the slowest close, not for one batch after another.
    pub async fn dispose(&self) -> Result<(), McpError> {
        let shared = std::mem::take(
            &mut *self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let entries = std::mem::take(
            &mut *self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let connections = entries
            .into_values()
            .flatten()
            .map(|entry| entry.connection)
            .collect::<Vec<_>>();
        let owned_disposals = connections
            .iter()
            .map(|connection| connection.dispose())
            .collect::<Vec<_>>();
        let shared_disposals = shared
            .values()
            .map(|connection| connection.dispose())
            .collect::<Vec<_>>();
        settle_all(owned_disposals, shared_disposals).await
    }
    pub fn size(&self) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|connection| !connection.is_disposed())
            .count()
            + self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .map(Vec::len)
                .sum::<usize>()
    }
}
/// senpi mcp host-registry.ts `dispose`: one `Promise.all` over every connection. Every disposal runs to
/// completion and the first error (owned connections before shared ones) is reported only after all of them
/// (lat-regress/mcp-quit-close). It takes collected futures rather than iterators: a mapping closure carried in
/// this future's state is not higher-ranked, so callers boxing `dispose` as a `Send` future would fail to compile.
async fn settle_all<O, S, E>(owned: Vec<O>, shared: Vec<S>) -> Result<(), E>
where
    O: std::future::Future<Output = Result<(), E>>,
    S: std::future::Future<Output = Result<(), E>>,
{
    let (owned, shared) = futures::future::join(
        futures::future::join_all(owned),
        futures::future::join_all(shared),
    )
    .await;
    owned.into_iter().chain(shared).collect()
}
#[cfg(test)]
mod tests {
    use futures::{FutureExt, future::LocalBoxFuture};
    use std::sync::atomic::{AtomicUsize, Ordering};
    type Disposal<'a> = LocalBoxFuture<'a, Result<(), &'static str>>;
    #[tokio::test]
    async fn settle_all_finishes_every_disposal_before_reporting_the_first_error() {
        let counter = AtomicUsize::new(0);
        let finished = &counter;
        // Each finishing disposal is still pending after its first poll, when the failing ones have already
        // returned; a short-circuiting join would drop it there.
        let finishing = move || {
            async move {
                tokio::task::yield_now().await;
                finished.fetch_add(1, Ordering::SeqCst);
                Ok::<(), &'static str>(())
            }
            .boxed_local()
        };
        let failing =
            |error: &'static str| async move { Err::<(), &'static str>(error) }.boxed_local();
        let owned: Vec<Disposal<'_>> = vec![failing("owned"), finishing()];
        let shared: Vec<Disposal<'_>> = vec![finishing(), failing("shared")];
        let result = super::settle_all(owned, shared).await;
        assert_eq!(result, Err("owned"));
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }
}
