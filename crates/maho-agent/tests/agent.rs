use crate::support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use maho_agent::agent::{QueuedDrain, QueuedGiveBack, QueuedInputPort};
use maho_agent::{
    Agent, AgentContinuationOptions, AgentEvent, AgentMessage, AgentOptions, AgentPromptInput,
    AgentTool, AgentTurnDecision, PartialAgentState, PendingQueue, StreamFn,
};
use maho_ai::types::{BoxFuture, ModelThinkingLevel, StopReason, Usage};
use maho_ai::utils::abort::{AbortReason, AbortSignal};
use maho_ai::utils::event_stream::AssistantMessageEventStream;
use support::{
    assistant, message_stream, scripted_stream_fn, test_model, text_block, user_message,
};

fn unused_stream_fn() -> StreamFn {
    Arc::new(|_model, _context, _options| {
        message_stream(assistant(vec![text_block("ok")], StopReason::Stop))
    })
}

fn agent_with(stream_fn: StreamFn) -> Agent {
    Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        ..AgentOptions::default()
    })
}

/// The user text each message of a provider request carries, in transcript order.
fn user_texts(context: &maho_ai::types::Context) -> Vec<String> {
    use maho_ai::types::{ContentBlock, Message, UserContent};
    context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User(user) => match &user.content {
                UserContent::Text(text) => Some(text.clone()),
                UserContent::Blocks(blocks) => blocks.iter().find_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                }),
            },
            _ => None,
        })
        .collect()
}

#[test]
fn creates_an_agent_with_default_state() {
    let agent = agent_with(unused_stream_fn());
    let state = agent.state();
    assert_eq!(state.system_prompt, "");
    assert_eq!(state.thinking_level, ModelThinkingLevel::Off);
    assert!(state.tools().is_empty());
    assert!(state.messages().is_empty());
    assert!(!state.is_streaming);
    assert!(state.streaming_message.is_none());
    assert!(state.pending_tool_calls.is_empty());
    assert!(state.error_message.is_none());
}

#[test]
fn creates_an_agent_with_custom_initial_state() {
    let model = test_model();
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        initial_state: Some(PartialAgentState {
            system_prompt: Some("You are a helpful assistant.".to_owned()),
            model: Some(model.clone()),
            thinking_level: Some(ModelThinkingLevel::Low),
            ..PartialAgentState::default()
        }),
        ..AgentOptions::default()
    });
    let state = agent.state();
    assert_eq!(state.system_prompt, "You are a helpful assistant.");
    assert_eq!(state.model.id, model.id);
    assert_eq!(state.thinking_level, ModelThinkingLevel::Low);
}

#[test]
fn subscribes_and_unsubscribes_without_emitting_on_subscribe() {
    let agent = agent_with(unused_stream_fn());
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let subscription = agent.subscribe(Arc::new(move |_event, _signal| {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    agent.set_system_prompt("Test prompt");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(agent.state().system_prompt, "Test prompt");
    agent.unsubscribe(&subscription);
    agent.set_system_prompt("Another prompt");
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn emits_full_lifecycle_events_for_thrown_run_failures() {
    let failing: StreamFn = Arc::new(|_model, _context, _options| {
        let stream = AssistantMessageEventStream::assistant();
        stream.fail(maho_ai::utils::event_stream::StreamError::new(
            "provider exploded",
        ));
        stream
    });
    let agent = agent_with(failing);
    let events: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    agent.subscribe(Arc::new(move |event, _signal| {
        sink.lock()
            .unwrap()
            .push(support::event_name(&event).to_owned());
        Box::pin(async {})
    }));

    agent.prompt(AgentPromptInput::text("hello")).await;

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
        ]
    );
    let state = agent.state();
    let last = state
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Error);
    assert_eq!(last.error_message.as_deref(), Some("provider exploded"));
    assert_eq!(state.error_message.as_deref(), Some("provider exploded"));
}

#[tokio::test]
async fn passes_the_active_abort_signal_to_subscribers() {
    let agent = agent_with(scripted_stream_fn(vec![assistant(
        vec![text_block("ok")],
        StopReason::Stop,
    )]));
    let seen = Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
    let sink = Arc::clone(&seen);
    agent.subscribe(Arc::new(move |_event, signal: AbortSignal| {
        sink.lock().unwrap().push(signal.aborted());
        Box::pin(async {})
    }));
    agent.prompt(AgentPromptInput::text("hello")).await;
    let observed = seen.lock().unwrap().clone();
    assert!(!observed.is_empty());
    assert!(observed.iter().all(|aborted| !aborted));
}

#[tokio::test]
async fn steer_and_follow_up_queue_messages() {
    let agent = agent_with(scripted_stream_fn(vec![assistant(
        vec![text_block("ok")],
        StopReason::Stop,
    )]));
    assert!(!agent.has_queued_messages());
    agent.steer(user_message("steering"));
    assert!(agent.has_queued_messages());
    agent.clear_steering_queue();
    assert!(!agent.has_queued_messages());
    agent.follow_up(user_message("follow-up"));
    assert!(agent.has_queued_messages());
    agent.clear_follow_up_queue();
    assert!(!agent.has_queued_messages());
    agent.steer(user_message("a"));
    agent.follow_up(user_message("b"));
    agent.clear_all_queues();
    assert!(!agent.has_queued_messages());
}

#[tokio::test]
async fn abort_marks_the_active_run_signal_aborted() {
    let agent = agent_with(unused_stream_fn());
    assert!(agent.signal().is_none());
    agent.abort(None);
    assert!(agent.signal().is_none());
}

/// A stream function that reports when the run has started and then never emits a terminal event,
/// so the test can observe the in-flight run deterministically (no sleeps).
struct HangingRun {
    stream_fn: StreamFn,
    started: tokio::sync::oneshot::Receiver<()>,
    stream: AssistantMessageEventStream,
}

fn hanging_run() -> HangingRun {
    let (started_tx, started) = tokio::sync::oneshot::channel();
    let started_tx = std::sync::Mutex::new(Some(started_tx));
    let stream = AssistantMessageEventStream::assistant();
    let created = stream.clone();
    let stream_fn: StreamFn = Arc::new(move |_model, _context, _options| {
        created.push(maho_ai::types::AssistantMessageEvent::Start {
            partial: assistant(Vec::new(), StopReason::Pending),
        });
        if let Some(sender) = started_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = sender.send(());
        }
        created.clone()
    });
    HangingRun {
        stream_fn,
        started,
        stream,
    }
}

#[tokio::test]
async fn reset_while_processing_panics() {
    let run = hanging_run();
    let agent = agent_with(run.stream_fn);
    let runner = agent.clone();
    let task = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("hello")).await });
    run.started.await.expect("run started");
    let resetter = agent.clone();
    let reset_task = tokio::spawn(async move { resetter.reset() });
    let outcome = reset_task.await;
    agent.abort(None);
    run.stream.end(None);
    let _ = task.await;
    assert!(outcome.is_err(), "reset while processing must panic");
}

#[tokio::test]
async fn prompt_while_streaming_panics() {
    let run = hanging_run();
    let agent = agent_with(run.stream_fn);
    let runner = agent.clone();
    let task = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("first")).await });
    run.started.await.expect("run started");
    let second = agent.clone();
    let second_task =
        tokio::spawn(async move { second.prompt(AgentPromptInput::text("second")).await });
    let outcome = second_task.await;
    agent.abort(None);
    run.stream.end(None);
    let _ = task.await;
    assert!(
        outcome.is_err(),
        "a second prompt while streaming must panic"
    );
}

#[tokio::test]
async fn continue_while_streaming_is_refused_and_keeps_the_queue() {
    let run = hanging_run();
    let agent = agent_with(run.stream_fn);
    let runner = agent.clone();
    let task = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("first")).await });
    run.started.await.expect("run started");
    agent.follow_up(user_message("queued follow-up"));
    assert_eq!(
        agent
            .continue_with_queued_messages(AgentContinuationOptions::default())
            .await,
        Err(maho_agent::AgentContinueError::AlreadyProcessing)
    );
    assert_eq!(agent.peek_queued_messages(false).len(), 1);
    agent.abort(None);
    run.stream.end(None);
    let _ = task.await;
}

