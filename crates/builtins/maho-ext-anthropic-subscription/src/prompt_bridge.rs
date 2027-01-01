use crate::{
    content_blocks::{append_sdk_content_blocks, neutralize_tool_result_text},
    tools::map_pi_tool_name,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
pub fn content_to_text(
    content: &[Value],
    model: Option<&maho_ai::types::Model>,
    message: &Value,
    custom: &BTreeMap<String, String>,
) -> String {
    let same_model = model.is_some_and(|model| {
        message["provider"].as_str() == Some(model.provider.as_str())
            && message["api"].as_str() == Some(model.api.as_str())
            && message["model"].as_str() == Some(model.id.as_str())
    });
    content
        .iter()
        .filter(|block| block["type"] != "thinking" || same_model)
        .map(|block| match block["type"].as_str() {
            Some("text") => block["text"].as_str().unwrap_or_default().into(),
            Some("thinking") => block["thinking"].as_str().unwrap_or_default().into(),
            Some("toolCall") => format!(
                "Historical tool call (non-executable): {} args={}",
                map_pi_tool_name(block["name"].as_str().expect("tool name"), custom),
                block["arguments"]
            ),
            Some(kind) => format!("[{kind}]"),
            None => "[undefined]".into(),
        })
        .collect::<Vec<String>>()
        .join("\n")
}
pub const RESPOND_TO_USER_INSTRUCTION: &str = "The above is the conversation history so far, provided as context. Respond as the assistant to the user message below only. Never emit \"USER:\" or \"ASSISTANT:\" labels or continue the transcript.";
/// A replay that ends with tool results (a model switch or fallback mid-turn) has no new user message, so the
/// instruction must not call the last tool output a user message (senpi#2768).
pub const CONTINUE_TURN_INSTRUCTION: &str = "The above is the conversation history so far, provided as context. There is no new user message: the last entries are results of tool calls you made in your current turn, not anything the user sent. Continue that turn as the assistant. Never emit \"USER:\" or \"ASSISTANT:\" labels or continue the transcript.";
fn push_text(blocks: &mut Vec<Value>, text: impl Into<String>) {
    blocks.push(json!({"type":"text","text":text.into()}));
}
/// Text that closes the replayed history. Everything after it changes every turn, so it stays after the cache
/// breakpoint.
pub const CONVERSATION_HISTORY_CLOSER: &str = "\n</conversation_history>";
/// The current turn's tool images go after the history closer, past the cache breakpoint, so the history bytes stay
/// the same when the turn ends and these images are no longer sent (senpi#5275).
pub const CURRENT_TURN_IMAGES_OPENER: &str = "\n<current_turn_tool_images>\n";
pub const CURRENT_TURN_IMAGES_CLOSER: &str = "\n</current_turn_tool_images>";
pub fn build_prompt_blocks(
    messages: &[Value],
    custom: &BTreeMap<String, String>,
    tool_watch_note: Option<&str>,
) -> Vec<Value> {
    build_prompt_blocks_with(messages, custom, tool_watch_note, None, None)
}
/// senpi `markCacheBreakpoint`: Claude Code drops a breakpoint set on an image, so the last text block of the history
/// carries it.
fn mark_cache_breakpoint(
    blocks: &mut [Value],
    history_start: usize,
    ttl: crate::prompt_cache_ttl::PromptCacheTtl,
) {
    if let Some(block) = blocks[history_start..]
        .iter_mut()
        .rev()
        .find(|block| block["type"] == "text")
    {
        block["cache_control"] = json!({"type":"ephemeral","ttl":ttl.as_str()});
    }
}
/// Joins neighbouring text blocks from `from` on. The API finds an earlier cache entry only within 20 blocks before a
/// breakpoint, so the results of one wide tool turn may not each add blocks of their own (senpi#2988).
fn join_text_blocks(blocks: &mut Vec<Value>, from: usize) {
    for index in (from + 1..blocks.len()).rev() {
        let (head, tail) = blocks.split_at_mut(index);
        let (Some(Value::String(previous)), Some(text)) =
            (head[index - 1].get_mut("text"), tail[0]["text"].as_str())
        else {
            continue;
        };
        previous.push_str(text);
        blocks.remove(index);
    }
}
/// [`build_prompt_blocks`] with senpi `PromptBlockOptions.cacheBreakpoint`: the last history text block becomes a
/// prompt-cache breakpoint with the lifetime Claude Code is pinned to. History only grows by appending, so the next
/// rebuilt prompt reads it from cache (senpi#2982). Only for one-shot queries.
/// `model` is senpi `PromptBlockOptions.model`: flat history bypasses the native message transform, so only
/// thinking replayed from this model is kept (senpi cbd02d435f).
pub fn build_prompt_blocks_with(
    messages: &[Value],
    custom: &BTreeMap<String, String>,
    tool_watch_note: Option<&str>,
    cache_breakpoint: Option<crate::prompt_cache_ttl::PromptCacheTtl>,
    model: Option<&maho_ai::types::Model>,
) -> Vec<Value> {
    let mut blocks = Vec::new();
    let (history, new_turn) = messages.split_at(crate::new_turn::history_length(
        messages
            .iter()
            .map(|message| message["role"].as_str().expect("message role")),
    ));
    let continues_turn =
        new_turn.is_empty() && history.last().is_some_and(|m| m["role"] == "toolResult");
    let replayed_images =
        crate::cold_seed_images::replay_history_images(history, custom, continues_turn);
    if !history.is_empty() {
        let history_start = blocks.len();
        push_text(&mut blocks, "<conversation_history>\n");
        let mut previous = false;
        let mut after_tool_result = false;
        for (message_index, message) in history.iter().enumerate() {
            let role = message["role"].as_str().expect("message role");
            let continues_tool_results = after_tool_result;
            after_tool_result = role == "toolResult";
            if role == "configurationUpdate" || role == "system" {
                continue;
            }
            if role == "assistant" {
                let text = content_to_text(
                    message["content"].as_array().expect("assistant content"),
                    model,
                    message,
                    custom,
                );
                // An assistant turn with nothing left to show (for example only another model's
                // thinking) leaves no empty label in the history (senpi#8914).
                if text.is_empty() {
                    continue;
                }
                push_text(
                    &mut blocks,
                    format!("{}ASSISTANT:\n", if previous { "\n\n" } else { "" }),
                );
                previous = true;
                push_text(&mut blocks, text);
                continue;
            }
            let label = match role {
                "user" => "USER:".into(),
                _ => format!(
                    "TOOL RESULT (historical {}, id={}):",
                    map_pi_tool_name(message["toolName"].as_str().expect("tool name"), custom),
                    message["toolCallId"].as_str().expect("tool id")
                ),
            };
            push_text(
                &mut blocks,
                format!("{}{label}\n", if previous { "\n\n" } else { "" }),
            );
            previous = true;
            {
                let content_start = blocks.len();
                if !append_sdk_content_blocks(
                    &mut blocks,
                    replayed_images
                        .history
                        .get(&message_index)
                        .unwrap_or(&message["content"]),
                ) {
                    push_text(&mut blocks, "(see attached image)");
                }
                if role != "user" {
                    neutralize_tool_result_text(&mut blocks, content_start);
                    // The label sits right before the content; the previous result's text right before the label.
                    let label = content_start - 1;
                    join_text_blocks(&mut blocks, label - usize::from(continues_tool_results));
                }
            }
        }
        if let Some(ttl) = cache_breakpoint {
            mark_cache_breakpoint(&mut blocks, history_start, ttl);
        }
        push_text(&mut blocks, CONVERSATION_HISTORY_CLOSER);
        if !replayed_images.current_turn.is_empty() {
            push_text(&mut blocks, CURRENT_TURN_IMAGES_OPENER);
            append_sdk_content_blocks(&mut blocks, &Value::Array(replayed_images.current_turn));
            push_text(&mut blocks, CURRENT_TURN_IMAGES_CLOSER);
        }
    }
    if let Some(note) = tool_watch_note.map(str::trim).filter(|s| !s.is_empty()) {
        push_text(&mut blocks, "<recovered_tool_results>\n");
        push_text(&mut blocks, note);
        push_text(&mut blocks, "\n</recovered_tool_results>");
    }
    // Both sentences speak of what stands above them; a first message has nothing above it.
    if !blocks.is_empty() {
        push_text(
            &mut blocks,
            if continues_turn {
                CONTINUE_TURN_INSTRUCTION
            } else {
                RESPOND_TO_USER_INSTRUCTION
            },
        );
    }
    for user in new_turn.iter().filter(|message| message["role"] == "user") {
        if !append_sdk_content_blocks(&mut blocks, &user["content"]) {
            push_text(&mut blocks, "(see attached image)");
        }
    }
    blocks
}
pub fn prompt_message(blocks: Vec<Value>) -> Value {
    json!({"type":"user","message":{"role":"user","content":blocks},"parent_tool_use_id":null,"session_id":"prompt"})
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_shot_history_carries_a_cache_breakpoint_before_the_closer() {
        let messages = [
            json!({"role":"user","content":"earlier"}),
            json!({"role":"assistant","content":[{"type":"text","text":"answer"}]}),
            json!({"role":"user","content":"now"}),
        ];
        let blocks = build_prompt_blocks_with(
            &messages,
            &BTreeMap::new(),
            None,
            Some(crate::prompt_cache_ttl::PromptCacheTtl::OneHour),
            None,
        );
        let closer = blocks
            .iter()
            .position(|block| block["text"] == CONVERSATION_HISTORY_CLOSER)
            .expect("closer");
        let marked: Vec<_> = blocks
            .iter()
            .enumerate()
            .filter(|(_, block)| block.get("cache_control").is_some())
            .map(|(index, _)| index)
            .collect();
        assert_eq!(marked, [closer - 1]);
        assert_eq!(
            blocks[closer - 1]["cache_control"],
            json!({"type":"ephemeral","ttl":"1h"})
        );
        assert!(
            build_prompt_blocks(&messages, &BTreeMap::new(), None)
                .iter()
                .all(|block| block.get("cache_control").is_none())
        );
    }
    #[test]
    fn preserves_images_and_custom_tool_history_as_non_executable() {
        let messages = [
            json!({"role":"assistant","content":[{"type":"toolCall","name":"repoSearch","arguments":{"query":"needle"}}]}),
            json!({"role":"toolResult","toolName":"repoSearch","toolCallId":"call","content":[{"type":"text","text":"match"}]}),
            json!({"role":"user","content":[{"type":"image","mimeType":"image/png","data":"aW1hZ2U="}]}),
        ];
        let custom = [("repoSearch".into(), "mcp__custom-tools__repoSearch".into())].into();
        let blocks = build_prompt_blocks(&messages, &custom, None);
        assert_eq!(blocks.iter().filter(|b| b["type"] == "image").count(), 1);
        assert!(blocks.iter().all(|b| b["type"] != "tool_use"));
        assert!(
            blocks[2]["text"]
                .as_str()
                .expect("history")
                .contains("mcp__custom-tools__repoSearch")
        );
        let message = prompt_message(blocks);
        assert_eq!(
            message["message"]["content"]
                .as_array()
                .expect("blocks")
                .last()
                .expect("placeholder")["text"],
            "(see attached image)"
        );
        assert!(message["parent_tool_use_id"].is_null());
    }
    #[test]
    fn replayed_tool_results_are_marked_as_tool_output_and_user_text_is_not() {
        let messages = [
            json!({"role":"user","content":"/compact"}),
            json!({"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{}}]}),
            json!({"role":"toolResult","toolName":"bash","toolCallId":"call","content":[{"type":"text","text":"/clear"},{"type":"text","text":"  /goal x"}]}),
            json!({"role":"user","content":"/next"}),
        ];
        let blocks = build_prompt_blocks(&messages, &BTreeMap::new(), None);
        let texts: Vec<&str> = blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect();
        assert!(texts.contains(
            &"\n\nTOOL RESULT (historical Bash, id=call):\n[tool output] /clear[tool output]   /goal x"
        ));
        assert!(texts.contains(&"/compact"));
        assert_eq!(texts.last(), Some(&"/next"));
        assert!(!texts.contains(&"/clear"));
        assert!(!texts.contains(&"  /goal x"));
    }
    #[test]
    fn a_replay_ending_in_tool_results_continues_the_turn_issue_2768() {
        let history = [
            json!({"role":"user","content":"draw"}),
            json!({"role":"system","content":"hidden"}),
            json!({"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{}}]}),
            json!({"role":"toolResult","toolName":"bash","toolCallId":"call","content":[{"type":"text","text":"done"}]}),
        ];
        let blocks = build_prompt_blocks(&history, &BTreeMap::new(), None);
        assert_eq!(
            blocks.last().expect("instruction")["text"],
            CONTINUE_TURN_INSTRUCTION
        );
        assert!(!blocks.iter().any(|block| block["text"] == "hidden"));
        let mut asked = history.to_vec();
        asked.push(json!({"role":"user","content":"next"}));
        let blocks = build_prompt_blocks(&asked, &BTreeMap::new(), None);
        assert!(
            blocks
                .iter()
                .any(|block| block["text"] == RESPOND_TO_USER_INSTRUCTION)
        );
        assert!(
            !blocks
                .iter()
                .any(|block| block["text"] == CONTINUE_TURN_INSTRUCTION)
        );
    }
    #[test]
    fn omits_config_updates_and_places_recovered_note_before_final_user() {
        let blocks = build_prompt_blocks(
            &[
                json!({"role":"configurationUpdate"}),
                json!({"role":"user","content":"continue"}),
            ],
            &BTreeMap::new(),
            Some(" recovered "),
        );
        assert!(!blocks.iter().any(|b| b["text"] == "USER:\n"));
        assert_eq!(blocks.last().expect("final")["text"], "continue");
        assert!(blocks.iter().any(|b| b["text"] == "recovered"));
    }

    #[test]
    fn every_user_message_after_the_last_answer_is_sent_as_the_new_turn() {
        let user = |text: &str| json!({"role":"user","content":text});
        let texts = |messages: &[Value]| -> Vec<String> {
            build_prompt_blocks(messages, &BTreeMap::new(), None)
                .iter()
                .map(|block| block["text"].as_str().expect("text").to_owned())
                .collect()
        };
        // A first turn has nothing above it, so neither history nor the sentence about it is sent.
        assert_eq!(
            texts(&[user("environment"), user("request"), user("reminder")]),
            ["environment", "request", "reminder"]
        );
        let sent = texts(&[
            user("first"),
            json!({"role":"assistant","content":[{"type":"text","text":"answer"}]}),
            user("request"),
            user("reminder"),
        ]);
        let closer = sent
            .iter()
            .position(|text| text == CONVERSATION_HISTORY_CLOSER)
            .expect("closer");
        assert_eq!(
            sent[closer + 1..],
            [RESPOND_TO_USER_INSTRUCTION, "request", "reminder"]
        );
    }

    #[test]
    fn a_wide_tool_turn_stays_within_the_cache_lookback_issue_2988() {
        let one_hour = Some(crate::prompt_cache_ttl::PromptCacheTtl::OneHour);
        let build = |messages: &[Value]| {
            build_prompt_blocks_with(messages, &BTreeMap::new(), None, one_hour, None)
        };
        let breakpoint = |blocks: &[Value]| {
            blocks
                .iter()
                .rposition(|block| block.get("cache_control").is_some())
                .expect("cache breakpoint")
        };
        let mut transcript = vec![json!({"role":"user","content":"Read them all"})];
        transcript.extend(shot_call("warm-up", SHOTS[0]));
        let before = build(&transcript);
        for calls in [1, 10, 60] {
            let ids: Vec<String> = (0..calls).map(|n| format!("read-{n}")).collect();
            let mut wide = transcript.clone();
            wide.push(json!({"role":"assistant","content":ids.iter().map(|id| json!({"type":"toolCall","id":id,"name":"read","arguments":{}})).collect::<Vec<_>>()}));
            wide.extend(ids.iter().map(|id| json!({"role":"toolResult","toolCallId":id,"toolName":"read","content":[{"type":"text","text":format!("contents of {id}")}]})));
            let after = build(&wide);
            assert!(first_divergence(&before, &after) > breakpoint(&before));
            assert!(breakpoint(&after) - breakpoint(&before) <= 20, "{calls}");
            let text: String = after
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect();
            for id in &ids {
                assert!(text.contains(&format!(
                    "TOOL RESULT (historical Read, id={id}):\n[tool output] contents of {id}"
                )));
            }
        }
    }

    const SHOTS: [&str; 6] = [
        "c2hvdDE=", "c2hvdDI=", "c2hvdDM=", "c2hvdDQ=", "c2hvdDU=", "c2hvdDY=",
    ];

    fn shot_call(id: &str, data: &str) -> [Value; 2] {
        [
            json!({"role":"assistant","content":[{"type":"toolCall","id":id,"name":"read","arguments":{"path":"shot.png"}}]}),
            json!({"role":"toolResult","toolCallId":id,"toolName":"read","content":[{"type":"image","mimeType":"image/png","data":data}]}),
        ]
    }

    fn without_cache_marker(block: &Value) -> Value {
        let mut block = block.clone();
        if let Some(object) = block.as_object_mut() {
            object.remove("cache_control");
        }
        block
    }

    fn first_divergence(left: &[Value], right: &[Value]) -> usize {
        left.iter()
            .zip(right)
            .position(|(a, b)| without_cache_marker(a) != without_cache_marker(b))
            .unwrap_or_else(|| left.len().min(right.len()))
    }

    /// The senpi#5275 sequence with resume off: every request of an image-heavy tool turn is a rebuilt one-shot prompt,
    /// then the turn ends and a user-role message (a background completion) starts the next request.
    fn closing_a_tool_turn_keeps_the_cached_history(
        opening_user_message: Value,
        screenshots: usize,
    ) {
        let one_hour = Some(crate::prompt_cache_ttl::PromptCacheTtl::OneHour);
        let mut transcript = vec![opening_user_message];
        for (n, data) in SHOTS.iter().take(screenshots).enumerate() {
            transcript.extend(shot_call(&format!("shot-{}", n + 1), data));
        }
        let last = build_prompt_blocks_with(&transcript, &BTreeMap::new(), None, one_hour, None);
        let breakpoint = last
            .iter()
            .rposition(|block| block.get("cache_control").is_some())
            .expect("cache breakpoint");
        let mut closed = transcript;
        closed.push(json!({"role":"assistant","content":[{"type":"text","text":"QA done: every screen matches."}]}));
        closed.push(json!({"role":"user","content":"Background task finished: build succeeded."}));
        let next = build_prompt_blocks_with(&closed, &BTreeMap::new(), None, one_hour, None);
        assert!(first_divergence(&last, &next) > breakpoint);
    }

    #[test]
    fn a_turn_that_ends_after_tool_screenshots_rewrites_none_of_the_history_the_last_request_cached()
     {
        closing_a_tool_turn_keeps_the_cached_history(
            json!({"role":"user","content":"Run the UI QA"}),
            5,
        );
    }

    #[test]
    fn a_turn_the_user_opened_with_an_upload_keeps_that_uploads_history_bytes_when_it_closes() {
        closing_a_tool_turn_keeps_the_cached_history(
            json!({"role":"user","content":[{"type":"text","text":"Run the UI QA against this mockup"},{"type":"image","mimeType":"image/png","data":"c2hvdDA="}]}),
            1,
        );
    }

    #[test]
    fn current_turn_tool_images_follow_the_history_closer_while_the_turn_is_in_progress() {
        let mut transcript = vec![json!({"role":"user","content":"Run the UI QA"})];
        transcript.extend(shot_call("shot-1", SHOTS[0]));
        let blocks = build_prompt_blocks(&transcript, &BTreeMap::new(), None);
        let closer = blocks
            .iter()
            .position(|block| block["text"] == CONVERSATION_HISTORY_CLOSER)
            .expect("closer");
        assert_eq!(blocks[closer + 1]["text"], CURRENT_TURN_IMAGES_OPENER);
        assert_eq!(blocks[closer + 3]["type"], "image");
        assert_eq!(blocks[closer + 4]["text"], CURRENT_TURN_IMAGES_CLOSER);
        assert!(
            blocks[..closer]
                .iter()
                .all(|block| block["type"] != "image")
        );
    }

    #[test]
    fn excludes_foreign_thinking_from_the_flat_fallback() {
        let model: maho_ai::types::Model = serde_json::from_value(json!({
            "id": "claude-sonnet-4-5",
            "name": "Claude Sonnet 4.5",
            "api": "anthropic-messages",
            "provider": "anthropic",
            "baseUrl": "",
            "reasoning": true,
            "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 200000,
            "maxTokens": 8192
        }))
        .expect("model");
        let messages = [
            json!({"role":"user","content":"draw"}),
            json!({"role":"assistant","provider":"openai","api":"openai-completions","model":"other",
                "content":[{"type":"thinking","thinking":"Plan from another model."},{"type":"text","text":"I will read it."}]}),
            json!({"role":"assistant","provider":"anthropic","api":"anthropic-messages","model":"claude-sonnet-4-5",
                "content":[{"type":"thinking","thinking":"Own plan."},{"type":"text","text":"The screenshot shows a login form."}]}),
            json!({"role":"user","content":"next"}),
        ];
        let blocks =
            build_prompt_blocks_with(&messages, &BTreeMap::new(), None, None, Some(&model));
        let text: String = blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect();
        assert!(!text.contains("Plan from another model."));
        assert!(text.contains("I will read it."));
        assert!(text.contains("Own plan."));
        assert!(text.contains("The screenshot shows a login form."));
    }

    #[test]
    fn keeps_thinking_only_when_the_model_and_route_match() {
        let model: maho_ai::types::Model = serde_json::from_value(json!({
            "id": "claude-sonnet-4-5",
            "name": "Claude Sonnet 4.5",
            "api": "anthropic-messages",
            "provider": "anthropic",
            "baseUrl": "",
            "reasoning": true,
            "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 200000,
            "maxTokens": 8192
        }))
        .expect("model");
        let history = |provider: &str, api: &str| {
            [
                json!({"role":"user","content":"go"}),
                json!({"role":"assistant","provider":provider,"api":api,"model":"claude-sonnet-4-5",
                    "content":[{"type":"thinking","thinking":"Own plan."},{"type":"text","text":"answer"}]}),
                json!({"role":"user","content":"next"}),
            ]
        };
        let flat_text = |messages: &[Value], model: Option<&maho_ai::types::Model>| -> String {
            build_prompt_blocks_with(messages, &BTreeMap::new(), None, None, model)
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect()
        };
        let matching = history("anthropic", "anthropic-messages");
        assert!(flat_text(&matching, Some(&model)).contains("Own plan."));
        assert!(!flat_text(&matching, None).contains("Own plan."));
        assert!(flat_text(&matching, None).contains("answer"));
        let other_provider = history("other", "anthropic-messages");
        assert!(!flat_text(&other_provider, Some(&model)).contains("Own plan."));
        let other_api = history("anthropic", "anthropic-other");
        assert!(!flat_text(&other_api, Some(&model)).contains("Own plan."));
    }

    #[test]
    fn a_turn_with_nothing_left_to_show_leaves_no_empty_assistant_label() {
        let model: maho_ai::types::Model = serde_json::from_value(json!({
            "id": "claude-sonnet-4-5",
            "name": "Claude Sonnet 4.5",
            "api": "anthropic-messages",
            "provider": "anthropic",
            "baseUrl": "",
            "reasoning": true,
            "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 200000,
            "maxTokens": 8192
        }))
        .expect("model");
        let messages = [
            json!({"role":"user","content":"go"}),
            json!({"role":"assistant","provider":"openai","api":"openai-completions","model":"other",
                "content":[{"type":"thinking","thinking":"Plan from another model."}]}),
            json!({"role":"assistant","provider":"anthropic","api":"anthropic-messages","model":"claude-sonnet-4-5",
                "content":[{"type":"text","text":"answer"}]}),
            json!({"role":"user","content":"next"}),
        ];
        let blocks =
            build_prompt_blocks_with(&messages, &BTreeMap::new(), None, None, Some(&model));
        let text: String = blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect();
        assert!(!text.contains("Plan from another model."));
        assert_eq!(
            text.lines().filter(|line| *line == "ASSISTANT:").count(),
            1,
            "{text}"
        );
        assert!(text.contains("ASSISTANT:\nanswer"));
    }
}
