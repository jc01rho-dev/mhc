//! Regression coverage for the 250-pure-LOC oversized-file rule added to the programming skill's
//! no-excuse checkers (omo commits 970a79f62e / b7a8a0d6e4 and follow-ups).
//!
//! The TypeScript checker resolves `typescript/unstable/async` and `typescript/unstable/ast` from
//! the caller project (TypeScript 7 arrives without a repo-root dependency here), so the fixture
//! supplies a minimal stub package under a tempdir. The Go and Rust shell checkers run on plain
//! source fixtures. Only the oversized-file outcome is asserted.

use crate::support::{find_bun, skills_root};

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::tempdir;

const TS_ASYNC_STUB: &str = r#"
const fs = require("node:fs");

function sourceFileFor(file) {
  const text = fs.readFileSync(file, "utf8");
  const lineStarts = [0];
  for (let i = 0; i < text.length; i++) if (text[i] === "\n") lineStarts.push(i + 1);
  return {
    text,
    getLineStarts: () => lineStarts,
    getEnd: () => text.length,
    getStart: () => 0,
    getLineAndCharacterOfPosition(index) {
      let line = 0;
      while (line + 1 < lineStarts.length && lineStarts[line + 1] <= index) line++;
      return { line, character: index - lineStarts[line] };
    },
    forEachChild() {},
  };
}

class API {
  constructor() {}
  async updateSnapshot({ openFiles }) {
    return {
      async getDefaultProjectForFile() {
        return {
          program: {
            getSourceFile(file) {
              return sourceFileFor(file);
            },
          },
        };
      },
      async dispose() {},
    };
  }
  async createSnapshot(args) {
    return this.updateSnapshot(args);
  }
  async close() {}
}

module.exports = { API };
"#;

const TS_AST_STUB: &str = r#"
const no = () => false;
module.exports = {
  SyntaxKind: { AnyKeyword: 1, ExportKeyword: 2 },
  NodeFlags: { Const: 2 },
  isAsExpression: no,
  isEnumDeclaration: no,
  isNonNullExpression: no,
  isThrowStatement: no,
  isStringLiteral: no,
  isNumericLiteral: no,
  isNoSubstitutionTemplateLiteral: no,
  isTemplateExpression: no,
  isVariableStatement: no,
  isTypeReferenceNode: no,
  isCatchClause: no,
  getLeadingCommentRanges: () => [],
};
"#;

fn write_ts_fixture(dir: &Path) {
    let ts_root = dir.join("node_modules/typescript");
    let unstable = ts_root.join("unstable");
    fs::create_dir_all(&unstable).expect("create fake typescript package");
    fs::write(
        ts_root.join("package.json"),
        r#"{"name":"typescript","version":"7.1.2"}"#,
    )
    .expect("write typescript package.json");
    fs::write(unstable.join("async.js"), TS_ASYNC_STUB).expect("write async stub");
    fs::write(unstable.join("ast.js"), TS_AST_STUB).expect("write ast stub");
}

fn export_const_lines(count: usize) -> String {
    let mut source = String::new();
    for i in 0..count {
        source.push_str(&format!("export const line{i} = {i}\n"));
    }
    source
}

