use super::{
    detached_cell_contract::{
        EvalDetachedCellSnapshot, EvalDetachedCellState, EvalDetachedCellStatusEntry,
    },
    detached_cell_snapshot::{
        LiveResultProvider, QueueSnapshotProvider, current_detached_result, detached_error_result,
        snapshot_detached_cell,
    },
    detached_cell_state::{
        active_detached_cell_reuse_error, allows_detached_cell_transition, detached_cell_is_active,
    },
    detached_cell_status::{detached_status_entries, detached_wake_source_state},
    detached_notification_queue::{
        DetachedNotificationQueue, DetachedNotifier, PendingDetachedNotification,
    },
    managed_cell::{ManagedCell, create_managed_cell},
    terminal_snapshot_store::TerminalSnapshotStore,
    types::{EvalLanguage, EvalToolInput},
};
use crate::{
    config::settings::{
        DEFAULT_HARD_LIMIT_SECONDS, DEFAULT_MAX_DETACHED_CELLS, DEFAULT_RUN_BUDGET_SECONDS,
    },
    extension::detached_cell_ledger::{DetachedCellLedger, OwedCell},
    extension::wake_source_state::WakeSourceState,
    timeouts::idle_timeout::TimeoutPauseHandle,
};
use maho_ext_api::AgentToolResult;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub type ManagedCellHandle = Arc<Mutex<ManagedCell>>;
/// Ended detached cells whose completion notice is still owed: cell id, language, start and end time.
type UnannouncedCells = Arc<Mutex<Vec<(String, EvalLanguage, f64, f64)>>>;
pub type DetachedStatusCallback = Arc<dyn Fn(Vec<EvalDetachedCellStatusEntry>) + Send + Sync>;
pub type DetachedWakeCallback = Arc<dyn Fn(WakeSourceState) + Send + Sync>;

pub struct DetachedCellManagerOptions {
    pub artifacts_dir: Option<PathBuf>,
    pub on_status_change: Option<DetachedStatusCallback>,
    pub on_wake_source_state: Option<DetachedWakeCallback>,
    pub notifier: Option<DetachedNotifier>,
    pub now: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub hard_limit_seconds: f64,
    pub run_budget_seconds: f64,
    pub max_detached_cells: usize,
    /// Settled-snapshot in-memory byte budget; 0 keeps only the count cap.
    pub retained_results_bytes: u64,
    /// Disk budget for settled-cell images spilled under `artifacts_dir/settled-images`.
    pub retained_images_bytes: u64,
    /// Remembers across a crash which detached cells still owe the session their end (senpi#10052).
    pub ledger: Option<Arc<Mutex<DetachedCellLedger>>>,
}

impl Default for DetachedCellManagerOptions {
    fn default() -> Self {
        Self {
            artifacts_dir: None,
            on_status_change: None,
            on_wake_source_state: None,
            notifier: None,
            now: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("system clock")
                    .as_secs_f64()
                    * 1000.0
            }),
            hard_limit_seconds: DEFAULT_HARD_LIMIT_SECONDS,
            run_budget_seconds: DEFAULT_RUN_BUDGET_SECONDS,
            max_detached_cells: DEFAULT_MAX_DETACHED_CELLS as usize,
            retained_results_bytes: crate::config::memory_settings::DEFAULT_RETAINED_RESULTS_MB
                * 1024
                * 1024,
            retained_images_bytes: crate::config::memory_settings::DEFAULT_RETAINED_IMAGES_MB
                * 1024
                * 1024,
            ledger: None,
        }
    }
}

pub struct EvalDetachedCellManager {
    options: DetachedCellManagerOptions,
    cells: Vec<(String, ManagedCellHandle)>,
    detached: Vec<(String, ManagedCellHandle)>,
    terminal_snapshots: TerminalSnapshotStore,
    notification_queue: DetachedNotificationQueue,
    /// Ended detached cells whose completion notice was not handed to the notifier yet: cell id, language,
    /// start time and the time it ended, in the order they ended.
    unannounced: UnannouncedCells,
}

