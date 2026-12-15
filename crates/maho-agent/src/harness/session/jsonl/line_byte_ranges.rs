//! Port of senpi `packages/coding-agent/src/core/session-entry-file.ts`'s `LineByteRanges`
//! (senpi#7445, #3968): where every parsed line of a session file sits, so one entry's body can be
//! fetched from the file by byte range instead of being held in memory for the whole session.
//!
//! The basis is one thing only, and every entry point here says it: an offset is a **byte offset from
//! the first byte of the file**, so an index computed from a file's whole content uses offsets into that
//! file, and an index computed from a fragment uses `of_at(content, base)` with the fragment's own start
//! offset. An index never silently mixes the two: [`LineByteRanges::append_line`] extends the recorded end
//! and is the only way lines are added after construction.

use std::ops::Range;

/// The byte range of every line of a session file, in 0-based file line order (`0` is the header
/// line; `1+` are subsequent lines in the file, including any empty lines).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineByteRanges {
    /// One range per line, `start..end` as byte offsets from the file's first byte, `end` exclusive and
    /// covering the line's own text without its terminating `\n` (a `\r\n` line stops before the `\r`).
    ranges: Vec<Range<usize>>,
    /// The file length this index covers: where the next line starts.
    end: usize,
}

impl LineByteRanges {
    /// Records the ranges of `content`'s lines, in order, with offsets from the file's first byte (i.e.
    /// `content` is the whole file).
    ///
    /// A trailing newline does not open an empty final line, matching how a session file is written
    /// (each entry is one `\n`-terminated line).
    pub fn of(content: &str) -> LineByteRanges {
        LineByteRanges::of_at(content, 0)
    }

    /// [`LineByteRanges::of`] for a fragment of a file: `base` is the byte offset at which `content`
    /// starts, so every recorded range is relative to the file's first byte, not to `content`.
    pub fn of_at(content: &str, base: usize) -> LineByteRanges {
        let bytes = content.as_bytes();
        let mut ranges = Vec::new();
        let mut start = base;
        for (index, byte) in bytes.iter().enumerate() {
            if *byte != b'\n' {
                continue;
            }
            let mut end = base + index;
            if end > start && bytes[index - 1] == b'\r' {
                end -= 1;
            }
            ranges.push(start..end);
            start = base + index + 1;
        }
        if start < base + bytes.len() {
            ranges.push(start..base + bytes.len());
        }
        LineByteRanges {
            ranges,
            end: base + bytes.len(),
        }
    }

    /// Records one appended `\n`-terminated line of `written` bytes (`\n` included), starting where
    /// the index's covered bytes end. This is what keeps an opened session's index true as its writer appends.
    ///
    /// Callers must pass the byte length of a complete `\n`-terminated line; a `0`-byte append is ignored.
    pub fn append_line(&mut self, written: usize) {
        if written == 0 {
            return;
        }
        let start = self.end;
        let end = start + written - 1;
        self.ranges.push(start..end);
        self.end = start + written;
    }

    /// How many lines were recorded.
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// How many bytes of the file the index covers: the offset at which the next line would start.
    pub fn covered_bytes(&self) -> usize {
        self.end
    }

    /// The range of line `index`, when it was recorded. `0` is the file's first line (the header).
    pub fn get(&self, index: usize) -> Option<Range<usize>> {
        self.ranges.get(index).cloned()
    }