#[tokio::test]
async fn set_tools_and_messages_round_trip() {
    let agent = agent_with(unused_stream_fn());
    let tool: AgentTool = support::result_tool("noop", maho_agent::AgentToolResult::text("ok"));
    agent.set_tools(vec![tool]);
    assert_eq!(agent.state().tools().len(), 1);
    agent.set_messages(vec![user_message("hi")]);
    assert_eq!(agent.state().messages().len(), 1);
    agent.set_model(test_model());
    assert_eq!(agent.state().model.id, "mock");
}

#[tokio::test]
async fn continue_run_without_messages_is_refused() {
    let agent = agent_with(unused_stream_fn());
    assert_eq!(
        agent
            .continue_run(AgentContinuationOptions::default())
            .await,
        Err(maho_agent::AgentContinueError::NoMessages)
    );
}

#[tokio::test]
async fn continue_run_from_assistant_tail_without_queue_is_refused() {
    let agent = agent_with(unused_stream_fn());
    agent.set_messages(vec![
        user_message("hi"),
        AgentMessage::Llm(maho_ai::types::Message::Assistant(std::sync::Arc::new(
            assistant(vec![text_block("done")], StopReason::Stop),
        ))),
    ]);
    assert_eq!(
        agent
            .continue_run(AgentContinuationOptions::default())
            .await,
        Err(maho_agent::AgentContinueError::AssistantTail)
    );
    assert_eq!(
        agent
            .continue_with_queued_messages(AgentContinuationOptions::default())
            .await,
        Err(maho_agent::AgentContinueError::AssistantTail)
    );
}

#[tokio::test]
async fn session_id_and_timeouts_round_trip() {
    let agent = agent_with(unused_stream_fn());
    assert!(agent.session_id().is_none());
    agent.set_session_id(Some("session-1".to_owned()));
    assert_eq!(agent.session_id().as_deref(), Some("session-1"));
    agent.set_timeout_ms(Some(1234));
    assert_eq!(agent.timeout_ms(), Some(1234));
    agent.set_stream_start_timeout_ms(Some(50));
    assert_eq!(agent.stream_start_timeout_ms(), Some(50));
    agent.set_max_retry_delay_ms(Some(7));
    assert_eq!(agent.max_retry_delay_ms(), Some(7));
    let _ = Usage::default();
}

#[tokio::test]
async fn peek_and_remove_queued_messages() {
    let agent = agent_with(unused_stream_fn());
    let steering = user_message("steering");
    let follow_up = user_message("follow_up");
    agent.steer(steering.clone());
    agent.follow_up(follow_up.clone());

    // Without all: previews only the next queue batch (steering first)
    assert_eq!(agent.peek_queued_messages(false), vec![steering.clone()]);
    // With all: returns both queues combined without consuming
    assert_eq!(
        agent.peek_queued_messages(true),
        vec![steering.clone(), follow_up.clone()]
    );
    // Messages remain queued after peek
    assert!(agent.has_queued_messages());

    // remove_queued_message removes the target message
    assert!(agent.remove_queued_message(&steering, None));
    assert_eq!(agent.peek_queued_messages(false), vec![follow_up.clone()]);
    assert!(!agent.remove_queued_message(&steering, None));
    assert!(agent.remove_queued_message(&follow_up, None));
    assert_eq!(agent.peek_queued_messages(true), Vec::<AgentMessage>::new());
    assert!(!agent.has_queued_messages());
}

#[test]
fn removes_a_queued_message_only_from_the_named_queue() {
    let agent = agent_with(unused_stream_fn());
    let steer = user_message("steer");
    let follow_up = user_message("follow-up");
    agent.steer(steer.clone());
    agent.follow_up(follow_up.clone());

    assert!(!agent.remove_queued_message(&steer, Some(PendingQueue::FollowUp)));
    assert!(!agent.remove_queued_message(&follow_up, Some(PendingQueue::Steering)));
    assert_eq!(
        agent.peek_queued_messages(true),
        [steer.clone(), follow_up.clone()]
    );
    assert!(agent.remove_queued_message(&steer, Some(PendingQueue::Steering)));
    assert!(agent.remove_queued_message(&follow_up, Some(PendingQueue::FollowUp)));
    assert!(!agent.has_queued_messages());
}

#[tokio::test]
async fn finish_turn_end_suppresses_queue_drain() {
    // Steering is consumed as input to the first turn, so it is not the observable
    // marker here. The follow-up is queued while the response streams: without
    // suppression the post-run drain would start a second turn and consume it.
    let calls = Arc::new(AtomicUsize::new(0));
    let scripted = scripted_stream_fn(vec![assistant(
        vec![text_block("assistant response")],
        StopReason::Stop,
    )]);
    let stream_fn: StreamFn = {
        let calls = calls.clone();
        Arc::new(move |model, context, options| {
            calls.fetch_add(1, Ordering::SeqCst);
            scripted(model, context, options)
        })
    };
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        finish_turn: Some(Arc::new(|_context, _signal| {
            Box::pin(async { Some(AgentTurnDecision::End) })
        })),
        ..AgentOptions::default()
    });

    agent.steer(user_message("steering"));
    let follow_up = user_message("follow_up");
    let queued_agent = agent.clone();
    let queued_follow_up = follow_up.clone();
    agent.subscribe(Arc::new(move |event, _signal| {
        if matches!(
            &event,
            AgentEvent::MessageEnd { message } if message.as_assistant().is_some()
        ) {
            queued_agent.follow_up(queued_follow_up.clone());
        }
        Box::pin(async {})
    }));

    agent.prompt(AgentPromptInput::text("user prompt")).await;

    // AgentTurnDecision::End suppressed the post-run queue drain, so no second turn
    // ran and the follow-up message is still owned by the queue.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(agent.has_queued_messages());
    assert_eq!(agent.peek_queued_messages(true), vec![follow_up.clone()]);
    // The steering queue is empty, so the next batch is the follow-up queue.
    assert_eq!(agent.peek_queued_messages(false), vec![follow_up]);
}

#[tokio::test]
async fn peek_queued_messages_all_returns_every_item_in_one_at_a_time_mode() {
    let agent = agent_with(unused_stream_fn());
    let s1 = user_message("steer-1");
    let s2 = user_message("steer-2");
    let f1 = user_message("follow-1");
    let f2 = user_message("follow-2");
    agent.steer(s1.clone());
    agent.steer(s2.clone());
    agent.follow_up(f1.clone());
    agent.follow_up(f2.clone());

    assert_eq!(agent.peek_queued_messages(false), vec![s1.clone()]);
    assert_eq!(agent.peek_queued_messages(true), vec![s1, s2, f1, f2]);
}

#[tokio::test]
async fn parked_follow_up_from_error_ended_run_joins_next_prompt_first_turn_even_if_it_fails() {
    use maho_ai::types::{ContentBlock, Message, UserContent};
    use std::sync::Mutex;

    let provider_user_texts: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let stream_fn: StreamFn = {
        let recorded = provider_user_texts.clone();
        Arc::new(move |_model, context, _options| {
            let texts = context
                .messages
                .iter()
                .filter_map(|message| match message {
                    Message::User(user) => match &user.content {
                        UserContent::Text(text) => Some(text.clone()),
                        UserContent::Blocks(blocks) => {
                            blocks.iter().find_map(|block| match block {
                                ContentBlock::Text(text) => Some(text.text.clone()),
                                _ => None,
                            })
                        }
                    },
                    _ => None,
                })
                .collect::<Vec<_>>();
            recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(texts);
            support::error_stream(support::assistant_with(
                vec![text_block("")],
                StopReason::Error,
                Some("provider error".to_owned()),
                None,
            ))
        })
    };
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        ..AgentOptions::default()
    });
    let queued_agent = agent.clone();
    let queued_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    agent.subscribe(Arc::new(move |event, _signal| {
        if matches!(&event, AgentEvent::AgentEnd { .. })
            && !queued_once.swap(true, Ordering::SeqCst)
        {
            queued_agent.follow_up(user_message("retained queued input"));
        }
        Box::pin(async {})
    }));

    agent
        .prompt(AgentPromptInput::text("initial request"))
        .await;
    // The first run ended in StopReason::Error, so the follow-up remained queued for the next prompt.
    assert!(agent.has_queued_messages());

    agent
        .prompt(AgentPromptInput::text("later admitted prompt"))
        .await;

    assert!(!agent.has_queued_messages());
    // Input the ended run retained reaches the later prompt's first request ahead of it, in submit order (senpi#6308).
    assert_eq!(
        *provider_user_texts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![
            vec!["initial request".to_owned()],
            vec![
                "initial request".to_owned(),
                "retained queued input".to_owned(),
                "later admitted prompt".to_owned(),
            ],
        ]
    );
}

