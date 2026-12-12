use maho_ai::types::ImageContent;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
/// A regular message the user submits while a blocking question waits is that question's answer (senpi#3774).
pub const TYPED_MESSAGE: &str = "typed_message";
pub const IMAGE_ONLY_ANSWER: &str = "(The user answered with the attached image.)";
/// Images a typed message attached, held until the question's result is built. Keyed by the question's request id:
/// the response is cloned on its way to the tool result, so its address names no one thing.
fn typed_message_images() -> &'static Mutex<HashMap<String, Vec<ImageContent>>> {
    static IMAGES: OnceLock<Mutex<HashMap<String, Vec<ImageContent>>>> = OnceLock::new();
    IMAGES.get_or_init(|| Mutex::new(HashMap::new()))
}
pub fn store_typed_message_images(request_id: &str, images: Vec<ImageContent>) {
    typed_message_images()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(request_id.to_owned(), images);
}
pub fn take_typed_message_images(request_id: &str) -> Vec<ImageContent> {
    typed_message_images()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(request_id)
        .unwrap_or_default()
}
