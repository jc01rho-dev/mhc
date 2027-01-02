use super::{
    interrupt_bounds::{WORKER_TERMINATE_DEADLINE_MS, WorkerRetirement, retire_worker},
    worker_host::{JavaScriptKernelMode, WorkerHost},
    worker_startup::{WorkerStartupOptions, explicit_or_resolved_worker_entry},
};
use crate::{
    kernels::shared::subprocess_process::ProcessError, tool::scoped_watches::WorkerWatches,
};
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// The host's upper bound on a retire offer answer. The worker's own offer window is 200 ms; a worker whose event
/// loop is blocked by a synchronous call never reads the offer, so the host must stop waiting on it.
pub(super) const RETIRE_OFFER_TIMEOUT_MS: u64 = 3000;

struct RetireOffer {
    held: Vec<Value>,
    answer: Option<tokio::sync::oneshot::Sender<Result<bool, String>>>,
}

pub struct WorkerSlot {
    pub(super) watches: Arc<Mutex<WorkerWatches>>,
    worker: Option<WorkerHost>,
    mode: JavaScriptKernelMode,
    generation: u64,
    child_pids: std::collections::HashSet<u32>,
    offer: Option<RetireOffer>,
    retire_accepted: bool,
    #[cfg(unix)]
    scoped_groups: super::process_tree_host::ScopedGroups,
}

impl Default for WorkerSlot {
    fn default() -> Self {
        Self {
            watches: Default::default(),
            worker: None,
            mode: JavaScriptKernelMode::Worker,
            generation: 0,
            child_pids: Default::default(),
            offer: None,
            retire_accepted: false,
            #[cfg(unix)]
            scoped_groups: Default::default(),
        }
    }
}