#[tokio::test]
async fn steering_and_follow_ups_queued_before_a_prompt_reach_the_prompt_in_submit_order() {
    // One-at-a-time queue modes: every queued message is still taken whole ahead of the prompt.
    let requests: Arc<std::sync::Mutex<Vec<Vec<String>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let stream_fn: StreamFn = Arc::new(move |_model, context, _options| {
        recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(user_texts(context));
        message_stream(assistant(vec![text_block("ok")], StopReason::Stop))
    });
    let agent = agent_with(stream_fn);
    agent.steer(user_message("steer one"));
    agent.steer(user_message("steer two"));
    agent.follow_up(user_message("follow one"));
    agent.follow_up(user_message("follow two"));

    agent.prompt(AgentPromptInput::text("prompt")).await;

    assert!(!agent.has_queued_messages());
    assert_eq!(
        *requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![vec![
            "steer one".to_owned(),
            "steer two".to_owned(),
            "follow one".to_owned(),
            "follow two".to_owned(),
            "prompt".to_owned(),
        ]]
    );
}

#[tokio::test]
async fn a_claimed_run_takes_only_the_follow_ups_queued_at_its_claim_ahead_of_itself() {
    let requests: Arc<std::sync::Mutex<Vec<Vec<String>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let stream_fn: StreamFn = Arc::new(move |_model, context, _options| {
        recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(user_texts(context));
        message_stream(assistant(vec![text_block("ok")], StopReason::Stop))
    });
    let agent = agent_with(stream_fn);
    agent.follow_up(user_message("queued before the claim"));
    let at_claim = agent.queued_messages(PendingQueue::FollowUp);
    agent.follow_up(user_message("queued after the claim"));

    agent
        .prompt_ahead_of_later_follow_ups(AgentPromptInput::text("claimed prompt"), at_claim)
        .await;

    assert!(!agent.has_queued_messages());
    assert_eq!(
        *requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![
            vec![
                "queued before the claim".to_owned(),
                "claimed prompt".to_owned(),
            ],
            vec![
                "queued before the claim".to_owned(),
                "claimed prompt".to_owned(),
                "queued after the claim".to_owned(),
            ],
        ]
    );
}

/// A queued-input port that writes what it claims, commits and releases to one log.
struct LoggingPort {
    log: Arc<std::sync::Mutex<Vec<String>>>,
    /// Whether to refuse the commit with this 1-based number, counted in call order.
    rejects_commit: fn(usize) -> bool,
}

fn port_log() -> Arc<std::sync::Mutex<Vec<String>>> {
    Arc::new(std::sync::Mutex::new(Vec::new()))
}

impl QueuedInputPort for LoggingPort {
    fn claim(
        &self,
        queue: PendingQueue,
        drain: QueuedDrain,
    ) -> BoxFuture<'static, Vec<AgentMessage>> {
        let messages = drain();
        if !messages.is_empty() {
            self.log
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(format!("claim:{}:{}", queue_name(queue), messages.len()));
        }
        Box::pin(async move { messages })
    }

    fn release(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
        give_back: QueuedGiveBack,
    ) -> BoxFuture<'static, ()> {
        (give_back.restore)();
        self.log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(format!("release:{}:{}", queue_name(queue), messages.len()));
        Box::pin(async {})
    }

    fn commit_consumption(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
    ) -> BoxFuture<'static, Result<(), String>> {
        let commit = {
            let mut log = self
                .log
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            log.push(format!("commit:{}:{}", queue_name(queue), messages.len()));
            log.iter()
                .filter(|entry| entry.starts_with("commit:"))
                .count()
        };
        let rejected = (self.rejects_commit)(commit);
        Box::pin(async move {
            if rejected {
                Err("not durable".to_owned())
            } else {
                Ok(())
            }
        })
    }
}

fn queue_name(queue: PendingQueue) -> &'static str {
    match queue {
        PendingQueue::Steering => "steering",
        PendingQueue::FollowUp => "followUp",
    }
}

#[tokio::test]
async fn a_prompt_takes_queued_input_through_the_port_ahead_of_itself() {
    let log = port_log();
    let recorded = Arc::clone(&log);
    let stream_fn: StreamFn = Arc::new(move |_model, context, _options| {
        recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(format!("request:{}", user_texts(context).join("|")));
        message_stream(assistant(vec![text_block("ok")], StopReason::Stop))
    });
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        queued_input_port: Some(Arc::new(LoggingPort {
            log: Arc::clone(&log),
            rejects_commit: |_| false,
        })),
        ..AgentOptions::default()
    });
    agent.follow_up(user_message("later"));

    agent.prompt(AgentPromptInput::text("first")).await;

    // Queued before the prompt, it reaches the model ahead of it, in submit order (senpi#6308).
    assert_eq!(
        *log.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![
            "claim:followUp:1",
            "commit:followUp:1",
            "request:later|first"
        ]
    );
    assert!(!agent.has_queued_messages());
}

#[tokio::test]
async fn a_prompt_whose_claimed_queued_input_is_rejected_keeps_it_queued_and_out_of_the_model() {
    let log = port_log();
    let recorded = Arc::clone(&log);
    let stream_fn: StreamFn = Arc::new(move |_model, context, _options| {
        recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(format!("request:{}", user_texts(context).join("|")));
        message_stream(assistant(vec![text_block("ok")], StopReason::Stop))
    });
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        queued_input_port: Some(Arc::new(LoggingPort {
            log: Arc::clone(&log),
            rejects_commit: |_| true,
        })),
        ..AgentOptions::default()
    });
    agent.follow_up(user_message("later"));

    agent.prompt(AgentPromptInput::text("first")).await;

    assert_eq!(
        *log.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![
            "claim:followUp:1",
            "commit:followUp:1",
            "release:followUp:1"
        ]
    );
    assert!(
        !agent
            .state()
            .messages()
            .iter()
            .any(|message| message.role() == "user"),
        "the prompt never reached the model"
    );
    assert_eq!(
        agent.queued_messages(PendingQueue::FollowUp),
        vec![user_message("later")]
    );
}

#[tokio::test]
async fn a_refused_second_queued_commit_still_delivers_the_input_committed_before_it() {
    let log = port_log();
    let recorded = Arc::clone(&log);
    let stream_fn: StreamFn = Arc::new(move |_model, context, _options| {
        recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(format!("request:{}", user_texts(context).join("|")));
        message_stream(assistant(vec![text_block("ok")], StopReason::Stop))
    });
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        queued_input_port: Some(Arc::new(LoggingPort {
            log: Arc::clone(&log),
            rejects_commit: |commit| commit == 2,
        })),
        ..AgentOptions::default()
    });
    agent.steer(user_message("steer one"));
    agent.steer(user_message("steer two"));
    agent.follow_up(user_message("follow one"));

    agent.prompt(AgentPromptInput::text("prompt")).await;

    // Every drain is claimed before the first commit, so the refused second commit (the
    // follow-up's) finds the steering already committed: it reaches the model first, the prompt
    // queues behind the follow-up given back, and the run's own follow-up polls deliver both in
    // submit order (senpi#6308).
    assert_eq!(
        *log.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![
            "claim:steering:1",
            "claim:steering:1",
            "claim:followUp:1",
            "commit:steering:2",
            "commit:followUp:1",
            "release:followUp:1",
            "request:steer one|steer two",
            "claim:followUp:1",
            "commit:followUp:1",
            "request:steer one|steer two|follow one",
            "claim:followUp:1",
            "commit:followUp:1",
            "request:steer one|steer two|follow one|prompt",
        ]
    );
    assert!(!agent.has_queued_messages());
}

