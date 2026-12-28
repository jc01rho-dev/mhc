use super::{
    erase_types::{TypeErasure, erase_typescript},
    rewrite_imports::rewrite_imports,
};

const UNSUPPORTED_REMEDY: &str = "eval only erases types, so write it as JavaScript (a const object for an enum, assigned fields for a parameter property) or import it from a checked .ts module";

/// Erase types in place or throw before execution when a construct cannot be erased safely.
/// `None` leaves the original JavaScript syntax error intact for invalid TypeScript.
///
/// Upstream `javaScriptCellSource` decides here whether the cell already compiles as JavaScript. The Rust host has
/// no JavaScript engine, so the worker, which has the real one, decides: it runs this text only when the engine
/// rejects the cell as JavaScript (`worker-runtime.js`).
pub fn typescript_cell_source(code: &str) -> Option<String> {
    match erase_typescript(code) {
        TypeErasure::Erased(erased) => Some(rewrite_imports(&erased)),
        TypeErasure::Unsupported {
            construct,
            line,
            column,
        } => {
            let message = format!(
                "TypeScript {construct} at line {line}, column {column} cannot be erased safely in a cell; {UNSUPPORTED_REMEDY}."
            );
            Some(format!(
                "throw new SyntaxError({});",
                serde_json::Value::String(message)
            ))
        }
        TypeErasure::Invalid => None,
    }
}
