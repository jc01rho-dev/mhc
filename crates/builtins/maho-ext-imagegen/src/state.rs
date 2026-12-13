use std::{collections::BTreeSet, sync::Mutex};

pub const NATIVE_BYPASS_MESSAGE: &str = "Image generation is handled by the provider's native server-side tool for the current model. Call the native image_generation tool instead of generate_image.";
/// The sessions whose generate_image defers to the native image_generation tool. One host process can run several
/// sessions on different models, so the bypass is recorded per session, never process-wide (senpi#5674).
static NATIVE_BYPASS_SESSIONS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
fn bypass_sessions() -> std::sync::MutexGuard<'static, BTreeSet<String>> {
    NATIVE_BYPASS_SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
static REGISTRY_OVERRIDE: std::sync::OnceLock<
    std::sync::Mutex<Option<std::sync::Arc<dyn crate::auth::ImageGenAuthRegistry>>>,
> = std::sync::OnceLock::new();
pub fn set_image_gen_registry_override(
    registry: Option<std::sync::Arc<dyn crate::auth::ImageGenAuthRegistry>>,
) {
    *REGISTRY_OVERRIDE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = registry;
}
pub fn image_gen_registry_override() -> Option<std::sync::Arc<dyn crate::auth::ImageGenAuthRegistry>>
{
    REGISTRY_OVERRIDE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}
/// Enables or disables, for one session, deferral to a provider-native image generation tool.
pub fn set_native_bypass(session_id: &str, enabled: bool) {
    if enabled {
        bypass_sessions().insert(session_id.to_owned());
    } else {
        bypass_sessions().remove(session_id);
    }
}
/// Whether generate_image in `session_id` should defer to a provider-native image generation tool.
pub fn is_native_bypass(session_id: &str) -> bool {
    bypass_sessions().contains(session_id)
}
/// Forgets every session's bypass; for fixtures that share the process-wide state.
pub fn clear_native_bypass() {
    bypass_sessions().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bypass_is_kept_per_session() {
        set_native_bypass("bypass-a", true);
        assert!(is_native_bypass("bypass-a"));
        assert!(!is_native_bypass("bypass-b"));
        set_native_bypass("bypass-b", true);
        set_native_bypass("bypass-a", false);
        assert!(!is_native_bypass("bypass-a"));
        assert!(is_native_bypass("bypass-b"));
        set_native_bypass("bypass-b", false);
    }
}