impl EvalDetachedCellManager {
    pub fn new(mut options: DetachedCellManagerOptions) -> Self {
        let notification_queue = DetachedNotificationQueue::new(options.notifier.take());
        let spill = options.artifacts_dir.as_ref().map(|dir| {
            super::settled_image_spill::SettledImageSpill::new(
                dir.join("settled-images"),
                options.retained_images_bytes,
            )
        });
        let terminal_snapshots = TerminalSnapshotStore::with_budget(
            super::terminal_snapshot_store::TERMINAL_SNAPSHOT_CAP,
            options.retained_results_bytes,
            spill,
        );
        Self {
            options,
            cells: Vec::new(),
            detached: Vec::new(),
            terminal_snapshots,
            notification_queue,
            unannounced: Arc::default(),
        }
    }

    pub fn max_detached_cells(&self) -> usize {
        self.options.max_detached_cells
    }

    pub fn create(
        &mut self,
        cell_id: String,
        input: EvalToolInput,
    ) -> Result<ManagedCellHandle, String> {
        if let Some((_, existing)) = self.cells.iter().find(|(id, _)| id == &cell_id) {
            let existing = existing.lock().expect("managed cell poisoned");
            if detached_cell_is_active(existing.source.state) {
                return Err(active_detached_cell_reuse_error(
                    &cell_id,
                    existing.source.input.language,
                    existing.source.state,
                    existing.source.detached,
                ));
            }
        }
        self.cells.retain(|(id, _)| id != &cell_id);
        self.terminal_snapshots.delete(&cell_id);
        let cell = Arc::new(Mutex::new(create_managed_cell(
            cell_id.clone(),
            input,
            self.options.artifacts_dir.as_deref(),
            (self.options.now)(),
            self.options.hard_limit_seconds,
            self.options.run_budget_seconds,
        )));
        self.cells.push((cell_id, cell.clone()));
        Ok(cell)
    }

    pub fn bind_kernel(
        &self,
        cell: &ManagedCellHandle,
        live_result: LiveResultProvider,
        queue_snapshot: QueueSnapshotProvider,
    ) {
        let mut cell = cell.lock().expect("managed cell poisoned");
        if !detached_cell_is_active(cell.source.state) {
            return;
        }
        cell.source.live_result = Some(live_result);
        cell.source.queue_snapshot = Some(queue_snapshot);
        cell.can_detach = true;
    }

    pub fn mark_running(&self, cell: &ManagedCellHandle) {
        let mut cell = cell.lock().expect("managed cell poisoned");
        if !allows_detached_cell_transition(cell.source.state, EvalDetachedCellState::Running) {
            return;
        }
        cell.source.state = EvalDetachedCellState::Running;
        cell.source.run_started_at_ms = Some((self.options.now)());
        cell.deadlines.resume();
        let detached = cell.source.detached;
        drop(cell);
        if detached {
            self.emit_status();
        }
    }

    pub fn pause(&self, cell: &ManagedCellHandle) {
        cell.lock()
            .expect("managed cell poisoned")
            .deadlines
            .pause();
    }
    pub fn resume(&self, cell: &ManagedCellHandle) {
        cell.lock()
            .expect("managed cell poisoned")
            .deadlines
            .resume();
    }

    pub fn detach(&mut self, cell: &ManagedCellHandle) -> bool {
        let mut managed = cell.lock().expect("managed cell poisoned");
        if !managed.can_detach
            || !detached_cell_is_active(managed.source.state)
            || managed.source.detached
            || self.detached.len() >= self.options.max_detached_cells
        {
            return false;
        }
        managed.source.detached = true;
        managed.was_detached = true;
        self.detached
            .push((managed.source.cell_id.clone(), cell.clone()));
        let owed = OwedCell {
            cell_id: managed.source.cell_id.clone(),
            language: managed.source.input.language,
            summary: Some(managed.source.input.summary.clone())
                .filter(|summary| !summary.is_empty()),
        };
        drop(managed);
        if let Some(ledger) = &self.options.ledger {
            ledger.lock().expect("detached cell ledger").add(owed);
        }
        self.emit_status();
        true
    }

