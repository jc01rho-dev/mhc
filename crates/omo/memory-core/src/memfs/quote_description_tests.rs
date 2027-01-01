use super::quote_unsafe_description;
use crate::memfs::frontmatter_validation::describe_frontmatter_violation;

fn note(value: &str, newline: &str) -> String {
    [
        "---",
        &format!("description: {value}"),
        "kind: note",
        "---",
        "description: the body: stays",
        "",
    ]
    .join(newline)
}

#[test]
fn an_unsafe_plain_description_is_quoted_and_reads_the_same() {
    for value in [
        "Topic (2026-12-24) - working brief: step-1 objective",
        "Ports #1 and #2: which is which",
        "He said \"no\": twice",
        "C:\\notes: where they are",
        "@team: who owns what",
        "ends with a colon:",
    ] {
        for newline in ["\n", "\r\n"] {
            let quoted = quote_unsafe_description(&note(value, newline)).expect("quoted");
            assert_eq!(
                quoted,
                note(&serde_json::to_string(value).unwrap(), newline)
            );
            assert_eq!(describe_frontmatter_violation(&quoted), None);
        }
    }
}

#[test]
fn a_safe_or_ambiguous_description_is_left_alone() {
    for (name, content) in [
        ("a safe description", note("Where the notes are", "\n")),
        ("one that is quoted", note("\"brief: step 1\"", "\n")),
        (
            "one whose quotes do not close",
            note("\"brief\": step 1", "\n"),
        ),
        ("a block scalar", note("|", "\n")),
        (
            "two descriptions",
            "---\ndescription: a: b\ndescription: c: d\n---\nx\n".to_string(),
        ),
        ("no frontmatter", "description: a: b\n".to_string()),
    ] {
        assert_eq!(quote_unsafe_description(&content), None, "{name}");
    }
}
