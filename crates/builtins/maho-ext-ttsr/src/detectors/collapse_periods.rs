use super::collapse_scalars::{is_ascii_alphanumeric, is_decorative_scalar};
use crate::{
    stream_utils::{ScalarRing, is_ascii_whitespace},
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
fn read_unit(ring: &ScalarRing, period: usize) -> (Vec<u16>, usize) {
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
/// Compares the newest scalar in `ring` with the scalar each period back from it.
pub fn update_short_periods(
    state: &mut ShortPeriodState,
    ring: &ScalarRing,
) -> Option<DetectorMatch> {
    let code = ring.code_back(0);
    for period in PERIOD_MIN..=PERIOD_MAX {
        let matching = ring.code_back(period) == code;
        let back = if matching {
            ring.get_back(period)
        } else {
            None
        };
        let Some(back) = back else {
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
pub(super) mod tests {
    use super::*;
    use crate::stream_utils::{FixedRing, ScalarEntry, ScalarScanner};

    fn feed(text: &str) -> Option<DetectorMatch> {
        let mut state = create_short_period_state();
        let mut ring = ScalarRing::new(512);
        for entry in ScalarScanner::default().push(&text.encode_utf16().collect::<Vec<_>>()) {
            ring.push(entry);
            if let Some(matched) = update_short_periods(&mut state, &ring) {
                return Some(matched);
            }
        }
        None
    }
    /// senpi `lcg` from `test/ttsr/collapse-test-inputs.ts`.
    fn lcg(seed: u32) -> impl FnMut() -> u32 {
        let mut state = seed;
        move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state
        }
    }
    fn reference_read_unit(ring: &FixedRing<ScalarEntry>, period: usize) -> (Vec<u16>, usize) {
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
    /// The period loop before the ring kept each scalar's code point beside it: it compares the
    /// two scalars' units through the shift-based ring.
    pub(crate) fn reference_update_short_periods(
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
            let (unit, width) = reference_read_unit(ring, period);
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
    fn state_divergence(actual: &ShortPeriodState, expected: &ShortPeriodState) -> Option<String> {
        for period in 0..=PERIOD_MAX {
            if actual.matched[period] != expected.matched[period]
                || actual.block_start[period] != expected.block_start[period]
                || actual.unit_checked[period] != expected.unit_checked[period]
            {
                return Some(format!(
                    "period {period} holds matched={} block_start={} unit_checked={}, the reference \
                     matched={} block_start={} unit_checked={}",
                    actual.matched[period],
                    actual.block_start[period],
                    actual.unit_checked[period],
                    expected.matched[period],
                    expected.block_start[period],
                    expected.unit_checked[period],
                ));
            }
        }
        None
    }
    /// Feeds `chunks` to both the shipped loop and the reference one, scalar by scalar.
    fn period_divergence(chunks: &[String]) -> Option<String> {
        let mut scanner = ScalarScanner::default();
        let mut reference_ring: FixedRing<ScalarEntry> = FixedRing::new(512);
        let mut reference_state = create_short_period_state();
        let mut ring = ScalarRing::new(512);
        let mut state = create_short_period_state();
        let mut scalar = 0usize;
        for chunk in chunks {
            let units: Vec<u16> = chunk.encode_utf16().collect();
            for entry in scanner.push(&units) {
                reference_ring.push(entry.clone());
                ring.push(entry.clone());
                let expected =
                    reference_update_short_periods(&mut reference_state, &entry, &reference_ring);
                let actual = update_short_periods(&mut state, &ring);
                if actual != expected {
                    return Some(format!(
                        "scalar {scalar}: {actual:?} instead of {expected:?}"
                    ));
                }
                if let Some(divergence) = state_divergence(&state, &reference_state) {
                    return Some(format!("scalar {scalar}: {divergence}"));
                }
                scalar += 1;
            }
        }
        None
    }
    /// The whole text in one chunk, one chunk per scalar, and random chunks of up to 97 UTF-16 units.
    fn chunkings(input: &str, seed: u32) -> Vec<Vec<String>> {
        let scalars: Vec<String> = input
            .chars()
            .map(|character| character.to_string())
            .collect();
        let mut random: Vec<String> = Vec::new();
        let mut next = lcg(seed);
        let mut cursor = 0usize;
        while cursor < scalars.len() {
            let size = 1 + ((next() >> 16) as usize) % 97;
            let end = (cursor + size).min(scalars.len());
            random.push(scalars[cursor..end].concat());
            cursor = end;
        }
        vec![vec![input.to_string()], scalars, random]
    }
    pub(crate) fn random_text(seed: u32, scalars: usize) -> String {
        const RANGES: [(u32, u32); 12] = [
            (0x61, 0x7a),
            (0x20, 0x20),
            (0x0a, 0x0a),
            (0x21, 0x2f),
            (0x30, 0x39),
            (0xc0, 0xff),
            (0x300, 0x30f),
            (0x4e00, 0x4e3f),
            (0xac00, 0xac1f),
            (0x200d, 0x200d),
            (0xfe0f, 0xfe0f),
            (0x1f600, 0x1f64f),
        ];
        let mut next = lcg(seed);
        let mut text = String::new();
        for _ in 0..scalars {
            let (low, high) = RANGES[((next() >> 16) as usize) % RANGES.len()];
            let code = low + ((next() >> 16) % (high - low + 1));
            if let Some(character) = char::from_u32(code) {
                text.push(character);
            }
        }
        text
    }
    /// `period` scalars from `alphabet` repeated past the shortest span that can fire.
    pub(crate) fn periodic_stream(period: usize, alphabet: &[char], seed: u32) -> String {
        let mut next = lcg(seed);
        let mut unit = String::new();
        for _ in 0..period {
            unit.push(alphabet[((next() >> 16) as usize) % alphabet.len()]);
        }
        let repeats = 600.max(9 * period + 64).div_ceil(period);
        let mut text = String::new();
        for _ in 0..repeats {
            text.push_str(&unit);
        }
        text.push_str(&random_text(seed + 1, 40));
        text
    }
    #[test]
    fn short_periods_match_the_scalar_value_comparison_for_every_splitting() {
        let streams: Vec<(&str, String)> = vec![
            ("repeated words", "foo ".repeat(100)),
            ("alternating words", "yes no ".repeat(80)),
            (
                "emoji family loop",
                "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}".repeat(60),
            ),
            ("combining acute loop", "e\u{301}".repeat(290)),
            ("cjk loop", "\u{6c38}\u{8fdc}".repeat(300)),
            ("punctuation pair", "!?".repeat(200)),
            ("random text", random_text(11, 3000)),
        ];
        let mut failures: Vec<String> = Vec::new();
        for (name, input) in &streams {
            for chunks in chunkings(input, input.chars().count() as u32) {
                if let Some(divergence) = period_divergence(&chunks) {
                    failures.push(format!("{name}: {divergence}"));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }
    #[test]
    fn short_periods_fire_alike_for_units_of_every_period() {
        let alphabets: Vec<(&str, Vec<char>)> = vec![
            ("prose", "etaoin shrdlu".chars().collect()),
            (
                "mixed scripts",
                vec![
                    'a',
                    '\u{e9}',
                    '\u{754c}',
                    '\u{1f600}',
                    '\u{1f601}',
                    '\u{1d49c}',
                    ' ',
                    '\u{301}',
                    '\u{200d}',
                    '\n',
                ],
            ),
            ("decorative", "-=*~#_|".chars().collect()),
        ];
        let mut failures: Vec<String> = Vec::new();
        for period in 1..=PERIOD_MAX {
            for (name, alphabet) in &alphabets {
                let input =
                    periodic_stream(period, alphabet, period as u32 * 31 + name.len() as u32);
                for chunks in chunkings(&input, period as u32) {
                    if let Some(divergence) = period_divergence(&chunks) {
                        failures.push(format!("period {period} ({name}): {divergence}"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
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
        let mut ring = ScalarRing::new(4);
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
        let mut ring = ScalarRing::new(512);
        for entry in ScalarScanner::default().push(&escaped.encode_utf16().collect::<Vec<_>>()) {
            ring.push(entry);
            assert!(update_short_periods(&mut state, &ring).is_none());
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
        let mut ring = ScalarRing::new(512);
        let mut fired = false;
        for entry in ScalarScanner::default().push(&escaped.encode_utf16().collect::<Vec<_>>()) {
            ring.push(entry);
            if update_short_periods(&mut state, &ring).is_some() {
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
