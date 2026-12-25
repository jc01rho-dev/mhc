//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[path = "native.rs"]
mod native;
#[path = "source_cases.rs"]
mod source_cases;
#[path = "todo_call_tables.rs"]
mod todo_call_tables;
