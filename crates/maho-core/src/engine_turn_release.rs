//! Port of senpi packages/coding-agent/src/core/engine-turn-release.ts.
//!
//! Never uses the native follow-up queue: its `all` mode may combine unrelated sources.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::engine_turn_hold_notices::HeldMessage;

/// The slice of EngineTurnHold the release flow drives.
pub trait ReleasableHold {
    fn held(&self) -> bool;
    fn releasing(&self) -> bool;
    fn generation(&self) -> u64;
    fn release_all_resume_session(&mut self) -> BTreeMap<String, usize>;
    fn messages(&self) -> Vec<HeldMessage>;
    fn consume(&mut self, source: &str, notice_ids: &[String]) -> bool;
    fn reject_input(&mut self);
    /// Undoes a release whose input never reached admission, keeping every held wake held (senpi `abandonRelease`).
    /// A hold that cannot tell the two apart treats it as a rejection.
    fn abandon_release(&mut self) {
        self.reject_input();
    }
    fn finish(&mut self) -> BTreeMap<String, usize>;
}

#[derive(Debug, thiserror::Error)]
pub enum EngineTurnReleaseError {
    #[error("{0}")]
    Delivery(String),
}

#[derive(Default)]
pub struct EngineTurnRelease {
    running: AtomicBool,
}

impl EngineTurnRelease {
    pub fn new() -> Self {
        Self::default()
    }

    /// Single-flight: a concurrent call while a release runs is a no-op. `guard_refused` is the peer-resume guard
    /// (senpi#7104): a message that was not delivered because the guard refused it leaves the hold in place
    /// (`abandon_release`) instead of being consumed as rejected input.
    pub async fn resume<H, S, SFut, R, RFut>(
        &self,
        hold: &mut H,
        mut send_through_agent_end: S,
        release_sources: R,
        guard_refused: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<(), EngineTurnReleaseError>
    where
        H: ReleasableHold,
        S: FnMut(Value, String, Vec<String>) -> SFut,
        SFut: Future<Output = Result<bool, String>>,
        R: FnOnce(BTreeMap<String, usize>) -> RFut,
        RFut: Future<Output = Result<(), String>>,
    {
        if self.running.load(Ordering::SeqCst) || !hold.held() || hold.releasing() {
            return Ok(());
        }
        self.running.store(true, Ordering::SeqCst);
        let result = self
            .run(
                hold,
                &mut send_through_agent_end,
                release_sources,
                guard_refused,
            )
            .await;
        self.running.store(false, Ordering::SeqCst);
        result
    }

    async fn run<H, S, SFut, R, RFut>(
        &self,
        hold: &mut H,
        send: &mut S,
        release_sources: R,
        guard_refused: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<(), EngineTurnReleaseError>
    where
        H: ReleasableHold,
        S: FnMut(Value, String, Vec<String>) -> SFut,
        SFut: Future<Output = Result<bool, String>>,
        R: FnOnce(BTreeMap<String, usize>) -> RFut,
        RFut: Future<Output = Result<(), String>>,
    {
        let sources = hold.release_all_resume_session();
        let generation = hold.generation();
        for held in hold.messages() {
            if hold.generation() != generation {
                return Ok(());
            }
            // The callee admits through hold.consume(source, noticeIds) once the run accepts the message.
            let delivered = match send(
                held.message.clone(),
                held.source.clone(),
                held.notice_ids.clone(),
            )
            .await
            {
                Ok(delivered) => delivered,
                Err(error) => {
                    if hold.generation() == generation {
                        hold.reject_input();
                    }
                    return Err(EngineTurnReleaseError::Delivery(error));
                }
            };
            if hold.generation() != generation {
                return Ok(());
            }
            if !delivered {
                if guard_refused.is_some_and(|refused| refused()) {
                    hold.abandon_release();
                } else {
                    hold.reject_input();
                }
                return Ok(());
            }
            hold.consume(&held.source, &held.notice_ids);
        }
        if hold.generation() != generation {
            return Ok(());
        }
        // The peer-resume guard is asked once more before the release completes (senpi#7104): a Stop or pause that
        // landed meanwhile undoes it (`abandon_release`) while the released holds can still be put back, instead of
        // letting the held input be delivered under a stale resume.
        if guard_refused.is_some_and(|refused| refused()) {
            hold.abandon_release();
            return Ok(());
        }
        let mut merged = sources;
        merged.extend(hold.finish());
        if !hold.held()
            && let Err(error) = release_sources(merged).await
        {
            hold.reject_input();
            return Err(EngineTurnReleaseError::Delivery(error));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hold with one held wake that records how an undelivered release was undone.
    #[derive(Default)]
    struct Recording {
        rejected: usize,
        abandoned: usize,
        released: bool,
        finished: bool,
    }

    impl ReleasableHold for Recording {
        fn held(&self) -> bool {
            true
        }
        fn releasing(&self) -> bool {
            false
        }
        fn generation(&self) -> u64 {
            0
        }
        fn release_all_resume_session(&mut self) -> BTreeMap<String, usize> {
            self.released = true;
            BTreeMap::new()
        }
        fn messages(&self) -> Vec<HeldMessage> {
            vec![HeldMessage {
                source: "goal".to_owned(),
                notice_ids: Vec::new(),
                message: Value::Null,
            }]
        }
        fn consume(&mut self, _: &str, _: &[String]) -> bool {
            true
        }
        fn reject_input(&mut self) {
            self.rejected += 1;
        }
        fn abandon_release(&mut self) {
            self.abandoned += 1;
        }
        fn finish(&mut self) -> BTreeMap<String, usize> {
            self.finished = true;
            BTreeMap::new()
        }
    }

    async fn resume_undelivered(
        guard_refused: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Recording {
        let mut hold = Recording::default();
        EngineTurnRelease::new()
            .resume(
                &mut hold,
                |_, _, _| async { Ok(false) },
                |_| async { Ok(()) },
                guard_refused,
            )
            .await
            .expect("an undelivered wake is not an error");
        hold
    }

    /// senpi#7104: a wake the peer-resume guard refused at admission keeps its hold (`abandon_release`); it is not
    /// consumed as rejected input.
    #[tokio::test]
    async fn a_wake_the_guard_refused_is_abandoned_not_rejected() {
        let hold = resume_undelivered(Some(&|| true)).await;
        assert!(hold.released);
        assert_eq!((hold.abandoned, hold.rejected), (1, 0));
    }

    /// A guard that only refuses once every wake was delivered still undoes the release before it completes, so the
    /// released holds are put back (and nothing is finished).
    #[tokio::test]
    async fn a_guard_refusing_after_the_wakes_were_delivered_still_abandons_the_release() {
        let mut hold = Recording::default();
        EngineTurnRelease::new()
            .resume(
                &mut hold,
                |_, _, _| async { Ok(true) },
                |_| async { Ok(()) },
                Some(&|| true),
            )
            .await
            .expect("a refused guard is not an error");
        assert_eq!((hold.abandoned, hold.rejected), (1, 0));
        assert!(!hold.finished, "a refused release is not finished");
    }

    /// Without a guard, or one that did not refuse, an undelivered wake is rejected input as before.
    #[tokio::test]
    async fn an_undelivered_wake_nobody_refused_is_rejected_input() {
        let unguarded = resume_undelivered(None).await;
        assert_eq!((unguarded.abandoned, unguarded.rejected), (0, 1));
        let allowed = resume_undelivered(Some(&|| false)).await;
        assert_eq!((allowed.abandoned, allowed.rejected), (0, 1));
    }
}