#[tokio::test]
async fn a_refused_first_queued_commit_gives_every_claimed_batch_back_in_submit_order() {
    let log = port_log();
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        queued_input_port: Some(Arc::new(LoggingPort {
            log: Arc::clone(&log),
            rejects_commit: |_| true,
        })),
        ..AgentOptions::default()
    });
    agent.steer(user_message("steer one"));
    agent.steer(user_message("steer two"));
    agent.follow_up(user_message("follow one"));

    agent.prompt(AgentPromptInput::text("prompt")).await;

    // Nothing was committed, so every claimed batch goes back, newest first, and both queues keep
    // their submit order.
    assert_eq!(
        *log.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![
            "claim:steering:1",
            "claim:steering:1",
            "claim:followUp:1",
            "commit:steering:2",
            "release:followUp:1",
            "release:steering:1",
            "release:steering:1",
        ]
    );
    assert_eq!(
        agent.queued_messages(PendingQueue::Steering),
        vec![user_message("steer one"), user_message("steer two")]
    );
    assert_eq!(
        agent.queued_messages(PendingQueue::FollowUp),
        vec![user_message("follow one")]
    );
    assert!(
        !agent
            .state()
            .messages()
            .iter()
            .any(|message| message.role() == "user"),
        "the prompt never reached the model"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn release_held_listeners_releases_a_held_subscriber_without_waiting_for_its_deadline() {
    let agent = agent_with_listener_timeout(60_000);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
    agent.subscribe(Arc::new(move |event, _signal| {
        let entered_tx = Arc::clone(&entered_tx);
        let release_rx = Arc::clone(&release_rx);
        Box::pin(async move {
            if !matches!(event, AgentEvent::AgentEnd { .. }) {
                return;
            }
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let rx = release_rx.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
        })
    }));
    let prompt_agent = agent.clone();
    let prompt = tokio::spawn(async move {
        prompt_agent.prompt(AgentPromptInput::text("first")).await;
    });
    let _ = entered_rx.await;
    assert_eq!(agent.release_held_listeners(), 1);
    tokio::time::timeout(std::time::Duration::from_secs(5), prompt)
        .await
        .expect("held listener released within the bound")
        .expect("prompt task");
    assert!(!agent.state().is_streaming);
    let last = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Stop);
    let _ = release_tx.send(());
}

fn agent_with_listener_timeout(timeout_ms: u64) -> Agent {
    Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        listener_timeout_ms: Some(timeout_ms),
        ..AgentOptions::default()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timed_out_subscriber_settles_as_a_local_failure_and_accepts_another_prompt() {
    let agent = agent_with_listener_timeout(100);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
    let ends = Arc::new(AtomicUsize::new(0));
    let ends_seen = Arc::clone(&ends);
    agent.subscribe(Arc::new(move |event, _signal| {
        let ends_seen = Arc::clone(&ends_seen);
        let entered_tx = Arc::clone(&entered_tx);
        let release_rx = Arc::clone(&release_rx);
        Box::pin(async move {
            if !matches!(event, maho_agent::types::AgentEvent::AgentEnd { .. })
                || ends_seen.fetch_add(1, Ordering::SeqCst) > 0
            {
                return;
            }
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let rx = release_rx.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
        })
    }));
    let prompt_agent = agent.clone();
    let first = tokio::spawn(async move {
        prompt_agent.prompt(AgentPromptInput::text("first")).await;
    });
    let _ = entered_rx.await;
    tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("timed-out subscriber must settle the run")
        .expect("prompt task");
    let last = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Error);
    assert_eq!(
        last.failure_source,
        Some(maho_ai::types::AssistantFailureSource::Local)
    );
    assert!(!agent.state().is_streaming);
    let _ = release_tx.send(());
    agent.prompt(AgentPromptInput::text("second")).await;
    assert!(ends.load(Ordering::SeqCst) >= 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn abort_releases_a_held_subscriber_without_waiting_for_its_deadline() {
    let agent = agent_with_listener_timeout(60_000);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
    agent.subscribe(Arc::new(move |event, _signal| {
        let entered_tx = Arc::clone(&entered_tx);
        let release_rx = Arc::clone(&release_rx);
        Box::pin(async move {
            if !matches!(event, maho_agent::types::AgentEvent::AgentEnd { .. }) {
                return;
            }
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let rx = release_rx.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
        })
    }));
    let prompt_agent = agent.clone();
    let prompt = tokio::spawn(async move {
        prompt_agent.prompt(AgentPromptInput::text("first")).await;
    });
    let _ = entered_rx.await;
    // A subscriber that never completes must not hold the abort: the agent stops waiting on it and
    // its pending work detaches, whatever its own deadline is (senpi#4054).
    let prompt_state = agent.clone();
    let prompt_done = tokio::spawn(async move {
        prompt_state.abort(None);
        prompt
            .await
            .expect("the held subscriber's prompt task settles");
    });
    tokio::time::timeout(std::time::Duration::from_millis(500), prompt_done)
        .await
        .expect("abort releases the held subscriber without waiting out its deadline")
        .expect("abort task");
    assert!(!agent.state().is_streaming);
    let _ = release_tx.send(());
}

#[tokio::test(flavor = "multi_thread")]
async fn subscription_order_is_preserved_for_a_slow_subscriber_inside_its_budget() {
    let agent = agent_with_listener_timeout(5_000);
    let order: Arc<std::sync::Mutex<Vec<&'static str>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let first_order = Arc::clone(&order);
    agent.subscribe(Arc::new(move |event, _signal| {
        let first_order = Arc::clone(&first_order);
        let release_rx = Arc::clone(&release_rx);
        let entered_tx = Arc::clone(&entered_tx);
        Box::pin(async move {
            if !matches!(event, maho_agent::types::AgentEvent::AgentEnd { .. }) {
                return;
            }
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let rx = release_rx.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
            first_order.lock().unwrap().push("first");
        })
    }));
    let second_order = Arc::clone(&order);
    agent.subscribe(Arc::new(move |event, _signal| {
        let second_order = Arc::clone(&second_order);
        Box::pin(async move {
            if matches!(event, maho_agent::types::AgentEvent::AgentEnd { .. }) {
                second_order.lock().unwrap().push("second");
            }
        })
    }));
    let prompt_agent = agent.clone();
    let prompt = tokio::spawn(async move {
        prompt_agent.prompt(AgentPromptInput::text("first")).await;
    });
    // The second subscriber does not run until the slow first one finishes.
    let _ = entered_rx.await;
    assert_eq!(*order.lock().unwrap(), Vec::<&str>::new());
    assert!(agent.state().is_streaming);
    let _ = release_tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(5), prompt)
        .await
        .expect("slow subscriber inside its budget completes")
        .expect("prompt task");
    assert_eq!(*order.lock().unwrap(), vec!["first", "second"]);
}

#[tokio::test(start_paused = true)]
async fn an_unbounded_subscriber_outlives_the_budget_without_failing_the_run_or_being_released() {
    let agent = agent_with_listener_timeout(100);
    let (entered_tx, entered) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = std::sync::Mutex::new(Some(entered_tx));
    agent.subscribe_unbounded(Arc::new(move |event, _signal| {
        let sender = matches!(event, AgentEvent::AgentEnd { .. })
            .then(|| entered_tx.lock().unwrap().take())
            .flatten();
        Box::pin(async move {
            if let Some(sender) = sender {
                let _ = sender.send(());
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        })
    }));
    let started = tokio::time::Instant::now();
    let runner = agent.clone();
    let prompt = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("first")).await });
    entered.await.expect("the subscriber holds agent_end");
    assert_eq!(agent.release_held_listeners(), 0);
    prompt.await.expect("the run settles");
    assert_eq!(
        tokio::time::Instant::now() - started,
        std::time::Duration::from_millis(250)
    );
    let last = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn abandon_run_without_an_active_run_reports_false() {
    let agent = agent_with(unused_stream_fn());
    assert!(
        !agent
            .abandon_run(AbortReason::new("Error", "nothing to abandon"))
            .await
    );
}

