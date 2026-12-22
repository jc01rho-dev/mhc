//! Port of streaming-reveal-content.ts; grapheme-aware content preserves opaque metadata.
use maho_tui::utils::grapheme_indices;
use serde_json::Value;
use std::collections::BTreeMap;
/// Segment only the wanted prefix before the grapheme fast-path scans the entire pending tail.
/// A cluster ending strictly inside a code-point-aligned window has the same boundary in the tail.
fn segment_from(text: &str, start: usize, clusters: usize) -> (usize, usize, usize) {
    let mut window_end = start
        .saturating_add(clusters.saturating_mul(4))
        .saturating_add(4);
    if window_end < text.len() {
        while !text.is_char_boundary(window_end) {
            window_end += 1;
        }
        let window = segment_clusters(&text[start..window_end], start, clusters);
        if window.0 == clusters && window.1 < window_end {
            return window;
        }
    }
    segment_clusters(&text[start..], start, clusters)
}

fn segment_clusters(source: &str, start: usize, clusters: usize) -> (usize, usize, usize) {
    let mut count = 0;
    let mut end = start;
    let mut last = start;
    for (index, grapheme) in grapheme_indices(source).take(clusters) {
        count += 1;
        last = start + index;
        end = last + grapheme.len();
    }
    (count, end, last)
}

