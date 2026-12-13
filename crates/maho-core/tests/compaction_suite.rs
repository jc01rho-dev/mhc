use maho_core::compaction::compaction::{
    cjk_extra_chars, estimate_cut_point_tokens, estimate_tokens, find_cut_point,
};
use maho_core::compaction::compaction_execution::{
    failed_compaction_latches_admission, is_non_latching_rejection_cause,
    should_exclude_from_provider_fallback,
};
use maho_core::compaction::lifecycle::{
    BeginCompactionOperation, CompactionFinishStatus, CompactionLifecycleState, CompactionStage,
    FinishCompactionOperation, begin_compaction_operation, finish_compaction_operation,
    initial_compaction_lifecycle_state,
};
use maho_core::compaction::overflow_retry::bound_summarization_input;
use maho_core::compaction::summarization_input_text::serialize_summarization_input;
use maho_core::compaction::utils::truncate_utf8_at_char_boundary;
use serde_json::{Value, json};

fn message_entry(id: &str, parent_id: Option<&str>, role: &str, text: &str) -> Value {
    let content = if role == "assistant" {
        json!([{ "type": "text", "text": text }])
    } else {
        json!(text)
    };
    json!({
        "type": "message",
        "id": id,
        "parentId": parent_id,
        "timestamp": "2026-11-19T00:00:00.000Z",
        "message": {
            "role": role,
            "content": content,
            "timestamp": 1
        }
    })
}

#[test]
fn cjk_and_korean_cut_point_budget_weights_dense_text_and_cuts_recent_turn() {
    let korean_turn = "가나다라마바사아자차카타파하".repeat(20);
    let msg = json!({
        "role": "user",
        "content": korean_turn,
    });
    let base = estimate_tokens(&msg);
    let weighted = estimate_cut_point_tokens(&msg);
    assert!(
        cjk_extra_chars(&korean_turn) >= korean_turn.chars().count() * 2,
        "each Korean syllable adds 2 extra UTF-16 char weights"
    );
    assert!(
        weighted > base * 2,
        "CJK cut-point token estimate ({weighted}) must exceed 2x base chars/4 estimate ({base})"
    );

    let entries = vec![
        message_entry("e1", None, "user", "first turn question"),
        message_entry("e2", Some("e1"), "assistant", "first turn answer"),
        message_entry("e3", Some("e2"), "user", &korean_turn),
        message_entry("e4", Some("e3"), "assistant", &korean_turn),
    ];
    let budget = (base as i64) * 3;
    let cut = find_cut_point(&entries, 0, entries.len(), budget);
    assert!(
        cut.first_kept_entry_index >= 2,
        "CJK turn must fill the keep budget and advance cut index past 0 (got {})",
        cut.first_kept_entry_index
    );
}

fn user_text(text: &str) -> Value {
    json!({ "role": "user", "content": text, "timestamp": 0 })
}

fn assistant_text(text: &str) -> Value {
    json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": text }],
        "api": "faux",
        "provider": "faux",
        "model": "faux",
        "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } },
        "stopReason": "stop",
        "timestamp": 0,
    })
}

#[test]
fn each_omitted_gap_is_marked_where_it_is() {
    let request = user_text(&format!("the request {}", "q".repeat(200_000)));
    let cut = bound_summarization_input(std::slice::from_ref(&request), 8000, 100);
    assert_eq!(cut.len(), 1, "the bound keeps the cut request");
    let tail = assistant_text("last step");
    let source = vec![
        user_text("old question"),
        assistant_text("old answer"),
        request,
        assistant_text("first step"),
        assistant_text("second step"),
        tail.clone(),
    ];
    let kept = vec![cut[0].clone(), tail];
    let text = serialize_summarization_input(&source, &kept);
    assert!(
        text.starts_with("<omitted-history messages=\"2\" />"),
        "first gap: {text:.120}"
    );
    assert!(
        text.contains("[User]: the request q"),
        "cut request follows its gap: {text:.200}"
    );
    assert!(
        text.contains("\n\n<omitted-history messages=\"2\" />\n\n[Assistant]: last step"),
        "second gap: {text:.200}"
    );
    assert!(text.ends_with("[Assistant]: last step"));
}