/// senpi#8804: a subscriber that ignores the abort holds the run; abandoning it emits the aborted
/// terminal events, frees the agent, drops the abandoned loop's late events and leaves queued
/// input queued.
#[tokio::test]
async fn abandon_run_terminalizes_a_held_run_and_keeps_queued_input() {
    let run = hanging_run();
    let agent = agent_with(run.stream_fn);
    let events: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (entered_tx, entered) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = std::sync::Mutex::new(Some(entered_tx));
    let sink = Arc::clone(&events);
    agent.subscribe(Arc::new(move |event, _signal| {
        sink.lock()
            .unwrap()
            .push(support::event_name(&event).to_owned());
        let holds = matches!(
            &event,
            AgentEvent::MessageStart { message, .. } if message.as_assistant().is_some()
        );
        let sender = holds.then(|| entered_tx.lock().unwrap().take()).flatten();
        Box::pin(async move {
            if let Some(sender) = sender {
                let _ = sender.send(());
                std::future::pending::<()>().await;
            }
        })
    }));
    let assistant_starts: Arc<std::sync::Mutex<Vec<StopReason>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let later_sink = Arc::clone(&assistant_starts);
    agent.subscribe(Arc::new(move |event, _signal| {
        if let AgentEvent::MessageStart { message, .. } = &event
            && let Some(assistant) = message.as_assistant()
        {
            later_sink.lock().unwrap().push(assistant.stop_reason);
        }
        Box::pin(async {})
    }));
    let runner = agent.clone();
    let abandoned =
        tokio::spawn(async move { runner.prompt(AgentPromptInput::text("hello")).await });
    entered
        .await
        .expect("the subscriber holds the assistant stream");
    let steer = user_message("steer");
    let later = user_message("later");
    agent.steer(steer.clone());
    agent.follow_up(later.clone());

    assert!(
        agent
            .abandon_run(AbortReason::new("Error", "turn abandoned"))
            .await
    );
    assert!(!agent.state().is_streaming);
    agent.wait_for_idle().await;
    let terminal = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("terminal assistant message");
    assert_eq!(terminal.stop_reason, StopReason::Aborted);
    assert_eq!(terminal.error_message.as_deref(), Some("turn abandoned"));
    let events_at_abandon = events.lock().unwrap().clone();
    assert_eq!(
        events_at_abandon[events_at_abandon.len() - 4..],
        ["message_start", "message_end", "turn_end", "agent_end"]
    );
    let messages_at_abandon = agent.message_count();

    abandoned.await.expect("the released loop winds down");
    assert_eq!(*events.lock().unwrap(), events_at_abandon);
    assert_eq!(agent.message_count(), messages_at_abandon);
    assert_eq!(agent.queued_messages(PendingQueue::Steering), vec![steer]);
    assert_eq!(agent.queued_messages(PendingQueue::FollowUp), vec![later]);
    assert!(!agent.state().is_streaming);
    assert_eq!(
        *assistant_starts.lock().unwrap(),
        [StopReason::Aborted],
        "the abandoned loop's held message_start must not reach the next subscriber once released"
    );
}

/// Dropping `abandon_run` while `emit_abandoned_run` is awaiting subscribers must still finish the
/// terminal run via `RunGuard`, leaving the agent idle and able to accept subsequent prompts.
#[tokio::test]
async fn abandon_run_cancellation_still_settles_the_agent() {
    let run = hanging_run();
    let agent = agent_with(run.stream_fn);
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let held_tx = std::sync::Mutex::new(Some(held_tx));
    let (abandon_emit_tx, abandon_emit_rx) = tokio::sync::oneshot::channel::<()>();
    let abandon_emit_tx = std::sync::Mutex::new(Some(abandon_emit_tx));
    agent.subscribe(Arc::new(move |event, _signal| {
        let is_pending_start = matches!(
            &event,
            AgentEvent::MessageStart { message, .. }
                if message
                    .as_assistant()
                    .is_some_and(|assistant| assistant.stop_reason == StopReason::Pending)
        );
        let is_abandoned_start = matches!(
            &event,
            AgentEvent::MessageStart { message, .. }
                if message
                    .as_assistant()
                    .is_some_and(|assistant| assistant.stop_reason == StopReason::Aborted)
        );
        let first_sender = is_pending_start
            .then(|| held_tx.lock().unwrap().take())
            .flatten();
        let second_sender = is_abandoned_start
            .then(|| abandon_emit_tx.lock().unwrap().take())
            .flatten();
        Box::pin(async move {
            if let Some(sender) = first_sender {
                let _ = sender.send(());
                std::future::pending::<()>().await;
            }
            if let Some(sender) = second_sender {
                let _ = sender.send(());
                std::future::pending::<()>().await;
            }
        })
    }));
    let runner = agent.clone();
    let abandoned_prompt =
        tokio::spawn(async move { runner.prompt(AgentPromptInput::text("hello")).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), held_rx)
        .await
        .expect("the initial run reached the subscriber")
        .ok();

    let abandon_agent = agent.clone();
    let abandon_task = tokio::spawn(async move {
        abandon_agent
            .abandon_run(AbortReason::new("Error", "deadline abandoned"))
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), abandon_emit_rx)
        .await
        .expect("abandon_run entered emit_abandoned_run")
        .ok();
    // Cancel `abandon_run` mid-emission: `RunGuard` must finish the terminal run anyway.
    abandon_task.abort();
    let _ = abandon_task.await;

    assert!(!agent.state().is_streaming);
    tokio::time::timeout(std::time::Duration::from_secs(5), agent.wait_for_idle())
        .await
        .expect("agent becomes idle after cancelled abandon_run");
    abandoned_prompt.await.expect("released loop exits");
    agent.set_stream_function(Arc::new(|_model, _context, _options| {
        let stream = AssistantMessageEventStream::assistant();
        let done = assistant(
            vec![maho_ai::types::ContentBlock::text("recovered")],
            StopReason::Stop,
        );
        stream.push(maho_ai::types::AssistantMessageEvent::Done {
            reason: maho_ai::types::DoneReason::Stop,
            message: done.clone(),
        });
        stream.end(Some(done));
        stream
    }));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        agent.prompt(AgentPromptInput::text("next")),
    )
    .await
    .expect("agent accepts a follow-up prompt after cancelled abandon_run");
    let last = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("recovered assistant message");
    assert_eq!(last.stop_reason, StopReason::Stop);
}

