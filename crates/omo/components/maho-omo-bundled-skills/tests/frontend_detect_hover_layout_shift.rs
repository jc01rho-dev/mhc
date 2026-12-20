//! Port of the upstream `hover-layout-shift` detect rule tests (omo commit
//! d6cd0295df) to the shipped v5.1.52 detect SDK. A small bun program imports
//! the shipped rule + testing helpers by absolute path and prints JSON; the
//! `#[test]` fns assert exactly what the upstream cases assert.
//!
//! Upstream sources:
//!   packages/shared-skills/skills/frontend/scripts/detect/rules/layout/hover-layout-shift.test.ts
//!   packages/shared-skills/skills/frontend/scripts/detect/rules/source/hover-layout-shift.test.ts

use crate::support::{find_bun, skills_root};

use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::tempdir;

/// Embedded bun runner. It imports the SHIPPED modules from the skills root
/// (passed as argv[2]) via `pathToFileURL`, runs one or all upstream groups,
/// and prints a single JSON object to stdout. argv[3] optionally selects a
/// group: `layout_css`, `layout_tailwind`, `layout_waiver`, or `source`.
const HOVER_LAYOUT_SHIFT_JS: &str = r###"
import { pathToFileURL } from "node:url";
import nodePath from "node:path";

(async () => {
  const root = process.argv[2];
  const groupId = process.argv[3] ?? "all";
  if (!root) {
    console.error("usage: bun hover_layout_shift_check.ts <skills-root> [group]");
    process.exit(2);
  }

  const detect = nodePath.join(root, "frontend", "scripts", "detect");
  const url = (p) => pathToFileURL(nodePath.join(detect, p)).href;

  const [
    { buildSnapshot },
    { lintSnapshot },
    { hoverLayoutShift: layoutRule },
    { hoverLayoutShift: sourceRule },
    { checkSource },
  ] = await Promise.all([
    import(url("testing/build-snapshot.ts")),
    import(url("lint.ts")),
    import(url("rules/layout/hover-layout-shift.ts")),
    import(url("rules/source/hover-layout-shift.ts")),
    import(url("rules/source/support/check-source.ts")),
  ]);

  // Mirrors the upstream test's selector extraction.
  const elementSelectors = (findings) =>
    findings.map((f) => (f.location.kind === "element" ? f.location.selector : ""));

  const findingDetails = (findings) =>
    findings.map((f) => ({
      selector: f.location.kind === "element" ? f.location.selector : "",
      ruleId: f.ruleId,
      message: f.message,
    }));

  // ---- layout test 1: hover/focus CSS mutating layout geometry ----------
  const runLayoutCss = () => {
    const snapshot = buildSnapshot(
      [
        { tag: "button", id: "flag-border", text: "Get started" },
        { tag: "button", id: "flag-focus-border", text: "Subscribe" },
        { tag: "button", id: "flag-bold", text: "Pricing" },
        {
          tag: "button",
          id: "flag-padding",
          text: "Expand",
          style: { "padding-top": "8px", "padding-bottom": "8px", "padding-left": "12px", "padding-right": "12px" },
        },
        { tag: "a", id: "flag-margin", text: "Docs", attributes: { href: "/docs" } },
        { tag: "button", id: "flag-size", text: "Zoom", style: { "font-size": "16px" } },
        {
          tag: "button",
          id: "pass-reserved-border",
          text: "Reserved",
          style: {
            "border-top-width": "2px",
            "border-right-width": "2px",
            "border-bottom-width": "2px",
            "border-left-width": "2px",
          },
        },
        { tag: "button", id: "pass-paint", text: "Paint only" },
        { tag: "button", id: "pass-transform", text: "Lift" },
      ],
      {
        cssText: [
          `
        #flag-border:hover { border: 2px solid #2563eb; }
        #flag-focus-border:focus-visible { border-bottom-width: 2px; }
        #flag-bold:hover { font-weight: 700; }
        #flag-padding:hover { padding: 12px 20px; }
        #flag-margin:hover { margin-left: 10px; }
        #flag-size:hover { font-size: 19px; }
        #pass-reserved-border:hover { border: 2px solid #2563eb; }
        #pass-paint:hover { background-color: #111; color: #fff; box-shadow: 0 2px 8px rgba(0,0,0,0.2); outline: 2px solid #2563eb; }
        #pass-transform:hover { transform: translateY(-2px); }
        `,
        ],
      },
    );

    const findings = lintSnapshot(snapshot, { rules: [layoutRule] });
    // Upstream sorts the mapped selectors.
    const selectors = elementSelectors(findings).sort();
    return { selectors, findings: findingDetails(findings) };
  };

  // ---- layout test 2: Tailwind hover/focus utilities --------------------
  const runLayoutTailwind = () => {
    const snapshot = buildSnapshot([
      { tag: "button", id: "tw-border", text: "Save", attributes: { class: "px-4 py-2 hover:border-2" } },
      { tag: "button", id: "tw-bold", text: "Tab", attributes: { class: "font-normal hover:font-bold" } },
      {
        tag: "button",
        id: "tw-safe",
        text: "Safe",
        attributes: {
          class: "border-2 border-transparent hover:border-blue-500 hover:bg-blue-50 focus-visible:outline-2",
        },
        style: {
          "border-top-width": "2px",
          "border-right-width": "2px",
          "border-bottom-width": "2px",
          "border-left-width": "2px",
        },
      },
    ]);

    const findings = lintSnapshot(snapshot, { rules: [layoutRule] });
    const selectors = elementSelectors(findings).sort();
    return { selectors, findings: findingDetails(findings) };
  };

  // ---- layout test 3: data-impeccable-ignore / data-detect-ignore waiver -
  const runLayoutWaiver = () => {
    const snapshot = buildSnapshot(
      [
        { tag: "button", id: "waived-imp", text: "One", attributes: { "data-impeccable-ignore": "hover-layout-shift" } },
        { tag: "button", id: "waived-det", text: "Two", attributes: { "data-detect-ignore": "hover-layout-shift" } },
        { tag: "button", id: "active", text: "Three" },
      ],
      {
        cssText: ["button:hover { border: 2px solid #000; }"],
      },
    );

    const findings = lintSnapshot(snapshot, { rules: [layoutRule] });
    // Upstream does NOT sort this one; toEqual(["#active"]).
    const selectors = elementSelectors(findings);
    return { selectors, findings: findingDetails(findings) };
  };

  // ---- source test: 13 test.each rows ------------------------------------
  // Each tuple is [source, path, expectedCount], copied in upstream order.
  const sourceCases = [
    [".btn:hover { border: 2px solid #2563eb; }", "a.css", 1],
    [".btn { border: 2px solid transparent; } .btn:hover { border: 2px solid #2563eb; }", "a.css", 0],
    [".btn:hover { border-color: #2563eb; background: #eee; transform: translateY(-2px); }", "a.css", 0],
    [".btn:focus-visible { padding: 12px 20px; }", "a.css", 1],
    [".btn:hover { font-weight: 700; }", "a.css", 1],
    [".btn:hover { margin-left: 8px; }", "a.css", 1],
    [".btn:hover { font-size: 18px; }", "a.css", 1],
    [".btn:hover { letter-spacing: 0.05em; }", "a.css", 1],
    [".btn:hover::after { width: 100%; border-bottom: 2px solid currentColor; }", "a.css", 0],
    ['<button className="px-4 py-2 hover:border-2">Save</button>', "a.tsx", 1],
    ['<button className="border-2 border-transparent hover:border-blue-500">Save</button>', "a.tsx", 0],
    ['<button className="px-4 py-2 hover:font-bold">Tab</button>', "a.tsx", 1],
    ['<button className="px-4 py-2 focus:px-6">Expand</button>', "a.tsx", 1],
  ];

  const runSource = () => {
    const results = sourceCases.map(([source, path, expected]) => {
      const hits = checkSource(sourceRule, source, { path });
      return {
        path,
        expected,
        count: hits.length,
        messages: hits.map((h) => h.message),
      };
    });
    return {
      // Upstream asserts toHaveLength(count) per row; the ordered counts array
      // is the exact third column, returned for a single ordered assertion.
      counts: results.map((r) => r.count),
      expected: results.map((r) => r.expected),
      results,
    };
  };

  const borderParityCases = [
    ['<button className="border-2 hover:border-2">Same</button>', "a.tsx", 0],
    ['<button className="border-2 focus-visible:border-2">Focus same</button>', "a.tsx", 0],
    ['<button className="border-t-2 hover:border-t-2">Side same</button>', "a.tsx", 0],
    ['<button className="border hover:border">Hairline same</button>', "a.tsx", 0],
    ['<button className="border hover:border-2">Thicker</button>', "a.tsx", 1],
    ['<button className="border-0 hover:border-2">Zero to two</button>', "a.tsx", 1],
    ['<button className="border-2 hover:border-4">Two to four</button>', "a.tsx", 1],
    ['<button className="border-t hover:border-t-2">Side thicker</button>', "a.tsx", 1],
    ['<button className="hover:border-2">None at rest</button>', "a.tsx", 1],
  ];

  const runSourceBorderParity = () => {
    const results = borderParityCases.map(([source, path, expected]) => {
      const hits = checkSource(sourceRule, source, { path });
      return {
        source,
        expected,
        count: hits.length,
        messages: hits.map((h) => h.message),
      };
    });
    return {
      counts: results.map((r) => r.count),
      expected: results.map((r) => r.expected),
      results,
    };
  };

  const groups = {
    layout_css: runLayoutCss,
    layout_tailwind: runLayoutTailwind,
    layout_waiver: runLayoutWaiver,
    source: runSource,
    source_border_parity: runSourceBorderParity,
  };

  let output;
  if (groupId === "all") {
    output = {};
    for (const [k, fn] of Object.entries(groups)) output[k] = fn();
  } else {
    const fn = groups[groupId];
    if (!fn) {
      console.error(`unknown group: ${groupId}`);
      process.exit(2);
    }
    output = { [groupId]: fn() };
  }

  console.log(JSON.stringify(output, null, 2));
})().catch((err) => {
  console.error(err && err.stack ? err.stack : String(err));
  process.exit(1);
});
"###;

