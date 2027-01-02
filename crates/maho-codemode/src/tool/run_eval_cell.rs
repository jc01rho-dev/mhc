use super::detached_cell_manager::{EvalDetachedCellManager, ManagedCellHandle};
use super::{
    cell_execution::CellExecution,
    cell_handler::{CellBridgeRuntime, CellHandler},
    cell_runtime::{CellResultBuilder, CellState},
    detached_cell_contract::EvalDetachedCellState,
    detached_eval_result::{
        EvalBackgroundCapacityError, result_after_detach, result_for_detached_state,
    },
    eval_kernel_reset_refused_error::EvalKernelResetRefusedError,
    eval_request::{EvalTurnHold, eval_turn_hold},
    eval_tool_options::{CreateEvalToolOptions, EvalCellInvocation},
    image::EvalOutputOptions,
    types::EvalKernelRunInput,
};
use maho_ai::utils::abort::{AbortController, AbortReason};
use maho_ext_api::AgentToolResult;
use std::sync::{Arc, Mutex};

/// The cell's fill-by-reference hook is the codemode session's `ctx.resolveSecretForFill` (senpi `runtime.ctx`,
/// senpi#7945), carried on `CreateEvalToolOptions`; a detached test run with no context has none, and the
/// reserved fill tool answers `unavailable`.
pub async fn run_eval_cell(
    options: Arc<CreateEvalToolOptions>,
    invocation: EvalCellInvocation,
) -> Result<AgentToolResult, String> {
    invocation
        .signal
        .throw_if_aborted()
        .map_err(|reason| super::cell_execution::abort_error(reason).message)?;
    let turn_hold = eval_turn_hold(&invocation.input, &invocation.mode);
    let detaches = turn_hold != EvalTurnHold::Settle;
    let manager = options.cell_manager.clone();
    let cell = manager
        .lock()
        .expect("cell manager lock")
        .create(invocation.cell_id.clone(), invocation.input.clone())?;
    let started_at = cell.lock().expect("managed cell lock").source.started_at_ms;
    let controller = AbortController::new();
    let bridge_signal = controller.signal();
    let binding_cell = options
        .bindings
        .as_ref()
        .map(|bindings| Arc::new(bindings.bind(&invocation.cell_id, &bridge_signal)));
    let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let active_abort = active.clone();
    // senpi catches `EvalBackgroundCapacityError` by type; the native abort reason carries its name.
    let capacity_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let capacity_abort = capacity_cancelled.clone();
    // senpi settles `CodemodeSessionDisposedError` through `finalizeCancellation`; every other
    // cancellation (timeouts, caller aborts, deadlines) is rethrown as a tool error.
    let session_disposed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let disposed_abort = session_disposed.clone();
    let execution = CellExecution::new(
        invocation.signal.clone(),
        invocation.cell_id.clone(),
        None,
        Arc::new(move |reason| {
            active_abort.store(false, std::sync::atomic::Ordering::SeqCst);
            if reason.name == "EvalBackgroundCapacityError" {
                capacity_abort.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if reason.name == "CodemodeSessionDisposedError" {
                disposed_abort.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            controller.abort(Some(reason));
        }),
    );
    let weak = Arc::downgrade(&execution);
    cell.lock().expect("managed cell lock").on_kill = Some(Arc::new(move |error| {
        if let Some(execution) = weak.upgrade() {
            execution.cancel(AbortReason::new("Error", error));
        }
    }));
    if detaches {
        let manager = manager.clone();
        let cell = cell.clone();
        let weak = Arc::downgrade(&execution);
        let cap = manager
            .lock()
            .expect("cell manager lock")
            .max_detached_cells();
        let cell_id = invocation.cell_id.clone();
        let foreground_ms = options.settings.foreground_window_seconds * 1000.0;
        let foreground_start = tokio::time::Instant::now();
        // The per-call `timeout` is the cell's run budget; how long an interactive call blocks the turn is the
        // idle detach budget, capped at the foreground window — the window itself for `on_timeout: "error"`
        // (senpi#9412) — so `timeout` never delays the detach.
        let detach_after_ms = if turn_hold == EvalTurnHold::Window {
            foreground_ms
        } else {
            options
                .settings
                .cell_timeout_seconds
                .min(options.settings.foreground_window_seconds)
                * 1000.0
        };
        execution.rearm_idle(detach_after_ms as u64,foreground_ms as u64,Arc::new(move |error| {
            let Some(execution)=weak.upgrade() else {return;};
            let mut locked=manager.lock().expect("cell manager lock");
            if locked.detach(&cell) {execution.detach();return;}
            let remaining=(foreground_ms-foreground_start.elapsed().as_secs_f64()*1000.0).max(0.0);
            if remaining>0.0 {
                drop(locked);
                let manager=manager.clone();let cell=cell.clone();let weak=Arc::downgrade(&execution);let cell_id=cell_id.clone();
                execution.rearm_idle(remaining.ceil() as u64,remaining.ceil() as u64,Arc::new(move |_| {
                    let Some(execution)=weak.upgrade() else {return;};
                    let mut locked=manager.lock().expect("cell manager lock");
                    if locked.detach(&cell) {execution.detach();return;}
                    let live=locked.live_cells(None,Some(&cell_id));
                    let detached_count=live.iter().filter(|cell|cell.state==super::detached_cell_contract::EvalDetachedCellState::Detached).count();
                    let ids=live.into_iter().map(|cell|cell.cell_id).collect::<Vec<_>>();
                    let capacity=EvalBackgroundCapacityError::new(cap,&cell_id,foreground_start.elapsed().as_secs_f64()*1000.0,&ids);
                    let can_detach=cell.lock().expect("managed cell lock").can_detach;
                    drop(locked);
                    execution.cancel(AbortReason::new(if !can_detach && detached_count<cap {"TimeoutError"} else {"EvalBackgroundCapacityError"},if !can_detach && detached_count<cap {error.clone()} else {capacity.to_string()}));
                }));
                return;
            }
            let live=locked.live_cells(None,Some(&cell_id));
            let detached_count=live.iter().filter(|cell|cell.state==super::detached_cell_contract::EvalDetachedCellState::Detached).count();
            let ids=live.into_iter().map(|cell|cell.cell_id).collect::<Vec<_>>();
            let capacity=EvalBackgroundCapacityError::new(cap,&cell_id,foreground_start.elapsed().as_secs_f64()*1000.0,&ids);
            let can_detach=cell.lock().expect("managed cell lock").can_detach;
            drop(locked);
            execution.cancel(AbortReason::new(if !can_detach && detached_count<cap {"TimeoutError"} else {"EvalBackgroundCapacityError"},if !can_detach && detached_count<cap {error} else {capacity.to_string()}));
        }));
    }
    let mut detached = execution.detached();
    let mut acquisition_deadline = cell.lock().expect("managed cell lock").deadlines.signal();
    let acquisition = execution.wait(options.kernel_manager.get_kernel(invocation.input.language));
    tokio::pin!(acquisition);
    let acquired = tokio::select! {
        result=&mut acquisition=>result,
        changed=acquisition_deadline.changed()=>{
            let expiry=if changed.is_ok() {acquisition_deadline.borrow_and_update().clone()} else {None};
            if let Some(expiry)=expiry {cell.lock().expect("managed cell lock").record_deadline_expiry(expiry.kind);execution.cancel(AbortReason::new("TimeoutError",expiry.error));}
            acquisition.await
        }
    };
    let kernel = match acquired {
        Ok(kernel) => kernel,
        Err(error) if capacity_cancelled.load(std::sync::atomic::Ordering::SeqCst) => {
            execution.finish();
            let details = manager
                .lock()
                .expect("cell manager lock")
                .peek(&invocation.cell_id)?
                .result
                .details;
            let mut result = AgentToolResult::text(error.clone());
            result.details = details;
            let result = capacity_result(&result, 0.0);
            if let Some(callback) = &options.on_cell_settled {
                let completed_at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("system clock")
                    .as_secs_f64()
                    * 1000.0;
                callback(
                    super::eval_execution_event::build_eval_execution_event_payload(
                        super::eval_execution_event::BuildEvalExecutionEventOptions {
                            cell_id: &invocation.cell_id,
                            language: invocation.input.language,
                            started_at,
                            completed_at,
                            queued_ms: (completed_at - started_at).max(0.0),
                            detached: false,
                            metrics: &[],
                            tool_calls: &[],
                            state_error: None,
                            outcome:
                                super::eval_execution_event::EvalExecutionSettleOutcome::Result(
                                    &result,
                                ),
                        },
                    ),
                );
            }
            manager
                .lock()
                .expect("cell manager lock")
                .complete(&cell, result.clone());
            return Ok(result);
        }
        Err(mut error) => {
            if execution.timed_out() {
                error = super::interrupt_note::describe_timeout_state(
                    error.as_str(),
                    None::<std::future::Ready<(bool, Option<String>)>>,
                )
                .await;
            }
            execution.finish();
            manager
                .lock()
                .expect("cell manager lock")
                .fail(&cell, &error);
            emit_early_failure(&options, &invocation, started_at, &error);
            return Err(error);
        }
    };
    struct InvocationContextGuard(Option<Box<dyn FnOnce() + Send>>);
    impl Drop for InvocationContextGuard {
        fn drop(&mut self) {
            if let Some(clear) = self.0.take() {
                clear();
            }
        }
    }
    let context_guard = InvocationContextGuard(invocation.context.as_ref().and_then(|context| {
        options
            .kernel_manager
            .set_invocation_context(&invocation.cell_id, context.clone())
    }));
    let queue = kernel.queue_snapshot();
    let state = CellState {
        input: invocation.input.clone(),
        runtime: options.runtimes.get(&invocation.input.language).cloned(),
        started_at,
        run_started_at: None,
        queued_behind: Some(queue.0.into_iter().chain(queue.1).collect()),
        on_update: invocation.on_update.clone(),
        tool_calls: vec![],
        tool_call_metrics: vec![],
        status_events: vec![],
        active: true,
        output: String::new(),
        phase: None,
        error: None,
        duration_ms: 0.0,
        status: "queued".into(),
    };
    let builder = CellResultBuilder::new(
        state,
        EvalOutputOptions {
            artifact_path: options
                .artifacts_dir
                .as_ref()
                .map(|root| root.join(format!("eval-{}.log", uuid::Uuid::new_v4()))),
            head_bytes: options.settings.output_sink.head_bytes as usize,
            tail_bytes: options.settings.output_sink.tail_bytes as usize,
            max_columns: options.settings.output_sink.max_columns as usize,
            provider: invocation
                .model
                .as_ref()
                .map(|model| model.provider.clone()),
            api: invocation.model.as_ref().map(|model| model.api.clone()),
            image_sdk: options.image_sdk.clone(),
        },
    );
    let reply_kernel = kernel.clone();
    let (messages_tx, mut messages) = tokio::sync::mpsc::unbounded_channel();
    let complete = options.complete.as_ref().map(|complete| {
        let complete = complete.clone();
        let context = invocation.context.clone();
        Arc::new(move |request, signal, _| complete(request, signal, context.clone()))
            as super::cell_handler::CellCompletionHandler
    });
    let mut handler = CellHandler::new(
        builder,
        CellBridgeRuntime {
            binding_cell: binding_cell.clone(),
            executor: options.executor.clone(),
            tools: options.list_tools.clone(),
            settings: options.settings.clone(),
            signal: bridge_signal,
            complete,
            eval_handle_host: options.eval_handle_host.clone(),
            owner_session_id: invocation.owner_session_id.clone(),
            completion_handles: options.completion_handles.clone(),
            // senpi `cell-reserved-dispatch.ts`: only this route carries the session's fill hook.
            resolve_secret_for_fill: options.resolve_secret_for_fill.clone(),
            deliver_reply: Arc::new(move |reply| {
                let _ = reply_kernel.deliver_tool_reply(reply);
            }),
        },
    );
    // Frame updates are published with the live snapshot below; `finish` always emits the final one.
    let environments = options.kernel_manager.js_environments();
    handler.set_environments(environments.clone());
    handler.builder.coalesce_updates();
    let status_tx = messages_tx.clone();
    handler.set_status_emitter(Arc::new(move |event| {
        let _ = status_tx.send(serde_json::json!({"type":"status","event":event}));
    }));
    let live = Arc::new(Mutex::new(handler.builder.live_result()));
    let live_provider = live.clone();
    let queue_kernel = kernel.clone();
    manager.lock().expect("cell manager lock").bind_kernel(
        &cell,
        Arc::new(move || live_provider.lock().expect("live result lock").clone()),
        Arc::new(move || queue_kernel.queue_snapshot()),
    );
    if invocation.input.reset == Some(true) {
        let busy = manager
            .lock()
            .expect("cell manager lock")
            .live_cells(Some(invocation.input.language), Some(&invocation.cell_id));
        if !busy.is_empty() {
            let refused = EvalKernelResetRefusedError::new(
                invocation.input.language,
                &busy
                    .into_iter()
                    .map(|cell| cell.cell_id)
                    .collect::<Vec<_>>(),
            );
            let error = refused.to_string();
            execution.finish();
            manager.lock().expect("cell manager lock").fail_with_code(
                &cell,
                &error,
                Some(refused.code),
            );
            emit_early_failure(&options, &invocation, started_at, &error);
            return Err(error);
        }
        if let Err(error) = execution.wait(kernel.reset()).await {
            execution.finish();
            manager
                .lock()
                .expect("cell manager lock")
                .fail(&cell, &error);
            emit_early_failure(&options, &invocation, started_at, &error);
            return Err(error);
        }
    }
    execution.set_kernel(kernel.clone());
    cell.lock().expect("managed cell lock").kernel = Some(kernel.clone());
    let started_manager = manager.clone();
    let started_cell = cell.clone();
    let started_tx = messages_tx.clone();
    let preludes = match options
        .active_kernel_preludes
        .as_ref()
        .map_or_else(|| Ok(Vec::new()), |f| f())
    {
        Ok(preludes) => preludes,
        Err(error) => {
            execution.finish();
            manager
                .lock()
                .expect("cell manager lock")
                .fail(&cell, &error);
            emit_early_failure(&options, &invocation, started_at, &error);
            return Err(error);
        }
    };
    let watches = options
        .settings
        .js_cells
        .scope
        .then(|| handler.scoped_watches.clone());
    let watch_cell = invocation.cell_id.clone();
    let run_input = EvalKernelRunInput {
        scoped_watches: watches.clone(),
        // senpi#8614: the model may have switched since the kernel started, so each cell carries the
        // requesting model's environment from this call's context.
        model_env: invocation.context.as_ref().map(|context| {
            crate::kernels::session_env::model_environment_from(
                context
                    .model
                    .as_ref()
                    .map(|model| (model.provider.as_str(), model.id.as_str())),
                context
                    .thinking_level
                    .map(crate::kernels::session_env::thinking_level_name),
            )
        }),
        cell_id: invocation.cell_id.clone(),
        code: invocation.input.code.clone(),
        timeout_ms: None,
        preludes,
        on_started: Some(Arc::new(move || {
            started_manager
                .lock()
                .expect("cell manager lock")
                .mark_running(&started_cell);
            let _ = started_tx.send(serde_json::json!({"type":"host-started"}));
        })),
        on_message: Some(Arc::new(move |message| {
            // Transfer synchronously: the kernel can start the next cell before this one drains its frames.
            if let Some(watches) = &watches {
                if watches.observe(message) {
                    return;
                }
                if message["type"] == "result"
                    && message["ok"] == true
                    && message["cellId"] == watch_cell
                {
                    watches.commit_moves();
                }
            } else if message["type"] == "status"
                && message["event"]["op"] == crate::bridge::reserved::SCOPE_MONITOR_OP
            {
                return;
            }
            let _ = messages_tx.send(message.clone());
        })),
        resolve_at_start: load_at_start(&invocation, &options),
        bridge_cell_token: binding_cell.map(|cell| cell.token.clone()),
        host_executor: super::magic_cell_host::plan_magic_cell(
            &invocation.input.code,
            environments.clone(),
        ),
        package_root: environments.map(|environment| {
            Arc::new(move || {
                environment
                    .package_root()
                    .map_err(|error| error.to_string())
            })
                as Arc<dyn Fn() -> Result<Option<std::path::PathBuf>, String> + Send + Sync>
        }),
        // senpi#8167: a succeeded `%load` in the kernel is listed by a later loss notice.
        loaded_path: match super::magic_cells::parse_magic_cell(&invocation.input.code) {
            Ok(Some(super::magic_cells::MagicCell::Load(target)))
                if invocation.input.isolate != Some(true) =>
            {
                Some(target)
            }
            _ => None,
        },
    };
    let mut deadline = cell.lock().expect("managed cell lock").deadlines.signal();
    let (result_tx, mut result_rx) = tokio::sync::oneshot::channel();
    let work_execution = execution.clone();
    let work_manager = manager.clone();
    let work_cell = cell.clone();
    let work_options = options.clone();
    let event_cell_id = invocation.cell_id.clone();
    let event_language = invocation.input.language;
    let kernel_tools = if event_language == super::types::EvalLanguage::Js {
        kernel.clone().kernel_tools()
    } else {
        None
    };
    let steering_active = active.clone();
    let outer_kernel_tools = kernel_tools.clone();
    // The invocation this cell belongs to: the spawned worker re-installs it so the tools the cell calls are
    // attributed to it (senpi#8086).
    let outer_parent = maho_ext_api::current_parent_invocation();
    let failed_execution = execution.clone();
    let failed_manager = manager.clone();
    let failed_cell = cell.clone();
    let failed_options = options.clone();
    let failed_cell_id = invocation.cell_id.clone();
    let failed_language = invocation.input.language;
    let failed_watches = handler.scoped_watches.clone();
    let run_bound = async move {
        let _context_guard = context_guard;
        let operation = kernel.run(run_input);
        let guarded = work_execution.wait(operation);
        tokio::pin!(guarded);
        let mut bridge_calls = Vec::<super::cell_handler::PendingCellToolCall>::new();
        // Frame updates publish at most once per LIVE_REBUILD_INTERVAL (a trailing timer publishes
        // the last frames of a quiet burst), and always on host-started, tool-call completion and
        // detach; the final result comes from `finish`, not from this snapshot.
        let mut live_gate = LiveRebuildGate::new();
        let mut detach_watch = work_execution.detached();
        let mut detach_seen = false;
        let mut result = loop {
            tokio::select! {
                result=&mut guarded=>break result,
                completed=std::future::poll_fn(|cx| {
                    for index in 0..bridge_calls.len() {
                        if let std::task::Poll::Ready(result)=bridge_calls[index].as_mut().poll(cx) {
                            drop(bridge_calls.swap_remove(index));
                            return std::task::Poll::Ready(result);
                        }
                    }
                    std::task::Poll::Pending
                }),if !bridge_calls.is_empty()=>{
                    if let Err(error)=handler.finish_tool_call(completed) {work_execution.cancel(AbortReason::new("Error",error));}
                    *live.lock().expect("live result lock")=handler.builder.live_result();live_gate.rebuilt();
                },
                detached=async {detach_watch.wait_for(|detached|*detached).await.is_ok()},if !detach_seen=>{
                    detach_seen=true;
                    if detached {*live.lock().expect("live result lock")=handler.builder.live_result();live_gate.rebuilt();}
                },
                ()=tokio::time::sleep_until(live_gate.trailing()),if handler.builder.update_pending()=>{
                    handler.builder.flush_update();
                    *live.lock().expect("live result lock")=handler.builder.live_result();live_gate.rebuilt();
                },
                message=messages.recv()=>if let Some(message)=message {
                    if !active.load(std::sync::atomic::Ordering::SeqCst) {continue;}
                    if message["type"]=="host-started" {
                        handler.builder.state.run_started_at=work_cell.lock().expect("managed cell lock").source.run_started_at_ms;
                        handler.builder.state.status="running".into();handler.builder.state.queued_behind=None;handler.builder.emit_update(false);
                    } else if message["type"]=="status" && message["event"]["op"]==crate::bridge::reserved::TIMEOUT_PAUSE_OP {
                        work_execution.pause();work_manager.lock().expect("cell manager lock").pause(&work_cell);
                    } else if message["type"]=="status" && message["event"]["op"]==crate::bridge::reserved::TIMEOUT_RESUME_OP {
                        work_execution.resume();work_manager.lock().expect("cell manager lock").resume(&work_cell);
                    } else if message["type"]=="tool-call" {
                        bridge_calls.push(Box::pin(maho_ext_api::with_kernel_tools(kernel_tools.clone(), handler.begin_tool_call(&message))));
                    } else {
                        let pending=work_execution.wait(handler.handle(&message));
                        tokio::pin!(pending);
                        let handled=tokio::select! {
                            result=&mut pending=>result,
                            changed=deadline.changed()=>{
                                if changed.is_ok() && let Some(expiry)=deadline.borrow_and_update().clone() {work_cell.lock().expect("managed cell lock").record_deadline_expiry(expiry.kind);work_execution.cancel(AbortReason::new("TimeoutError",expiry.error));}
                                pending.await
                            }
                        };
                        if let Err(error)=handled {work_execution.cancel(AbortReason::new("Error",error));}
                    }
                    if live_gate.due(message["type"]=="host-started") {
                        handler.builder.flush_update();
                        *live.lock().expect("live result lock")=handler.builder.live_result();live_gate.rebuilt();
                    }
                },
                changed=deadline.changed()=>if changed.is_ok() && let Some(expiry)=deadline.borrow_and_update().clone() {work_cell.lock().expect("managed cell lock").record_deadline_expiry(expiry.kind);work_execution.cancel(AbortReason::new("TimeoutError",expiry.error));}
            }
        };
        // Kernel results can become ready together with their final output frames.
        while let Ok(message) = messages.try_recv() {
            if message["type"] == "host-started" {
                handler.builder.state.run_started_at = work_cell
                    .lock()
                    .expect("managed cell lock")
                    .source
                    .run_started_at_ms;
                handler.builder.state.status = "running".into();
                handler.builder.state.queued_behind = None;
            } else if active.load(std::sync::atomic::Ordering::SeqCst)
                && message["type"] == "tool-call"
            {
                bridge_calls.push(Box::pin(maho_ext_api::with_kernel_tools(
                    kernel_tools.clone(),
                    handler.begin_tool_call(&message),
                )));
            } else if active.load(std::sync::atomic::Ordering::SeqCst)
                && let Err(error) = work_execution.wait(handler.handle(&message)).await
            {
                work_execution.cancel(AbortReason::new("Error", error.clone()));
                result = Err(error);
            }
        }
        if result.as_ref().is_ok_and(|frame| frame["ok"] == true) {
            while !bridge_calls.is_empty() {
                let settlement = work_execution.wait(async {
                    let completed = std::future::poll_fn(|cx| {
                        for index in 0..bridge_calls.len() {
                            if let std::task::Poll::Ready(result) =
                                bridge_calls[index].as_mut().poll(cx)
                            {
                                drop(bridge_calls.swap_remove(index));
                                return std::task::Poll::Ready(result);
                            }
                        }
                        std::task::Poll::Pending
                    })
                    .await;
                    Ok(completed)
                });
                tokio::pin!(settlement);
                let completed = tokio::select! {
                    result=&mut settlement=>result,
                    changed=deadline.changed()=>{
                        if changed.is_ok() && let Some(expiry)=deadline.borrow_and_update().clone() {work_cell.lock().expect("managed cell lock").record_deadline_expiry(expiry.kind);work_execution.cancel(AbortReason::new("TimeoutError",expiry.error));}
                        settlement.await
                    }
                };
                if let Err(error) =
                    completed.and_then(|completed| handler.finish_tool_call(completed))
                {
                    work_execution.cancel(AbortReason::new("Error", error.clone()));
                    result = Err(error);
                    break;
                }
                *live.lock().expect("live result lock") = handler.builder.live_result();
            }
        }
        bridge_calls.clear();
        while let Ok(message) = messages.try_recv() {
            if active.load(std::sync::atomic::Ordering::SeqCst)
                && message["type"] == "status"
                && let Err(error) = handler.handle(&message).await
            {
                result = Err(error);
            }
        }
        if !active.load(std::sync::atomic::Ordering::SeqCst) {
            handler.builder.state.active = false;
        }
        if work_execution.timed_out()
            && let Err(error) = &mut result
        {
            let mut outcome = None;
            let pending = async {
                let Some(handle) = work_execution.wait_interrupt_handle().await else {
                    return std::future::pending().await;
                };
                let Ok(retained) = handle.state_retained.await else {
                    return std::future::pending().await;
                };
                outcome = Some((retained, handle.note.clone()));
                (retained, handle.note)
            };
            *error = super::interrupt_note::describe_timeout_state(error, Some(pending)).await;
            if let Some((retained, note)) = outcome {
                let mut cell = work_cell.lock().expect("managed cell lock");
                cell.source.state_retained = Some(retained);
                cell.source.interrupt_note = note;
            }
        }
        for failure in handler.scoped_watches.stop_held().await {
            match &mut result {
                Err(error) => error.push_str(&format!("\n{failure}")),
                Ok(frame) if frame["ok"] == true => {
                    frame["ok"] = serde_json::json!(false);
                    frame["error"] = serde_json::json!({"message":failure});
                }
                Ok(_) => {
                    if let Err(error) = handler.builder.push(&format!("{failure}\n")).await {
                        result = Err(format!("{error}\n{failure}"));
                    }
                }
            }
        }
        let settles_as_result = capacity_cancelled.load(std::sync::atomic::Ordering::SeqCst)
            || session_disposed.load(std::sync::atomic::Ordering::SeqCst);
        let final_result = match result {
            Ok(mut result) => {
                if result["ok"] != true
                    && result["error"]["code"].as_str() == Some("js_cell_parse_error")
                    && handler.builder.state.input.language == super::types::EvalLanguage::Js
                    && matches!(
                        super::magic_cells::parse_magic_cell(&handler.builder.state.input.code),
                        Ok(None)
                    )
                {
                    let message = super::js_cell_parse_message::js_cell_parse_message(
                        &handler.builder.state.input.code,
                        result["error"]["message"].as_str().unwrap_or(""),
                        work_options.settings.js_cells.typescript,
                    );
                    result["error"]["message"] = serde_json::Value::String(message);
                }
                handler.builder.finalize(&result).await
            }
            Err(error) if settles_as_result => handler.builder.finalize_cancellation(&error).await,
            Err(error) => Err(error),
        };
        let final_result = if capacity_cancelled.load(std::sync::atomic::Ordering::SeqCst) {
            final_result.map(|result| capacity_result(&result, handler.builder.state.duration_ms))
        } else {
            final_result
        };
        handler.builder.state.active = false;
        active.store(false, std::sync::atomic::Ordering::SeqCst);
        work_execution.finish();
        let final_result = match handler.builder.flush_output().await {
            Ok(()) => final_result,
            Err(error) => Err(error),
        };
        if let Some(callback) = &work_options.on_cell_settled {
            let state = &handler.builder.state;
            let completed_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock")
                .as_secs_f64()
                * 1000.0;
            callback(
                super::eval_execution_event::build_eval_execution_event_payload(
                    super::eval_execution_event::BuildEvalExecutionEventOptions {
                        cell_id: &event_cell_id,
                        language: event_language,
                        started_at,
                        completed_at,
                        queued_ms: (state.run_started_at.unwrap_or(completed_at) - started_at)
                            .max(0.0),
                        detached: work_cell.lock().expect("managed cell lock").was_detached,
                        metrics: &state.tool_call_metrics,
                        tool_calls: &state.tool_calls,
                        state_error: state.error.as_deref(),
                        outcome: match &final_result {
                            Ok(result) => {
                                super::eval_execution_event::EvalExecutionSettleOutcome::Result(
                                    result,
                                )
                            }
                            Err(error) => {
                                super::eval_execution_event::EvalExecutionSettleOutcome::Error(
                                    error,
                                )
                            }
                        },
                    },
                ),
            );
        }
        match &final_result {
            Ok(result) => {
                work_manager
                    .lock()
                    .expect("cell manager lock")
                    .complete(&work_cell, result.clone());
            }
            Err(error) => {
                work_manager
                    .lock()
                    .expect("cell manager lock")
                    .fail(&work_cell, error);
            }
        }
        final_result
    };
    let worker = tokio::spawn(async move {
        let run_bound = async move {
            match outer_parent {
                Some(parent) => maho_ext_api::with_parent_invocation(parent, run_bound).await,
                None => run_bound.await,
            }
        };
        match outer_kernel_tools {
            Some(tools) => {
                maho_ext_host::kernel_tools_context::with_kernel_tools(tools, run_bound).await
            }
            None => run_bound.await,
        }
    });
    // The supervisor outlives the foreground wait, including after a cell detaches.
    // A panicking host tool must not strand the managed cell or its kernel queue.
    tokio::spawn(async move {
        let result = match worker.await {
            Ok(result) => result,
            Err(error) => {
                let mut error = format!("Eval execution task failed: {error}");
                failed_execution.cancel(AbortReason::new("Error", &error));
                for failure in failed_watches.stop_held().await {
                    error.push_str(&format!("\n{failure}"));
                }
                let pending = async {
                    let handle = failed_execution.wait_interrupt_handle().await?;
                    let retained = handle.state_retained.await.ok()?;
                    Some((retained, handle.note))
                };
                let outcome = tokio::time::timeout(
                    std::time::Duration::from_millis(super::interrupt_note::TIMEOUT_STATE_GRACE_MS),
                    pending,
                )
                .await
                .ok()
                .flatten();
                if let Some((retained, note)) = outcome {
                    let mut cell = failed_cell.lock().expect("managed cell lock");
                    cell.source.state_retained = Some(retained);
                    cell.source.interrupt_note = note;
                }
                failed_execution.finish();
                let detached = failed_cell.lock().expect("managed cell lock").was_detached;
                failed_manager
                    .lock()
                    .expect("cell manager lock")
                    .fail(&failed_cell, &error);
                if let Some(callback) = &failed_options.on_cell_settled {
                    let completed_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .expect("system clock")
                        .as_secs_f64()
                        * 1000.0;
                    callback(
                        super::eval_execution_event::build_eval_execution_event_payload(
                            super::eval_execution_event::BuildEvalExecutionEventOptions {
                                cell_id: &failed_cell_id,
                                language: failed_language,
                                started_at,
                                completed_at,
                                queued_ms: 0.0,
                                detached,
                                metrics: &[],
                                tool_calls: &[],
                                state_error: Some(&error),
                                outcome:
                                    super::eval_execution_event::EvalExecutionSettleOutcome::Error(
                                        &error,
                                    ),
                            },
                        ),
                    );
                }
                Err(error)
            }
        };
        let _ = result_tx.send(result);
    });
    let steering = invocation
        .steering_signal
        .as_ref()
        .filter(|_| detaches && !matches!(invocation.mode.as_str(), "print" | "json"));
    let mut steering_observed = false;
    loop {
        tokio::select! {
            result=&mut result_rx=>break result.map_err(|_|"Eval execution task ended without a result".to_string())?,
            changed=detached.wait_for(|detached|*detached)=>{
                changed.map_err(|_|"Eval detach signal closed".to_string())?;
                register_detached_cell_job(&options, &invocation, &manager, &cell);
                let manager=manager.lock().expect("cell manager lock");
                break Ok(result_after_detach(&manager.peek(&invocation.cell_id)?,&invocation.input,manager.live_cells(None,Some(&invocation.cell_id)).len()));
            }
            ()=async {match steering {Some(signal)=>signal.cancelled().await,None=>std::future::pending().await}},if !steering_observed=>{
                steering_observed=true;
                if !invocation.signal.aborted() && steering_active.load(std::sync::atomic::Ordering::SeqCst) && manager.lock().expect("cell manager lock").detach(&cell) {execution.detach();}
            }
        }
    }
}

/// Longest a sustained burst of kernel frames may leave the live (peek) snapshot unrebuilt.
const LIVE_REBUILD_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Time floor between frame-driven live rebuilds; `trailing` is when a pending update is due.
struct LiveRebuildGate {
    built: tokio::time::Instant,
}

impl LiveRebuildGate {
    fn new() -> Self {
        Self {
            built: tokio::time::Instant::now(),
        }
    }
    fn due(&self, host_started: bool) -> bool {
        host_started || self.built.elapsed() >= LIVE_REBUILD_INTERVAL
    }
    fn trailing(&self) -> tokio::time::Instant {
        self.built + LIVE_REBUILD_INTERVAL
    }
    fn rebuilt(&mut self) {
        self.built = tokio::time::Instant::now();
    }
}

/// senpi's `EvalBackgroundCapacityError` catch: the refused cell settles `cancelled` with the
/// machine-readable capacity code on an error result.
fn capacity_result(result: &AgentToolResult, duration_ms: f64) -> AgentToolResult {
    let mut result =
        result_for_detached_state(result, EvalDetachedCellState::Cancelled, duration_ms, None);
    result.details["isError"] = serde_json::json!(true);
    result.details["code"] = serde_json::json!(EvalBackgroundCapacityError::CODE);
    result
}

fn emit_early_failure(
    options: &CreateEvalToolOptions,
    invocation: &EvalCellInvocation,
    started_at: f64,
    error: &str,
) {
    if let Some(callback) = &options.on_cell_settled {
        let completed_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_secs_f64()
            * 1000.0;
        callback(
            super::eval_execution_event::build_eval_execution_event_payload(
                super::eval_execution_event::BuildEvalExecutionEventOptions {
                    cell_id: &invocation.cell_id,
                    language: invocation.input.language,
                    started_at,
                    completed_at,
                    queued_ms: (completed_at - started_at).max(0.0),
                    detached: false,
                    metrics: &[],
                    tool_calls: &[],
                    state_error: Some(error),
                    outcome: super::eval_execution_event::EvalExecutionSettleOutcome::Error(error),
                },
            ),
        );
    }
}

/// run-eval-cell.ts `resolveAtStart` for `%load`: the file is read when the cell's turn comes in
/// the kernel's queue, with the session cwd and artifacts directory as roots.
fn load_at_start(
    invocation: &EvalCellInvocation,
    options: &CreateEvalToolOptions,
) -> Option<super::types::ResolveAtStart> {
    let Ok(Some(super::magic_cells::MagicCell::Load(target))) =
        super::magic_cells::parse_magic_cell(&invocation.input.code)
    else {
        return None;
    };
    let load_options = super::load_cell::LoadCellOptions {
        cwd: invocation
            .context
            .as_ref()
            .map(|context| context.cwd.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default(),
        artifacts_dir: options.artifacts_dir.clone(),
    };
    Some(Arc::new(move || {
        super::load_cell::load_cell(&target, &load_options).map(|loaded| {
            (
                loaded.code,
                Some(loaded.source_file.to_string_lossy().into_owned()),
            )
        })
    }))
}

/// Records a detached cell as a job of the running turn (senpi#7986) and releases the registration
/// once the cell settles.
fn register_detached_cell_job(
    options: &CreateEvalToolOptions,
    invocation: &EvalCellInvocation,
    manager: &Arc<Mutex<EvalDetachedCellManager>>,
    cell: &ManagedCellHandle,
) {
    let Some(register) = options.register_detached_cell_job.as_ref() else {
        return;
    };
    let mut terminal = cell.lock().expect("managed cell lock").terminal.subscribe();
    let terminal_for_stop = terminal.clone();
    let stop: maho_ext_api::RunBackgroundJobStop = {
        let manager = manager.clone();
        let cell_id = invocation.cell_id.clone();
        Arc::new(move |_turn_id| {
            let manager = manager.clone();
            let cell_id = cell_id.clone();
            let terminal = terminal_for_stop.clone();
            Box::pin(async move {
                match super::detached_cell_manager::EvalDetachedCellManager::stop(
                    &manager,
                    &cell_id,
                    "stopped by interrupt",
                )
                .await
                {
                    Ok(_) => Ok(()),
                    // If the turn's abort raced and settled the cell while stop ran, treat the
                    // stop as idempotent so the cell is named as stopped rather than failed.
                    Err(_) if terminal.borrow().is_some() => Ok(()),
                    Err(error) => Err(maho_ext_api::ExtensionFailure::new(error)),
                }
            })
        })
    };
    let description = Some(invocation.input.summary.clone()).filter(|summary| !summary.is_empty());
    let release = register(invocation.cell_id.clone(), description, stop);
    tokio::spawn(async move {
        if terminal.borrow().is_none() {
            let _ = terminal.changed().await;
        }
        release();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors the run loop's frame and trailing-timer arms: a slow stream (1 frame/ms for 200 ms)
    // must flush on the time floor, not once per frame, and still publish its last frame promptly.
    #[tokio::test(start_paused = true)]
    async fn slow_frame_stream_flushes_on_interval_and_publishes_last_frame() {
        let start = tokio::time::Instant::now();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
        tokio::spawn(async move {
            for frame in 1..=200 {
                tokio::time::sleep_until(start + std::time::Duration::from_millis(frame.into()))
                    .await;
                if tx.send(frame).is_err() {
                    return;
                }
            }
        });
        let mut gate = LiveRebuildGate::new();
        let (mut pending, mut open, mut latest) = (false, true, 0);
        let mut flushes = Vec::<(std::time::Duration, u32)>::new();
        while open || pending {
            tokio::select! {
                frame=rx.recv(),if open=>match frame {
                    Some(frame)=>{latest=frame;pending=true;if gate.due(false) {pending=false;flushes.push((start.elapsed(),latest));gate.rebuilt();}},
                    None=>open=false,
                },
                ()=tokio::time::sleep_until(gate.trailing()),if pending=>{pending=false;flushes.push((start.elapsed(),latest));gate.rebuilt();},
            }
        }
        let last_frame_at = std::time::Duration::from_millis(200);
        assert!(flushes.len() <= 5, "{flushes:?}");
        let (at, frame) = *flushes.last().expect("a flush");
        assert_eq!(frame, 200, "{flushes:?}");
        assert!(at <= last_frame_at + LIVE_REBUILD_INTERVAL, "{flushes:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn gate_is_due_on_host_started_or_after_interval() {
        let mut gate = LiveRebuildGate::new();
        assert!(!gate.due(false));
        assert!(gate.due(true));
        tokio::time::advance(LIVE_REBUILD_INTERVAL).await;
        assert!(gate.due(false));
        gate.rebuilt();
        assert!(!gate.due(false));
        assert_eq!(
            gate.trailing(),
            tokio::time::Instant::now() + LIVE_REBUILD_INTERVAL
        );
    }
}