#[tokio::test(flavor = "multi_thread")]
async fn emitted_events_carry_the_usage_as_of_their_own_push() {
    use maho_ai::types::{AssistantMessageEvent, Usage};
    use maho_ai::utils::event_stream::AssistantMessageEventStream;

    fn usage(input: u64, output: u64) -> Usage {
        Usage {
            input,
            output,
            total_tokens: input + output,
            ..Default::default()
        }
    }
    for mode in ["replaced", "mutated"] {
        let stream_fn: StreamFn = Arc::new(move |_model, _context, _options| {
            let stream = AssistantMessageEventStream::assistant();
            let mut output = assistant(vec![], StopReason::Stop);
            output.usage = usage(0, 0);
            stream.push(AssistantMessageEvent::Start {
                partial: output.clone(),
            });
            output.content.push(text_block(""));
            stream.push(AssistantMessageEvent::TextStart {
                content_index: 0,
                partial: output.clone(),
            });
            if let maho_ai::types::ContentBlock::Text(text) = &mut output.content[0] {
                text.text = "hi".to_owned();
            }
            stream.push(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "hi".to_owned(),
                partial: output.clone(),
            });
            if mode == "replaced" {
                output.usage = usage(1, 1);
            } else {
                let next = usage(1, 1);
                output.usage.input = next.input;
                output.usage.output = next.output;
                output.usage.total_tokens = next.total_tokens;
            }
            stream.push(AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: output,
            });
            stream
        });
        let agent = agent_with(stream_fn);
        let seen: Arc<std::sync::Mutex<Vec<(String, u64)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_sink = Arc::clone(&seen);
        agent.subscribe(Arc::new(move |event, _signal| {
            let seen_sink = Arc::clone(&seen_sink);
            Box::pin(async move {
                let (kind, message) = match &event {
                    maho_agent::types::AgentEvent::MessageStart { message, .. } => {
                        ("message_start", message)
                    }
                    maho_agent::types::AgentEvent::MessageUpdate { message, .. } => {
                        ("message_update", message)
                    }
                    maho_agent::types::AgentEvent::MessageEnd { message } => {
                        ("message_end", message)
                    }
                    _ => return,
                };
                if let Some(assistant) = message.as_assistant() {
                    seen_sink
                        .lock()
                        .unwrap()
                        .push((kind.to_owned(), assistant.usage.total_tokens));
                }
            })
        }));
        agent.prompt(AgentPromptInput::text("go")).await;
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("message_start".to_owned(), 0),
                ("message_update".to_owned(), 0),
                ("message_update".to_owned(), 0),
                ("message_end".to_owned(), 2),
            ],
            "mode {mode}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_keep_alive_route_ends_with_a_retryable_stall() {
    use maho_ai::types::AssistantFailureSource;
    let stream_fn: StreamFn =
        Arc::new(|_model, _context, _options| AssistantMessageEventStream::assistant());
    let mut model = test_model();
    model.api = "anthropic-messages".to_owned();
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        initial_state: Some(PartialAgentState {
            model: Some(model),
            ..PartialAgentState::default()
        }),
        transport_silence_timeout_ms: Some(80),
        timeout_ms: None,
        stream_start_timeout_ms: None,
        ..AgentOptions::default()
    });
    let statuses: Arc<std::sync::Mutex<Vec<Option<i64>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&statuses);
    let _sub = agent.on_transport_silence(Arc::new(move |status| {
        seen.lock().unwrap().push(status.silent_since);
    }));
    let seen = Arc::clone(&statuses);
    let prompt_agent = agent.clone();
    let prompt = tokio::spawn(async move {
        prompt_agent.prompt(AgentPromptInput::text("go")).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), prompt)
        .await
        .expect("silence bound settles the run")
        .expect("prompt task");
    let last = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Error);
    assert_ne!(last.failure_source, Some(AssistantFailureSource::Local));
    let mut provider_message = last.clone();
    let message = provider_message.error_message.clone().unwrap_or_default();
    assert!(
        message.starts_with("Provider transport went silent and timed out after 80ms"),
        "unexpected error: {message}"
    );
    provider_message.stop_reason = StopReason::Error;
    assert!(maho_ai::utils::retry::is_provider_stream_stall_error(
        &provider_message
    ));
    let shown = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|status| status.is_some())
        .count();
    assert_eq!(
        shown, 0,
        "the 80ms bound ends the request before the 15s notice"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_compaction_abort_reason_pauses_the_turn_instead_of_failing_it() {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
    let agent = agent_with(Arc::new(move |_model, _context, options| {
        let stream = AssistantMessageEventStream::assistant();
        let signal = options
            .as_ref()
            .and_then(|options| options.simple.stream.request.signal.clone());
        if let Some(tx) = started_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let stream_for_task = stream.clone();
        tokio::spawn(async move {
            if let Some(signal) = signal {
                signal.cancelled().await;
            }
            let _ = &stream_for_task;
        });
        stream
    }));
    let prompt_agent = agent.clone();
    let prompt = tokio::spawn(async move {
        prompt_agent.prompt(AgentPromptInput::text("go")).await;
    });
    // Abort with the compaction reason once the stream has started, so the abort cannot be lost
    // before the provider request exists.
    tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
        .await
        .expect("the provider stream starts")
        .ok();
    agent.abort(Some(
        maho_agent::CompactionAbortError::new().into_abort_reason(),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(10), prompt)
        .await
        .expect("compaction pause settles the run")
        .expect("prompt task");
    let last = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Aborted);
    assert_eq!(
        last.abort_source,
        Some(maho_ai::types::AbortSource::Compaction)
    );
}

/// senpi#10148: ending one response as a completed reply lets its run go on; the same response cannot be
/// ended twice, and the provider's own abort report does not turn the reply into an aborted turn.
#[tokio::test(flavor = "multi_thread")]
async fn end_response_completes_the_reply_and_its_run_goes_on() {
    use maho_ai::types::{AssistantMessageEvent, ContentBlock, ErrorReason};
    use std::sync::Mutex;
    let request_signals: Arc<Mutex<Vec<AbortSignal>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_signals = Arc::clone(&request_signals);
    let calls = Arc::new(AtomicUsize::new(0));
    let call_count = Arc::clone(&calls);
    let stream_fn: StreamFn = Arc::new(move |_model, _context, options| {
        let stream = AssistantMessageEventStream::assistant();
        if call_count.fetch_add(1, Ordering::SeqCst) > 0 {
            stream.push(AssistantMessageEvent::Done {
                reason: support::done_reason(StopReason::Stop),
                message: assistant(vec![text_block("second answer")], StopReason::Stop),
            });
            return stream;
        }
        let signal = options.and_then(|options| options.simple.stream.request.signal);
        if let Some(signal) = signal.clone() {
            seen_signals
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(signal);
        }
        let mut partial = assistant(vec![text_block("")], StopReason::Pending);
        stream.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
        });
        if let ContentBlock::Text(text) = &mut partial.content[0] {
            text.text = "answer".to_owned();
        }
        stream.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "answer".to_owned(),
            partial: partial.clone(),
        });
        // The provider reports the abort it received before the reader sees the end of the stream.
        let reporting = stream.clone();
        if let Some(signal) = signal {
            tokio::spawn(async move {
                signal.cancelled().await;
                let aborted = assistant(Vec::new(), StopReason::Aborted);
                reporting.push(AssistantMessageEvent::Error {
                    reason: ErrorReason::Aborted,
                    error: aborted.clone(),
                });
                reporting.end(Some(aborted));
            });
        }
        stream
    });
    let agent = agent_with(stream_fn);
    let ended: Arc<Mutex<Vec<(u64, bool, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let ended_sink = Arc::clone(&ended);
    let subscriber = agent.clone();
    agent.subscribe(Arc::new(move |event, _signal| {
        let ended_sink = Arc::clone(&ended_sink);
        let subscriber = subscriber.clone();
        Box::pin(async move {
            if let AgentEvent::MessageUpdate { .. } = &event
                && let Some(id) = subscriber.response_id()
            {
                let first = subscriber.end_response(id);
                // The response is still open and already ended: a second verdict changes nothing.
                let second = subscriber.end_response(id);
                if first {
                    // Input queued while the reply streams runs after the ended reply: the run goes on
                    // instead of being aborted.
                    subscriber.follow_up(user_message("next"));
                }
                ended_sink
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push((id, first, second));
            }
        })
    }));
    agent.prompt(AgentPromptInput::text("hello")).await;
    let ended = ended
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert!(ended[0].1, "the update ends the response: {ended:?}");
    assert!(
        !ended[0].2,
        "an ended response cannot be ended twice: {ended:?}"
    );
    // A late verdict about the ended response changes nothing.
    assert!(!agent.end_response(ended[0].0));
    assert_eq!(calls.load(Ordering::SeqCst), 2, "the follow-up runs");
    assert!(
        request_signals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .all(AbortSignal::aborted)
    );
    let replies: Vec<(StopReason, Vec<maho_ai::types::ContentBlock>)> = agent
        .state()
        .messages()
        .iter()
        .filter_map(AgentMessage::as_assistant)
        .map(|message| (message.stop_reason, message.content.clone()))
        .collect();
    assert_eq!(
        replies,
        vec![
            (StopReason::Stop, vec![text_block("answer")]),
            (StopReason::Stop, vec![text_block("second answer")]),
        ]
    );
}

