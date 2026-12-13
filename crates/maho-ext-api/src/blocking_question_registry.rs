use std::sync::{Arc, LazyLock, Mutex};

pub type BlockingQuestionReader = Arc<dyn Fn() -> bool + Send + Sync>;

static READERS: LazyLock<Mutex<std::collections::HashMap<String, BlockingQuestionReader>>> =
    LazyLock::new(Default::default);

fn readers()
-> std::sync::MutexGuard<'static, std::collections::HashMap<String, BlockingQuestionReader>> {
    READERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Registers `read` for `session`; the returned retire function removes it only while it is still
/// the registered reader.
pub fn register_blocking_question_reader(
    session: &str,
    read: BlockingQuestionReader,
) -> impl FnOnce() + Send + use<> {
    readers().insert(session.to_owned(), Arc::clone(&read));
    let session = session.to_owned();
    move || {
        let mut readers = readers();
        if readers
            .get(&session)
            .is_some_and(|current| Arc::ptr_eq(current, &read))
        {
            readers.remove(&session);
        }
    }
}

/// Whether a blocking question waits in `session`; `false` when no ask-user runs for the session.
pub fn has_blocking_question(session: &str) -> bool {
    readers().get(session).is_some_and(|reader| reader())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_an_older_reader_keeps_the_newer_one() {
        let older: BlockingQuestionReader = Arc::new(|| false);
        let retire_older = register_blocking_question_reader("blocking-registry-test", older);
        let newer: BlockingQuestionReader = Arc::new(|| true);
        let retire_newer = register_blocking_question_reader("blocking-registry-test", newer);
        retire_older();
        assert!(has_blocking_question("blocking-registry-test"));
        retire_newer();
        assert!(!has_blocking_question("blocking-registry-test"));
    }
}
