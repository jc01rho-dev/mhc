//! Port of `continuity-turn-cost.ts` (senpi#1976): what the retained attempt's SDK `result` reported for the turn.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The cache bill of a re-send or delta, read from the turn's last `result` message. A field the SDK did not
/// report stays absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContinuityTurnCost {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_turns: Option<u64>,
}

/// A reported count: a finite, non-negative whole number. Anything else is treated as not reported.
fn count(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|number| number.is_finite() && *number >= 0.0 && number.fract() == 0.0)
            .map(|number| number as u64)
    })
}

pub fn continuity_turn_cost(messages: &[Value]) -> ContinuityTurnCost {
    let Some(result) = messages
        .iter()
        .rev()
        .find(|message| message["type"] == "result")
    else {
        return ContinuityTurnCost::default();
    };
    let usage = &result["usage"];
    ContinuityTurnCost {
        cache_read: count(&usage["cache_read_input_tokens"]),
        cache_write: count(&usage["cache_creation_input_tokens"]),
        input_tokens: count(&usage["input_tokens"]),
        num_turns: count(&result["num_turns"]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_the_cache_bill_and_turn_count_of_the_last_result() {
        let messages = [
            json!({"type":"assistant"}),
            json!({"type":"result","num_turns":1,"usage":{"input_tokens":1,"cache_read_input_tokens":2,"cache_creation_input_tokens":3}}),
            json!({"type":"result","num_turns":2,"usage":{"input_tokens":12,"cache_read_input_tokens":0,"cache_creation_input_tokens":397_299}}),
        ];
        assert_eq!(
            continuity_turn_cost(&messages),
            ContinuityTurnCost {
                cache_read: Some(0),
                cache_write: Some(397_299),
                input_tokens: Some(12),
                num_turns: Some(2),
            }
        );
    }

    #[test]
    fn a_field_the_result_did_not_report_or_reported_badly_stays_absent() {
        let messages = [json!({
            "type":"result",
            "num_turns":-1,
            "usage":{"input_tokens":"12","cache_read_input_tokens":null,"cache_creation_input_tokens":7.0}
        })];
        assert_eq!(
            continuity_turn_cost(&messages),
            ContinuityTurnCost {
                cache_write: Some(7),
                ..Default::default()
            }
        );
        assert_eq!(
            serde_json::to_value(continuity_turn_cost(&messages)).expect("cost"),
            json!({"cacheWrite":7})
        );
    }

    #[test]
    fn a_turn_without_a_result_reports_nothing() {
        let messages = [json!({"type":"assistant"}), json!({"type":"user"})];
        assert_eq!(
            continuity_turn_cost(&messages),
            ContinuityTurnCost::default()
        );
        assert_eq!(continuity_turn_cost(&[]), ContinuityTurnCost::default());
    }
}
