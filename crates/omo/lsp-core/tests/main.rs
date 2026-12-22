//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[path = "client_diagnostics_concurrency.rs"]
pub mod client_diagnostics_concurrency;
#[path = "client_diagnostics_freshness.rs"]
pub mod client_diagnostics_freshness;
#[path = "client_typescript_diagnostics.rs"]
pub mod client_typescript_diagnostics;
#[cfg(unix)]
#[path = "directory_diagnostics_group_scan.rs"]
pub mod directory_diagnostics_group_scan;
#[cfg(unix)]
#[path = "directory_diagnostics_mixed_typescript.rs"]
pub mod directory_diagnostics_mixed_typescript;
#[cfg(unix)]
#[path = "directory_freshness.rs"]
pub mod directory_freshness;
#[path = "formatting_latest.rs"]
pub mod formatting_latest;
#[path = "lifecycle_latest.rs"]
pub mod lifecycle_latest;
#[path = "manager_acquisition.rs"]
pub mod manager_acquisition;
#[path = "manager_reaping.rs"]
pub mod manager_reaping;
#[path = "post_edit_not_installed.rs"]
pub mod post_edit_not_installed;
#[path = "server_installation_latest.rs"]
pub mod server_installation_latest;
#[path = "server_requests.rs"]
pub mod server_requests;
#[path = "server_resolution_local_binary.rs"]
pub mod server_resolution_local_binary;
#[cfg(unix)]
#[path = "server_resolution_typescript_native.rs"]
pub mod server_resolution_typescript_native;
#[path = "typescript_server_defaults.rs"]
pub mod typescript_server_defaults;
#[path = "workspace_apply_edit.rs"]
pub mod workspace_apply_edit;
#[path = "workspace_apply_edit_lease.rs"]
pub mod workspace_apply_edit_lease;
#[path = "workspace_apply_edit_sync.rs"]
pub mod workspace_apply_edit_sync;

// Helpers several test modules share, declared once so each file compiles once.
#[path = "support/mod.rs"]
pub mod support;
