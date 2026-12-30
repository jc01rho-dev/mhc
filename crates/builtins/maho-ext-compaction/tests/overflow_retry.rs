use maho_ext_compaction::overflow_retry::*;
use maho_ext_compaction::speculative::halve_summarization_input;
use serde_json::json;
#[test]
fn retry_attempts_and_elapsed_budget_are_bounded() {
    assert!(allow_overflow_retry(2, 239999.0));
    assert!(!allow_overflow_retry(3, 0.0));
    assert!(!allow_overflow_retry(0, 240000.0));
}
#[test]
fn history_budget_leaves_prompt_room_and_floor() {
    assert_eq!(summarization_history_budget(8000, 1000), 3800);
    assert_eq!(summarization_history_budget(100, 1000), 256);
}
#[test]
fn old_tool_pairs_are_removed_together() {
    let messages = [
        json!({"role":"assistant","content":[{"type":"toolCall","id":"old","name":"bash","arguments":{}}]}),
        json!({"role":"toolResult","toolCallId":"old","content":[{"type":"text","text":"x".repeat(4000)}]}),
        json!({"role":"user","content":"latest"}),
    ];
    let pruned = prune_old_messages_to_budget(&messages, 10);
    assert_eq!(pruned, vec![messages[2].clone()]);
}
#[test]
fn last_user_and_current_turn_are_preserved() {
    let messages = [
        json!({"role":"user","content":"x".repeat(4000)}),
        json!({"role":"assistant","content":[{"type":"text","text":"y".repeat(4000)}]}),
    ];
    assert_eq!(prune_old_messages_to_budget(&messages, 1), messages);
}
#[test]
fn oversized_input_is_presized() {
    let messages:Vec<_>=(0..40).map(|index|json!({"role":"assistant","content":[{"type":"text","text":format!("history-{index} {}","x".repeat(1200))}]})).collect();
    let bounded = bound_summarization_input(&messages, 8000, 100);
    assert!(estimate_total_tokens(&bounded) <= 4700);
    assert!(bounded.len() < messages.len());
}
/// senpi#9716: results that are too large together are shortened from the oldest, the newest
/// stays whole, and none is missing.
#[test]
fn the_oldest_tool_results_are_shortened_first_and_none_is_missing() {
    let steps = ["a", "b", "c", "d", "e"];
    let mut messages = vec![json!({"role":"user","content":"read every part"})];
    for (index, step) in steps.iter().enumerate() {
        messages.push(json!({"role":"assistant","content":[{"type":"toolCall","id":step,"name":"bash","arguments":{}}],"timestamp": index * 2 + 1}));
        messages.push(json!({"role":"toolResult","toolCallId":step,"content":[{"type":"text","text":format!("<{step}>{}", format!("{step}-word ").repeat(1700))}],"isError":false}));
    }
    let target = summarization_history_budget(20_000, 0);
    let shortened =
        maho_ext_compaction::emergency_prune::shorten_oldest_tool_results(&messages, target);
    let text = serde_json::to_string(&shortened).expect("json");
    for step in steps {
        assert!(text.contains(&format!("<{step}>")), "{step} is missing");
    }
    assert!(
        text.contains(&format!("<e>{}", "e-word ".repeat(1700))),
        "the newest stays whole"
    );
    assert!(
        !text.contains(&"a-word ".repeat(1500)),
        "the oldest is shortened"
    );
    assert_eq!(shortened.len(), messages.len());
}

/// The second stage replaces what the first stage left with the marker alone.
#[test]
fn results_whose_head_and_tail_still_do_not_fit_keep_only_the_marker() {
    let mut messages = vec![json!({"role":"user","content":"read every part"})];
    for index in 0..30 {
        messages.push(json!({"role":"assistant","content":[{"type":"toolCall","id":format!("call-{index}"),"name":"bash","arguments":{}}]}));
        messages.push(json!({"role":"toolResult","toolCallId":format!("call-{index}"),"content":[{"type":"text","text":format!("<out{index}>{}","word ".repeat(1400))}],"isError":false}));
    }
    let shortened =
        maho_ext_compaction::emergency_prune::shorten_oldest_tool_results(&messages, 50);
    let text = shortened[2]["content"][0]["text"].as_str().expect("text");
    assert!(text.starts_with("<truncated:"), "{text:.40}");
    assert!(!text.contains("word"));
    assert_eq!(shortened.len(), messages.len());
}

