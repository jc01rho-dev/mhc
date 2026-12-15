//! The workspace lint set and this crate's restatement of it must not drift apart.
//!
//! Cargo will not inherit workspace lints and override one in the same manifest, so maho-tools
//! restates [workspace.lints] with only unsafe_code relaxed to deny. This test reads both
//! manifests as text and fails when the workspace set gains, loses or renames a lint without
//! this crate's restatement following it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

type LintTable = BTreeMap<String, String>;

fn lint_tables(text: &str, prefix: &str) -> BTreeMap<String, LintTable> {
    let mut tables: BTreeMap<String, LintTable> = BTreeMap::new();
    let mut current: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            let name = line.trim_start_matches('[').trim_end_matches(']').trim();
            current = name
                .strip_prefix(prefix)
                .map(str::to_owned)
                .filter(|_| !name.starts_with("["));
            if let Some(name) = &current {
                tables.entry(name.clone()).or_default();
            }
            continue;
        }
        if let Some(name) = &current
            && let Some((key, value)) = line.split_once('=')
        {
            let value = value.trim().trim_matches('"');
            if !value.is_empty() {
                let key = key.trim();
                if key
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
                {
                    tables
                        .entry(name.clone())
                        .or_default()
                        .insert(key.to_owned(), value.to_owned());
                }
            }
        }
    }
    tables
}

fn manifest(start: &Path) -> String {
    let mut dir = Some(start);
    while let Some(current) = dir {
        let candidate = current.join("Cargo.toml");
        if candidate.is_file() {
            let text = std::fs::read_to_string(&candidate).expect("manifest readable");
            if text.contains("[workspace.lints.rust]") {
                return text;
            }
        }
        dir = current.parent();
    }
    panic!("workspace Cargo.toml not found above {}", start.display());
}

#[test]
fn the_tools_lint_restatement_matches_the_workspace_set_apart_from_unsafe_code() {
    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = lint_tables(&manifest(&crate_root), "workspace.lints.");
    let own = lint_tables(
        &std::fs::read_to_string(crate_root.join("Cargo.toml")).expect("own manifest readable"),
        "lints.",
    );
    assert_eq!(
        workspace.keys().collect::<Vec<_>>(),
        own.keys().collect::<Vec<_>>(),
        "both lint tables must restate the same groups",
    );
    for (group, want) in &workspace {
        let got = own.get(group).expect("group present in both");
        if group == "rust" {
            assert_eq!(got.get("unsafe_code").map(String::as_str), Some("deny"));
            let mut rest = got.clone();
            rest.remove("unsafe_code");
            let mut want_rest = want.clone();
            want_rest.remove("unsafe_code");
            assert_eq!(rest, want_rest, "rust lints apart from unsafe_code");
        } else {
            assert_eq!(got, want, "{group} lints");
        }
    }
}
