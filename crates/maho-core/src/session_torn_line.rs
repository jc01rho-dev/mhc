//! Port of senpi packages/coding-agent/src/core/session-torn-line.ts (senpi#3904, fc4e6459de).
//!
//! A committed entry that shares a line with a torn write. Session writers share no lock, so when one
//! write stops part-way, another writer's append can land right after the fragment, before the first
//! writer ends that line, and one physical line holds `<fragment><entry>`. Nothing a writer does
//! afterwards can move bytes that are already there, so the reader recovers the entry: it is the last
//! `{` from which the rest of the line parses as one whole entry. An object nested inside that entry
//! never reaches the line end on its own (its parent's closing bytes follow it), so the search cannot
//! stop inside the entry, and the fragment, which was never committed, is still skipped.

use serde_json::Value;

/// A whole session line: a header, or an entry with its id, parent and time (`SessionEntryBase`).
pub(crate) fn is_whole_entry(value: &Value) -> bool {
    let Some(entry) = value.as_object() else {
        return false;
    };
    let Some(kind) = entry.get("type").and_then(Value::as_str) else {
        return false;
    };
    if entry.get("id").and_then(Value::as_str).is_none() {
        return false;
    }
    let has_timestamp = entry.get("timestamp").and_then(Value::as_str).is_some();
    if kind == "session" {
        return has_timestamp;
    }
    matches!(
        entry.get("parentId"),
        Some(Value::Null) | Some(Value::String(_))
    ) && has_timestamp
}

/// Budgets for the backward candidate scan, which walks from the line end toward the entry's opening brace.
/// Each closed object inside the entry costs one parse that fails on its trailing bytes, and a large entry can
/// hold thousands of those, so the count budget sits well above that. What must stay bounded is the bytes the
/// failed parses actually read (the error's column on this one-line input): an object nested in an object
/// re-reads everything inside it, so many levels over a large payload are charged per re-read and stop early,
/// while sibling objects are charged only their own size.
const MAX_FAILED_CANDIDATES: usize = 4096;
const MAX_CANDIDATE_BYTES: usize = 16 * 1024 * 1024;