/// senpi#10148: a response that already holds a tool call is an action the model meant; it is left to finish.
#[tokio::test(flavor = "multi_thread")]
async fn end_response_leaves_a_response_that_holds_a_tool_call_alone() {
    use maho_ai::types::AssistantMessageEvent;
    use std::sync::Mutex;
    let calls = Arc::new(AtomicUsize::new(0));
    let call_count = Arc::clone(&calls);
    let stream_fn: StreamFn = Arc::new(move |_model, _context, _options| {
        let stream = AssistantMessageEventStream::assistant();
        if call_count.fetch_add(1, Ordering::SeqCst) == 0 {
            let mut partial = assistant(Vec::new(), StopReason::Pending);
            stream.push(AssistantMessageEvent::Start {
                partial: partial.clone(),
            });
            partial
                .content
                .push(support::tool_call("call-1", "noop", serde_json::json!({})));
            partial.stop_reason = StopReason::ToolUse;
            stream.push(AssistantMessageEvent::ToolcallStart {
                content_index: 0,
                partial: partial.clone(),
            });
            stream.push(AssistantMessageEvent::Done {
                reason: support::done_reason(StopReason::ToolUse),
                message: partial,
            });
            return stream;
        }
        stream.push(AssistantMessageEvent::Done {
            reason: support::done_reason(StopReason::Stop),
            message: assistant(vec![text_block("done")], StopReason::Stop),
        });
        stream
    });
    let tool = support::result_tool("noop", maho_agent::AgentToolResult::text("ok"));
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        initial_state: Some(PartialAgentState {
            tools: Some(vec![tool]),
            ..PartialAgentState::default()
        }),
        ..AgentOptions::default()
    });
    let ended: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ended_sink = Arc::clone(&ended);
    let subscriber = agent.clone();
    agent.subscribe(Arc::new(move |event, _signal| {
        let ended_sink = Arc::clone(&ended_sink);
        let subscriber = subscriber.clone();
        Box::pin(async move {
            if let AgentEvent::MessageUpdate { .. } = &event
                && let Some(id) = subscriber.response_id()
            {
                let ended = subscriber.end_response(id);
                ended_sink
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(ended);
            }
        })
    }));
    agent.prompt(AgentPromptInput::text("hello")).await;
    assert_eq!(
        *ended
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![false]
    );
    let replies: Vec<StopReason> = agent
        .state()
        .messages()
        .iter()
        .filter_map(AgentMessage::as_assistant)
        .map(|message| message.stop_reason)
        .collect();
    assert_eq!(replies, vec![StopReason::ToolUse, StopReason::Stop]);
}

/// `(response id, id known, verdict)` recorded by the end-response lifecycle test.
type SeenResponseEnd = (Option<u64>, bool, bool);

/// senpi#10148: the response is no longer open once its stream ends, so a `MessageEnd` subscriber
/// cannot end it.
#[tokio::test(flavor = "multi_thread")]
async fn end_response_is_closed_before_message_end_is_dispatched() {
    use maho_ai::types::{AssistantMessageEvent, ContentBlock};
    use std::sync::Mutex;
    let stream_fn: StreamFn = Arc::new(|_model, _context, _options| {
        let stream = AssistantMessageEventStream::assistant();
        let mut partial = assistant(vec![text_block("")], StopReason::Pending);
        stream.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
        });
        if let ContentBlock::Text(text) = &mut partial.content[0] {
            text.text = "answer".to_owned();
        }
        stream.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "answer".to_owned(),
            partial: partial.clone(),
        });
        stream.push(AssistantMessageEvent::Done {
            reason: support::done_reason(StopReason::Stop),
            message: assistant(vec![text_block("answer")], StopReason::Stop),
        });
        stream
    });
    let agent = agent_with(stream_fn);
    let seen: Arc<Mutex<Vec<SeenResponseEnd>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let subscriber = agent.clone();
    agent.subscribe(Arc::new(move |event, _signal| {
        let sink = Arc::clone(&sink);
        let subscriber = subscriber.clone();
        Box::pin(async move {
            match &event {
                AgentEvent::MessageUpdate { .. } => {
                    let id = subscriber.response_id();
                    sink.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push((id, id.is_some(), false));
                }
                AgentEvent::MessageEnd { .. } => {
                    let id = sink
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .iter()
                        .rev()
                        .find_map(|entry| entry.0);
                    let ended = id.is_some_and(|id| subscriber.end_response(id));
                    let open = subscriber.response_id();
                    sink.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push((open, id.is_some(), ended));
                }
                _ => {}
            }
        })
    }));
    agent.prompt(AgentPromptInput::text("hello")).await;
    let seen = seen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert!(
        seen.iter().any(|entry| entry.1),
        "a message update saw the open response: {seen:?}"
    );
    let end = seen.last().expect("message end");
    assert_eq!(
        end.0, None,
        "the response is closed at message_end: {seen:?}"
    );
    assert!(
        end.1,
        "the assistant message_end still knows the response id: {seen:?}"
    );
    assert!(
        !end.2,
        "a message_end subscriber cannot end the response: {seen:?}"
    );
}

/// senpi#10148: a verdict ends the response even when more events are already buffered behind the
/// update that triggered it; the buffered text and the truncated tool call never reach the reply.
#[tokio::test(flavor = "multi_thread")]
async fn end_response_ignores_buffered_text_and_tool_calls() {
    use maho_ai::types::{AssistantMessageEvent, ContentBlock};
    let calls = Arc::new(AtomicUsize::new(0));
    let call_count = Arc::clone(&calls);
    let stream_fn: StreamFn = Arc::new(move |_model, _context, _options| {
        call_count.fetch_add(1, Ordering::SeqCst);
        let stream = AssistantMessageEventStream::assistant();
        let mut partial = assistant(vec![text_block("")], StopReason::Pending);
        stream.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
        });
        if let ContentBlock::Text(text) = &mut partial.content[0] {
            text.text = "answer".to_owned();
        }
        stream.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "answer".to_owned(),
            partial: partial.clone(),
        });
        if let ContentBlock::Text(text) = &mut partial.content[0] {
            text.text = "answer leak".to_owned();
        }
        stream.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: " leak".to_owned(),
            partial: partial.clone(),
        });
        partial
            .content
            .push(support::tool_call("call-1", "noop", serde_json::json!({})));
        partial.stop_reason = StopReason::ToolUse;
        stream.push(AssistantMessageEvent::ToolcallStart {
            content_index: 1,
            partial: partial.clone(),
        });
        stream.push(AssistantMessageEvent::Done {
            reason: support::done_reason(StopReason::ToolUse),
            message: partial,
        });
        stream
    });
    let tool = support::result_tool("noop", maho_agent::AgentToolResult::text("ok"));
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        initial_state: Some(PartialAgentState {
            tools: Some(vec![tool]),
            ..PartialAgentState::default()
        }),
        ..AgentOptions::default()
    });
    let subscriber = agent.clone();
    agent.subscribe(Arc::new(move |event, _signal| {
        let subscriber = subscriber.clone();
        Box::pin(async move {
            if let AgentEvent::MessageUpdate { .. } = &event
                && let Some(id) = subscriber.response_id()
            {
                subscriber.end_response(id);
            }
        })
    }));
    agent.prompt(AgentPromptInput::text("hello")).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let replies: Vec<(StopReason, Vec<maho_ai::types::ContentBlock>)> = agent
        .state()
        .messages()
        .iter()
        .filter_map(AgentMessage::as_assistant)
        .map(|message| (message.stop_reason, message.content.clone()))
        .collect();
    assert_eq!(
        replies,
        vec![(StopReason::Stop, vec![text_block("answer")])],
        "buffered text and the truncated tool call never reach the reply"
    );
}

/// senpi#10148: a run abort that already landed wins over `end_response`; the verdict answers false
/// and the aborted outcome is kept.
#[tokio::test(flavor = "multi_thread")]
async fn end_response_answers_false_once_the_run_is_aborted() {
    use maho_ai::types::{AssistantMessageEvent, ContentBlock};
    use std::sync::Mutex;
    let stream_fn: StreamFn = Arc::new(|_model, _context, _options| {
        let stream = AssistantMessageEventStream::assistant();
        let mut partial = assistant(vec![text_block("")], StopReason::Pending);
        stream.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
        });
        if let ContentBlock::Text(text) = &mut partial.content[0] {
            text.text = "answer".to_owned();
        }
        stream.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "answer".to_owned(),
            partial: partial.clone(),
        });
        stream.push(AssistantMessageEvent::Done {
            reason: support::done_reason(StopReason::Stop),
            message: assistant(vec![text_block("answer")], StopReason::Stop),
        });
        stream
    });
    let agent = agent_with(stream_fn);
    let ended: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&ended);
    let subscriber = agent.clone();
    agent.subscribe(Arc::new(move |event, _signal| {
        let sink = Arc::clone(&sink);
        let subscriber = subscriber.clone();
        Box::pin(async move {
            if let AgentEvent::MessageUpdate { .. } = &event
                && let Some(id) = subscriber.response_id()
            {
                subscriber.abort(None);
                let ended_now = subscriber.end_response(id);
                sink.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(ended_now);
            }
        })
    }));
    agent.prompt(AgentPromptInput::text("hello")).await;
    assert_eq!(
        *ended
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![false]
    );
    let last = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Aborted);
}

