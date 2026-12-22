//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[path = "jsonc.rs"]
mod jsonc;
#[path = "loader.rs"]
mod loader;
#[path = "migration.rs"]
mod migration;
#[path = "models.rs"]
mod models;
#[path = "models_distribution.rs"]
mod models_distribution;
#[path = "schema.rs"]
mod schema;
#[path = "schema_5101.rs"]
mod schema_5101;
#[path = "schema_5179.rs"]
mod schema_5179;
#[path = "schema_5183.rs"]
mod schema_5183;
#[path = "schema_evidence.rs"]
mod schema_evidence;
#[path = "schema_json.rs"]
mod schema_json;
#[path = "telemetry_switch.rs"]
mod telemetry_switch;
#[path = "writer.rs"]
mod writer;
