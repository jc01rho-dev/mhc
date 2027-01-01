use crate::model_usability_budget::ModelUsabilityBudgetProjection;
use maho_core::{
    compaction::{compaction::estimate_tokens, resume_slice::plan_resume_slice_with},
    session_manager::build_session_context,
};
use serde_json::{Value, json};
pub const RESUME_SLICE_SCHEMA: &str = "senpi.compaction.resume-slice.v1";
pub const RESUME_SLICE_ORIGIN: &str = "resume-admission";
const PREVIEW_ENTRY_ID: &str = "__senpi_resume_slice_preview__";
const CHECKPOINT_MARKER: &str = "[Resume recovery checkpoint]\nThe conversation was larger than this model's context window has room for, so older context was reduced without any provider request.\nThe complete transcript is still recorded in the session file. Continue from the retained messages and treat omitted details as unknown.";
#[derive(Clone, Debug, PartialEq)]
pub struct ResumeSlicePlan {
    pub first_kept_entry_id: String,
    pub summary: String,
    pub tokens_before: f64,
    pub tokens_after: f64,
    pub dropped_entries: usize,
}
/// `switched_to`: the model a switch or a fallback fitted the context to (its id and context
/// window); without it a session was restored.
pub fn resume_slice_notice(plan: &ResumeSlicePlan, switched_to: Option<(&str, u64)>) -> String {
    let cause = match switched_to {
        None => format!(
            "Restored context of {} tokens exceeded this model's window, so older context was reduced to {} tokens before the first prompt.",
            plan.tokens_before, plan.tokens_after
        ),
        Some((id, context_window)) => format!(
            "Switching to {id}: the conversation's {} tokens do not fit its {context_window}-token window together with the room reserved for the answer and the next compaction, so older context was reduced to {} tokens without a summary.",
            plan.tokens_before, plan.tokens_after
        ),
    };
    format!("{cause} The full transcript is preserved in the session file.")
}

