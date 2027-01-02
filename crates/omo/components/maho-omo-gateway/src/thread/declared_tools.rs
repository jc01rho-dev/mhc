//! When a session reads the session tools its store extensions declare (upstream `tools/extension-tools.ts`
//! `registerExtensionTools`, omo#17956).
//!
//! A terminal reads them after its first paint, so it takes the first prompt without waiting for the store. A prompt, a
//! turn or a prompt-cache preview that comes first runs the read and waits for it, so every turn has the tools; a read
//! whose session ended or was replaced does nothing. Other modes answer clients that may list the tools as soon as the
//! session is open, so they read at `session_start`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maho_ext_api::DeferredMacrotask;

#[derive(Default)]
struct Pending {
    /// Bumped by every session start and end: a deferred read of an earlier session finds another number.
    session: u64,
    read: Option<Box<dyn FnOnce() + Send>>,
}

/// The one read of the session that started last.
#[derive(Clone, Default)]
pub struct DeclaredToolsRead(Arc<Mutex<Pending>>);

impl DeclaredToolsRead {
    /// The lock is held while a read runs, so whoever needs the tools meanwhile waits for it.
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A session started: `read` runs through `defer`, or now when there is none.
    pub fn session_start(
        &self,
        read: impl FnOnce() + Send + 'static,
        defer: Option<&DeferredMacrotask>,
    ) {
        let session = {
            let mut pending = self.lock();
            pending.session += 1;
            pending.read = Some(Box::new(read));
            pending.session
        };
        match defer {
            Some(defer) => {
                let this = self.clone();
                defer(Box::new(move || {
                    let mut pending = this.lock();
                    if pending.session == session
                        && let Some(read) = pending.read.take()
                    {
                        read();
                    }
                }));
            }
            None => self.finish(),
        }
    }

    /// Runs the read unless it already ran.
    pub fn finish(&self) {
        let mut pending = self.lock();
        if let Some(read) = pending.read.take() {
            read();
        }
    }

    /// The session ended: a read that has not run never does.
    pub fn session_end(&self) {
        let mut pending = self.lock();
        pending.session += 1;
        pending.read = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Queued = Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>;

    /// A terminal whose first paint has not happened: `paint` runs what startup queued.
    struct Unpainted {
        read: DeclaredToolsRead,
        queued: Queued,
        registered: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Unpainted {
        fn new() -> Self {
            Self {
                read: DeclaredToolsRead::default(),
                queued: Queued::default(),
                registered: Arc::default(),
            }
        }

        fn start(&self, session: &'static str) {
            let queued = Arc::clone(&self.queued);
            let defer: DeferredMacrotask =
                Arc::new(move |work| queued.lock().expect("queued").push(work));
            self.read.session_start(self.reading(session), Some(&defer));
        }

        fn reading(&self, session: &'static str) -> impl FnOnce() + Send + use<> {
            let registered = Arc::clone(&self.registered);
            move || registered.lock().expect("registered").push(session)
        }

        fn paint(&self) {
            let work = std::mem::take(&mut *self.queued.lock().expect("queued"));
            for work in work {
                work();
            }
        }

        fn registered(&self) -> Vec<&'static str> {
            self.registered.lock().expect("registered").clone()
        }
    }

    #[test]
    fn a_terminal_reads_the_declared_tools_after_its_first_paint() {
        let terminal = Unpainted::new();
        terminal.start("a");
        assert!(terminal.registered().is_empty());
        terminal.paint();
        assert_eq!(terminal.registered(), ["a"]);
    }

    #[test]
    fn input_before_the_first_paint_waits_for_the_tools_which_register_once() {
        let terminal = Unpainted::new();
        terminal.start("a");
        terminal.read.finish();
        assert_eq!(terminal.registered(), ["a"]);
        terminal.read.finish();
        terminal.paint();
        assert_eq!(terminal.registered(), ["a"]);
    }

    #[test]
    fn a_session_that_cannot_defer_has_the_tools_when_it_started() {
        let session = Unpainted::new();
        session.read.session_start(session.reading("a"), None);
        assert_eq!(session.registered(), ["a"]);
    }

    #[test]
    fn a_session_that_ended_before_its_read_registers_nothing() {
        let terminal = Unpainted::new();
        terminal.start("a");
        terminal.read.session_end();
        terminal.paint();
        terminal.read.finish();
        assert!(terminal.registered().is_empty());
    }

    #[test]
    fn a_replaced_session_registers_the_tools_once_for_the_new_one() {
        let terminal = Unpainted::new();
        terminal.start("a");
        terminal.start("b");
        terminal.paint();
        assert_eq!(terminal.registered(), ["b"]);
    }
}