/// senpi#10148: a run abort that races the ended response keeps its own error and abort source.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_abort_that_races_end_response_keeps_its_abort_source() {
    use maho_ai::types::{AssistantMessageEvent, ContentBlock};
    use std::sync::Mutex;
    let stream_fn: StreamFn = Arc::new(|_model, _context, _options| {
        let stream = AssistantMessageEventStream::assistant();
        let mut partial = assistant(vec![text_block("")], StopReason::Pending);
        stream.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
        });
        if let ContentBlock::Text(text) = &mut partial.content[0] {
            text.text = "answer".to_owned();
        }
        stream.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "answer".to_owned(),
            partial: partial.clone(),
        });
        stream.push(AssistantMessageEvent::Done {
            reason: support::done_reason(StopReason::Stop),
            message: assistant(vec![text_block("answer")], StopReason::Stop),
        });
        stream
    });
    let agent = agent_with(stream_fn);
    let ended: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&ended);
    let subscriber = agent.clone();
    agent.subscribe(Arc::new(move |event, _signal| {
        let sink = Arc::clone(&sink);
        let subscriber = subscriber.clone();
        Box::pin(async move {
            if let AgentEvent::MessageUpdate { .. } = &event
                && let Some(id) = subscriber.response_id()
            {
                let ended_now = subscriber.end_response(id);
                subscriber.abort(Some(
                    maho_agent::CompactionAbortError::new().into_abort_reason(),
                ));
                sink.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(ended_now);
            }
        })
    }));
    agent.prompt(AgentPromptInput::text("hello")).await;
    assert_eq!(
        *ended
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![true]
    );
    let last = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Aborted);
    assert_eq!(
        last.abort_source,
        Some(maho_ai::types::AbortSource::Compaction)
    );
    assert_eq!(
        last.error_message.as_deref(),
        Some("Paused to compact the conversation")
    );
}

/// senpi#10148: a provider-side tool result already buffered makes the response one the model
/// acted on, so `end_response` leaves it alone.
#[tokio::test(flavor = "multi_thread")]
async fn end_response_leaves_a_response_with_a_provider_tool_result_alone() {
    use maho_ai::types::{AssistantMessageEvent, ContentBlock, ToolResultMessage};
    use std::sync::Mutex;
    let stream_fn: StreamFn = Arc::new(|_model, _context, options| {
        let stream = AssistantMessageEventStream::assistant();
        let output = stream.clone();
        let on_tool_result = options.and_then(|options| options.on_tool_result);
        tokio::spawn(async move {
            if let Some(handler) = on_tool_result {
                let _ = handler(ToolResultMessage {
                    tool_call_id: "call-1".into(),
                    tool_name: "noop".into(),
                    content: Vec::new(),
                    details: None,
                    usage: None,
                    added_tool_names: None,
                    nested_calls: None,
                    is_error: false,
                    timestamp: 0,
                })
                .await;
            }
            let mut partial = assistant(vec![text_block("")], StopReason::Pending);
            output.push(AssistantMessageEvent::Start {
                partial: partial.clone(),
            });
            if let ContentBlock::Text(text) = &mut partial.content[0] {
                text.text = "answer".to_owned();
            }
            output.push(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "answer".to_owned(),
                partial: partial.clone(),
            });
            output.push(AssistantMessageEvent::Done {
                reason: support::done_reason(StopReason::Stop),
                message: assistant(vec![text_block("answer")], StopReason::Stop),
            });
        });
        stream
    });
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        cursor_exec_handlers: Some(maho_agent::types::CursorExecHandlersConfig::Handlers(
            Arc::new(maho_ai::api::cursor_agent::types::CursorExecHandlers::default()),
        )),
        ..AgentOptions::default()
    });
    let ended: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&ended);
    let subscriber = agent.clone();
    agent.subscribe(Arc::new(move |event, _signal| {
        let sink = Arc::clone(&sink);
        let subscriber = subscriber.clone();
        Box::pin(async move {
            if let AgentEvent::MessageUpdate { .. } = &event
                && let Some(id) = subscriber.response_id()
            {
                let ended_now = subscriber.end_response(id);
                sink.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(ended_now);
            }
        })
    }));
    agent.prompt(AgentPromptInput::text("hello")).await;
    assert_eq!(
        *ended
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![false]
    );
    let replies: Vec<StopReason> = agent
        .state()
        .messages()
        .iter()
        .filter_map(AgentMessage::as_assistant)
        .map(|message| message.stop_reason)
        .collect();
    assert_eq!(replies, vec![StopReason::Stop]);
}
fn aborted_tool_agent(execute: support::ToolExecuteFn) -> Arc<Agent> {
    let mut tool = support::result_tool("wait", maho_agent::AgentToolResult::text("unused"));
    tool.execute = execute;
    Arc::new(Agent::new(AgentOptions {
        initial_state: Some(PartialAgentState {
            model: Some(test_model()),
            tools: Some(vec![tool]),
            ..Default::default()
        }),
        stream_fn: Some(scripted_stream_fn(vec![
            assistant(
                vec![support::tool_call("call-1", "wait", serde_json::json!({}))],
                StopReason::ToolUse,
            ),
            assistant(vec![text_block("done")], StopReason::Stop),
        ])),
        ..Default::default()
    }))
}

/// The turn ends at once, and the tool that waits for its signal still gets to end its children.
#[tokio::test]
async fn aborted_tool_cleans_up_without_holding_the_turn() {
    let (started, mut starts) = tokio::sync::mpsc::channel(1);
    let (cleaned, mut cleanups) = tokio::sync::mpsc::channel(1);
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let agent = aborted_tool_agent(Arc::new(move |_, _, signal, _| {
        let (started, cleaned, gate) = (started.clone(), cleaned.clone(), gate.clone());
        Box::pin(async move {
            started.send(()).await.expect("started");
            signal.expect("signal").cancelled().await;
            gate.notified().await;
            cleaned.send(()).await.expect("cleaned");
            maho_agent::AgentToolResult::text("too late")
        })
    }));
    let runner = agent.clone();
    let turn = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("run")).await });
    let limit = std::time::Duration::from_secs(5);
    tokio::time::timeout(limit, starts.recv())
        .await
        .expect("tool started")
        .expect("start event");
    agent.abort(None);
    tokio::time::timeout(limit, turn)
        .await
        .expect("the turn does not wait for the cleanup")
        .expect("join");
    assert!(cleanups.try_recv().is_err());
    release.notify_one();
    tokio::time::timeout(limit, cleanups.recv())
        .await
        .expect("cleanup finished")
        .expect("cleanup event");
}

/// A tool that ignores the abort is dropped after a bounded time.
#[tokio::test(start_paused = true)]
async fn aborted_tool_that_ignores_its_signal_is_dropped() {
    let (started, mut starts) = tokio::sync::mpsc::channel(1);
    let (alive, mut dropped) = tokio::sync::mpsc::channel::<()>(1);
    let alive = std::sync::Mutex::new(Some(alive));
    let agent = aborted_tool_agent(Arc::new(move |_, _, _, _| {
        let started = started.clone();
        let alive = alive.lock().expect("alive").take();
        Box::pin(async move {
            let _alive = alive;
            started.send(()).await.expect("started");
            std::future::pending().await
        })
    }));
    let runner = agent.clone();
    let turn = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("run")).await });
    starts.recv().await.expect("start event");
    agent.abort(None);
    turn.await.expect("join");
    let end = tokio::time::timeout(std::time::Duration::from_secs(60), dropped.recv())
        .await
        .expect("tool dropped");
    assert!(end.is_none());
}