    pub fn complete(&mut self, cell: &ManagedCellHandle, result: AgentToolResult) -> bool {
        // A kill deadline (hard limit / run budget) cancels the cell, as upstream `#expireDeadline` settles it.
        let state = if result.details["cells"][0]["status"] == "cancelled"
            || Self::deadline_expired(cell)
        {
            EvalDetachedCellState::Cancelled
        } else if result.details["isError"] == true {
            EvalDetachedCellState::Failed
        } else {
            EvalDetachedCellState::Completed
        };
        self.settle(cell, state, result)
    }

    pub fn fail(&mut self, cell: &ManagedCellHandle, error: &str) -> bool {
        self.fail_with_code(cell, error, None)
    }

    /// Upstream `fail(cell, error)` forwards `error.code` for an `EvalKernelResetRefusedError`
    /// (`detached-cell-snapshot.ts` detachedErrorResult); Rust callers pass that code explicitly.
    pub fn fail_with_code(
        &mut self,
        cell: &ManagedCellHandle,
        error: &str,
        code: Option<&str>,
    ) -> bool {
        let result = detached_error_result(
            &cell.lock().expect("managed cell poisoned").source,
            error,
            code,
        );
        if Self::deadline_expired(cell) {
            // Expired before the kernel ran it: upstream cancels the queued cell with its state retained.
            let mut managed = cell.lock().expect("managed cell poisoned");
            if managed.source.state == EvalDetachedCellState::Queued {
                managed.source.state_retained.get_or_insert(true);
            }
            drop(managed);
            return self.settle(cell, EvalDetachedCellState::Cancelled, result);
        }
        self.settle(cell, EvalDetachedCellState::Failed, result)
    }

    fn deadline_expired(cell: &ManagedCellHandle) -> bool {
        let cell = cell.lock().expect("managed cell poisoned");
        cell.source.hard_limited || cell.source.run_budget_exhausted
    }

    fn settle(
        &mut self,
        cell: &ManagedCellHandle,
        state: EvalDetachedCellState,
        result: AgentToolResult,
    ) -> bool {
        let mut managed = cell.lock().expect("managed cell poisoned");
        if !allows_detached_cell_transition(managed.source.state, state) {
            return false;
        }
        managed.deadlines.clear();
        managed.source.state = state;
        managed.source.terminal_result = Some(result);
        managed.source.live_result = None;
        let snapshot = snapshot_detached_cell(&managed.source, (self.options.now)());
        managed.terminal.send_replace(Some(snapshot.clone()));
        self.cells.retain(|(id, _)| id != &managed.source.cell_id);
        self.terminal_snapshots.remember(snapshot);
        let detached = managed.was_detached;
        if detached {
            self.detached
                .retain(|(id, _)| id != &managed.source.cell_id);
            if managed.notification_queued {
                if let Some(ledger) = &self.options.ledger {
                    ledger
                        .lock()
                        .expect("detached cell ledger")
                        .settle(&managed.source.cell_id);
                }
            } else {
                managed.notification_queued = true;
                let cell = cell.clone();
                let now = self.options.now.clone();
                let ended_at_ms = now();
                let unannounced = Arc::clone(&self.unannounced);
                let delivered_id = managed.source.cell_id.clone();
                let ledger = self.options.ledger.clone();
                self.unannounced
                    .lock()
                    .expect("unannounced cells poisoned")
                    .push((
                        managed.source.cell_id.clone(),
                        managed.source.input.language,
                        managed.source.started_at_ms,
                        ended_at_ms,
                    ));
                self.notification_queue
                    .enqueue(PendingDetachedNotification {
                        spill_path: managed.spill_path.clone(),
                        on_delivered: Some(Box::new(move || {
                            unannounced
                                .lock()
                                .expect("unannounced cells poisoned")
                                .retain(|(cell_id, _, _, _)| cell_id != &delivered_id);
                            if let Some(ledger) = &ledger {
                                ledger
                                    .lock()
                                    .expect("detached cell ledger")
                                    .settle(&delivered_id);
                            }
                        })),
                        snapshot: Box::new(move || {
                            Box::pin(async move {
                                let outcome = cell
                                    .lock()
                                    .expect("managed cell poisoned")
                                    .interrupt_outcome
                                    .clone();
                                if let Some(mut outcome) = outcome {
                                    let _ = outcome.wait_for(|settled| *settled).await;
                                }
                                snapshot_detached_cell(
                                    &cell.lock().expect("managed cell poisoned").source,
                                    now(),
                                )
                            })
                        }),
                    });
            }
        }
        drop(managed);
        if detached {
            self.emit_status();
        }
        true
    }

