//! Re-exports `maho_core::permission_storage` (`permission-system/storage.ts`). The store lives in `maho-core` so
//! the RPC host can list and remove remembered permissions (senpi#8870) without this crate depending on it.

pub use maho_core::permission_storage::*;
