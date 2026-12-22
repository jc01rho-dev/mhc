use super::index::GrepToolDetails;
use crate::{definition::ToolContent, model_only_text::model_only_text};
pub fn display_path(path: &str) -> String {
    if path.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}') {
        serde_json::Value::String(path.into()).to_string()
    } else {
        path.into()
    }
}
/// `Math.round`: halves round toward +infinity, unlike Rust's `{:.0}` (half to even).
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}
/// The first line of an incomplete search (status "partial"): why it stopped short, how much of the
/// ordered walk it covered, and how to continue. None for a complete search.
fn incomplete_headline(result: &GrepToolDetails) -> Option<String> {
    if result.status != "partial" {
        return None;
    }
    let scan = &result.scan;
    let why = if scan["timedOut"] == true {
        format!("timed out after {} ms", result.timeout_ms)
    } else {
        String::new()
    };
    let searched = scan["filesSearched"].as_u64().unwrap_or(0);
    let covered = match scan["filesTotal"].as_u64() {
        Some(total) => format!("searched {searched} of {total} candidate files"),
        None => format!("searched {searched} files before the file walk finished (total unknown)"),
    };
    let unread = unread_files(result);
    let next = match &result.resume {
        Some(cursor) => format!("continue with resume: {}", json_string(cursor)),
        None if unread > 0 => {
            format!("grep the {unread} file(s) listed without lines directly to read them")
        }
        None if scan["timedOut"] == true => {
            "raise timeoutMs or narrow path/glob to cover the rest".into()
        }
        None => "read those files directly to see the content that was not searched".into(),
    };
    Some(format!("INCOMPLETE ({why}): {covered}; {next}."))
}
/// Matching files whose lines the timed-out second phase never read; listed by path with no count.
fn unread_files(result: &GrepToolDetails) -> usize {
    if result.match_count.is_none() {
        return 0;
    }
    result
        .file_matches
        .iter()
        .filter(|file| file.count.is_none())
        .count()
}
/// `JSON.stringify` of a string: quoted with the JS escapes this tool's paths need.
fn json_string(value: &str) -> String {
    serde_json::Value::String(value.into()).to_string()
}
pub fn format_grep_content(result: &GrepToolDetails) -> Vec<ToolContent> {
    let headline = incomplete_headline(result);
    let mut blocks: Vec<String> = headline.iter().cloned().collect();
    if !result.matches.is_empty() {
        for file in &result.file_matches {
            let mut lines = vec![display_path(&file.path)];
            lines.extend(
                result
                    .matches
                    .iter()
                    .filter(|m| m.path == file.path)
                    .map(|r| {
                        format!(
                            "{}{} {}",
                            r.line,
                            if r.is_context { '-' } else { ':' },
                            r.text
                        )
                    }),
            );
            blocks.push(lines.join("\n"));
        }
    } else if result.file_count > 0 {
        blocks.push(
            result
                .file_matches
                .iter()
                .map(|f| match f.count {
                    Some(n) => format!("{}: {n}", display_path(&f.path)),
                    None => display_path(&f.path),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    } else if headline.is_some() {
        blocks.push("0 matches in the files searched so far.".into());
    } else {
        blocks.push(match result.status.as_str() {
            "pageEnd" => format!("No more results (skip={})", result.skip),
            _ => match &result.resumed_after {
                Some(cursor) => format!("No matches found after {}", json_string(cursor)),
                None => "No matches found".into(),
            },
        });
    }
    let scan = &result.scan;
    let mut notes = Vec::new();
    if let Some(n) = scan["skippedBinary"].as_u64().filter(|n| *n > 0) {
        notes.push(format!("Skipped {n} binary file(s)."));
    }
    if let Some(paths) = scan["missingPaths"].as_array().filter(|v| !v.is_empty()) {
        notes.push(format!(
            "Skipped missing path(s): {}",
            paths
                .iter()
                .filter_map(|p| p.as_str())
                .map(display_path)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if scan["regexEngine"] == "pcre2" {
        notes.push("Regex unsupported by the native engine; matched with ripgrep --pcre2.".into());
    }
    match scan["patternKind"].as_str() {
        Some("literal") => notes.push(format!(
            "Pattern searched literally: {}",
            scan["effectivePattern"].as_str().unwrap_or_default()
        )),
        Some("sanitized") => notes.push(format!(
            "Pattern sanitized: {}",
            scan["effectivePattern"].as_str().unwrap_or_default()
        )),
        _ => {}
    }
    let incomplete = match (&headline, &result.resume) {
        (Some(_), Some(cursor)) => format!(
            " complete=false total={} resume={}",
            scan["filesTotal"]
                .as_u64()
                .map_or("unknown".into(), |n| n.to_string()),
            json_string(cursor)
        ),
        (Some(_), None) => format!(
            " complete=false total={} resume=none",
            scan["filesTotal"]
                .as_u64()
                .map_or("unknown".into(), |n| n.to_string())
        ),
        (None, _) => String::new(),
    };
    let footer = format!(
        "[grep: matches={} files={} searched={} elapsedMs={} engine={} nextSkip={}{incomplete}]",
        result.match_count.map_or("n/a".into(), |n| n.to_string()),
        result.file_count,
        scan["filesSearched"],
        js_round(scan["elapsedMs"].as_f64().unwrap_or(0.0)).max(0.0),
        result.engine,
        result.next_skip.map_or("none".into(), |n| n.to_string())
    );
    vec![
        ToolContent::text(format!(
            "{}\n{}",
            blocks.join("\n\n"),
            if notes.is_empty() {
                String::new()
            } else {
                format!("\n{}", notes.join("\n"))
            }
        )),
        model_only_text(footer),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grep::index::{FileMatch, GrepToolDetails};
    use serde_json::{Value, json};

    fn scan(files_searched: u64, files_total: Option<u64>, timed_out: bool) -> Value {
        json!({
            "counts": {"matches": 0, "files": 0, "exact": !timed_out},
            "filesSearched": files_searched,
            "filesTotal": files_total,
            "resumeAfter": Value::Null,
            "limitReached": false,
            "perFileLimitReached": false,
            "skippedBinary": 0,
            "missingPaths": [],
            "warnings": [],
            "timedOut": timed_out,
            "elapsedMs": 5.0,
            "effectivePattern": "needle",
            "patternKind": "regex",
            "regexEngine": "rust",
        })
    }

    fn details(status: &str, resume: Option<&str>, scan: Value) -> GrepToolDetails {
        GrepToolDetails {
            version: 1,
            engine: "native".into(),
            status: status.into(),
            complete: status != "partial",
            resume: resume.map(str::to_owned),
            resumed_after: None,
            timeout_ms: 30000,
            cwd: "/tmp/project".into(),
            paths: vec!["/tmp/project".into()],
            matches: Vec::new(),
            file_matches: Vec::new(),
            match_count: Some(0),
            file_count: 0,
            skip: 0,
            next_skip: None,
            file_limit_reached: false,
            per_file_limit_reached: false,
            total_limit_reached: false,
            scan,
            lines_truncated: false,
        }
    }

    fn text(blocks: &[ToolContent]) -> &str {
        match &blocks[0] {
            ToolContent::Text { text, .. } => text,
            ToolContent::Image { .. } | ToolContent::Audio { .. } | ToolContent::Video { .. } => "",
        }
    }

    #[test]
    fn elapsed_rounds_halves_up_like_math_round() {
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(3.5), 4.0);
        assert_eq!(js_round(2.4), 2.0);
        assert_eq!(js_round(-0.5), 0.0);
    }

    /// senpi test/grep/renderer.test.ts: an incomplete no-match search leads with INCOMPLETE.
    #[test]
    fn incomplete_no_match_search_leads_with_incomplete_and_a_resume_cursor() {
        let incomplete = details(
            "partial",
            Some("logs/0398.jsonl"),
            scan(398, Some(1533), true),
        );
        let blocks = format_grep_content(&incomplete);
        let first = text(&blocks).lines().next().unwrap_or_default();
        assert_eq!(
            first,
            "INCOMPLETE (timed out after 30000 ms): searched 398 of 1533 candidate files; continue with resume: \"logs/0398.jsonl\"."
        );
        assert!(!text(&blocks).contains("No matches"));
        match &blocks[1] {
            ToolContent::Text { text: footer, .. } => assert_eq!(
                footer,
                "[grep: matches=0 files=0 searched=398 elapsedMs=5 engine=native nextSkip=none complete=false total=1533 resume=\"logs/0398.jsonl\"]"
            ),
            ToolContent::Image { .. } | ToolContent::Audio { .. } | ToolContent::Video { .. } => {
                panic!("footer is model text")
            }
        }
    }

    /// senpi 7252-grep-incomplete-not-success.test.ts: unread files are listed by path, not dropped.
    #[test]
    fn files_a_timed_out_content_phase_never_read_are_listed_by_path() {
        let mut result = details("partial", None, scan(100, Some(100), true));
        result.matches = Vec::new();
        result.file_matches = vec![FileMatch {
            path: "0072.txt".into(),
            count: None,
        }];
        result.match_count = Some(0);
        result.file_count = 1;
        let blocks = format_grep_content(&result);
        let text = text(&blocks);
        assert_eq!(
            text.lines().next().unwrap_or_default(),
            "INCOMPLETE (timed out after 30000 ms): searched 100 of 100 candidate files; grep the 1 file(s) listed without lines directly to read them."
        );
        assert!(text.contains("\n0072.txt\n"));
    }

    /// A complete search keeps its unchanged output.
    #[test]
    fn complete_search_keeps_the_plain_no_match_output() {
        let complete = details("noMatch", None, scan(4, Some(4), false));
        let blocks = format_grep_content(&complete);
        assert_eq!(text(&blocks), "No matches found\n");
        match &blocks[1] {
            ToolContent::Text { text: footer, .. } => {
                assert_eq!(
                    footer,
                    "[grep: matches=0 files=0 searched=4 elapsedMs=5 engine=native nextSkip=none]"
                );
            }
            ToolContent::Image { .. } | ToolContent::Audio { .. } | ToolContent::Video { .. } => {
                panic!("footer is model text")
            }
        }
    }

    /// A resumed complete search says which cursor it continued from.
    #[test]
    fn resumed_complete_search_names_the_cursor() {
        let mut resumed = details("noMatch", None, scan(4, Some(4), false));
        resumed.resumed_after = Some("b.ts".into());
        let blocks = format_grep_content(&resumed);
        assert_eq!(text(&blocks), "No matches found after \"b.ts\"\n");
    }

    /// A timed-out walk whose total is unknown still states how far it got.
    #[test]
    fn incomplete_walk_with_unknown_total_says_so() {
        let result = details("partial", None, scan(12, None, true));
        let blocks = format_grep_content(&result);
        assert_eq!(
            text(&blocks).lines().next().unwrap_or_default(),
            "INCOMPLETE (timed out after 30000 ms): searched 12 files before the file walk finished (total unknown); raise timeoutMs or narrow path/glob to cover the rest."
        );
    }

    #[test]
    fn no_prefix_or_oversized_note_survives_the_new_contract() {
        let mut complete = details("ok", None, scan(4, Some(4), false));
        complete.scan["skippedBinary"] = json!(2);
        let blocks = format_grep_content(&complete);
        let text = text(&blocks);
        assert!(text.contains("Skipped 2 binary file(s)."));
        assert!(!text.contains("4 MiB"));
        assert!(!text.contains("Partial coverage"));
        assert!(complete.scan.get("prefixSearched").is_none());
        assert!(complete.scan.get("skippedOversized").is_none());
    }
}
