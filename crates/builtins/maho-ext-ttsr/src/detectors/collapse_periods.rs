use super::collapse_scalars::{is_ascii_alphanumeric, is_decorative_scalar};
use crate::{
    stream_utils::{FixedRing, ScalarEntry, is_ascii_whitespace},
    types::{DetailValue, DetectorMatch, DetectorRule},
};
pub const PERIOD_MIN: usize = 2;
pub const PERIOD_MAX: usize = 64;
pub const PERIOD_SPAN_MIN: u32 = 256;
pub const PERIOD_REPS_MIN: usize = 8;
fn decode_json_escaped_unit(unit: &[u16]) -> Option<Vec<u16>> {
    let text: String = char::decode_utf16(unit.iter().copied())
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    if !text.contains('\\') {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut shifts: Vec<usize> = (0..chars.len())
        .filter(|shift| {
            // A rotation can only be a valid JSON string when what it ends with cannot dangle an escape or a split
            // surrogate: the char before the cut is not a backslash and not a high surrogate.
            let before = chars[(shift + chars.len() - 1) % chars.len()];
            !matches!(before, '\\') && !(0xd800..=0xdbff).contains(&(before as u32))
        })
        .collect();
    // The unrotated form is the overwhelmingly common one.
    shifts.sort_by_key(|shift| *shift != 0);
    for shift in shifts {
        let rotated: String = chars[shift..].iter().chain(&chars[..shift]).collect();
        if let Ok(serde_json::Value::String(decoded)) =
            serde_json::from_str::<serde_json::Value>(&format!("\"{rotated}\""))
        {
            return Some(decoded.encode_utf16().collect());
        }
    }
    None
}
fn is_whitespace_only_units(units: &[u16]) -> bool {
    units.iter().all(|c| is_ascii_whitespace(*c))
}
fn is_decorative_units(units: &[u16]) -> bool {
    units
        .iter()
        .all(|c| is_ascii_whitespace(*c) || is_decorative_scalar(u32::from(*c)))
}
fn eligible(unit: &[u16]) -> bool {
    if let Some(decoded) = decode_json_escaped_unit(unit)
        && !is_whitespace_only_units(&decoded)
        && is_decorative_units(&decoded)
    {
        return false;
    }
    !unit.iter().all(|c| is_ascii_whitespace(*c))
        && !unit
            .iter()
            .all(|c| is_ascii_whitespace(*c) || is_decorative_scalar(u32::from(*c)))
        && !unit
            .iter()
            .all(|c| is_ascii_alphanumeric(u32::from(*c)) || matches!(*c, 43 | 47 | 61))
        && !unit.iter().all(|c| {
            is_ascii_whitespace(*c)
                || matches!(*c, 46 | 44 | 58 | 59 | 45 | 47 | 124)
                || (48..=57).contains(c)
                || (65..=70).contains(c)
                || (97..=102).contains(c)
        })
        && !unit.iter().all(|c| {
            is_ascii_whitespace(*c)
                || "{}()[]<>,;.:=+-*/&|^%$#@~`'\"\\_"
                    .encode_utf16()
                    .any(|punct| punct == *c)
        })
}
pub struct ShortPeriodState {
    pub matched: [u32; PERIOD_MAX + 1],
    pub block_start: [usize; PERIOD_MAX + 1],
    pub unit_checked: [bool; PERIOD_MAX + 1],
}
pub fn create_short_period_state() -> ShortPeriodState {
    ShortPeriodState {
        matched: [0; PERIOD_MAX + 1],
        block_start: [0; PERIOD_MAX + 1],
        unit_checked: [false; PERIOD_MAX + 1],
    }
}
fn read_unit(ring: &FixedRing<ScalarEntry>, period: usize) -> (Vec<u16>, usize) {
    let mut text = Vec::new();
    let mut width = 0;
    for back in (0..period).rev() {
        let Some(scalar) = ring.get_back(back) else {
            break;
        };
        text.extend_from_slice(&scalar.value);
        width += scalar.width;
    }
    (text, width)
}
pub fn update_short_periods(
    state: &mut ShortPeriodState,
    entry: &ScalarEntry,
    ring: &FixedRing<ScalarEntry>,
) -> Option<DetectorMatch> {
    for period in PERIOD_MIN..=PERIOD_MAX {
        let Some(back) = ring
            .get_back(period)
            .filter(|back| back.value == entry.value)
        else {
            state.matched[period] = 0;
            state.unit_checked[period] = false;
            continue;
        };
        if state.matched[period] == 0 {
            state.block_start[period] = back.start_offset;
        }
        state.matched[period] += 1;
        let matched = state.matched[period];
        if state.unit_checked[period]
            || matched < PERIOD_SPAN_MIN
            || usize::try_from(matched).unwrap_or(usize::MAX) < PERIOD_REPS_MIN * period
        {
            continue;
        }
        state.unit_checked[period] = true;
        let (unit, width) = read_unit(ring, period);
        if !eligible(&unit) {
            continue;
        }
        let period_number = u32::try_from(period).unwrap_or(u32::MAX);
        return Some(DetectorMatch {
            rule: DetectorRule::CollapseRepetition,
            reason: format!(
                "short-period recurrence with period {period} spanning {matched} scalars"
            ),
            anomaly_start_offset: state.block_start[period],
            garbage_start_offset: state.block_start[period] + width,
            detail: [
                (
                    "mechanism".into(),
                    DetailValue::String("short-period".into()),
                ),
                (
                    "period".into(),
                    DetailValue::Number(f64::from(period_number)),
                ),
                ("span".into(), DetailValue::Number(f64::from(matched))),
                (
                    "repetitions".into(),
                    DetailValue::Number(f64::from(matched / period_number + 1)),
                ),
            ]
            .into(),
        });
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_utils::ScalarScanner;
    fn feed(text: &str) -> Option<DetectorMatch> {
        let mut state = create_short_period_state();
        let mut ring = FixedRing::new(512);
        for entry in ScalarScanner::default().push(&text.encode_utf16().collect::<Vec<_>>()) {
            ring.push(entry.clone());
            if let Some(matched) = update_short_periods(&mut state, &entry, &ring) {
                return Some(matched);
            }
        }
        None
    }
    #[test]
    fn decode_finds_the_escape_when_the_unit_starts_inside_it() {
        // `n\` is the rotation of the escape `\n`; the unrotated form dangles a backslash.
        let unit: Vec<u16> = "n\\".encode_utf16().collect();
        assert_eq!(decode_json_escaped_unit(&unit), Some(vec![10]));
    }
    #[test]
    fn decode_refuses_a_unit_with_no_valid_rotation() {
        let unit: Vec<u16> = "ab\\".encode_utf16().collect();
        assert_eq!(decode_json_escaped_unit(&unit), None);
    }
    #[test]
    fn read_unit_orders_oldest_to_newest_first() {
        // back=0 is the newest entry, so the unit reads oldest-to-newest.
        let mut ring = FixedRing::new(4);
        for (value, start) in [("a", 0), ("b", 1), ("c", 2), ("d", 3)] {
            ring.push(ScalarEntry {
                value: value.encode_utf16().collect(),
                start_offset: start,
                width: 1,
            });
        }
        let (unit, width) = read_unit(&ring, 3);
        let text: String = char::decode_utf16(unit.iter().copied())
            .map(|result| result.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        assert_eq!(text, "bcd");
        assert_eq!(width, 3);
    }
    #[test]
    fn repeated_words_fire_period_four() {
        let input = "foo ".repeat(100);
        let result = feed(&input).unwrap();
        assert_eq!(result.detail["period"], DetailValue::Number(4.0));
        assert_eq!(result.anomaly_start_offset, 0);
        assert_eq!(result.garbage_start_offset, 4);
    }
    #[test]
    fn alternating_words_fire_period_seven() {
        let input = "yes no ".repeat(80);
        let result = feed(&input).unwrap();
        assert_eq!(result.detail["period"], DetailValue::Number(7.0));
    }
    #[test]
    fn punctuation_pair_is_detected() {
        let input = "!?".repeat(200);
        let result = feed(&input).unwrap();
        assert_eq!(result.detail["period"], DetailValue::Number(2.0));
    }
    #[test]
    fn short_lines_fire_period_three() {
        let input = "ok\n".repeat(120);
        let result = feed(&input).unwrap();
        assert_eq!(result.detail["period"], DetailValue::Number(3.0));
    }
    #[test]
    fn whitespace_only_is_exempt() {
        let input = " \n".repeat(500);
        let result = feed(&input);
        assert!(result.is_none());
    }
    #[test]
    fn decorative_units_are_exempt() {
        let input = "=-".repeat(500);
        let result = feed(&input);
        assert!(result.is_none());
    }
    #[test]
    fn base64_units_are_exempt() {
        let input = "abc/=".repeat(500);
        let result = feed(&input);
        assert!(result.is_none());
    }
    #[test]
    fn numeric_table_units_are_exempt() {
        let input = "123,abc; ".repeat(500);
        let result = feed(&input);
        assert!(result.is_none());
    }
    #[test]
    fn box_drawing_divider_as_json_escapes_is_exempt() {
        let divider = format!(
            "// \u{2500}\u{2500} Scenes {}\nconst SCENES = {{\n",
            "\u{2500}".repeat(69)
        );
        let json = serde_json::to_string(&serde_json::json!({"oldText": divider})).expect("json");
        let escaped: String = json
            .chars()
            .map(|c| {
                if c.is_ascii() {
                    c.to_string()
                } else {
                    format!("\\u{:04x}", c as u32)
                }
            })
            .collect();
        assert!(feed(&escaped).is_none());
        let mut state = create_short_period_state();
        let mut ring = FixedRing::new(512);
        for entry in ScalarScanner::default().push(&escaped.encode_utf16().collect::<Vec<_>>()) {
            ring.push(entry.clone());
            assert!(update_short_periods(&mut state, &entry, &ring).is_none());
        }
    }
    #[test]
    fn real_loop_as_json_escapes_still_fires() {
        let text = "\u{43f}\u{440}\u{438}\u{432}\u{435}\u{442} ".repeat(60);
        let json = serde_json::to_string(&serde_json::json!({"text": text})).expect("json");
        let escaped: String = json
            .chars()
            .map(|c| {
                if c.is_ascii() {
                    c.to_string()
                } else {
                    format!("\\u{:04x}", c as u32)
                }
            })
            .collect();
        let mut state = create_short_period_state();
        let mut ring = FixedRing::new(512);
        let mut fired = false;
        for entry in ScalarScanner::default().push(&escaped.encode_utf16().collect::<Vec<_>>()) {
            ring.push(entry.clone());
            if update_short_periods(&mut state, &entry, &ring).is_some() {
                fired = true;
                break;
            }
        }
        assert!(fired);
    }
    #[test]
    fn code_punctuation_is_exempt() {
        let input = "{}();\n".repeat(500);
        let result = feed(&input);
        assert!(result.is_none());
    }
}