/// The last user turn is what the input is cut back to, so its results stay whole while dropping
/// the older messages can cover the excess.
#[test]
fn results_from_the_last_user_turn_stay_whole_when_dropping_old_messages_suffices() {
    let messages = [
        json!({"role":"user","content":"first"}),
        json!({"role":"assistant","content":[{"type":"text","text":"p".repeat(60_000)}]}),
        json!({"role":"user","content":"x".repeat(4000)}),
        json!({"role":"assistant","content":[{"type":"toolCall","id":"new","name":"bash","arguments":{}}]}),
        json!({"role":"toolResult","toolCallId":"new","content":[{"type":"text","text":"new ".repeat(1400)}],"isError":false}),
    ];
    let target = 12_000;
    assert!(estimate_total_tokens(&messages) > target);
    let shortened =
        maho_ext_compaction::emergency_prune::shorten_oldest_tool_results(&messages, target);
    assert_eq!(
        shortened.last(),
        messages.last(),
        "a result the input keeps is not cut"
    );

    // The same holds when the input ends on a user message and the one result sits before it.
    let ending_on_user = [
        json!({"role":"user","content":"first"}),
        json!({"role":"assistant","content":[{"type":"text","text":"p".repeat(60_000)}]}),
        json!({"role":"assistant","content":[{"type":"toolCall","id":"new","name":"bash","arguments":{}}]}),
        json!({"role":"toolResult","toolCallId":"new","content":[{"type":"text","text":"new ".repeat(1400)}],"isError":false}),
        json!({"role":"user","content":"continue"}),
    ];
    assert!(estimate_total_tokens(&ending_on_user) > target);
    let shortened =
        maho_ext_compaction::emergency_prune::shorten_oldest_tool_results(&ending_on_user, target);
    assert_eq!(
        shortened[3], ending_on_user[3],
        "the only result is not cut when an old message covers the excess"
    );
}

/// The retry shortens tool results when that reaches half, and drops whole messages when it does
/// not, without halving the already shortened input again.
#[test]
fn retry_shortens_results_before_dropping_messages() {
    let mut messages = vec![json!({"role":"user","content":"read every part"})];
    for index in 0..6 {
        messages.push(json!({"role":"assistant","content":[{"type":"toolCall","id":format!("call-{index}"),"name":"bash","arguments":{}}]}));
        messages.push(json!({"role":"toolResult","toolCallId":format!("call-{index}"),"content":[{"type":"text","text":format!("<out{index}>{}","word ".repeat(1700))}],"isError":false}));
    }
    let half = estimate_total_tokens(&messages) / 2;
    let shortened = halve_summarization_input(&messages, 200_000, 0).expect("retry input");
    assert_eq!(shortened.len(), messages.len(), "no message is dropped");
    let tokens = estimate_total_tokens(&shortened);
    assert!(tokens <= half, "{tokens} <= {half}");
    assert!(
        tokens * 2 > half,
        "the input is not halved twice: {tokens} of {half}"
    );

    let text_heavy = vec![
        json!({"role":"user","content":"x".repeat(400_000)}),
        json!({"role":"assistant","content":[{"type":"text","text":"y".repeat(40_000)}]}),
        json!({"role":"assistant","content":[{"type":"text","text":"z".repeat(40_000)}]}),
    ];
    let dropped = halve_summarization_input(&text_heavy, 200_000, 0).expect("retry input");
    assert!(
        dropped.len() < text_heavy.len(),
        "whole messages go when shortening cannot help"
    );

    // A lone result after one user message: the text alone is over half, so shortening cannot
    // reach the target, and the retry drops whole messages from the original input instead.
    let one_result = [
        json!({"role":"user","content":"first"}),
        json!({"role":"assistant","content":[{"type":"text","text":"p".repeat(60_000)}]}),
        json!({"role":"assistant","content":[{"type":"toolCall","id":"new","name":"bash","arguments":{}}]}),
        json!({"role":"toolResult","toolCallId":"new","content":[{"type":"text","text":"new ".repeat(1400)}],"isError":false}),
    ];
    let retried = halve_summarization_input(&one_result, 200_000, 0).expect("retry input");
    assert!(retried.len() < one_result.len());
    for message in &retried {
        if message["role"] == "toolResult" {
            assert!(
                one_result.contains(message),
                "a result that survives the retry keeps its body"
            );
        }
    }
}

