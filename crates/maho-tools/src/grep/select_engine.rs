use std::sync::atomic::{AtomicBool, Ordering};
static ABI_FALLBACK_WARNED: AtomicBool = AtomicBool::new(false);
static NATIVE_ABI_REJECTED: AtomicBool = AtomicBool::new(false);
pub fn resolve_grep_engine() -> Result<(), crate::definition::ToolError> {
    let requested = std::env::var("SENPI_GREP_ENGINE").unwrap_or_else(|_| "auto".into());
    let actual = maho_grep::senpi_grep_abi_sentinel();
    if rg_fallback_for(&requested, &actual)? {
        NATIVE_ABI_REJECTED.store(true, Ordering::Relaxed);
    }
    Ok(())
}
pub fn rg_fallback_for(
    requested: &str,
    actual: &str,
) -> Result<bool, crate::definition::ToolError> {
    if !["auto", "native", "rg"].contains(&requested) {
        return Err(crate::definition::ToolError::Message(format!(
            "Unknown SENPI_GREP_ENGINE value: {requested}"
        )));
    }
    match super::native_loader::verify_native_abi(actual) {
        Ok(()) => Ok(false),
        Err(error) if requested == "native" => {
            Err(crate::definition::ToolError::Message(error.to_string()))
        }
        Err(error) => {
            if requested == "auto" && !ABI_FALLBACK_WARNED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "[grep] {error}; falling back to rg. Reinstall senpi to restore a matching native prebuild, or set SENPI_GREP_ENGINE=native to make this an error."
                );
            }
            Ok(true)
        }
    }
}
pub fn rg_forced() -> bool {
    std::env::var("SENPI_GREP_ENGINE").as_deref() == Ok("rg")
        || NATIVE_ABI_REJECTED.load(Ordering::Relaxed)
}
#[cfg(test)]
#[path = "select_engine_tests.rs"]
mod tests;