impl WorkerSlot {
    pub fn mode(&self) -> JavaScriptKernelMode {
        self.mode
    }
    pub fn present(&self) -> bool {
        self.worker.is_some()
    }
    pub(super) fn has_scope(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.scope_root.is_some())
    }
    pub fn pid(&self) -> Option<u32> {
        self.worker.as_ref().and_then(WorkerHost::pid)
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub async fn ensure_ready(
        &mut self,
        mut options: WorkerStartupOptions<'_>,
        signal: &maho_ai::utils::abort::AbortSignal,
    ) -> Result<(), ProcessError> {
        if self.worker.is_some() {
            return Ok(());
        }
        if self.generation == 0 {
            self.generation = 1;
        }
        options.generation = self.generation;
        if signal.aborted() {
            return Err(ProcessError::Startup(
                "JavaScript worker startup was cancelled".into(),
            ));
        }
        if options.isolation == crate::config::feature_settings::JsIsolation::Process {
            self.mode = JavaScriptKernelMode::Process;
            self.worker = Some(
                super::worker_startup::start_worker_with_inline_fallback(&options, signal).await?,
            );
            return Ok(());
        }
        let primary = explicit_or_resolved_worker_entry(&options).and_then(|entry| {
            WorkerHost::spawn_scrubbed(
                &entry,
                options.cwd,
                options.parallel_pool_width,
                JavaScriptKernelMode::Worker,
                options.env_passthrough,
            )
        });
        if let Ok(worker) = primary {
            self.worker = Some(worker);
            let initialized = self
                .worker
                .as_mut()
                .expect("published worker")
                .initialize(&options, signal)
                .await;
            if initialized.is_ok() {
                self.mode = JavaScriptKernelMode::Worker;
                return Ok(());
            }
            // senpi worker-startup.ts:40 `hooks.retire(worker)` only unpublishes the failed worker; the
            // kernel generation is kept so the inline fallback continues the same generation.
            if let Some(mut failed) = self.worker.take() {
                let _ = failed.terminate().await;
            }
            if signal.aborted() {
                return initialized;
            }
        }
        self.worker = Some(super::inline_worker::create_inline_worker_scrubbed(
            options.cwd,
            options.parallel_pool_width,
            options.env_passthrough,
        )?);
        self.mode = JavaScriptKernelMode::Inline;
        if let Err(error) = self
            .worker
            .as_mut()
            .expect("published inline worker")
            .initialize(&options, signal)
            .await
        {
            self.retire().await?;
            return Err(error);
        }
        Ok(())
    }
    pub async fn post_message(&mut self, message: &Value) -> Result<(), ProcessError> {
        // A worker that was offered retirement gets nothing until it answers: a message would hold its loop open.
        if let Some(offer) = &mut self.offer {
            offer.held.push(message.clone());
            return Ok(());
        }
        if let Some(worker) = &mut self.worker {
            worker.post_message(message).await?;
        }
        Ok(())
    }

    pub fn offer_pending(&self) -> bool {
        self.offer.is_some()
    }

    pub fn take_retire_accepted(&mut self) -> bool {
        std::mem::take(&mut self.retire_accepted)
    }

    /// Offers the ready worker retirement (senpi#7770): the receiver answers true once it ended itself because
    /// nothing was alive in it, false when it declined or could not be asked.
    pub async fn offer_retire(
        &mut self,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<bool, String>>> {
        if self.worker.is_none() || self.offer.is_some() {
            return None;
        }
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.offer = Some(RetireOffer {
            held: Vec::new(),
            answer: Some(sender),
        });
        let posted = match &mut self.worker {
            Some(worker) => {
                worker
                    .post_message(&serde_json::json!({"type": "retire-offer"}))
                    .await
            }
            None => Ok(()),
        };
        if posted.is_err() {
            self.offer = None;
            return None;
        }
        Some(receiver)
    }

    fn settle_offer(&mut self, outcome: Result<bool, String>) {
        if let Some(mut offer) = self.offer.take()
            && let Some(answer) = offer.answer.take()
        {
            let _ = answer.send(outcome);
        }
    }

    /// Gives up on an offer the worker did not answer in time: the offer is released as a decline, what it held back
    /// is flushed, and a cancel is posted so the offer the worker never read cannot end it once its loop is free.
    pub async fn expire_offer(&mut self) {
        let Some(offer) = self.offer.take() else {
            return;
        };
        if let Some(answer) = offer.answer {
            let _ = answer.send(Ok(false));
        }
        let Some(worker) = &mut self.worker else {
            return;
        };
        if worker
            .post_message(&serde_json::json!({"type": "retire-cancel"}))
            .await
            .is_err()
        {
            return;
        }
        for held in offer.held {
            if worker.post_message(&held).await.is_err() {
                break;
            }
        }
    }

    pub async fn next_message(&mut self) -> Result<Value, ProcessError> {
        let message = match self
            .worker
            .as_mut()
            .ok_or(ProcessError::Closed)?
            .next_message()
            .await
        {
            Ok(message) => message,
            Err(error) => {
                if self.offer.is_some() {
                    // An offered worker that ends has accepted: nothing was alive in it, so this is no crash.
                    self.settle_offer(Ok(true));
                    self.retire_accepted = true;
                }
                return Err(error);
            }
        };
        if message["type"] == "retire-declined" && self.offer.is_some() {
            let Some(offer) = self.offer.take() else {
                unreachable!();
            };
            let mut flushed = Ok(());
            for held in offer.held {
                let posted = match &mut self.worker {
                    Some(worker) => worker.post_message(&held).await,
                    None => Err(ProcessError::Closed),
                };
                if let Err(error) = posted {
                    flushed = Err(error);
                    break;
                }
            }
            match flushed {
                Ok(()) => {
                    if let Some(answer) = offer.answer {
                        let _ = answer.send(Ok(false));
                    }
                }
                Err(error) => {
                    if let Some(answer) = offer.answer {
                        let _ = answer.send(Err(error.to_string()));
                    }
                    return Err(error);
                }
            }
        }
        if message["type"] == "status"
            && message["event"]["op"] == crate::bridge::reserved::CHILD_LIFECYCLE_OP
            && let Some(pid) = message["event"]["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
        {
            #[cfg(unix)]
            let scope_id = message["event"]["scopeId"]
                .as_str()
                .and_then(|id| uuid::Uuid::try_parse(id).ok())
                .filter(|id| id.get_version_num() == 4);
            match message["event"]["state"].as_str() {
                #[cfg(unix)]
                Some("spawned") if message["event"]["scopedGroup"] == true => {
                    // A tree sweep would kill the anchor before it could retire its group.
                    // Never downgrade a malformed lease to an ordinary PID target.
                    self.child_pids.remove(&pid);
                    if let Some(id) = scope_id {
                        self.scoped_groups.insert(pid, id);
                    }
                }
                Some("spawned") => {
                    self.child_pids.insert(pid);
                    #[cfg(unix)]
                    self.scoped_groups.remove(&pid);
                }
                Some("exited") => {
                    self.child_pids.remove(&pid);
                }
                #[cfg(unix)]
                Some("group-released") if self.scoped_groups.get(&pid).copied() == scope_id => {
                    self.scoped_groups.remove(&pid);
                }
                _ => {}
            }
        }
        Ok(message)
    }
    pub async fn retire(&mut self) -> Result<WorkerRetirement, ProcessError> {
        // The worker is being torn down by the host (reset, close or a memory recycle), not retiring itself, so an
        // offer still open was never accepted; what it held back is meant for a worker that is going away.
        self.settle_offer(Ok(false));
        self.generation += 1;
        let watches = self.watches.clone();
        let (result, ()) = tokio::join!(self.retire_process(), WorkerWatches::retire(&watches));
        result
    }

    async fn retire_process(&mut self) -> Result<WorkerRetirement, ProcessError> {
        let Some(mut worker) = self.worker.take() else {
            return Ok(WorkerRetirement::Terminated);
        };
        let children = self.child_pids.drain().collect::<Vec<_>>();
        // `pid()` is `None` once the child has been reaped, but the group outlives it.
        if let Some(owner) = worker.group_pid() {
            super::process_tree_host::terminate_process_trees(
                &children,
                super::process_tree_host::TerminateProcessTreesOptions {
                    grace_ms: 1000,
                    kill_wait_ms: None,
                    owner_pid: Some(owner),
                },
            )
            .await;
        }
        #[cfg(unix)]
        super::process_tree_host::retire_scoped_groups(
            std::mem::take(&mut self.scoped_groups),
            worker.group_pid(),
            worker.scope_root.as_ref().map(|root| root.path()),
        )
        .await;
        // A worker blocked in a synchronous call is abandoned at the deadline; its termination keeps running detached.
        let _scope_root = worker.scope_root.take();
        let termination = tokio::spawn(async move { worker.terminate().await });
        let mut outcome = None;
        let retirement = retire_worker(
            async {
                outcome = Some(termination.await);
            },
            WORKER_TERMINATE_DEADLINE_MS,
        )
        .await;
        match outcome {
            Some(Ok(result)) => {
                result?;
                Ok(WorkerRetirement::Terminated)
            }
            Some(Err(error)) => Err(ProcessError::Startup(format!(
                "JavaScript worker termination failed: {error}"
            ))),
            None => Ok(retirement),
        }
    }
}