#[test]
fn retry_shrinks_geometrically() {
    let messages: Vec<_> = (0..40)
        .map(|_| json!({"role":"assistant","content":[{"type":"text","text":"x".repeat(1200)}]}))
        .collect();
    let bounded = bound_summarization_input(&messages, 8000, 100);
    let shrunk =
        shrink_summarization_input_for_overflow_retry(&bounded, 8000, 100).expect("shrink");
    assert!(shrunk.len() <= bounded.len().div_ceil(2));
}
#[test]
fn unprunable_current_turn_still_changes_retry() {
    let messages = [
        json!({"role":"user","content":"latest"}),
        json!({"role":"assistant","content":[{"type":"text","text":"answer"}]}),
    ];
    assert_eq!(
        shrink_summarization_input_for_overflow_retry(&messages, 8000, 0),
        Some(vec![messages[0].clone()])
    );
}
#[test]
fn one_message_cannot_shrink() {
    assert!(
        shrink_summarization_input_for_overflow_retry(
            &[json!({"role":"user","content":"only"})],
            8000,
            0
        )
        .is_none()
    );
}
#[test]
fn cjk_density_is_charged_in_wire_fields() {
    let ascii = json!({"role":"user","content":"x".repeat(100)});
    let cjk = json!({"role":"user","content":"\u{ac00}".repeat(100)});
    assert_eq!(estimate_total_tokens(&[ascii]), 25);
    assert_eq!(estimate_total_tokens(&[cjk]), 75);
}
// senpi#9336: several old tool groups leave in one forward pass, keeping later ones until needed.
#[test]
fn several_old_tool_pairs_are_removed_in_one_pass() {
    let messages = [
        json!({"role":"assistant","content":[{"type":"toolCall","id":"one","name":"bash","arguments":{}}]}),
        json!({"role":"toolResult","toolCallId":"one","content":[{"type":"text","text":"a".repeat(4000)}]}),
        json!({"role":"assistant","content":[{"type":"toolCall","id":"two","name":"bash","arguments":{}}]}),
        json!({"role":"toolResult","toolCallId":"two","content":[{"type":"text","text":"b".repeat(4000)}]}),
        json!({"role":"user","content":"latest"}),
    ];
    let total = estimate_total_tokens(&messages);
    let first_pair = estimate_total_tokens(&messages[..2]);
    let kept = prune_old_messages_to_budget(&messages, total - first_pair);
    assert_eq!(kept, messages[2..].to_vec());
    let all_gone = prune_old_messages_to_budget(&messages, 10);
    assert_eq!(all_gone, vec![messages[4].clone()]);
}
// senpi#9336: an image block's base64 `data` is not scanned for CJK density.
#[test]
fn image_block_data_does_not_pay_the_cjk_surcharge() {
    let ascii_data = json!({"role":"user","content":[{"type":"image","data":"x".repeat(4000),"mimeType":"image/png"},{"type":"text","text":"hi"}]});
    let cjk_data = json!({"role":"user","content":[{"type":"image","data":"\u{ac00}".repeat(4000),"mimeType":"image/png"},{"type":"text","text":"hi"}]});
    assert_eq!(
        estimate_total_tokens(&[ascii_data]),
        estimate_total_tokens(&[cjk_data])
    );
}