    pub fn peek(&self, cell_id: &str) -> Result<EvalDetachedCellSnapshot, String> {
        if let Some((_, cell)) = self.cells.iter().find(|(id, _)| id == cell_id) {
            return Ok(snapshot_detached_cell(
                &cell.lock().expect("managed cell poisoned").source,
                (self.options.now)(),
            ));
        }
        self.terminal_snapshots
            .get(cell_id)
            .ok_or_else(|| self.cell_not_found(cell_id))
    }

    fn cell_not_found(&self, cell_id: &str) -> String {
        let mut known: Vec<&str> = self
            .cells
            .iter()
            .map(|(id, _)| id.as_str())
            .chain(
                self.terminal_snapshots
                    .list()
                    .iter()
                    .map(|snapshot| snapshot.cell_id.as_str()),
            )
            .collect();
        known.sort_unstable();
        known.dedup();
        match closest_cell_id(cell_id, known.into_iter()) {
            Some(suggestion) => {
                format!("Unknown detached eval cell \"{cell_id}\"; did you mean \"{suggestion}\"?")
            }
            None => format!("Unknown detached eval cell \"{cell_id}\""),
        }
    }
}

/// Whether a stop failed because the cell was already gone: `stop` answers with this, not a typed error, and a
/// Whether a stop failed because the cell was already gone: `stop` answers with this, not a typed error, and a
/// whole-set stop counts a cell another caller already finished as stopped.
fn is_unknown_cell(error: &str) -> bool {
    error.starts_with("Unknown detached eval cell")
}

impl EvalDetachedCellManager {
    /// Stops every live detached cell (senpi#7862 `eval_cells.stop_all`): a whole-set `background: "stop"` ends the
    /// eval cells too, with or without a running turn. Cells that cannot stop are named with their reason.
    ///
    /// It re-reads the live set until nothing is left, so a cell started while the call runs is not missed. The
    /// stops run together (senpi `Promise.allSettled`), so one cell that never settles cannot hold the cells behind
    /// it. A cell already stopped by another caller counts as stopped, not as an error.
    pub async fn stop_all(
        manager: &Arc<Mutex<Self>>,
        reason: &str,
    ) -> (Vec<String>, Vec<(String, String)>) {
        /// How many times the live set is re-read before the call answers what it has: a caller that starts a new
        /// cell on every pass cannot keep this one here forever.
        const MAX_SNAPSHOTS: usize = 8;
        let mut stopped = Vec::new();
        let mut failed = Vec::new();
        for _ in 0..MAX_SNAPSHOTS {
            let ids: Vec<String> = manager
                .lock()
                .expect("cell manager lock")
                .live_cells(None, None)
                .into_iter()
                .map(|cell| cell.cell_id)
                .filter(|id| !stopped.contains(id) && !failed.iter().any(|(done, _)| done == id))
                .collect();
            if ids.is_empty() {
                return (stopped, failed);
            }
            // senpi `Promise.allSettled`: the stops run together, so a cell that never settles cannot hold the
            // cells behind it. Each stop is its own task; a panic or cancel is that cell's failure, never the set's.
            let mut tasks = tokio::task::JoinSet::new();
            for id in &ids {
                let manager = Arc::clone(manager);
                let id = id.clone();
                let reason = reason.to_owned();
                tasks.spawn(async move {
                    let result = Self::stop(&manager, &id, &reason).await;
                    (id, result)
                });
            }
            while let Some(joined) = tasks.join_next().await {
                match joined {
                    Ok((id, Ok(_))) => stopped.push(id),
                    // Another caller finished this cell first: it is stopped, which is what was asked.
                    Ok((id, Err(error))) if is_unknown_cell(&error) => stopped.push(id),
                    Ok((id, Err(error))) => failed.push((id, error)),
                    // A panicking stop is that cell's failure, named from the set it came from: the tasks that
                    // joined cleanly are already recorded, so the first cell not yet recorded is the one that died.
                    Err(error) => {
                        let next = ids
                            .iter()
                            .find(|id| {
                                !stopped.contains(id) && !failed.iter().any(|(done, _)| done == *id)
                            })
                            .cloned()
                            .unwrap_or_default();
                        failed.push((next, format!("stop task failed: {error}")));
                    }
                }
            }
        }
        (stopped, failed)
    }

