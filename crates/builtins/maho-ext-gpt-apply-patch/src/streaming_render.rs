use crate::{
    streaming_parser::StreamingPatchParser,
    types::{ParsedPatch, PatchChunk},
};

/// How far an added file's body was scanned and its non-empty line count so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AddedLineScan {
    pub scanned: usize,
    pub count: usize,
}

/// Per added-file hunk scan progress, keyed by the hunk's position in the live hunk list.
#[derive(Default)]
pub struct AddedLineCounts {
    scans: Vec<Option<AddedLineScan>>,
}

impl AddedLineCounts {
    fn get(&self, index: usize) -> Option<AddedLineScan> {
        self.scans.get(index).copied().flatten()
    }

    fn set(&mut self, index: usize, scan: AddedLineScan) {
        if self.scans.len() <= index {
            self.scans.resize(index + 1, None);
        }
        self.scans[index] = Some(scan);
    }
}

#[derive(Default)]
pub struct StreamingRenderState {
    parser: Option<StreamingPatchParser>,
    pub input: String,
    pub hunks: Vec<ParsedPatch>,
    pub error: Option<String>,
    /// Per added-file hunk scan progress, cleared with the parser when the stream restarts.
    pub added_line_counts: AddedLineCounts,
}
impl StreamingRenderState {
    pub fn update(&mut self, input: &str) -> &[ParsedPatch] {
        if self.parser.is_none() || !input.starts_with(&self.input) {
            *self = Self {
                parser: Some(StreamingPatchParser::default()),
                ..Default::default()
            };
        }
        match self
            .parser
            .as_mut()
            .expect("initialized parser")
            .push_delta(&input[self.input.len()..])
        {
            Ok(hunks) => {
                self.hunks = hunks;
                self.input = input.into();
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        &self.hunks
    }

    /// Formats the live hunks with this stream's added-file scan progress.
    pub fn format_hunks(&mut self) -> String {
        let Self {
            hunks,
            added_line_counts,
            ..
        } = self;
        format_streaming_hunks(hunks.as_slice(), added_line_counts)
    }
}

// Every streamed delta re-renders the preview, so nothing here may walk a file's whole body: a
// pass per delta over a growing patch is O(n^2) over the stream (omo#16922). The live hunks only
// ever grow by appending, so the non-empty line count of an added file is resumed from where the
// last delta stopped, and the visible tail is read backwards from the end.
fn added_line_count(content: &str, index: usize, added_line_counts: &mut AddedLineCounts) -> usize {
    let cached = added_line_counts
        .get(index)
        .filter(|scan| scan.scanned <= content.len());
    let (mut start, mut count) = cached.map_or((0, 0), |scan| (scan.scanned, scan.count));
    note_scanned(content.len() - start);
    while let Some(offset) = content[start..].find('\n') {
        let end = start + offset;
        if end > start {
            count += 1;
        }
        start = end + 1;
    }
    added_line_counts.set(
        index,
        AddedLineScan {
            scanned: start,
            count,
        },
    );
    if start < content.len() {
        count + 1
    } else {
        count
    }
}

fn added_tail(content: &str, max: usize) -> Vec<String> {
    let mut tail = Vec::new();
    let mut stop = content.len();
    while stop > 0 && tail.len() < max {
        let newline = content[..stop].rfind('\n');
        let line_start = newline.map_or(0, |index| index + 1);
        let line = &content[line_start..stop];
        if !line.is_empty() {
            tail.push(format!("  + {line}"));
        }
        match newline {
            Some(index) => stop = index,
            None => break,
        }
    }
    tail.reverse();
    tail
}

fn update_tail(chunks: &[PatchChunk], max: usize) -> Vec<String> {
    let mut tail = Vec::new();
    for chunk in chunks.iter().rev() {
        if tail.len() >= max {
            break;
        }
        let groups: [(&[String], &str); 3] = [
            (chunk.new_lines.as_slice(), "  + "),
            (chunk.old_lines.as_slice(), "  - "),
            (chunk.change_contexts.as_slice(), "  @@ "),
        ];
        for (lines, prefix) in groups {
            for line in lines.iter().rev() {
                if tail.len() >= max {
                    break;
                }
                note_tail_read();
                tail.push(format!("{prefix}{line}"));
            }
        }
    }
    tail.reverse();
    tail
}

/// The number of diff rows a hunk shows, and its last `max` rows, without materializing the rest.
fn hunk_diff_tail(
    hunk: &ParsedPatch,
    index: usize,
    max: usize,
    added_line_counts: &mut AddedLineCounts,
) -> (usize, Vec<String>) {
    match hunk {
        ParsedPatch::Delete { .. } => (0, Vec::new()),
        ParsedPatch::Add { content, .. } => (
            added_line_count(content, index, added_line_counts),
            added_tail(content, max),
        ),
        ParsedPatch::Update { chunks, .. } => {
            let total = chunks
                .iter()
                .map(|chunk| {
                    chunk.change_contexts.len() + chunk.old_lines.len() + chunk.new_lines.len()
                })
                .sum();
            (total, update_tail(chunks, max))
        }
    }
}

fn hunk_change_counts(
    hunk: &ParsedPatch,
    index: usize,
    added_line_counts: &mut AddedLineCounts,
) -> (usize, usize) {
    match hunk {
        ParsedPatch::Add { content, .. } => {
            (added_line_count(content, index, added_line_counts), 0)
        }
        ParsedPatch::Delete { .. } => (0, 0),
        // added_count/removed_count are tracked by prefix at parse time, so context lines are
        // excluded and a + line equal to a context line still counts as an addition.
        ParsedPatch::Update { chunks, .. } => {
            chunks.iter().fold((0, 0), |(added, removed), chunk| {
                (added + chunk.added_count, removed + chunk.removed_count)
            })
        }
    }
}

// One bounded block per file: sticky header with net counts, then the last N diff lines
// with a "+N lines above" marker when the file outgrew the window.
pub fn format_streaming_hunks(
    hunks: &[ParsedPatch],
    added_line_counts: &mut AddedLineCounts,
) -> String {
    const TAIL_LINES_PER_FILE: usize = 12;
    let mut lines = Vec::new();
    for (index, hunk) in hunks.iter().enumerate() {
        let (added, removed) = hunk_change_counts(hunk, index, added_line_counts);
        let suffix = if added + removed > 0 {
            format!(" (+{added} -{removed})")
        } else {
            String::new()
        };
        let (operation, path) = match hunk {
            ParsedPatch::Add { file_path, .. } => ("Added", file_path.clone()),
            ParsedPatch::Delete { file_path } => ("Deleted", file_path.clone()),
            ParsedPatch::Update {
                file_path,
                move_path,
                ..
            } => match move_path.as_deref().filter(|path| !path.is_empty()) {
                Some(destination) => ("Moved", format!("{file_path} → {destination}")),
                None => ("Edited", file_path.clone()),
            },
        };
        lines.push(format!("• {operation} {path}{suffix}"));
        let (total, tail) = hunk_diff_tail(hunk, index, TAIL_LINES_PER_FILE, added_line_counts);
        if total > TAIL_LINES_PER_FILE {
            lines.push(format!(
                "  … (+{} lines above)",
                total - TAIL_LINES_PER_FILE
            ));
        }
        lines.extend(tail);
    }
    lines.join("\n")
}

#[cfg(test)]
fn note_scanned(bytes: usize) {
    meter::record_scanned(bytes);
}

#[cfg(not(test))]
fn note_scanned(_bytes: usize) {}

#[cfg(test)]
fn note_tail_read() {
    meter::record_tail_read();
}

#[cfg(not(test))]
fn note_tail_read() {}

#[cfg(test)]
mod meter {
    use std::cell::Cell;

    thread_local! {
        static SCANNED_BYTES: Cell<usize> = const { Cell::new(0) };
        static TAIL_READS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record_scanned(bytes: usize) {
        SCANNED_BYTES.with(|cell| cell.set(cell.get() + bytes));
    }

    pub(super) fn take_scanned_bytes() -> usize {
        SCANNED_BYTES.with(|cell| cell.take())
    }

    pub(super) fn record_tail_read() {
        TAIL_READS.with(|cell| cell.set(cell.get() + 1));
    }

    pub(super) fn take_tail_reads() -> usize {
        TAIL_READS.with(|cell| cell.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn streaming_prefix_reuses_state_and_replacement_resets() {
        let mut state = StreamingRenderState::default();
        state.update("*** Begin Patch\n*** Add File: a\n");
        state.update("*** Begin Patch\n*** Add File: a\n+one\n");
        assert_eq!(state.hunks.len(), 1);
        state.update("*** Begin Patch\n*** Delete File: b\n");
        assert_eq!(
            state.hunks,
            [ParsedPatch::Delete {
                file_path: "b".into()
            }]
        );
        assert!(state.error.is_none());
    }
    #[test]
    fn a_restarted_stream_counts_its_added_lines_from_zero() {
        // The old scan offset (after "+aa\n") falls inside the first character of the new body.
        let mut state = StreamingRenderState::default();
        let first = render_patch("*** Begin Patch\n*** Add File: a\n+aa\n+bb\n", &mut state);
        assert!(first.contains("• Added a (+2 -0)"), "{first}");
        let restarted = render_patch("*** Begin Patch\n*** Add File: b\n+가나다\n", &mut state);
        assert!(restarted.contains("• Added b (+1 -0)"), "{restarted}");
        assert!(restarted.contains("  + 가나다"), "{restarted}");
    }
    #[test]
    fn error_retains_previous_input_and_hunks() {
        let mut state = StreamingRenderState::default();
        let input = "*** Begin Patch\n*** Add File: a\n";
        state.update(input);
        state.update(&format!("{input}bad\n"));
        assert!(state.error.is_some());
        assert_eq!(state.input, input);
        assert_eq!(state.hunks.len(), 1);
    }
    #[test]
    fn streaming_hunks_show_counts_and_bound_each_file_to_tail() {
        let patch = "*** Begin Patch\n*** Update File: a\n@@\n-old\n+new\n*** End Patch";
        let hunks = crate::parser::parse_patch(patch).unwrap();
        let rendered = format_streaming_hunks(&hunks, &mut AddedLineCounts::default());
        assert!(rendered.starts_with("• Edited a (+1 -1)"));
        let content = (0..20).map(|line| format!("line {line}\n")).collect();
        let hunks = [ParsedPatch::Add {
            file_path: "b".into(),
            content,
        }];
        let rendered = format_streaming_hunks(&hunks, &mut AddedLineCounts::default());
        let output: Vec<&str> = rendered.lines().collect();
        assert_eq!(output.len(), 14);
        assert_eq!(output[0], "• Added b (+20 -0)");
        assert_eq!(output[1], "  … (+8 lines above)");
        assert_eq!(output[2], "  + line 8");
        assert_eq!(output[13], "  + line 19");
    }
    #[test]
    fn streaming_counts_exclude_context_lines() {
        let patch = "*** Begin Patch\n*** Update File: a\n@@\n ctx\n+ctx\n ctx2\n*** End Patch";
        let hunks = crate::parser::parse_patch(patch).unwrap();
        assert!(
            format_streaming_hunks(&hunks, &mut AddedLineCounts::default())
                .starts_with("• Edited a (+1 -0)")
        );
    }
    fn add_patch(lines: &[String]) -> String {
        let body = lines
            .iter()
            .map(|line| format!("+{line}\n"))
            .collect::<String>();
        format!("*** Begin Patch\n*** Add File: src/big.ts\n{body}*** End Patch\n")
    }
    fn render_patch(input: &str, state: &mut StreamingRenderState) -> String {
        state.update(input);
        format_streaming_hunks(&state.hunks, &mut state.added_line_counts)
    }
    #[test]
    fn a_delta_to_a_long_added_file_never_rescans_the_file_body() {
        let lines = (0..2000)
            .map(|index| format!("line {index} {}", "x".repeat(100)))
            .collect::<Vec<_>>();
        let input = add_patch(&lines);
        let cut = input.find("+line 1999").expect("the last added line");
        let mut state = StreamingRenderState::default();
        render_patch(&input[..cut], &mut state);
        let _ = meter::take_scanned_bytes();

        let output = render_patch(&input[..cut + 20], &mut state);

        let scanned = meter::take_scanned_bytes();
        assert!(scanned < 4096, "the delta rescanned {scanned} bytes");
        assert!(output.contains("• Added src/big.ts (+1999 -0)"));
        assert!(output.contains("  … (+1987 lines above)"));
    }
    #[test]
    fn a_delta_to_a_long_update_hunk_reads_only_the_visible_tail() {
        let new_lines = (0..5000)
            .map(|index| format!("new {index}"))
            .collect::<Vec<_>>();
        let hunks = [ParsedPatch::Update {
            file_path: "src/a.ts".into(),
            move_path: None,
            chunks: vec![PatchChunk {
                change_contexts: vec!["fn".into()],
                old_lines: vec!["old".into()],
                new_lines,
                context_line_indices: Vec::new(),
                is_end_of_file: false,
                added_count: 5000,
                removed_count: 1,
            }],
        }];
        let mut added_line_counts = AddedLineCounts::default();
        let _ = meter::take_tail_reads();

        let output = format_streaming_hunks(&hunks, &mut added_line_counts);

        let reads = meter::take_tail_reads();
        assert!(reads <= 12, "the tail read {reads} lines");
        assert!(output.contains("• Edited src/a.ts (+5000 -1)"));
        assert!(output.contains("  … (+4990 lines above)"));
        assert!(output.contains("  + new 4999"));
    }
    #[test]
    fn rendering_delta_by_delta_shows_exactly_what_one_render_of_the_whole_input_shows() {
        let mut lines = vec![
            "*** Begin Patch".to_owned(),
            "*** Add File: src/a.ts".to_owned(),
        ];
        for index in 0..30 {
            lines.push(if index % 7 == 0 {
                "+".to_owned()
            } else {
                format!("+added {index}")
            });
        }
        lines.extend([
            "*** Update File: src/b.ts".to_owned(),
            "@@ first".to_owned(),
            " keep".to_owned(),
            "-gone".to_owned(),
            "+came".to_owned(),
            "@@ second".to_owned(),
        ]);
        for index in 0..20 {
            lines.push(format!("+more {index}"));
        }
        lines.extend(["*** End Patch".to_owned(), String::new()]);
        let input = lines.join("\n");

        let mut streamed = StreamingRenderState::default();
        let mut end = 7;
        while end < input.len() {
            render_patch(&input[..end], &mut streamed);
            end += 7;
        }
        let last = render_patch(&input, &mut streamed);

        assert_eq!(
            last,
            render_patch(&input, &mut StreamingRenderState::default())
        );
        assert!(last.contains("• Added src/a.ts (+25 -0)"));
        assert!(last.contains("• Edited src/b.ts (+21 -1)"));
    }
}