fn run_ts_checker(bun: &Path, dir: &Path, file: &Path) -> Output {
    let checker = skills_root().join("programming/scripts/typescript/check-no-excuse-rules.ts");
    Command::new(bun)
        .arg(&checker)
        .arg(file)
        .current_dir(dir)
        .output()
        .expect("run TypeScript no-excuse checker")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn typescript_checker_limits_files_to_250_pure_loc_unless_a_size_ok_marker_justifies_it() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    write_ts_fixture(dir.path());

    let at_limit = dir.path().join("at-limit.ts");
    fs::write(&at_limit, export_const_lines(250)).expect("write 250-line fixture");
    let ok = run_ts_checker(&bun, dir.path(), &at_limit);
    assert!(
        ok.status.success(),
        "250 pure LOC must pass:\n{}",
        stderr(&ok)
    );

    let oversized = dir.path().join("oversized.ts");
    fs::write(&oversized, export_const_lines(251)).expect("write 251-line fixture");
    let refused = run_ts_checker(&bun, dir.path(), &oversized);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("[oversized-file]"),
        "stderr:\n{}",
        stderr(&refused)
    );

    let recommended = dir.path().join("oversized-with-marker.ts");
    fs::write(
        &recommended,
        format!(
            "// allow: SIZE_OK one AST traversal owns the rules for this fixture\n{}",
            export_const_lines(251)
        ),
    )
    .expect("write marked 251-line fixture");
    let allowed = run_ts_checker(&bun, dir.path(), &recommended);
    assert!(
        allowed.status.success(),
        "SIZE_OK marker in the first 10 lines must exempt:\n{}",
        stderr(&allowed)
    );

    let late_marker = dir.path().join("late-marker.ts");
    let mut late = String::new();
    for i in 0..11 {
        late.push_str(&format!("export const early{i} = {i}\n"));
    }
    late.push_str("// allow: SIZE_OK too late to count\n");
    late.push_str(&export_const_lines(240));
    fs::write(&late_marker, late).expect("write late-marker fixture");
    let refused_late = run_ts_checker(&bun, dir.path(), &late_marker);
    assert_eq!(refused_late.status.code(), Some(1));
    assert!(
        stderr(&refused_late).contains("[oversized-file]"),
        "a marker after line 10 must not exempt:\n{}",
        stderr(&refused_late)
    );
}

#[test]
fn typescript_checker_reports_a_missing_typescript_instead_of_letting_bun_auto_install_it() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let caller = dir.path().join("caller");
    fs::create_dir_all(&caller).expect("create caller dir");
    let checker = dir.path().join("check-no-excuse-rules.ts");
    fs::copy(
        skills_root().join("programming/scripts/typescript/check-no-excuse-rules.ts"),
        &checker,
    )
    .expect("copy checker beside the caller");
    let file = caller.join("clean.ts");
    fs::write(&file, export_const_lines(1)).expect("write fixture");
    let cache = dir.path().join("bun-cache");
    let output = Command::new(bun)
        .arg("run")
        .arg(&checker)
        .arg(&file)
        .current_dir(&caller)
        .env("BUN_INSTALL_CACHE_DIR", &cache)
        .output()
        .expect("run TypeScript no-excuse checker");
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr:\n{}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("cannot resolve \"typescript\" from the caller project"),
        "stderr:\n{}",
        stderr(&output)
    );
    assert!(
        !cache.exists(),
        "Bun auto-installed typescript into {}",
        cache.display()
    );
}

#[test]
fn typescript_checker_counts_code_lines_and_reads_comment_markers_in_literals_as_text() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    write_ts_fixture(dir.path());
    for (name, prefix, prefix_loc) in [
        ("glob", "export const glob = \"src/*\"\n", 1),
        ("regex", "export const marker = /[/*]/\n", 1),
        (
            "template",
            "export const text = `one // x\n/* two\n\nthree`\n",
            3,
        ),
        (
            "block",
            "/**\n * doc\n */\n\n// line\n/* a */ export const b = 1 /* c\n d */\n",
            1,
        ),
    ] {
        for (total, code) in [(250, Some(0)), (251, Some(1))] {
            let file = dir.path().join(format!("{name}-{total}.ts"));
            fs::write(
                &file,
                format!("{prefix}{}", export_const_lines(total - prefix_loc)),
            )
            .expect("write commented fixture");
            let output = run_ts_checker(&bun, dir.path(), &file);
            assert_eq!(
                output.status.code(),
                code,
                "{name} with {total} pure LOC:\n{}",
                stderr(&output)
            );
        }
    }
}

#[cfg(unix)]
mod shell {
    use super::*;

    fn go_lines(count: usize) -> String {
        let mut source = String::new();
        for i in 0..count {
            source.push_str(&format!("var line{i} = {i}\n"));
        }
        source
    }

