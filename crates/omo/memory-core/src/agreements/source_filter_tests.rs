use pretty_assertions::assert_eq;
use serde_json::{Value, json};

use super::{is_agreement_eligible_user_text, strip_gateway_envelope_boilerplate};

#[test]
fn rejects_gateway_control_observation_member_and_delegated_turns() {
    let ineligible = [
        json!({"source":"internal-lead","content":"[LEAD] 방금 답변이 한국어가 아니라서 다시 써서 내세요."}).to_string(),
        json!({"source":"internal-backlog","content":"불편 백로그에서 시작: 반복 지시"}).to_string(),
        json!({"source":"internal-retry","content":"[LEAD] OMOMEOW_MODEL_RETRY: continue"}).to_string(),
        json!({"source":"slack-observation","content":"always reply in Korean"}).to_string(),
        json!({"source":"discord-member","content":"never run tests locally"}).to_string(),
        json!({"source":"slack-owner","content":"subtask (요청 장비: dev1) do not push or edit other files"}).to_string(),
        json!({"source":"slack-owner","content":"[LEAD] not done: unpushed work"}).to_string(),
        json!({"source":"slack-owner","content":"불편 백로그에서 시작: 동작·실패"}).to_string(),
        "[LEAD] 이번 턴이 상태 선언 없이 끝나서 지금 선언하세요.".to_string(),
        "subtask (요청 장비: firebat) mhc 이식 조각".to_string(),
        "You are one slice of a larger task split across machines. Do not touch other files.".to_string(),
        "[다른 작업에서 전달됨: 장비 teamcity의 bridge:abc. 답장은 `bun src/worker-control.ts prompt bridge:abc 내용`으로 보내세요]\n\n비공개 설정 원문은 출력하지 마세요.".to_string(),
        "[Answer to question toolu_1|fc_1]\nThe user did not answer within 10 minutes.\nContinue the work to completion on your best judgment; do not ask this question again this turn.".to_string(),
        "[Answer to question call]\nThe user did not answer the question.\nUnanswered: 범위".to_string(),
        "[Answer to question call]\nThe user dismissed the question.".to_string(),
        "[Answer to question call]\nThe pending question could not be resumed after a restart; continue on best judgment.".to_string(),
        "[Answer to question call]\nThis session has no user attached (subagent or headless).\nNo answer: do not take the action it gates.".to_string(),
    ];
    for text in ineligible {
        assert!(
            !is_agreement_eligible_user_text(&text),
            "expected ineligible: {text}"
        );
    }
}

#[test]
fn accepts_direct_human_and_owner_envelope_turns() {
    let eligible = [
        "항상 한국어로만 답해줘".to_string(),
        json!({"source":"slack-owner","content":"같은 알림을 반복하지 마세요"}).to_string(),
        json!({"source":"discord-owner","content":"plan only, do not edit files"}).to_string(),
        json!({"note":"plain json without gateway source"}).to_string(),
        "[Answer to question call]\n쿨다운 대기: 10회 재시도 이후 안풀리면 주인에게 모델 수동변경요청".to_string(),
        "[Answer to question call]\nThe user responded: 다시는 묻지 마".to_string(),
        "[Answer to question call]\nThe user did not answer within 10 minutes.\nBefore going idle the user had selected: 알림: 변할 때만\nContinue the work to completion on your best judgment; do not ask this question again this turn.".to_string(),
        "[Answer to question call]\nThe user did not answer within 10 minutes.\nThe user responded: 재시작은 하지 마\nNo answer: do not take the action it gates.".to_string(),
        "The user did not answer 알림을 이제 보내지 마".to_string(),
    ];
    for text in eligible {
        assert!(
            is_agreement_eligible_user_text(&text),
            "expected eligible: {text}"
        );
    }
}

#[test]
fn strips_gateway_boilerplate_keys_while_preserving_owner_content() {
    let raw = json!({
        "source": "slack-owner",
        "channelId": "bridge:abc",
        "taskContext": "[게이트웨이 자동 문맥] 답변 언어: 항상 한국어. 상태 선언: task-control",
        "outputLanguage": "한국어 전용(Korean only)",
        "turnPlan": "OMOMEOW_FIRST_TURN: bun src/task-control.ts status ...",
        "authority": "authorized harness control",
        "content": "원인 확인하고 고쳐줘"
    })
    .to_string();

    let stripped = strip_gateway_envelope_boilerplate(&raw);
    let parsed: Value = serde_json::from_str(&stripped).expect("valid json");
    assert_eq!(parsed["source"], "slack-owner");
    assert_eq!(parsed["channelId"], "bridge:abc");
    assert_eq!(parsed["content"], "원인 확인하고 고쳐줘");
    for key in ["taskContext", "outputLanguage", "turnPlan", "authority"] {
        assert!(parsed.get(key).is_none(), "expected {key} to be stripped");
    }
}

#[test]
fn leaves_non_gateway_text_and_plain_json_unchanged() {
    for raw in [
        "일반 한국어 메시지",
        r#"{"taskContext":"keep when not a gateway envelope"}"#,
        r#"{"source":"slack-owner","channelId":"bridge:abc","content":"no boilerplate keys"}"#,
        r#"{"source":"import.json","content":"설정 설명","authority":"관리자"}"#,
        r#"{"source":"import.json","channelId":"doc-1","content":"설정 설명","authority":"관리자"}"#,
        r#"{"source":"slack-owner","content":"설정 설명","authority":"관리자"}"#,
        r#"{"source":"slack-owner","channelId":"bridge:abc","content":123,"authority":"관리자"}"#,
        r#"{"source":"slack-owner","channelId":"bridge:abc","content":"설명","authority":{"role":"admin"}}"#,
    ] {
        let out = strip_gateway_envelope_boilerplate(raw);
        assert_eq!(
            out.as_ref(),
            raw,
            "must not modify non-gateway input: {raw}"
        );
    }
}