    pub async fn stop(
        manager: &Arc<Mutex<Self>>,
        cell_id: &str,
        reason: &str,
    ) -> Result<EvalDetachedCellSnapshot, String> {
        let cell = {
            let manager = manager.lock().expect("cell manager lock");
            let Some((_, cell)) = manager.cells.iter().find(|(id, _)| id == cell_id) else {
                return manager.peek(cell_id);
            };
            cell.clone()
        };
        let (kernel, queued, on_kill) = {
            let cell = cell.lock().expect("managed cell lock");
            (
                cell.kernel.clone(),
                cell.source.state == EvalDetachedCellState::Queued,
                cell.on_kill.clone(),
            )
        };
        if queued {
            let removed = if let Some(kernel) = kernel {
                kernel.cancel_queued(cell_id, reason).await?
            } else {
                false
            };
            cell.lock()
                .expect("managed cell lock")
                .source
                .state_retained = Some(true);
            manager
                .lock()
                .expect("cell manager lock")
                .cancel_without_interrupt(&cell);
            if !removed && let Some(on_kill) = on_kill {
                on_kill(reason.into());
            }
        } else {
            let (settled, signal) = tokio::sync::watch::channel(false);
            cell.lock().expect("managed cell lock").interrupt_outcome = Some(signal);
            let cancelled = manager
                .lock()
                .expect("cell manager lock")
                .cancel_without_interrupt(&cell);
            let outcome = if cancelled && let Some(kernel) = kernel {
                match kernel.interrupt(reason, Some(cell_id)).await {
                    Ok(handle) => {
                        cell.lock()
                            .expect("managed cell lock")
                            .source
                            .interrupt_note = handle.note;
                        handle.state_retained.await.map(|retained| {
                            cell.lock()
                                .expect("managed cell lock")
                                .source
                                .state_retained = Some(retained)
                        })
                    }
                    Err(error) => Err(error),
                }
            } else {
                Ok(())
            };
            settled.send_replace(true);
            let now = (manager.lock().expect("cell manager lock").options.now)();
            let snapshot =
                snapshot_detached_cell(&cell.lock().expect("managed cell lock").source, now);
            manager
                .lock()
                .expect("cell manager lock")
                .terminal_snapshots
                .remember(snapshot);
            outcome?;
        }
        manager.lock().expect("cell manager lock").peek(cell_id)
    }

    pub fn live_cells(
        &self,
        language: Option<EvalLanguage>,
        except: Option<&str>,
    ) -> Vec<EvalDetachedCellSnapshot> {
        let mut live: Vec<_> = self
            .cells
            .iter()
            .filter_map(|(_, cell)| {
                let cell = cell.lock().expect("managed cell poisoned");
                (detached_cell_is_active(cell.source.state)
                    && language.is_none_or(|language| cell.source.input.language == language)
                    && except != Some(cell.source.cell_id.as_str()))
                .then(|| snapshot_detached_cell(&cell.source, (self.options.now)()))
            })
            .collect();
        live.sort_by(|left, right| left.started_at_ms.total_cmp(&right.started_at_ms));
        live
    }

