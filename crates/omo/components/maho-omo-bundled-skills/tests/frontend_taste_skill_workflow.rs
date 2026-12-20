use crate::support::{find_bun, skills_root};

use std::process::Command;

use serde_json::Value;
use tempfile::tempdir;

#[test]
fn taste_skill_references_only_bundled_files_and_no_unshipped_scripts() {
    let frontend = skills_root().join("frontend");
    let design = frontend.join("references/design");
    let taste = std::fs::read_to_string(design.join("taste-skill.md"))
        .expect("read bundled taste-skill.md");
    let copywriting = std::fs::read_to_string(design.join("taste-copywriting.md"))
        .expect("read bundled taste-copywriting.md");

    for forbidden in [
        "scripts/style.mjs",
        "scripts/look.mjs",
        "scripts/button.mjs",
        "scripts/gate.mjs",
        "rates.mjs",
        "sign.mjs",
        "references/kit.md",
        "references/writing.md",
        ".taste-skill/look",
    ] {
        assert!(
            !taste.contains(forbidden),
            "taste-skill.md still references unshipped `{forbidden}`"
        );
        assert!(
            !copywriting.contains(forbidden),
            "taste-copywriting.md references unshipped `{forbidden}`"
        );
    }

    for doc in [
        "taste-copywriting.md",
        "_INDEX.md",
        "design-system-architecture.md",
        "dribbble.md",
        "lazyweb.md",
        "stylegallery.md",
        "layout-skill.md",
        "interaction-skill.md",
    ] {
        assert!(
            taste.contains(doc),
            "taste-skill.md should route to bundled design reference `{doc}`"
        );
        let path = design.join(doc);
        assert!(
            path.is_file(),
            "referenced design doc missing from bundle: {}",
            path.display()
        );
    }

    for script in [
        "scripts/perfection/check-accent-stripes.ts",
        "scripts/perfection/check-draft-guard.ts",
        "scripts/detect/cli.ts",
    ] {
        assert!(
            taste.contains(script),
            "taste-skill.md should name bundled verification script `{script}`"
        );
        let path = frontend.join(script);
        assert!(
            path.is_file(),
            "referenced verification script missing from bundle: {}",
            path.display()
        );
    }
}

#[test]
fn taste_skill_bundled_verification_commands_run_from_skill_dir() {
    let Some(bun) = find_bun() else {
        return;
    };

    let frontend = skills_root().join("frontend");
    let dir = tempdir().expect("create tempdir");
    let clean = dir.path().join("clean.tsx");
    let dirty = dir.path().join("dirty.tsx");

    std::fs::write(
        &clean,
        "export function SaveButton() {\n  return <button className=\"px-4 py-2 border-2 border-transparent hover:border-blue-500\">Save</button>;\n}\n",
    )
    .expect("write clean fixture");
    std::fs::write(
        &dirty,
        "export function BadCard() {\n  return <div className=\"border-l-4 border-indigo-500\"><button className=\"hover:border-2\">Save</button></div>;\n}\n",
    )
    .expect("write dirty fixture");

    for script in [
        "scripts/perfection/check-accent-stripes.ts",
        "scripts/perfection/check-draft-guard.ts",
    ] {
        let script_path = frontend.join(script);
        let ok = Command::new(&bun)
            .arg(&script_path)
            .arg(&clean)
            .output()
            .expect("run bundled lint script on clean fixture");
        assert!(
            ok.status.success(),
            "{script} failed on clean fixture:\n{}\n{}",
            String::from_utf8_lossy(&ok.stdout),
            String::from_utf8_lossy(&ok.stderr),
        );

        let flagged = Command::new(&bun)
            .arg(&script_path)
            .arg(&dirty)
            .output()
            .expect("run bundled lint script on dirty fixture");
        assert_eq!(
            flagged.status.code(),
            Some(1),
            "{script} should exit 1 on accent-stripe fixture:\n{}\n{}",
            String::from_utf8_lossy(&flagged.stdout),
            String::from_utf8_lossy(&flagged.stderr),
        );
    }

    let detect_cli = frontend.join("scripts/detect/cli.ts");
    let detect_clean = Command::new(&bun)
        .arg(&detect_cli)
        .arg("--json")
        .arg(&clean)
        .output()
        .expect("run bundled detect cli on clean fixture");
    assert!(
        detect_clean.status.success(),
        "detect cli failed on clean fixture:\n{}\n{}",
        String::from_utf8_lossy(&detect_clean.stdout),
        String::from_utf8_lossy(&detect_clean.stderr),
    );
    let clean_findings: Value =
        serde_json::from_slice(&detect_clean.stdout).expect("parse detect cli clean JSON");
    assert!(
        clean_findings.as_array().is_some_and(Vec::is_empty),
        "expected no detect findings on clean fixture, got: {clean_findings}"
    );

    let detect_dirty = Command::new(&bun)
        .arg(&detect_cli)
        .arg("--json")
        .arg(&dirty)
        .output()
        .expect("run bundled detect cli on dirty fixture");
    assert_eq!(
        detect_dirty.status.code(),
        Some(1),
        "detect cli should exit 1 on dirty fixture:\n{}\n{}",
        String::from_utf8_lossy(&detect_dirty.stdout),
        String::from_utf8_lossy(&detect_dirty.stderr),
    );
    let dirty_findings: Value =
        serde_json::from_slice(&detect_dirty.stdout).expect("parse detect cli dirty JSON");
    let has_hover_shift = dirty_findings
        .as_array()
        .expect("dirty detect findings array")
        .iter()
        .any(|item| item["ruleId"].as_str() == Some("hover-layout-shift"));
    assert!(
        has_hover_shift,
        "expected hover-layout-shift finding from detect cli, got: {dirty_findings}"
    );
}
