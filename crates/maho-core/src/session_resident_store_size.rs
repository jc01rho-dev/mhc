//! Port of senpi `packages/coding-agent/src/core/session-resident-store-size.ts`.

use serde_json::Value;

/// What a resident store holds in memory right now: entry count, representation bytes and their UTF-8 length.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResidentStoreSize {
    pub entries: usize,
    /// Representation bytes of the held strings (`string_representation_bytes`): what the budget counts.
    pub approx_bytes: usize,
    /// The same strings' UTF-8 length, which `approx_bytes` reported before it counted representation bytes.
    pub utf8_bytes: usize,
}

/// Bytes JavaScriptCore spends on a string's characters: one per UTF-16 code unit when every unit is at most
/// U+00FF (an 8-bit string), two per unit otherwise (a 16-bit string). A mostly ASCII log holding one arrow
/// takes twice its UTF-8 length.
pub fn string_representation_bytes(text: &str) -> usize {
    let mut units = 0usize;
    let mut wide = false;
    for character in text.chars() {
        units += character.len_utf16();
        wide |= character > '\u{ff}';
    }
    if wide { units * 2 } else { units }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StringFigures {
    pub utf16_units: usize,
    pub representation_bytes: usize,
}

/// Sums the strings reachable from `value` through arrays and objects, as they are: nothing is materialized,
/// so a resident token counts as the token. A string held twice counts twice.
pub fn measure_strings(value: &Value) -> StringFigures {
    let mut figures = StringFigures::default();
    let mut pending = vec![value];
    while let Some(current) = pending.pop() {
        match current {
            Value::String(text) => {
                figures.utf16_units += text.encode_utf16().count();
                figures.representation_bytes += string_representation_bytes(text);
            }
            Value::Array(items) => pending.extend(items.iter()),
            Value::Object(map) => pending.extend(map.values()),
            _ => {}
        }
    }
    figures
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResidentSizeStats {
    pub blob_bytes: usize,
    pub evicted_count: usize,
    pub evicted_bytes: usize,
}

/// Incremental byte accounting of a resident string store: updated per string, never by re-serializing.
#[derive(Debug, Clone, Default)]
pub struct ResidentSizeAccounting {
    bytes: usize,
    utf8: usize,
    evicted_count: usize,
    evicted_bytes: usize,
}

impl ResidentSizeAccounting {
    pub fn resident_bytes(&self) -> usize {
        self.bytes
    }

    pub fn resident_utf8_bytes(&self) -> usize {
        self.utf8
    }

    pub fn added(&mut self, text: &str) {
        self.bytes += string_representation_bytes(text);
        self.utf8 += text.len();
    }

    pub fn removed(&mut self, text: &str) {
        self.bytes = self.bytes.saturating_sub(string_representation_bytes(text));
        self.utf8 = self.utf8.saturating_sub(text.len());
    }

    /// A string left memory for its blob file.
    pub fn evicted(&mut self, text: &str) {
        self.evicted_count += 1;
        self.evicted_bytes += string_representation_bytes(text);
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn stats(&self) -> ResidentSizeStats {
        ResidentSizeStats {
            blob_bytes: self.bytes,
            evicted_count: self.evicted_count,
            evicted_bytes: self.evicted_bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn counts_representation_bytes_and_utf8_bytes_incrementally() {
        let mut accounting = ResidentSizeAccounting::default();
        accounting.added("ab");
        accounting.added("\u{d55c}");
        assert_eq!(accounting.resident_bytes(), 4);
        assert_eq!(accounting.resident_utf8_bytes(), 5);
        accounting.removed("ab");
        accounting.evicted("\u{d55c}");
        assert_eq!(
            accounting.stats(),
            ResidentSizeStats {
                blob_bytes: 2,
                evicted_count: 1,
                evicted_bytes: 2
            }
        );
        accounting.reset();
        assert_eq!(accounting.stats(), ResidentSizeStats::default());
    }

    #[test]
    fn a_mostly_ascii_string_holding_one_wide_unit_doubles() {
        assert_eq!(string_representation_bytes("plain ascii"), 11);
        assert_eq!(string_representation_bytes("caf\u{e9}"), 4);
        assert_eq!(string_representation_bytes("a\u{2192}b"), 6);
        assert_eq!(string_representation_bytes("\u{1f600}"), 4);
    }

    #[test]
    fn measures_the_strings_of_a_value_as_they_are() {
        let value = json!({
            "text": "abcd",
            "parts": [{"type": "text", "text": "hello \u{d55c}"}, 1, true, null],
            "token": "\u{f00}resident-token",
        });
        let figures = measure_strings(&value);
        assert_eq!(
            figures,
            StringFigures {
                utf16_units: 4 + 4 + 7 + 15,
                representation_bytes: 4 + 4 + 14 + 30,
            }
        );
    }
}