    /// The text of line `index` in `content`, when both the line and its range are present and `content`
    /// starts at the file's first byte.
    pub fn line<'a>(&self, content: &'a str, index: usize) -> Option<&'a str> {
        let range = self.get(index)?;
        content.get(range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// senpi test `session-entry-file.test.ts`: one range per line, no extra empty line after the
    /// final newline, and each range reads back exactly that line.
    #[test]
    fn every_line_records_a_range_that_reads_back_itself() {
        let content = "{\"a\":1}\n{\"b\":2}\n";
        let ranges = LineByteRanges::of(content);
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges.line(content, 0), Some("{\"a\":1}"));
        assert_eq!(ranges.line(content, 1), Some("{\"b\":2}"));
        assert_eq!(ranges.get(2), None);
        assert_eq!(ranges.covered_bytes(), content.len());
        // The basis is the file, so the second line starts right after the first line's newline.
        assert_eq!(ranges.get(1), Some(8..15));
    }

    #[test]
    fn a_file_without_a_trailing_newline_still_records_its_last_line() {
        let content = "first\nsecond";
        let ranges = LineByteRanges::of(content);
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges.line(content, 1), Some("second"));
        assert_eq!(ranges.covered_bytes(), content.len());
    }

    /// senpi: a `\r\n` line's range stops before the `\r`, so a JSON line parses without it.
    #[test]
    fn a_crlf_line_stops_before_its_carriage_return() {
        let content = "{\"a\":1}\r\n{\"b\":2}\r\n";
        let ranges = LineByteRanges::of(content);
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges.line(content, 0), Some("{\"a\":1}"));
        assert_eq!(ranges.line(content, 1), Some("{\"b\":2}"));
    }

    #[test]
    fn an_empty_file_records_no_lines() {
        assert!(LineByteRanges::of("").is_empty());
        assert_eq!(
            LineByteRanges::of("\n").len(),
            1,
            "one empty line was written"
        );
    }

    #[test]
    fn an_empty_interior_line_is_indexed_as_a_file_line() {
        let content = "{\"a\":1}\n\n{\"b\":2}\n";
        let ranges = LineByteRanges::of(content);
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges.line(content, 0), Some("{\"a\":1}"));
        assert_eq!(ranges.line(content, 1), Some(""));
        assert_eq!(ranges.line(content, 2), Some("{\"b\":2}"));
        assert_eq!(ranges.covered_bytes(), content.len());
    }

    /// A fragment's index is still stated in the file's offsets, so it composes with the whole-file
    /// convention instead of shifting every range by the fragment's start.
    #[test]
    fn a_fragment_index_states_offsets_from_the_files_first_byte() {
        let fragment = "{\"b\":2}\n";
        let ranges = LineByteRanges::of_at(fragment, 8);
        assert_eq!(ranges.get(0), Some(8..15));
        assert_eq!(ranges.covered_bytes(), 8 + fragment.len());
    }

    /// Review finding (b): the index follows an opened session's writer, so a line appended after the
    /// load is addressable with the same basis as the lines the load indexed.
    #[test]
    fn an_appended_line_extends_the_index_without_moving_earlier_ranges() {
        let mut ranges = LineByteRanges::of("{\"a\":1}\n");
        assert_eq!(ranges.covered_bytes(), 8);
        let appended = "{\"b\":2}\n";
        ranges.append_line(appended.len());
        assert_eq!(ranges.len(), 2);
        assert_eq!(
            ranges.get(1),
            Some(8..15),
            "the append starts at the covered end"
        );
        assert_eq!(ranges.covered_bytes(), 16);
        let whole = format!("{{\"a\":1}}\n{appended}");
        assert_eq!(ranges.line(&whole, 1), Some("{\"b\":2}"));
        // A zero-byte append is ignored.
        ranges.append_line(0);
        assert_eq!(ranges.len(), 2);
    }

    /// Review finding (b): an appended line is addressable on the same basis as a loaded one, and the
    /// earlier ranges never move.
    #[test]
    fn a_line_appended_after_a_load_reads_back_by_its_range() {
        let loaded = "{\"a\":1}\n";
        let mut ranges = LineByteRanges::of(loaded);
        let appended = "{\"b\":2}\n";
        ranges.append_line(appended.len());
        // What the file holds now, read as one whole file: the basis every offset is stated in.
        let file = format!("{loaded}{appended}");
        assert_eq!(ranges.line(&file, 0), Some("{\"a\":1}"));
        assert_eq!(ranges.line(&file, 1), Some("{\"b\":2}"));
        assert_eq!(ranges.covered_bytes(), file.len());
    }
}
