//! Production hosted session connection and exact-turn tracking.
#[cfg(unix)]
use senpi_task::runners::rpc_host::{
    host_command_dispatch::HostRpcClient, task_parent_wire::HostRunHoldClient,
};
#[cfg(unix)]
use senpi_task::{
    host::HostError,
    runners::{RunnerFailureKind, RunnerOutcome},
};
#[cfg(unix)]
use serde_json::{Value, json};
use std::sync::{Arc, Condvar, Mutex};

#[cfg(unix)]
fn failure(error: impl std::fmt::Display) -> HostError {
    HostError {
        message: error.to_string(),
    }
}
<<<<<<< HEAD
#[cfg(unix)]
fn host_command_error(error: maho_rpc::rpc_client::RpcClientError) -> HostError {
    let message = error.to_string();
    if senpi_task::runners::rpc_host::session_wire::is_session_held_elsewhere_code(
        error.error_code(),
    ) || senpi_task::runners::rpc_host::session_wire::is_session_held_elsewhere_message(&message)
    {
        return senpi_task::runners::rpc_host::session_wire::session_held_elsewhere_error(&message);
    }
    failure(message)
}
#[cfg(unix)]
std::thread_local! {
    static DELIVERING_HOST_EVENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Marks this thread as delivering a host event while it lives. The client's reader runs listeners inline,
/// so a command sent from one cannot wait for an answer only that reader can read.
#[cfg(unix)]
struct DeliveringHostEvent(bool);
#[cfg(unix)]
impl DeliveringHostEvent {
    fn enter() -> Self {
        Self(DELIVERING_HOST_EVENT.replace(true))
    }
}
#[cfg(unix)]
impl Drop for DeliveringHostEvent {
    fn drop(&mut self) {
        DELIVERING_HOST_EVENT.set(self.0);
    }
}
/// The answer to a steer or follow-up matters for its refusal. An unanswered one stays delivered, as a written
/// one did before: this connection sends no `clientMessageId`, so reporting it uncertain would let the retry
/// queue the same message twice.
#[cfg(unix)]
fn settle_queued_input(
    answer: Result<
        maho_rpc::rpc_client::QueuedInputDisposition,
        maho_rpc::rpc_client::RpcClientError,
    >,
) -> Result<(), maho_rpc::rpc_client::RpcClientError> {
    match answer {
        Ok(_) => Ok(()),
        Err(maho_rpc::rpc_client::RpcClientError::Transport(error))
            if error.kind() == std::io::ErrorKind::TimedOut =>
        {
            omo_utils::logger::log(
                "senpi-task host input unanswered",
                Some(&json!({ "error": error.to_string() })),
            );
            Ok(())
        }
        Err(error) => Err(error),
    }
=======
/// The ids of a session listing. Absence from it ends a child, so a row that names no session is an
/// error, never a session that is not there.
#[cfg(unix)]
fn listed_session_ids(rows: &[Value]) -> Result<Vec<String>, HostError> {
    rows.iter()
        .map(|row| {
            row["sessionId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| failure("list_sessions answered a row without a session id"))
        })
        .collect()
>>>>>>> origin/main
}
#[derive(Default)]
pub struct TurnData {
    #[cfg(unix)]
    generation: u64,
    #[cfg(unix)]
    outcome: Option<RunnerOutcome>,
    #[cfg(unix)]
    next_watch: u64,
    #[cfg(unix)]
    watches: std::collections::BTreeMap<u64, (bool, std::sync::mpsc::SyncSender<RunnerOutcome>)>,
}
pub type TurnState = Arc<(Mutex<TurnData>, Condvar)>;

#[cfg(unix)]
pub struct LiveClient {
    pub client: Arc<maho_rpc::rpc_client::RpcClient>,
    pub runtime: tokio::runtime::Handle,
    /// The runtime this client was built on, which drives its socket. A response deadline fires there even
    /// while the thread of `runtime` is the one blocked on the command.
    io: tokio::runtime::Handle,
    turn: TurnState,
    subscription: Mutex<Option<maho_rpc::rpc_client::RpcClientUnsubscribe>>,
}
#[cfg(unix)]
impl LiveClient {
    pub fn new(
        client: Arc<maho_rpc::rpc_client::RpcClient>,
        runtime: tokio::runtime::Handle,
        turn: TurnState,
    ) -> Arc<Self> {
        let observed = turn.clone();
        let limit_reset =
            Mutex::new(senpi_task::runners::rpc::turn_outcome::TurnLimitTracker::default());
        let subscription = client.on_event(Arc::new(move |event| {
            let mut state = observed.0.lock().expect("host turn state lock poisoned");
            let mut limit_reset = limit_reset.lock().expect("host limit reset lock poisoned");
            limit_reset.observe(event);
            if event["type"] == "agent_start" {
                state.generation += 1;
                state.outcome = None;
                for (started, _) in state.watches.values_mut() {
                    *started = true;
                }
            }
            if event["type"] == "agent_end" && event["willRetry"] != true {
                let outcome = senpi_task::runners::rpc::turn_outcome::agent_end_outcome(
                    event,
                    None,
                    None,
                    limit_reset.take().as_ref(),
                );
                state.outcome = Some(outcome.clone());
                state.watches.retain(|_, (started, tx)| {
                    if *started {
                        let _ = tx.try_send(outcome.clone());
                        false
                    } else {
                        true
                    }
                });
                observed.1.notify_all();
            }
        }));
        Arc::new(Self {
            client,
            runtime,
            io: tokio::runtime::Handle::current(),
            turn,
            subscription: Mutex::new(Some(subscription)),
        })
    }
    pub fn call<T: Send + 'static>(
        &self,
        future: impl std::future::Future<Output = Result<T, maho_rpc::rpc_client::RpcClientError>>
        + Send
        + 'static,
    ) -> Result<T, HostError> {
        self.call_with(self.runtime.clone(), future, failure)
    }
    fn call_with<T: Send + 'static>(
        &self,
        runtime: tokio::runtime::Handle,
        future: impl std::future::Future<Output = Result<T, maho_rpc::rpc_client::RpcClientError>>
        + Send
        + 'static,
        map_error: impl FnOnce(maho_rpc::rpc_client::RpcClientError) -> HostError + Send + 'static,
    ) -> Result<T, HostError> {
        std::thread::spawn(move || runtime.block_on(future))
            .join()
            .map_err(|_| failure("host client thread panicked"))?
            .map_err(map_error)
    }
    pub fn outcome(&self) -> RunnerOutcome {
        let mut state = self.turn.0.lock().expect("host turn state lock poisoned");
        while state.outcome.is_none() {
            state = self
                .turn
                .1
                .wait(state)
                .expect("host turn state lock poisoned");
        }
        state
            .outcome
            .clone()
            .expect("completed host turn has an outcome")
    }
    pub fn watch(
        self: &Arc<Self>,
    ) -> senpi_task::runners::in_process::native_run_pause::EngineTurnWatch {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let token = {
            let mut state = self.turn.0.lock().expect("host turn state lock poisoned");
            state.next_watch += 1;
            let token = state.next_watch;
            state.watches.insert(token, (false, tx));
            token
        };
        let cancel = self.turn.clone();
        senpi_task::runners::in_process::native_run_pause::EngineTurnWatch {
            outcome: Box::new(move || {
                rx.recv().unwrap_or_else(|_| {
                    RunnerOutcome::error(
                        RunnerFailureKind::ChildTurnFailed,
                        "host turn observer closed",
                    )
                })
            }),
            cancel: Box::new(move || {
                cancel
                    .0
                    .lock()
                    .expect("host turn state lock poisoned")
                    .watches
                    .remove(&token);
            }),
        }
    }
}
#[cfg(unix)]
impl HostRpcClient for LiveClient {
    fn get_available_models(
        &self,
    ) -> Result<Vec<senpi_task::runners::pinned_model_equivalence::CatalogModelIdentity>, HostError>
    {
        let client = self.client.clone();
        let value = self.call(async move { client.get_available_models().await })?;
        serde_json::from_value(value.get("models").cloned().unwrap_or(value)).map_err(failure)
    }
    fn wait_for_outcome(&self) -> Option<RunnerOutcome> {
        Some(self.outcome())
    }
    fn transport_lost(&self, message: String) {
        let mut state = self.turn.0.lock().expect("host turn state lock poisoned");
        let outcome = RunnerOutcome::error(RunnerFailureKind::ChildTurnFailed, message);
        state.outcome = Some(outcome.clone());
        for (_, (_, tx)) in std::mem::take(&mut state.watches) {
            let _ = tx.try_send(outcome.clone());
        }
        drop(state);
        self.turn.1.notify_all();
    }
    fn command(&self, command: Value) -> Result<(), HostError> {
        if matches!(
            command["type"].as_str(),
            Some("prompt" | "followUp" | "steer")
        ) {
            self.turn
                .0
                .lock()
                .expect("host turn state lock poisoned")
                .outcome = None;
        }
        let client = self.client.clone();
        // The answer carries the host's refusal, so a steer or follow-up waits for it (senpi `steer`/`followUp`).
        let await_answer = !DELIVERING_HOST_EVENT.get();
        let runtime = match command["type"].as_str() {
            Some("steer" | "followUp") => self.io.clone(),
            _ => self.runtime.clone(),
        };
        self.call_with(
            runtime,
            async move {
                match command["type"].as_str().unwrap_or_default() {
                    "prompt" => client
                        .prompt(command["message"].as_str().unwrap_or_default(), json!({}))
                        .await
                        .map(|_| ()),
                    "steer" => {
                        let message = command["message"].as_str().unwrap_or_default();
                        if await_answer {
                            settle_queued_input(
                                client
                                    .steer_with_disposition(message, None, None, None)
                                    .await,
                            )
                        } else {
                            client.steer(message, None, None, None).await
                        }
                    }
                    "followUp" => {
                        let message = command["message"].as_str().unwrap_or_default();
                        if await_answer {
                            settle_queued_input(
                                client.follow_up_with_disposition(message, None, None).await,
                            )
                        } else {
                            client.follow_up(message, None, None).await
                        }
                    }
                    "abort" => client.abort().await,
                    "set_session_context" => {
                        let patch =
                            serde_json::from_value(command["patch"].clone()).map_err(|e| {
                                maho_rpc::rpc_client::RpcClientError::Transport(
                                    std::io::Error::other(e),
                                )
                            })?;
                        client.set_session_context(patch).await.map(|_| ())
                    }
                    "set_scoped_models" => {
                        match command.get("models").filter(|models| models.is_array()) {
                            Some(models) => client.set_scoped_models(models.clone()).await,
                            None => Err(std::io::Error::other(
                                "set_scoped_models needs a models array",
                            )
                            .into()),
                        }
                    }
                    _ => Err(std::io::Error::other("unsupported hosted command").into()),
                }
            },
            host_command_error,
        )
    }
    fn get_state(&self) -> Result<Value, HostError> {
        let client = self.client.clone();
        self.call(async move { client.get_state().await })
    }
    fn on_event(
        &self,
        listener: senpi_task::manager::child_handle::ManagedChildListener,
    ) -> senpi_task::manager::child_handle::Unsubscribe {
        let subscription = self.client.on_event(Arc::new(move |event| {
            let event = senpi_task::runners::rpc::handle::managed_event(event);
            let _delivering = DeliveringHostEvent::enter();
            listener(&event);
        }));
        Box::new(move || drop(subscription))
    }
    fn list_sessions(&self) -> Result<Option<Vec<String>>, HostError> {
        let client = self.client.clone();
        let rows = self.call(async move {
            client
                .list_sessions(maho_rpc::rpc_client::ListSessionsOptions {
                    observe: None,
                    include_workers: Some(true),
                })
                .await
        })?;
        listed_session_ids(&rows).map(Some)
    }
    fn close(&self, _: &str) -> Result<(), HostError> {
        let client = self.client.clone();
        self.call(async move { client.close_session(None).await })
    }
    fn detach(&self, _: &str) -> Result<(), HostError> {
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        std::thread::spawn(move || runtime.block_on(client.stop()))
            .join()
            .map_err(|_| failure("host detach panicked"))
    }
}
#[cfg(unix)]
impl HostRunHoldClient for LiveClient {
    fn set_client_info(&self, _: &Value) -> Option<Result<Value, String>> {
        let client = self.client.clone();
        Some(
            self.call(async move {
                client
                    .set_client_info(80., Some(vec!["task_parent".into()]))
                    .await
                    .map(|_| json!({}))
            })
            .map_err(|e| e.to_string()),
        )
    }
    fn get_state(&self) -> Option<Result<Value, String>> {
        Some(HostRpcClient::get_state(self).map_err(|e| e.to_string()))
    }
    fn pause_for_run(&self, command: &Value) -> Option<Result<Value, String>> {
        let c = command.clone();
        let client = self.client.clone();
        Some(
            self.call(async move {
                client
                    .pause_for_run(
                        c["parentSessionId"].as_str().unwrap_or_default(),
                        c["parentPauseSeq"].as_u64().unwrap_or_default(),
                        maho_core::run_holds::RunRef {
                            kind: c["runRef"]["kind"].as_str().unwrap_or_default().into(),
                            id: c["runRef"]["id"].as_str().unwrap_or_default().into(),
                        },
                    )
                    .await
            })
            .map_err(|e| e.to_string()),
        )
    }
    fn resume_for_run(&self, command: &Value) -> Option<Result<Value, String>> {
        let c = command.clone();
        let client = self.client.clone();
        Some(
            self.call(async move {
                client
                    .resume_for_run(
                        c["parentSessionId"].as_str().unwrap_or_default(),
                        c["parentPauseSeq"].as_u64().unwrap_or_default(),
                        c["resumeId"].as_str().unwrap_or_default(),
                        c["childSeqCutoff"].as_u64().unwrap_or_default(),
                    )
                    .await
            })
            .map_err(|e| e.to_string()),
        )
    }
    fn hold_input(&self, command: &Value) -> Option<Result<Value, String>> {
        let c = command.clone();
        let client = self.client.clone();
        Some(
            self.call(async move {
                client
                    .hold_input(
                        c["inputId"].as_str().unwrap_or_default(),
                        c["revision"].as_u64().unwrap_or_default(),
                        c["text"].as_str().unwrap_or_default(),
                        c["parentSessionId"].as_str(),
                    )
                    .await
            })
            .map_err(|e| e.to_string()),
        )
    }
}
#[cfg(unix)]
impl Drop for LiveClient {
    fn drop(&mut self) {
        self.subscription
            .get_mut()
            .expect("host subscription lock poisoned")
            .take();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
<<<<<<< HEAD
    use maho_rpc::rpc_client::{RpcClient, RpcClientError, RpcCommandError};
    use senpi_task::manager::child_handle::ManagedChildEvent;
    use senpi_task::runners::rpc_host::session_wire::is_session_held_elsewhere;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const DEADLINE: Duration = Duration::from_secs(10);

    fn refusal(message: &str, code: Option<&str>) -> RpcClientError {
        RpcCommandError {
            message: message.into(),
            error_code: code.map(str::to_owned),
            error_data: None,
        }
        .into()
    }

    #[test]
    fn a_held_refusal_is_typed_by_its_code_or_by_its_detail_alone() {
        let held = |message: &str, code: Option<&str>| {
            is_session_held_elsewhere(&host_command_error(refusal(message, code)))
        };
        assert!(held("the session is in use", Some("session_held")));
        assert!(held("the session is in use", Some("session_path_in_use")));
        assert!(held("session_path_in_use: session /tmp/s is held", None));
        assert!(held("session_held", None));
        assert!(!held("unknown_session", Some("unknown_session")));
        assert!(!held("the session is in use", None));
        assert!(!is_session_held_elsewhere(&host_command_error(
            RpcClientError::Transport(std::io::Error::other("broken pipe"))
        )));
    }

    #[test]
    fn only_an_unanswered_input_is_still_counted_as_delivered() {
        let lost = |kind| RpcClientError::Transport(std::io::Error::new(kind, "lost"));
        assert!(settle_queued_input(Err(lost(std::io::ErrorKind::TimedOut))).is_ok());
        assert!(settle_queued_input(Err(lost(std::io::ErrorKind::BrokenPipe))).is_err());
        assert!(settle_queued_input(Err(refusal("held", Some("session_held")))).is_err());
    }

    /// A live client on a scripted host: every command is answered with `reply`, and `events` are written
    /// to the client as the test sends them.
    fn live_client(
        reply: Value,
        mut events: tokio::sync::mpsc::UnboundedReceiver<Value>,
    ) -> Arc<LiveClient> {
        let (client_stream, host) = tokio::net::UnixStream::pair().expect("socket pair");
        let client = Arc::new(RpcClient::from_stream(client_stream, Default::default()));
        tokio::spawn(async move {
            let (read, mut write) = host.into_split();
            let mut lines = BufReader::new(read).lines();
            loop {
                let frame = tokio::select! {
                    line = lines.next_line() => {
                        let Ok(Some(line)) = line else { return };
                        let command: Value = serde_json::from_str(&line).expect("command frame");
                        let mut response = reply.clone();
                        response["type"] = "response".into();
                        response["id"] = command["id"].clone();
                        response
                    }
                    Some(event) = events.recv() => event,
                };
                if write
                    .write_all(format!("{frame}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        LiveClient::new(
            client,
            tokio::runtime::Handle::current(),
            TurnState::default(),
        )
    }

    async fn send(live: Arc<LiveClient>, kind: &'static str) -> Result<(), HostError> {
        tokio::time::timeout(
            DEADLINE,
            tokio::task::spawn_blocking(move || {
                live.command(json!({"type": kind, "message": "keep going"}))
            }),
        )
        .await
        .expect("command deadline")
        .expect("command thread")
    }

    #[tokio::test]
    async fn a_steer_or_follow_up_the_host_refuses_as_held_comes_back_as_held() {
        for kind in ["steer", "followUp"] {
            let (_events, receiver) = tokio::sync::mpsc::unbounded_channel();
            let live = live_client(
                json!({"success": false, "error": "held by another process", "errorCode": "session_held"}),
                receiver,
            );
            let refused = send(live, kind).await.expect_err("the host refused it");
            assert!(is_session_held_elsewhere(&refused), "{}", refused.message);

            let (_events, receiver) = tokio::sync::mpsc::unbounded_channel();
            let live = live_client(
                json!({"success": true, "data": {"disposition": "queued"}}),
                receiver,
            );
            send(live, kind).await.expect("the host accepted it");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steer_sent_from_a_host_event_listener_does_not_wait_on_its_own_reader() {
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let live = live_client(json!({"success": true}), receiver);
        let (sent, mut answered) = tokio::sync::mpsc::unbounded_channel();
        let sender = Arc::downgrade(&live);
        let _subscription = live.on_event(Arc::new(move |_: &ManagedChildEvent| {
            if let Some(live) = sender.upgrade() {
                let result = live.command(json!({"type": "steer", "message": "queued"}));
                // The receiver is gone only once the test has already finished.
                let _ = sent.send(result);
            }
        }));
        events.send(json!({"type": "agent_start"})).expect("host");
        tokio::time::timeout(DEADLINE, answered.recv())
            .await
            .expect("the listener's steer must not block the reader")
            .expect("listener ran")
            .expect("the steer was written");
    }
=======

    #[test]
    fn a_listing_row_without_a_session_id_is_an_error_not_an_absent_session() {
        let listed = listed_session_ids(&[json!({"sessionId": "a"}), json!({"sessionId": "b"})]);
        assert_eq!(listed.expect("ids"), ["a", "b"]);
        assert!(listed_session_ids(&[]).expect("empty").is_empty());
        for row in [json!({}), json!({"sessionId": ""}), json!({"sessionId": 7})] {
            assert!(
                listed_session_ids(&[json!({"sessionId": "a"}), row.clone()]).is_err(),
                "{row}"
            );
        }
    }
>>>>>>> origin/main
}
