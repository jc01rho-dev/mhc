//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[path = "contracts.rs"]
mod contracts;
#[path = "model_auth.rs"]
mod model_auth;
#[path = "private_dir.rs"]
mod private_dir;
#[path = "user_facing_error.rs"]
mod user_facing_error;