/// The entry that follows an unparsable prefix on `line`, with the byte index it starts at, or `None`
/// when the line holds none. Call it only for a line that failed to parse whole.
pub(crate) fn entry_after_torn_prefix(line: &str) -> Option<(Value, usize)> {
    let mut search_from = line.len();
    let mut failed = 0usize;
    let mut failed_bytes = 0usize;
    while let Some(found) = line[..search_from].rfind('{') {
        if found == 0 {
            return None;
        }
        match serde_json::from_str::<Value>(&line[found..]) {
            // Anything that starts further left would have to close after this value, past the line end.
            Ok(value) => return is_whole_entry(&value).then_some((value, found)),
            Err(error) => {
                failed += 1;
                failed_bytes += error.column();
                if failed >= MAX_FAILED_CANDIDATES || failed_bytes > MAX_CANDIDATE_BYTES {
                    return None;
                }
            }
        }
        search_from = found;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recovers_an_entry_appended_after_a_torn_fragment() {
        let first = json!({"type": "custom", "id": "a", "parentId": null, "timestamp": "t", "customType": "f", "data": "a"});
        // The fragment is the first 60 bytes of a longer entry, nested object included (senpi#3904 test).
        let torn = serde_json::to_string(
            &json!({"type": "custom", "id": "torn", "parentId": null, "timestamp": "t", "customType": "f", "data": {"nested": {"kept": false}}}),
        )
        .expect("serialize torn entry");
        let second = json!({"type": "custom", "id": "b", "parentId": "a", "timestamp": "t", "customType": "f", "data": {"x": 1}});
        let line = format!(
            "{}{}",
            &torn[..60],
            serde_json::to_string(&second).expect("serialize second")
        );
        assert!(serde_json::from_str::<Value>(&line).is_err());
        let (recovered, start) = entry_after_torn_prefix(&line).expect("entry after torn prefix");
        assert_eq!(recovered, second);
        assert_eq!(
            &line[start..],
            serde_json::to_string(&second).expect("serialize second")
        );
        assert_eq!(first["id"], "a");
    }

    #[test]
    fn recovers_a_header_appended_after_a_torn_fragment() {
        let header =
            json!({"type": "session", "version": 3, "id": "s1", "timestamp": "t", "cwd": "/tmp"});
        let line = format!(
            "{}{}",
            "{\"type\":\"custom\",\"id\":\"torn\"",
            serde_json::to_string(&header).expect("serialize header")
        );
        let (recovered, _) = entry_after_torn_prefix(&line).expect("header after torn prefix");
        assert_eq!(recovered, header);
    }

    #[test]
    fn rejects_a_tail_that_is_not_a_whole_entry() {
        // The nested object parses to the line end but is not a session entry.
        let line = "{\"type\":\"custom\",\"id\":\"torn\",\"data\":{\"x\":1}}";
        assert!(serde_json::from_str::<Value>(line).is_ok());
        // A fragment with a nested object and no whole entry after it recovers nothing.
        let fragment = "{\"type\":\"custom\",\"id\":\"torn\",\"data\":{\"nested\":{\"kept\":fal";
        assert_eq!(entry_after_torn_prefix(fragment), None);
        // Not an entry shape: no parentId/timestamp pair.
        let not_entry = format!("123{}", "{\"type\":\"custom\",\"id\":\"b\"}");
        assert_eq!(entry_after_torn_prefix(&not_entry), None);
        // No second `{` at all, and a line that is only a fragment started at index 0.
        assert_eq!(entry_after_torn_prefix("{\"type\":\"custom\""), None);
        assert_eq!(entry_after_torn_prefix("garbage"), None);
    }

    #[test]
    fn rejects_a_header_without_a_timestamp() {
        let header = json!({"type": "session", "version": 3, "id": "s1"});
        let line = format!(
            "123{}",
            serde_json::to_string(&header).expect("serialize header")
        );
        assert_eq!(entry_after_torn_prefix(&line), None);
        assert!(is_whole_entry(
            &json!({"type": "session", "id": "s1", "timestamp": "t"})
        ));
    }

    #[test]
    fn recovers_an_entry_holding_many_objects() {
        // A large entry (here 300 nested objects) is reached by walking past its own closed objects first.
        let items: Vec<Value> = (0..300).map(|i| json!({"i": i})).collect();
        let entry =
            json!({"type": "custom", "id": "b", "parentId": "a", "timestamp": "t", "data": items});
        let line = format!(
            "{}{}",
            "{\"type\":\"custom\",\"id\":\"torn\",\"data\":{\"kept\":fal",
            serde_json::to_string(&entry).expect("serialize entry")
        );
        let (recovered, _) = entry_after_torn_prefix(&line).expect("large entry after torn prefix");
        assert_eq!(recovered, entry);
    }

    #[test]
    fn rejects_a_line_of_unclosed_objects() {
        let line = "{\"a\":".repeat(20_000);
        assert_eq!(entry_after_torn_prefix(&line), None);
    }

    #[test]
    fn the_byte_budget_stops_nesting_over_a_large_payload_but_not_a_small_one() {
        // Each nested object holds the payload, so each failed attempt re-reads it: 100 levels over 200 KB cost
        // about 20 MB of parsing and pass the byte budget before the entry's own brace; over 1 KB they do not.
        let nested_entry = |payload_len: usize| {
            let mut entry = String::from(
                "{\"type\":\"custom\",\"id\":\"b\",\"parentId\":null,\"timestamp\":\"t\",\"d\":",
            );
            entry.push_str(&"{\"w\":".repeat(100));
            entry.push('"');
            entry.push_str(&"x".repeat(payload_len));
            entry.push('"');
            entry.push_str(&"}".repeat(100));
            entry.push('}');
            format!(
                "{}{}",
                "{\"type\":\"custom\",\"id\":\"torn\",\"data\":{\"kept\":fal", entry
            )
        };
        let small = nested_entry(1_000);
        let (recovered, _) =
            entry_after_torn_prefix(&small).expect("small nested entry is recovered");
        assert_eq!(recovered["id"], "b");
        assert_eq!(entry_after_torn_prefix(&nested_entry(200_000)), None);
    }
}