#[test]
fn zero_keep_budget_cuts_at_the_newest_cut_point() {
    // A failed (weightless) assistant turn must not pull the cut back when nothing is kept.
    let entries = vec![
        message_entry("e1", None, "user", "first question"),
        message_entry("e2", Some("e1"), "assistant", "first answer"),
        message_entry("e3", Some("e2"), "user", "second question"),
        {
            let mut failed = message_entry("e4", Some("e3"), "assistant", "");
            failed["message"]["stopReason"] = json!("error");
            failed
        },
    ];
    let cut = find_cut_point(&entries, 0, entries.len(), 0);
    assert_eq!(
        cut.first_kept_entry_index, 3,
        "keeping nothing cuts at the newest cut point, the failed attempt itself"
    );
    assert!(
        cut.is_split_turn,
        "the turn it interrupts is split, not pulled into the kept window"
    );
    assert_eq!(cut.turn_start_index, 2);

    // With a positive budget the weightless failed turn still does not count, so the walk reaches
    // the turn start before it.
    let kept = find_cut_point(&entries, 0, entries.len(), 1);
    assert_eq!(kept.first_kept_entry_index, 2);
    assert!(!kept.is_split_turn);
}

#[test]
fn truncate_utf8_at_char_boundary_never_splits_korean_cjk_or_emoji() {
    let sample = "한글テスト😀끝";
    for limit in 0..=sample.len() + 4 {
        let slice = truncate_utf8_at_char_boundary(sample, limit);
        assert!(slice.len() <= limit);
        assert!(sample.starts_with(slice));
    }
    assert_eq!(truncate_utf8_at_char_boundary("가나다", 0), "");
    assert_eq!(truncate_utf8_at_char_boundary("가나다", 1), "");
    assert_eq!(truncate_utf8_at_char_boundary("가나다", 2), "");
    assert_eq!(truncate_utf8_at_char_boundary("가나다", 3), "가");
    assert_eq!(truncate_utf8_at_char_boundary("😀", 3), "");
    assert_eq!(truncate_utf8_at_char_boundary("😀", 4), "😀");
}

#[test]
fn transient_failure_and_circuit_breaker_do_not_latch_compaction_admission() {
    let running = begin_compaction_operation(
        &initial_compaction_lifecycle_state(),
        BeginCompactionOperation {
            operation_id: "op-1".to_owned(),
            stage: CompactionStage::Execution,
            reason: "threshold".to_owned(),
            model: None,
            started_revision: 1,
        },
    );
    let finish_with = |cause: Option<&str>| -> CompactionLifecycleState {
        finish_compaction_operation(
            &running,
            &FinishCompactionOperation {
                operation_id: "op-1".to_owned(),
                status: CompactionFinishStatus::Failed,
                ended_revision: 1,
                rejection_cause: cause.map(str::to_owned),
                error_message: Some("failed".to_owned()),
            },
        )
    };

    assert!(is_non_latching_rejection_cause("transient-failure"));
    assert!(is_non_latching_rejection_cause("circuit-breaker"));
    assert!(is_non_latching_rejection_cause("external-owner"));
    assert!(!is_non_latching_rejection_cause("would-overflow"));

    assert!(!failed_compaction_latches_admission(
        &finish_with(Some("transient-failure")),
        true
    ));
    assert!(!failed_compaction_latches_admission(
        &finish_with(Some("circuit-breaker")),
        true
    ));
    assert!(!failed_compaction_latches_admission(
        &finish_with(Some("external-owner")),
        true
    ));
    assert!(failed_compaction_latches_admission(
        &finish_with(Some("would-overflow")),
        true
    ));
    assert!(failed_compaction_latches_admission(
        &finish_with(None),
        true
    ));
    assert!(!failed_compaction_latches_admission(
        &finish_with(Some("would-overflow")),
        false
    ));

    assert!(should_exclude_from_provider_fallback(false, true, false));
    assert!(!should_exclude_from_provider_fallback(false, false, false));
}