#[derive(Default)]
pub struct BlockUnitCounter {
    entries: BTreeMap<usize, (String, usize, usize)>,
    slices: BTreeMap<usize, (String, usize, usize, usize)>,
}
impl BlockUnitCounter {
    pub fn count(&mut self, index: usize, text: &str) -> usize {
        if let Some((old, count, tail)) = self.entries.get_mut(&index) {
            if old == text {
                return *count;
            }
            if *count > 0 && text.len() > old.len() && text.starts_with(old.as_str()) {
                let mut n = *count - 1;
                let mut last = *tail;
                for (i, _) in grapheme_indices(&text[*tail..]) {
                    n += 1;
                    last = *tail + i;
                }
                // Extend the cached copy in place instead of re-copying the whole block.
                old.push_str(&text[old.len()..]);
                *count = n;
                *tail = last;
                return n;
            }
        }
        let mut n = 0;
        let mut last = 0;
        for (i, _) in grapheme_indices(text) {
            n += 1;
            last = i;
        }
        self.entries.insert(index, (text.into(), n, last));
        n
    }
    pub fn slice(&mut self, index: usize, text: &str, units: usize) -> String {
        if units == 0 || text.is_empty() {
            return String::new();
        }
        if let Some((old, n, end, last)) = self.slices.get_mut(&index) {
            if old == text && *n == units {
                return text[..*end].into();
            }
            // The text only grew and more units are wanted: resume from the last counted
            // grapheme (it may have extended) instead of rescanning from the start.
            if *n > 0 && units >= *n && text.len() >= old.len() && text.starts_with(old.as_str()) {
                let previous_count = *n - 1;
                let (added, new_end, new_last) = segment_from(text, *last, units - previous_count);
                let count = previous_count + added;
                old.push_str(&text[old.len()..]);
                *n = count;
                *end = new_end;
                *last = new_last;
                return text[..new_end].into();
            }
        }
        let (count, end, last) = segment_from(text, 0, units);
        self.slices.insert(index, (text.into(), count, end, last));
        text[..end].into()
    }
    pub fn reset(&mut self) {
        self.entries.clear();
        self.slices.clear();
    }
}
fn field(block: &Value, hide: bool) -> Option<&'static str> {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => Some("text"),
        Some("thinking") if !hide => Some("thinking"),
        _ => None,
    }
}
pub fn count_visible_units(message: &Value, hide: bool, counter: &mut BlockUnitCounter) -> usize {
    message
        .get("content")
        .and_then(Value::as_array)
        .map_or(0, |blocks| {
            blocks
                .iter()
                .enumerate()
                .map(|(i, b)| {
                    field(b, hide)
                        .and_then(|k| b.get(k))
                        .and_then(Value::as_str)
                        .map_or(0, |s| counter.count(i, s))
                })
                .sum()
        })
}
pub fn visible_units(message: &Value, hide: bool) -> usize {
    count_visible_units(message, hide, &mut BlockUnitCounter::default())
}
pub fn build_display_message(
    target: &Value,
    revealed: usize,
    hide: bool,
    counter: &mut BlockUnitCounter,
) -> Value {
    let Some(fields) = target.as_object() else {
        return target.clone();
    };
    // Copy the target field by field so a partially revealed block's full text is never cloned
    // only to be overwritten by its slice.
    let mut display = serde_json::Map::with_capacity(fields.len());
    let mut remaining = revealed;
    for (name, value) in fields {
        let Some(blocks) = value.as_array().filter(|_| name == "content") else {
            display.insert(name.clone(), value.clone());
            continue;
        };
        let mut shown = Vec::with_capacity(blocks.len());
        for (i, block) in blocks.iter().enumerate() {
            let sliced = match field(block, hide).and_then(|key| {
                block
                    .get(key)
                    .and_then(Value::as_str)
                    .map(|text| (key, text))
            }) {
                Some((key, text)) => {
                    let units = counter.count(i, text);
                    let sliced =
                        (remaining < units).then(|| (key, counter.slice(i, text, remaining)));
                    remaining = remaining.saturating_sub(units);
                    sliced
                }
                None => None,
            };
            match (sliced, block.as_object()) {
                (Some((key, sliced)), Some(block_fields)) => {
                    let mut copy = serde_json::Map::with_capacity(block_fields.len());
                    let mut sliced = Some(sliced);
                    for (block_key, block_value) in block_fields {
                        let value = match sliced.take_if(|_| block_key == key) {
                            Some(text) => Value::String(text),
                            None => block_value.clone(),
                        };
                        copy.insert(block_key.clone(), value);
                    }
                    shown.push(Value::Object(copy));
                }
                _ => shown.push(block.clone()),
            }
        }
        display.insert(name.clone(), Value::Array(shown));
    }
    Value::Object(display)
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIXED: &str = "ab 中文 👨\u{200d}👩\u{200d}👧\u{200d}👦x e\u{301}\u{323} \u{1100}\u{1161}\u{11a8}\u{ac00}\u{11a8} 🇰🇷🇯🇵🇺 \u{915}\u{94d}\u{937}\u{93f} 👍🏽👍🏽 1\u{fe0f}\u{20e3} a\r\nb 🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f} 😀😀😀 ok";

    fn full_slice(text: &str, units: usize) -> String {
        grapheme_indices(text).take(units).map(|(_, g)| g).collect()
    }

    #[test]
    fn mixed_scripts_append_one_code_point_at_a_time_matches_full_recount() {
        let mut counter = BlockUnitCounter::default();
        for (index, ch) in MIXED.char_indices() {
            let text = &MIXED[..index + ch.len_utf8()];
            let count = grapheme_indices(text).count();
            assert_eq!(counter.count(0, text), count);
            for units in 0..=count + 1 {
                assert_eq!(counter.slice(0, text, units), full_slice(text, units));
            }
        }
    }

    #[test]
    fn mixed_script_prefixes_slice_from_scratch_and_then_further() {
        for (index, ch) in MIXED.char_indices() {
            let text = &MIXED[..index + ch.len_utf8()];
            for units in 0..=grapheme_indices(text).count() + 1 {
                for step in [1, 2, 3, 5] {
                    let mut counter = BlockUnitCounter::default();
                    assert_eq!(counter.slice(0, text, units), full_slice(text, units));
                    assert_eq!(
                        counter.slice(0, text, units + step),
                        full_slice(text, units + step)
                    );
                }
            }
        }
    }
}
