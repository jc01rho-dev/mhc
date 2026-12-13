//! Port of senpi `packages/coding-agent/src/core/session-entry-file.ts`'s `LineByteRanges`
//! (senpi#7445, #3968): the byte range of every parsed line, so a session entry's body can be read
//! back from the file later instead of being held in memory for the whole session.
//!
//! Opening a session records where each line starts and ends. A reader that needs one entry's body
//! asks the file for that range instead of the session keeping every long string resident.

use std::ops::Range;

/// The byte range of every parsed line of a session file, in file order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineByteRanges {
    /// One range per line, `start..end` in bytes, `end` exclusive and covering the line's own text
    /// without its terminating `\n` (a `\r\n` line stops before the `\r`).
    ranges: Vec<Range<usize>>,
}

impl LineByteRanges {
    /// Records the ranges of `content`'s lines, in order.
    ///
    /// A trailing newline does not open an empty final line, matching how a session file is written
    /// (each entry is one `\n`-terminated line).
    pub fn of(content: &str) -> LineByteRanges {
        let bytes = content.as_bytes();
        let mut ranges = Vec::new();
        let mut start = 0;
        for (index, byte) in bytes.iter().enumerate() {
            if *byte != b'\n' {
                continue;
            }
            let mut end = index;
            if end > start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
            ranges.push(start..end);
            start = index + 1;
        }
        if start < bytes.len() {
            ranges.push(start..bytes.len());
        }
        LineByteRanges { ranges }
    }

    /// How many lines were recorded.
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// The range of line `index`, when it was recorded.
    pub fn get(&self, index: usize) -> Option<Range<usize>> {
        self.ranges.get(index).cloned()
    }

    /// The text of line `index` in `content`, when both the line and its range are present.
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
    }

    #[test]
    fn a_file_without_a_trailing_newline_still_records_its_last_line() {
        let content = "first\nsecond";
        let ranges = LineByteRanges::of(content);
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges.line(content, 1), Some("second"));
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
}