    fn rust_lines(count: usize) -> String {
        let mut source = String::new();
        for i in 0..count {
            source.push_str(&format!("pub const LINE{i}: usize = {i};\n"));
        }
        source
    }

    fn run_bash_checker(script: &Path, fixture: &Path) -> Output {
        Command::new("bash")
            .arg(script)
            .arg(fixture)
            .output()
            .expect("run no-excuse shell checker")
    }

    fn assert_shell_checker_oversized_rule(
        dir: &Path,
        language: &str,
        extension: &str,
        script: &Path,
        lines: fn(usize) -> String,
    ) {
        if !script.is_file() {
            panic!("shipped {} checker missing: {}", language, script.display());
        }
        let at_limit = dir.join(format!("at-limit.{extension}"));
        fs::write(&at_limit, lines(250)).expect("write 250-line fixture");
        let ok = run_bash_checker(script, &at_limit);
        assert!(
            ok.status.success(),
            "{language} 250 pure LOC must pass:\n{}",
            stderr(&ok)
        );

        let oversized = dir.join(format!("oversized.{extension}"));
        fs::write(&oversized, lines(251)).expect("write 251-line fixture");
        let refused = run_bash_checker(script, &oversized);
        assert_eq!(refused.status.code(), Some(1));
        assert!(
            stderr(&refused).contains("[oversized-file]"),
            "{language} stderr:\n{}",
            stderr(&refused)
        );

        let marked = dir.join(format!("oversized-marked.{extension}"));
        fs::write(
            &marked,
            format!("// SIZE_OK: fixture spans one module\n{}", lines(251)),
        )
        .expect("write marked 251-line fixture");
        let allowed = run_bash_checker(script, &marked);
        assert!(
            allowed.status.success(),
            "{language} SIZE_OK marker must exempt:\n{}",
            stderr(&allowed)
        );
    }

    /// The upstream line count never ended on a block comment that stays open at the end of its line.
    fn assert_go_pure_loc(dir: &Path, name: &str, prefix: &str, prefix_loc: usize) {
        let script = skills_root().join("programming/scripts/go/check-no-excuse-rules.sh");
        for (total, code) in [(250, Some(0)), (251, Some(1))] {
            let file = dir.join(format!("{name}-{total}.go"));
            fs::write(&file, format!("{prefix}{}", go_lines(total - prefix_loc)))
                .expect("write commented fixture");
            let output = run_bash_checker(&script, &file);
            assert_eq!(
                output.status.code(),
                code,
                "{name} with {total} pure LOC:\n{}",
                stderr(&output)
            );
        }
    }

    #[test]
    fn go_checker_counts_code_only_and_ends_on_an_open_block_comment() {
        let dir = tempdir().expect("create tempdir");
        for (name, prefix, prefix_loc) in [
            ("license", "/*\nlicense\n\ntext\n*/\npackage a\n", 1),
            ("line-comment", "// a /* b\n\npackage a // */ c\n", 1),
            ("inline", "/* a */ var a = 1 /* b */\n/* c */ /* d */\n", 1),
            (
                "strings",
                "var a = \"/*\"\nvar b = \"x\\\"/*\"\nvar c = '\"'\n",
                3,
            ),
            ("raw-string", "var a = `one // x\n/* two\n\nthree`\n", 3),
        ] {
            assert_go_pure_loc(dir.path(), name, prefix, prefix_loc);
        }
    }

    #[test]
    fn go_and_rust_shell_checkers_limit_files_to_250_pure_loc_with_size_ok_markers() {
        let dir = tempdir().expect("create tempdir");
        assert_shell_checker_oversized_rule(
            dir.path(),
            "go",
            "go",
            &skills_root().join("programming/scripts/go/check-no-excuse-rules.sh"),
            go_lines,
        );
        assert_shell_checker_oversized_rule(
            dir.path(),
            "rust",
            "rs",
            &skills_root().join("programming/scripts/rust/check-no-excuse-rules.sh"),
            rust_lines,
        );
    }
}