    /// Cells a teardown would cut short: live, being interrupted, or ended with their completion notice still owed. An
    /// ended cell counts for a bounded time only: a write hook that never returns would keep its notice back forever.
    pub fn unfinished_cells(&self) -> Vec<(String, EvalLanguage)> {
        let now = (self.options.now)();
        let mut unfinished: Vec<(f64, String, EvalLanguage)> = self
            .cells
            .iter()
            .filter_map(|(_, cell)| {
                let cell = cell.lock().expect("managed cell poisoned");
                (detached_cell_is_active(cell.source.state) || cell.interrupt_outcome.is_some())
                    .then(|| {
                        (
                            cell.source.started_at_ms,
                            cell.source.cell_id.clone(),
                            cell.source.input.language,
                        )
                    })
            })
            .collect();
        for (cell_id, language, started_at_ms, ended_at_ms) in self
            .unannounced
            .lock()
            .expect("unannounced cells poisoned")
            .iter()
        {
            if now - ended_at_ms < crate::timeouts::idle_timeout::DEFAULT_MAX_PAUSE_GRACE_MS as f64
            {
                unfinished.push((*started_at_ms, cell_id.clone(), *language));
            }
        }
        unfinished.sort_by(|left, right| left.0.total_cmp(&right.0));
        unfinished
            .into_iter()
            .map(|(_, cell_id, language)| (cell_id, language))
            .collect()
    }

    pub fn list(&self) -> (Vec<EvalDetachedCellSnapshot>, Vec<EvalDetachedCellSnapshot>) {
        (
            self.live_cells(None, None),
            self.terminal_snapshots
                .list()
                .into_iter()
                .cloned()
                .collect(),
        )
    }

    pub fn terminal_signal(
        &self,
        cell_id: &str,
    ) -> Result<tokio::sync::watch::Receiver<Option<EvalDetachedCellSnapshot>>, String> {
        if let Some((_, cell)) = self.cells.iter().find(|(id, _)| id == cell_id) {
            return Ok(cell
                .lock()
                .expect("managed cell poisoned")
                .terminal
                .subscribe());
        }
        let (_, receiver) = tokio::sync::watch::channel(Some(self.peek(cell_id)?));
        Ok(receiver)
    }

    pub async fn flush_notifications(&self) -> Result<(), String> {
        self.notification_queue.flush().await
    }