/// senpi `chargeContextTokens`: live context tokens at `token_scale` reported tokens per estimated
/// token (senpi#3447). A compaction or branch summary is written fresh and its estimate is about
/// right, so only the other messages take the reported ratio.
fn charge_context_tokens(messages: &[Value], token_scale: f64) -> u64 {
    let mut summary_tokens = 0u64;
    let mut other_tokens = 0u64;
    for message in messages {
        let tokens = estimate_tokens(message);
        if matches!(
            message.get("role").and_then(Value::as_str),
            Some("compactionSummary" | "branchSummary")
        ) {
            summary_tokens += tokens;
        } else {
            other_tokens += tokens;
        }
    }
    (summary_tokens as f64 + other_tokens as f64 * token_scale).ceil() as u64
}
fn latest_compaction(entries: &[Value]) -> Option<(usize, &Value)> {
    entries
        .iter()
        .enumerate()
        .rev()
        .find(|(_, e)| e.get("type").and_then(Value::as_str) == Some("compaction"))
}
fn build_slice_summary(entries: &[Value]) -> String {
    // JS `trim`: ECMAScript whitespace (U+FEFF yes, U+0085 no), not Rust's Unicode White_Space.
    let carried = latest_compaction(entries)
        .and_then(|(_, e)| e.get("summary").and_then(Value::as_str))
        .map(maho_ai::utils::js::trim)
        .filter(|s| !s.is_empty());
    let Some(carried) = carried else {
        return CHECKPOINT_MARKER.into();
    };
    let note = "\n[Earlier checkpoint truncated]";
    // JS `slice` over UTF-16 units; a split surrogate pair decodes to U+FFFD, still one unit.
    let bounded = if carried.encode_utf16().count() <= 8000 {
        carried.into()
    } else {
        format!(
            "{}{note}",
            String::from_utf16_lossy(
                &carried
                    .encode_utf16()
                    .take(8000 - note.encode_utf16().count())
                    .collect::<Vec<_>>()
            )
        )
    };
    format!("{CHECKPOINT_MARKER}\n\nEarlier checkpoint:\n{bounded}")
}
pub fn plan_resume_slice(
    entries: &[Value],
    projection: &ModelUsabilityBudgetProjection,
    reported_scale: Option<f64>,
) -> Option<ResumeSlicePlan> {
    // Only a positive finite ratio is a reported scale; anything else is no report at all.
    let reported_scale = reported_scale.filter(|scale| scale.is_finite() && *scale > 0.0);
    let token_scale = reported_scale.unwrap_or(1.0);
    let overhead = projection.system_prompt_tokens
        + projection.active_tool_schema_tokens
        + projection.output_reserve_tokens
        + projection.compaction_reserve_tokens
        + projection.speculation_lead_tokens
        + projection.safety_margin_tokens;
    let keep_budget = projection.context_window - overhead;
    let previous = latest_compaction(entries);
    let boundary = previous.map_or(0, |(i, e)| {
        entries
            .iter()
            .position(|candidate| candidate.get("id") == e.get("firstKeptEntryId"))
            .unwrap_or(i + 1)
    });
    let summary = build_slice_summary(entries);
    let plan_at = |branch: &mut Vec<Value>, first_kept_index: usize| -> Option<ResumeSlicePlan> {
        let id = branch
            .get(first_kept_index)
            .and_then(|e| e.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?
            .to_owned();
        let mut entry = json!({"type":"compaction","id":PREVIEW_ENTRY_ID,"parentId":branch.last().and_then(|e|e.get("id")),"timestamp":"1970-01-01T00:00:00.000Z","summary":summary,"firstKeptEntryId":id,"tokensBefore":projection.live_context_tokens,"fromHook":false});
        // The appended slice pins the session's first user message (oh-my-openagent#9570), so its preview counts it.
        // DIVERGENCE(senpi resume-slice.ts): upstream's preview omits the pin; see `pin_before_kept_window`.
        if let Some(pin) = maho_core::session_brief::pin_before_kept_window(branch.as_slice(), &id)
        {
            entry["firstUserMessage"] = pin;
        }
        // PERF-DIVERGENCE(senpi resume-slice.ts): upstream copies the entry list into a new array for each cut; the port pushes the preview onto the one list and pops it after. The estimate is identical.
        branch.push(entry);
        let after = charge_context_tokens(
            &build_session_context(branch.as_slice(), Some(PREVIEW_ENTRY_ID)).messages,
            token_scale,
        ) as f64;
        branch.pop();
        (after + overhead <= projection.context_window).then(|| ResumeSlicePlan {
            first_kept_entry_id: id,
            summary: summary.clone(),
            tokens_before: projection.live_context_tokens,
            tokens_after: after,
            dropped_entries: first_kept_index.saturating_sub(boundary),
        })
    };
    plan_resume_slice_with(
        &mut entries.to_vec(),
        boundary,
        keep_budget,
        reported_scale,
        plan_at,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::session_manager::SessionManager;

    fn projection_for(
        context_window: f64,
        live_context_tokens: f64,
    ) -> ModelUsabilityBudgetProjection {
        ModelUsabilityBudgetProjection {
            model: "m".into(),
            context_window,
            live_context_tokens,
            system_prompt_tokens: 0.0,
            active_tool_schema_tokens: 0.0,
            output_reserve_tokens: 0.0,
            compaction_reserve_tokens: 0.0,
            speculation_lead_tokens: 0.0,
            safety_margin_tokens: 0.0,
            safety_margin_profile: "test",
            required_tokens: live_context_tokens,
            shortfall_tokens: live_context_tokens - context_window,
            usable: false,
            admission: crate::model_usability_budget::ModelUsabilityAdmission::Resume,
            verdict: crate::model_usability_budget::ModelUsabilityVerdict::FitsAfterCompaction,
            post_compaction_required_tokens: 0.0,
            compaction_required_tokens: 0.0,
            kept_first_message_tokens: 0.0,
            kept_first_message_outgrows_window: false,
        }
    }

    /// Text the estimator counts as `count` tokens; the spaces keep it from reading as a base64 run.
    fn tokens(count: usize) -> String {
        "w ".repeat(count * 2)
    }

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": text, "timestamp": 1})
    }

    fn reply(text: &str, stop_reason: &str) -> Value {
        json!({"role": "assistant", "content": [{"type": "text", "text": text}],
            "provider": "p", "model": "m", "stopReason": stop_reason, "timestamp": 2})
    }

    /// The entries an in-memory session records for `messages`, in order.
    fn recorded(messages: &[Value]) -> Vec<Value> {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        for message in messages {
            manager.append_message(message.clone());
        }
        manager.entries()
    }

    #[test]
    fn carried_summary_trims_ecmascript_whitespace_only() {
        let entries =
            [json!({"type":"compaction","id":"c","summary":"\u{feff} kept\u{85}\u{feff}"})];
        assert_eq!(
            build_slice_summary(&entries),
            format!("{CHECKPOINT_MARKER}\n\nEarlier checkpoint:\nkept\u{85}")
        );
        assert_eq!(
            build_slice_summary(&[
                json!({"type":"compaction","id":"c","summary":"\u{feff}\u{2028}"})
            ]),
            CHECKPOINT_MARKER
        );
    }

    #[test]
    fn the_plan_measures_the_pinned_first_user_message_the_append_projects() {
        use maho_core::session_manager::SessionManager;
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        // Spaced text: an unbroken run of 512+ base64 characters counts four times over (weightedChars).
        // The brief (1000 tokens) and the dropped reply (3000) leave a 3000-token window only by
        // cutting at the second user turn (1600), so the slice must pin the brief it drops.
        let first = manager
            .append_message(json!({"role": "user", "content": "x ".repeat(2_000), "timestamp": 1}));
        manager.append_message(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "y".repeat(12_000)}],
            "provider": "p",
            "model": "m",
            "timestamp": 2
        }));
        manager
            .append_message(json!({"role": "user", "content": "z ".repeat(3_200), "timestamp": 3}));
        manager.append_message(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "done"}],
            "provider": "p",
            "model": "m",
            "timestamp": 4
        }));
        let entries = manager.entries();
        let projection = ModelUsabilityBudgetProjection {
            model: "m".into(),
            context_window: 3_000.0,
            live_context_tokens: 5_700.0,
            system_prompt_tokens: 0.0,
            active_tool_schema_tokens: 0.0,
            output_reserve_tokens: 0.0,
            compaction_reserve_tokens: 0.0,
            speculation_lead_tokens: 0.0,
            safety_margin_tokens: 0.0,
            safety_margin_profile: "test",
            required_tokens: 5_700.0,
            shortfall_tokens: 2_700.0,
            usable: false,
            admission: crate::model_usability_budget::ModelUsabilityAdmission::Resume,
            verdict: crate::model_usability_budget::ModelUsabilityVerdict::FitsAfterCompaction,
            post_compaction_required_tokens: 0.0,
            compaction_required_tokens: 0.0,
            kept_first_message_tokens: 0.0,
            kept_first_message_outgrows_window: false,
        };
        let plan = plan_resume_slice(&entries, &projection, None).expect("a slice fits");
        assert_ne!(plan.first_kept_entry_id, first["id"].as_str().expect("id"));
        // The appended slice pins the first user message; the plan's estimate is that context's.
        let entry = manager.append_compaction(
            &plan.summary,
            &plan.first_kept_entry_id,
            plan.tokens_before as i64,
            None,
            None,
            Some(false),
        );
        assert!(entry.get("firstUserMessage").is_some());
        let appended = manager
            .current_context()
            .messages
            .iter()
            .map(estimate_tokens)
            .sum::<u64>() as f64;
        assert_eq!(plan.tokens_after, appended);
        // Brief (1000) + kept turn (1600 + 1) + summary: the estimate charges the pin.
        assert!(plan.tokens_after >= 2_601.0);
    }

    #[test]
    fn long_carried_summary_is_cut_to_8000_utf16_units() {
        let entries = [json!({"type":"compaction","id":"c","summary":"\u{1f600}".repeat(5000)})];
        let summary = build_slice_summary(&entries);
        let bounded = summary
            .split_once("Earlier checkpoint:\n")
            .expect("carried")
            .1;
        assert_eq!(bounded.encode_utf16().count(), 8000);
        assert!(bounded.ends_with("\u{fffd}\n[Earlier checkpoint truncated]"));
    }

    #[test]
    fn plan_resume_slice_drops_oversized_oldest_turn_and_refuses_only_failed_request() {
        let projection = ModelUsabilityBudgetProjection {
            model: "faux/small".into(),
            context_window: 10_000.0,
            live_context_tokens: 20_000.0,
            system_prompt_tokens: 1_000.0,
            active_tool_schema_tokens: 0.0,
            output_reserve_tokens: 1_000.0,
            compaction_reserve_tokens: 1_000.0,
            speculation_lead_tokens: 0.0,
            safety_margin_tokens: 0.0,
            safety_margin_profile: "default",
            required_tokens: 23_000.0,
            shortfall_tokens: 13_000.0,
            usable: false,
            admission: crate::model_usability_budget::ModelUsabilityAdmission::Resume,
            verdict: crate::model_usability_budget::ModelUsabilityVerdict::FitsAfterCompaction,
            post_compaction_required_tokens: 4_000.0,
            compaction_required_tokens: 23_000.0,
            kept_first_message_tokens: 0.0,
            kept_first_message_outgrows_window: false,
        };
        let brief = "w ".repeat(800);
        let huge_turn = "w ".repeat(14_000);
        let entries = vec![
            json!({"type":"message","id":"u0","parentId":null,"timestamp":"2026-01-01T00:00:00.000Z","message":{"role":"user","content":brief,"timestamp":0}}),
            json!({"type":"message","id":"u1","parentId":"u0","timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":huge_turn,"timestamp":1}}),
            json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"ok"}],"api":"faux","provider":"faux","model":"small","stopReason":"stop","timestamp":2}}),
            json!({"type":"message","id":"u2","parentId":"a1","timestamp":"2026-01-01T00:00:03.000Z","message":{"role":"user","content":"later turn","timestamp":3}}),
            json!({"type":"message","id":"a2","parentId":"u2","timestamp":"2026-01-01T00:00:04.000Z","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"api":"faux","provider":"faux","model":"small","stopReason":"stop","timestamp":4}}),
        ];
        let plan = plan_resume_slice(&entries, &projection, None)
            .expect("fallback must cut at earliest fitting user turn");
        assert_eq!(plan.first_kept_entry_id, "u2");
        assert!(plan.tokens_after + 3_000.0 <= 10_000.0);

        let failed_only = vec![
            json!({"type":"message","id":"u0","parentId":null,"timestamp":"2026-01-01T00:00:00.000Z","message":{"role":"user","content":brief,"timestamp":0}}),
            json!({"type":"message","id":"u1","parentId":"u0","timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":huge_turn,"timestamp":1}}),
            json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"ok"}],"api":"faux","provider":"faux","model":"small","stopReason":"stop","timestamp":2}}),
            json!({"type":"message","id":"u2","parentId":"a1","timestamp":"2026-01-01T00:00:03.000Z","message":{"role":"user","content":"failed turn","timestamp":3}}),
            json!({"type":"message","id":"a2","parentId":"u2","timestamp":"2026-01-01T00:00:04.000Z","message":{"role":"assistant","content":[],"api":"faux","provider":"faux","model":"small","stopReason":"error","errorMessage":"boom","timestamp":4}}),
        ];
        assert_eq!(plan_resume_slice(&failed_only, &projection, None), None);
    }

    #[test]
    fn an_oversized_oldest_turn_is_dropped_at_the_earliest_user_turn_that_fits() {
        // The pinned brief (1000 tokens) and the oldest turn (2400) overflow a 3000-token window
        // together, and `find_cut_point` keeps the turn that crosses its budget, so halving never
        // drops that turn: only a cut at a later user turn fits.
        let entries = recorded(&[
            user(&tokens(1_000)),
            user(&tokens(2_400)),
            reply("ok", "stop"),
            user(&tokens(50)),
            reply("ok", "stop"),
            user(&tokens(50)),
            reply("done", "stop"),
        ]);
        let plan = plan_resume_slice(&entries, &projection_for(3_000.0, 3_503.0), None)
            .expect("a later user turn fits beside the brief");
        // The earliest fitting turn, not the last: the second small turn fits as well.
        assert_eq!(
            plan.first_kept_entry_id,
            entries[3]["id"].as_str().expect("id")
        );
        assert_eq!(plan.dropped_entries, 3);
        assert!(
            plan.tokens_after > 1_000.0,
            "the estimate charges the pinned brief"
        );
        assert!(plan.tokens_after <= 3_000.0);
    }

    #[test]
    fn no_plan_when_no_user_turn_fits_beside_the_pinned_brief() {
        // Each later turn fits the window alone (2400 tokens) but not beside the 1000-token brief.
        let entries = recorded(&[
            user(&tokens(1_000)),
            user(&tokens(2_400)),
            reply("ok", "stop"),
            user(&tokens(2_400)),
            reply("done", "stop"),
        ]);
        assert_eq!(
            plan_resume_slice(&entries, &projection_for(3_000.0, 5_802.0), None),
            None
        );
    }

    #[test]
    fn a_reported_scale_fills_the_budget_of_a_korean_transcript() {
        // senpi#9737: the cut weighs Korean text higher than the charge does, so only a reported
        // scale makes the slice fill the budget; without one the cut's own higher count stands.
        let model: maho_ai::types::Model = serde_json::from_value(json!({
            "id": "small", "name": "small", "api": "faux-completion", "provider": "faux",
            "baseUrl": "", "reasoning": false, "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 72_000, "maxTokens": 4_000
        }))
        .expect("model");
        let settings = maho_core::compaction::settings::default_compaction_settings();
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        for turn in 0..60 {
            manager.append_message(json!({
                "role": "user",
                "content": format!("{turn} {}", "작업 기록 ".repeat(1_000)),
                "timestamp": turn * 2
            }));
            manager.append_message(json!({
                "role": "assistant",
                "content": [{"type": "text", "text": format!("answer {turn}")}],
                "provider": "faux",
                "model": "small",
                "stopReason": "stop",
                "timestamp": turn * 2 + 1
            }));
        }
        let entries = manager.entries();
        let projection = crate::model_usability_budget::project_model_usability_budget(
            crate::model_usability_budget::ModelUsabilityBudgetInput {
                model: &model,
                system_prompt: "",
                tools: &[],
                live_context_tokens: Some(90_000.0),
                compaction: &settings,
                include_speculation_lead: None,
                admission: None,
                kept_first_message_tokens: None,
            },
        );
        let budget = projection.context_window
            - (projection.required_tokens - projection.live_context_tokens);
        for scale in [1.0, 1.5] {
            let plan = plan_resume_slice(&entries, &projection, Some(scale)).expect("a slice");
            let filled = plan.tokens_after / budget;
            assert!(filled > 0.9, "scale {scale}: filled {filled}");
            assert!(filled <= 1.0, "scale {scale}: filled {filled}");
            assert!(plan.dropped_entries > 0, "scale {scale}: drops something");
        }
        let plan = plan_resume_slice(&entries, &projection, None).expect("a slice");
        let filled = plan.tokens_after / budget;
        assert!(filled < 0.6, "no scale: filled {filled}");
        assert!(
            resume_slice_notice(&plan, Some(("small", 72_000))).contains("Switching to small:"),
            "a switch names the model it fits"
        );
        assert!(resume_slice_notice(&plan, None).starts_with("Restored context of"));
    }

    #[test]
    fn the_earliest_turn_fallback_keeps_a_completed_reply() {
        // The last user turn is the request that just failed. A cut there fits but keeps nothing
        // else, which repairs nothing, so the slice is refused (#1873).
        for failed in ["error", "aborted"] {
            let entries = recorded(&[
                user(&tokens(1_000)),
                user(&tokens(2_400)),
                reply("ok", "stop"),
                user(&tokens(50)),
                reply("", failed),
            ]);
            assert_eq!(
                plan_resume_slice(&entries, &projection_for(3_000.0, 3_451.0), None),
                None,
                "a {failed} reply is no completed reply"
            );
        }
    }
}
