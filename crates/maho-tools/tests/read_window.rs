use maho_tools::{definition::*, model_only_text::model_only_text, read::*, truncate::*};
use serde_json::json;
use std::sync::Arc;

async fn read_bytes(
    bytes: &[u8],
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<ToolResult, ToolError> {
    let dir = tempfile::tempdir().expect("fixture directory");
    std::fs::write(dir.path().join("example.txt"), bytes).expect("fixture file");
    let tool = create_read_tool_definition(dir.path().into(), ReadToolOptions::default());
    let mut params = json!({"path": "example.txt"});
    if let Some(offset) = offset {
        params["offset"] = json!(offset);
    }
    if let Some(limit) = limit {
        params["limit"] = json!(limit);
    }
    (tool.execute)(ToolCall {
        id: "bytes",
        params,
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
}

struct FullTextFolder;

impl ReadFolder for FullTextFolder {
    fn summarize<'a>(&'a self, input: ReadSummaryInput<'a>) -> ToolFuture<'a, Option<String>> {
        Box::pin(async move {
            assert_eq!(input.offset, Some(2));
            assert_eq!(input.limit, Some(1));
            assert!(input.truncated);
            Ok(Some(input.text.to_owned()))
        })
    }
}

#[tokio::test]
async fn custom_folder_can_recover_full_lossy_text_from_truncated_window() {
    // Given invalid UTF-8 outside an oversized requested line and a trailing empty line.
    let dir = tempfile::tempdir().expect("fixture directory");
    let bytes = [
        b"\xff\r\n".as_slice(),
        &vec![b'a'; DEFAULT_MAX_BYTES + 1],
        b"\nend\n",
    ]
    .concat();
    std::fs::write(dir.path().join("fixture"), &bytes).expect("fixture file");
    let tool = create_read_tool_definition(
        dir.path().into(),
        ReadToolOptions {
            folder: Some(Arc::new(FullTextFolder)),
            ..Default::default()
        },
    );
    // When the custom folder chooses to return the original file as its summary.
    let result = (tool.execute)(ToolCall {
        id: "folder",
        params: json!({"path":"fixture","offset":2,"limit":1}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("read tool result");
    // Then the summary supersedes truncation, with no truncation details or notice.
    let [
        ToolContent::Text {
            text,
            audience: None,
        },
    ] = result.content.as_slice()
    else {
        panic!("expected a single visible summary");
    };
    assert_eq!(text.as_str(), String::from_utf8_lossy(&bytes));
    eprintln!(
        "RP2_OWNER {}",
        serde_json::json!({"tag": "folder", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": {"length":text.len(),"prefix":text.get(..5),"suffix":text.get(text.len()-5..),"aCount":text.bytes().filter(|b| *b == b'a').count(),"detailsAbsent":result.details.is_none()}})
    );
    assert!(result.details.is_none());
}

struct SelectedTextFolder;

impl ReadFolder for SelectedTextFolder {
    fn accepts_truncated_selection(&self) -> bool {
        true
    }

    fn summarize<'a>(&'a self, input: ReadSummaryInput<'a>) -> ToolFuture<'a, Option<String>> {
        Box::pin(async move {
            assert_eq!(input.offset, Some(2));
            assert_eq!(input.limit, Some(2));
            assert!(input.truncated);
            assert_eq!(input.text, "a".repeat(30_000));
            Ok(Some(input.text.to_owned()))
        })
    }
}

#[tokio::test]
async fn custom_folder_summarizes_the_truncated_selected_text() {
    // Given invalid UTF-8 outside a selected range whose second line overflows the byte budget.
    let dir = tempfile::tempdir().expect("fixture directory");
    let bytes = [
        b"\xff\r\n".as_slice(),
        &vec![b'a'; 30_000],
        b"\n",
        &vec![b'b'; 30_000],
        b"\n",
    ]
    .concat();
    std::fs::write(dir.path().join("fixture"), &bytes).expect("fixture file");
    let tool = create_read_tool_definition(
        dir.path().into(),
        ReadToolOptions {
            folder: Some(Arc::new(SelectedTextFolder)),
            ..Default::default()
        },
    );
    // When the custom folder chooses to return the selected truncated text as its summary.
    let result = (tool.execute)(ToolCall {
        id: "folder",
        params: json!({"path":"fixture","offset":2,"limit":2}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("read tool result");
    // Then the summary supersedes truncation, with no truncation details or notice.
    let [
        ToolContent::Text {
            text,
            audience: None,
        },
    ] = result.content.as_slice()
    else {
        panic!("expected a single visible summary");
    };
    assert_eq!(text.as_str(), "a".repeat(30_000));
    eprintln!(
        "RP2_OWNER {}",
        serde_json::json!({"tag": "folder", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": {"length":text.len(),"prefix":text.get(..5),"suffix":text.get(text.len()-5..),"aCount":text.bytes().filter(|b| *b == b'a').count(),"detailsAbsent":result.details.is_none()}})
    );
    assert!(result.details.is_none());
}

#[tokio::test]
async fn an_offset_at_the_line_after_a_trailing_newline_is_past_the_end() {
    // Given a one-line file whose newline ends the line rather than starting a second one.
    let dir = tempfile::tempdir().expect("fixture directory");
    std::fs::write(dir.path().join("fixture"), "only\n").expect("fixture file");
    let tool = create_read_tool_definition(dir.path().into(), ReadToolOptions::default());
    // When the offset names that phantom line.
    let result = (tool.execute)(ToolCall {
        id: "past-end",
        params: json!({"path":"fixture","offset":2}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await;
    // Then it is rejected as past the end of a one-line file.
    let Err(error) = result else {
        panic!("an offset past the last line must be rejected");
    };
    let message = error.to_string();
    assert!(
        message.contains("beyond end of file") && message.contains("(1 lines total)"),
        "{message}"
    );
}

#[tokio::test]
async fn a_trailing_newline_does_not_inflate_the_continue_hint() {
    // Given two lines, the last one ended by a newline (not a third empty line).
    let dir = tempfile::tempdir().expect("fixture directory");
    std::fs::write(dir.path().join("fixture"), "a\nb\n").expect("fixture file");
    let tool = create_read_tool_definition(dir.path().into(), ReadToolOptions::default());
    // When only the first line is read.
    let result = (tool.execute)(ToolCall {
        id: "window",
        params: json!({"path":"fixture","offset":1,"limit":1}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("read tool result");
    // Then the hint counts the one remaining line and points at offset 2.
    let hint = result
        .content
        .iter()
        .find_map(|part| match part {
            ToolContent::Text {
                text,
                audience: Some(audience),
            } if audience == "model" => Some(text.clone()),
            _ => None,
        })
        .expect("continue hint");
    assert_eq!(hint, "[1 more lines in file. Use offset=2 to continue.]");
}

#[tokio::test]
async fn reading_the_last_real_line_asks_for_no_more() {
    // Given two lines, the last one ended by a newline.
    let dir = tempfile::tempdir().expect("fixture directory");
    std::fs::write(dir.path().join("fixture"), "a\nb\n").expect("fixture file");
    let tool = create_read_tool_definition(dir.path().into(), ReadToolOptions::default());
    // When the last real line is read at a limit boundary.
    let result = (tool.execute)(ToolCall {
        id: "tail",
        params: json!({"path":"fixture","offset":2,"limit":1}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("read tool result");
    // Then the window covers the end of the file and no continue hint is offered.
    assert!(
        !result.content.iter().any(|part| matches!(
            part,
            ToolContent::Text {
                audience: Some(audience),
                ..
            } if audience == "model"
        )),
        "a hint would point past the last real line: {:?}",
        result.content
    );
}

#[tokio::test]
async fn a_file_at_the_line_cap_ending_with_a_newline_is_not_truncated() {
    // Given exactly the line cap, with every line ended by a newline.
    let dir = tempfile::tempdir().expect("fixture directory");
    let text: String = (1..=2000).map(|line| format!("line{line}\n")).collect();
    std::fs::write(dir.path().join("fixture"), &text).expect("fixture file");
    let tool = create_read_tool_definition(dir.path().into(), ReadToolOptions::default());
    // When it is read whole.
    let result = (tool.execute)(ToolCall {
        id: "cap",
        params: json!({"path":"fixture"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("read tool result");
    // Then no truncation is reported, so no hint can point at a rejected offset.
    assert!(result.details.is_none(), "{:?}", result.details);
    assert!(
        !result.content.iter().any(|part| matches!(
            part,
            ToolContent::Text {
                audience: Some(audience),
                ..
            } if audience == "model"
        )),
        "unexpected notice: {:?}",
        result.content
    );
}

#[test]
fn truncation_priority_when_partial_tail_reaches_line_cap() {
    // Given one permitted line and bytes that cut inside the final UTF-8 character.
    let options = TruncationOptions {
        max_lines: 1,
        max_bytes: 2,
    };
    // When truncating from the tail, the final LF is a terminator rather than its own line.
    let result = truncate_tail("one\r\n한\n", options);
    // Then the partial line counts even when no whole character fit, and lines take priority.
    assert_eq!(result.truncated_by.as_deref(), Some("lines"));
    assert!(result.last_line_partial);
    assert_eq!(
        (result.total_lines, result.output_lines, result.output_bytes),
        (2, 1, 0)
    );
    eprintln!(
        "RP2_OWNER {}",
        serde_json::json!({"tag": "cap", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": result})
    );
    assert_eq!(result.content, "");
}

#[tokio::test]
async fn selects_utf8_range_preserving_bom_crlf_and_malformed_bytes() {
    let mut body = b"ignored\n".repeat(40_000);
    body.extend_from_slice("\u{FEFF}한글 🚲\r\n".as_bytes());
    body.push(0xc2);
    body.extend_from_slice(b"\nnot selected\n");
    let result = read_bytes(&body, Some(40_001), Some(2))
        .await
        .expect("range read");
    assert_eq!(
        result.content,
        vec![
            ToolContent::text("\u{FEFF}한글 🚲\r\n\u{FFFD}\n"),
            model_only_text("[1 more lines in file. Use offset=40003 to continue.]"),
        ]
    );
    assert!(result.details.is_none());
}

#[tokio::test]
async fn preserves_empty_rows_and_multibyte_line_numbers() {
    let bytes = "한글\n\nx\n".as_bytes();
    let middle = read_bytes(bytes, Some(2), Some(1))
        .await
        .expect("empty middle line");
    assert_eq!(
        middle.content,
        vec![model_only_text(
            "[1 more lines in file. Use offset=3 to continue.]"
        )]
    );
    let last = read_bytes(bytes, Some(3), None).await.expect("last line");
    assert_eq!(last.content, vec![ToolContent::text("x\n")]);
    let err = read_bytes(bytes, Some(4), None)
        .await
        .expect_err("past EOF");
    assert!(
        err.to_string()
            .contains("Offset 4 is beyond end of file (3 lines total)"),
        "{err}"
    );
}

#[tokio::test]
async fn reports_first_selected_line_size_and_counts_only_selected_bytes_on_overflow() {
    let bytes = format!("ignored\n{}\nend\nignored", "🚲".repeat(13_312));
    let result = read_bytes(bytes.as_bytes(), Some(2), Some(2))
        .await
        .expect("overflow read");
    assert_eq!(
        result.content,
        vec![model_only_text(
            "[Line 2 is 52.0KB, exceeds 50.0KB limit. Use bash: sed -n '2p' example.txt | head -c 51200]"
        )]
    );
    let truncation = &result.details.expect("details")["truncation"];
    assert_eq!(truncation["totalLines"], 2);
    assert_eq!(truncation["totalBytes"], 53_252);
    assert_eq!(truncation["outputLines"], 0);
    assert_eq!(truncation["outputBytes"], 0);
    assert_eq!(truncation["truncatedBy"], "bytes");
    assert_eq!(truncation["firstLineExceedsLimit"], true);
}

#[tokio::test]
async fn measures_oversized_first_line_after_replacement_decoding() {
    let mut bytes = b"skip\n".to_vec();
    bytes.extend(std::iter::repeat_n(b'x', 51_199));
    bytes.extend_from_slice(&[0xff, b'\n']);
    bytes.extend_from_slice(b"last");
    let result = read_bytes(&bytes, Some(2), None)
        .await
        .expect("replacement overflow");
    let truncation = &result.details.expect("details")["truncation"];
    assert_eq!(truncation["totalBytes"], 51_207);
    assert_eq!(truncation["firstLineExceedsLimit"], true);
    assert_eq!(
        result.content,
        vec![model_only_text(
            "[Line 2 is 50.0KB, exceeds 50.0KB limit. Use bash: sed -n '2p' example.txt | head -c 51200]"
        )]
    );
}

#[tokio::test]
async fn uses_whole_file_line_count_in_truncated_selection_and_excludes_trailing_lf_in_details() {
    let bytes = b"x\n".repeat(2_004);
    let whole = read_bytes(&bytes, None, None).await.expect("whole read");
    assert_eq!(
        whole.content.last(),
        Some(&model_only_text(
            "[Showing lines 1-2000 of 2004. Use offset=2001 to continue.]"
        ))
    );
    let whole_trunc = &whole.details.expect("whole details")["truncation"];
    assert_eq!(whole_trunc["totalLines"], 2_004);
    assert_eq!(whole_trunc["totalBytes"], 4_008);

    let selected = read_bytes(&bytes, Some(2), Some(2_002))
        .await
        .expect("selected read");
    assert_eq!(
        selected.content.last(),
        Some(&model_only_text(
            "[Showing lines 2-2001 of 2004. Use offset=2002 to continue.]"
        ))
    );
    let selected_trunc = &selected.details.expect("selected details")["truncation"];
    assert_eq!(selected_trunc["totalLines"], 2_002);
    assert_eq!(selected_trunc["totalBytes"], 4_003);
}

#[tokio::test]
async fn counts_decoded_replacement_bytes_at_exact_limit_and_on_single_line_clip() {
    let start = "x".repeat(51_197);
    let mut malformed = start.as_bytes().to_vec();
    malformed.extend_from_slice(&[0xe2, 0x82]);
    let literal = format!("{start}\u{FFFD}").into_bytes();
    for line in [malformed, literal] {
        let exact = read_bytes(&line, None, None).await.expect("exact limit");
        assert!(exact.details.is_none());
        assert_eq!(
            exact.content,
            vec![ToolContent::text(format!("{start}\u{FFFD}"))]
        );

        let mut overflow_bytes = line;
        overflow_bytes.extend_from_slice(b"\na\nb");
        let overflow = read_bytes(&overflow_bytes, None, None)
            .await
            .expect("overflow");
        let truncation = &overflow.details.expect("details")["truncation"];
        assert_eq!(truncation["content"], format!("{start}\u{FFFD}"));
        assert_eq!(truncation["totalBytes"], 51_204);
        assert_eq!(truncation["outputBytes"], 51_200);
        assert_eq!(truncation["outputLines"], 1);
        assert_eq!(truncation["truncatedBy"], "bytes");
        assert_eq!(
            overflow.content.first(),
            Some(&ToolContent::text(format!("{start}\u{FFFD}\n")))
        );
    }
}

#[tokio::test]
async fn finds_row_boundaries_across_chunk_widths_without_neighbor_leak() {
    for width in [0usize, 1, 2, 3, 4, 63, 64, 65, 4097] {
        let visible = "\u{000b}汉🌐\r";
        let encoded = format!("{}\n{visible}\n\nend", "a".repeat(width));
        let mut backing = vec![b'\n'; encoded.len() + 6];
        backing[3..3 + encoded.len()].copy_from_slice(encoded.as_bytes());
        let result = read_bytes(&backing[3..backing.len() - 3], Some(2), Some(1))
            .await
            .expect("row boundary read");
        assert_eq!(
            result.content,
            vec![
                ToolContent::text(format!("{visible}\n")),
                model_only_text("[2 more lines in file. Use offset=3 to continue.]"),
            ]
        );
    }
}

#[tokio::test]
async fn keeps_selected_lines_intact_when_invalid_bytes_straddle_clipping_boundary() {
    let mut bytes = b"skip\n".to_vec();
    bytes.extend_from_slice(&[0x80, b'\n', 0xe2, 0x82, b'\n']);
    bytes.extend(std::iter::repeat_n(b'x', 51_200));
    bytes.extend_from_slice(&[0xff, b'\n']);
    bytes.extend_from_slice(b"ignore");
    let result = read_bytes(&bytes, Some(2), Some(3))
        .await
        .expect("straddling invalid bytes");
    let truncation = &result.details.expect("details")["truncation"];
    assert_eq!(truncation["content"], "\u{FFFD}\n\u{FFFD}");
    assert_eq!(truncation["totalLines"], 3);
    assert_eq!(truncation["totalBytes"], 51_211);
    assert_eq!(truncation["outputLines"], 2);
    assert_eq!(truncation["outputBytes"], 7);
    assert_eq!(truncation["truncatedBy"], "bytes");
    assert_eq!(
        result.content.first(),
        Some(&ToolContent::text("\u{FFFD}\n\u{FFFD}\n"))
    );
}