/// Writes the embedded runner to a fresh tempdir and runs it with bun against
/// the shipped `skills/` root, returning the parsed JSON for one group.
fn run_hover_layout_shift_check(bun: &Path, group: &str) -> Value {
    let dir = tempdir().expect("create tempdir for hover-layout-shift check");
    let script = dir.path().join("hover_layout_shift_check.ts");
    std::fs::write(&script, HOVER_LAYOUT_SHIFT_JS)
        .expect("write embedded hover-layout-shift check script");

    let root = skills_root();
    let output = Command::new(bun)
        .arg(&script)
        .arg(&root)
        .arg(group)
        .output()
        .expect("spawn bun for hover-layout-shift check");

    assert!(
        output.status.success(),
        "hover-layout-shift bun check failed (group={group}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    serde_json::from_slice(&output.stdout)
        .expect("parse hover-layout-shift check JSON from bun stdout")
}

#[test]
fn hover_focus_css_mutating_layout_geometry_reports_each_control_once() {
    // Ports layout test 1:
    // "#given hover and focus CSS rules that mutate layout geometry
    //  #then interactive controls report once each"
    let Some(bun) = find_bun() else {
        return;
    };

    let value = run_hover_layout_shift_check(&bun, "layout_css");
    let selectors: Vec<&str> = value["layout_css"]["selectors"]
        .as_array()
        .expect("layout_css.selectors array")
        .iter()
        .map(|s| s.as_str().expect("selector string"))
        .collect();

    assert_eq!(
        selectors,
        [
            "#flag-bold",
            "#flag-border",
            "#flag-focus-border",
            "#flag-margin",
            "#flag-padding",
            "#flag-size",
        ]
    );
}

#[test]
fn tailwind_hover_focus_utilities_flag_layout_classes_and_skip_paint() {
    // Ports layout test 2:
    // "#given Tailwind hover/focus utilities on interactive controls
    //  #then layout-shifting classes report and paint classes stay quiet"
    let Some(bun) = find_bun() else {
        return;
    };

    let value = run_hover_layout_shift_check(&bun, "layout_tailwind");
    let selectors: Vec<&str> = value["layout_tailwind"]["selectors"]
        .as_array()
        .expect("layout_tailwind.selectors array")
        .iter()
        .map(|s| s.as_str().expect("selector string"))
        .collect();

    assert_eq!(selectors, ["#tw-bold", "#tw-border"]);
}

#[test]
fn data_ignore_waivers_skip_the_waived_control() {
    // Ports layout test 3:
    // "#given data-impeccable-ignore or data-detect-ignore waiver
    //  #then the waived control is skipped"
    let Some(bun) = find_bun() else {
        return;
    };

    let value = run_hover_layout_shift_check(&bun, "layout_waiver");
    let selectors: Vec<&str> = value["layout_waiver"]["selectors"]
        .as_array()
        .expect("layout_waiver.selectors array")
        .iter()
        .map(|s| s.as_str().expect("selector string"))
        .collect();

    // Upstream asserts the un-sorted mapped array equals exactly ["#active"].
    assert_eq!(selectors, ["#active"]);
}

#[test]
fn source_engine_hover_focus_cases_return_expected_findings() {
    // Ports the source test.each table (13 rows) from:
    // rules/source/hover-layout-shift.test.ts
    // "#given hover/focus source %s #then returns expected findings"
    // Each row asserts `checkSource(hoverLayoutShift, source, { path })` has
    // the expected number of findings; the ordered counts below are the third
    // column of the upstream table in upstream row order.
    let Some(bun) = find_bun() else {
        return;
    };

    let value = run_hover_layout_shift_check(&bun, "source");
    let counts: Vec<i64> = value["source"]["counts"]
        .as_array()
        .expect("source.counts array")
        .iter()
        .map(|n| n.as_i64().expect("count integer"))
        .collect();

    let expected = [1i64, 0, 0, 1, 1, 1, 1, 1, 0, 1, 0, 1, 1];
    assert_eq!(counts, expected);

    // The runner also echoes the per-row expected count and messages; verify
    // the two agree so a copied table cannot silently drift from the fixtures.
    let results = value["source"]["results"]
        .as_array()
        .expect("source.results array");
    assert_eq!(results.len(), expected.len());
    for (index, row) in results.iter().enumerate() {
        let got = row["count"].as_i64().expect("row count");
        let want = row["expected"].as_i64().expect("row expected");
        assert_eq!(got, want, "source row {index} count != expected");
        assert_eq!(
            got, expected[index],
            "source row {index} diverges from upstream table"
        );
    }
}

#[test]
fn source_engine_tailwind_border_width_same_vs_changed() {
    let Some(bun) = find_bun() else {
        return;
    };

    let value = run_hover_layout_shift_check(&bun, "source_border_parity");
    let counts: Vec<i64> = value["source_border_parity"]["counts"]
        .as_array()
        .expect("source_border_parity.counts array")
        .iter()
        .map(|n| n.as_i64().expect("count integer"))
        .collect();
    let expected = [0i64, 0, 0, 0, 1, 1, 1, 1, 1];
    assert_eq!(counts, expected);
}