    pub async fn dispose(manager: &Arc<Mutex<Self>>) -> Result<(), String> {
        let cells = {
            let locked = manager.lock().expect("cell manager lock");
            locked
                .detached
                .iter()
                .map(|(_, cell)| {
                    let cell = cell.lock().expect("managed cell lock");
                    (
                        cell.source.cell_id.clone(),
                        cell.source.state == EvalDetachedCellState::Queued,
                    )
                })
                .collect::<Vec<_>>()
        };
        let reason = "Session ended; detached eval cell cancelled";
        for (id, queued) in &cells {
            if *queued {
                let _ = Self::stop(manager, id, reason).await;
            }
        }
        let mut stops = cells
            .iter()
            .map(|(id, _)| Box::pin(Self::stop(manager, id, reason)))
            .collect::<Vec<_>>();
        let mut settled = vec![false; stops.len()];
        std::future::poll_fn(|context| {
            for (stop, settled) in stops.iter_mut().zip(&mut settled) {
                if !*settled && stop.as_mut().poll(context).is_ready() {
                    *settled = true;
                }
            }
            if settled.iter().all(|settled| *settled) {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        let flush = {
            let locked = manager.lock().expect("cell manager lock");
            if cells.is_empty() {
                locked.publish_wake_source_state();
            }
            locked.notification_queue.flush_signal()
        };
        if let Some(mut flush) = flush {
            loop {
                if let Some(result) = flush.borrow().clone() {
                    result?;
                    break;
                }
                flush
                    .changed()
                    .await
                    .map_err(|_| "notification queue retired".to_string())?;
            }
        }
        let mut locked = manager.lock().expect("cell manager lock");
        locked.cells.clear();
        locked.terminal_snapshots.clear();
        Ok(())
    }

    pub fn cancel_without_interrupt(&mut self, cell: &ManagedCellHandle) -> bool {
        let result = current_detached_result(&cell.lock().expect("managed cell poisoned").source);
        self.settle(cell, EvalDetachedCellState::Cancelled, result)
    }

    fn emit_status(&self) {
        let cells: Vec<_> = self
            .detached
            .iter()
            .map(|(_, cell)| cell.lock().expect("managed cell poisoned"))
            .collect();
        let sources: Vec<_> = cells.iter().map(|cell| &cell.source).collect();
        let status = detached_status_entries(&sources);
        let wake = detached_wake_source_state(&sources);
        drop(cells);
        if let Some(callback) = &self.options.on_status_change {
            callback(status);
        }
        if let Some(callback) = &self.options.on_wake_source_state {
            callback(wake);
        }
    }

    pub fn publish_wake_source_state(&self) {
        let cells: Vec<_> = self
            .detached
            .iter()
            .map(|(_, cell)| cell.lock().expect("managed cell poisoned"))
            .collect();
        let sources: Vec<_> = cells.iter().map(|cell| &cell.source).collect();
        let wake = detached_wake_source_state(&sources);
        drop(cells);
        if let Some(callback) = &self.options.on_wake_source_state {
            callback(wake);
        }
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<u16> = a.encode_utf16().collect();
    let b: Vec<u16> = b.encode_utf16().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, a_unit) in a.iter().enumerate() {
        let mut current = Vec::with_capacity(b.len() + 1);
        current.push(i + 1);
        for (j, b_unit) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(a_unit != b_unit);
            current.push((previous[j + 1] + 1).min(current[j] + 1).min(substitution));
        }
        previous = current;
    }
    previous[b.len()]
}

fn closest_cell_id<'a>(cell_id: &str, known: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let limit = (cell_id.encode_utf16().count() / 4).max(1);
    let mut best: Option<&'a str> = None;
    let mut best_distance = usize::MAX;
    let mut tied = false;
    for candidate in known {
        let distance = edit_distance(cell_id, candidate);
        if distance > limit {
            continue;
        }
        if distance < best_distance {
            best = Some(candidate);
            best_distance = distance;
            tied = false;
        } else if distance == best_distance {
            tied = true;
        }
    }
    if tied { None } else { best }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// senpi#7862 review 7: a whole-set stop re-reads the live set and answers once it is empty, so a cell another
    /// caller is already stopping is counted as stopped rather than reported as an error. An empty manager answers
    /// the empty pair instead of looping, and a second call after it is still empty.
    #[tokio::test]
    async fn the_whole_set_stop_answers_once_nothing_is_live_and_again_when_still_empty() {
        let manager = Arc::new(Mutex::new(EvalDetachedCellManager::new(
            DetachedCellManagerOptions::default(),
        )));
        let (stopped, failed) = EvalDetachedCellManager::stop_all(&manager, "whole set").await;
        assert!(stopped.is_empty());
        assert!(failed.is_empty());
        let (stopped, failed) = EvalDetachedCellManager::stop_all(&manager, "whole set").await;
        assert!(stopped.is_empty(), "an empty set stays empty");
        assert!(failed.is_empty());
    }

    /// A cell that is already gone is stopped, not failed: `stop` answers `Unknown detached eval cell`, and a
    /// whole-set stop counts that as the stop it asked for (senpi `Promise.allSettled` with a finished cell).
    #[test]
    fn a_cell_another_caller_already_finished_counts_as_stopped() {
        assert!(is_unknown_cell("Unknown detached eval cell \"cell_1\""));
        assert!(!is_unknown_cell("kernel did not answer"));
    }
}
