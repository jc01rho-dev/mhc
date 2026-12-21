//! Port of the two upstream `run-logs.test.ts` cases added in omo commit 30269caa6e
//! ("fix(github-skill): run.logs reports an empty log download as that job's error (#16530)").
//!
//! The bundle ships the skill's `src/` but drops upstream `tests/`, so the upstream bun cases are
//! re-executed here against the shipped `github/scripts/src/run-logs.ts`. The upstream
//! `fakeDeps`/`json`/`on` helpers from `tests/fake.ts` and the test-local `step`/`job`/`LOG`/
//! `client` helpers are inlined below because those helper/test files are not shipped. The JS is
//! run with `bun <probe> <absolute run-logs.ts> <output dir> <case>` and prints one JSON object;
//! this module asserts what the upstream `expect(...)` calls assert, one case at a time.

use crate::support::{find_bun, skills_root};

use std::process::Command;

use serde_json::{Value, json};
use tempfile::tempdir;

const RUN_LOGS_JS: &str = r##"
// Inline port of the two run-logs.test.ts cases added by omo commit 30269caa6e, plus the
// fakeDeps/json/on helpers from tests/fake.ts and the step/job/LOG/client helpers local to the
// upstream test file; the bundle ships src/ but not tests/.
import { pathToFileURL } from "node:url";
import { dirname, join } from "node:path";

const runLogsPath = process.argv[2];
const outDir = process.argv[3];
const caseId = process.argv[4];

const srcDir = dirname(runLogsPath); // .../github/scripts/src
const scriptsDir = dirname(srcDir); // .../github/scripts
const urlOf = (p) => pathToFileURL(p).href;

const { runLogOps } = await import(urlOf(runLogsPath));
const { createGitHub } = await import(urlOf(join(scriptsDir, "src/http.ts")));
const { defaultDeps } = await import(urlOf(join(scriptsDir, "src/env.ts")));
const { bind } = await import(
  urlOf(join(scriptsDir, "vendor/surface/index.ts"))
);

// ---- inlined from upstream tests/run-logs.test.ts (the test's own helpers) ----
const step = (number, name, conclusion, from, to) => ({
  number,
  name,
  status: "completed",
  conclusion,
  started_at: from,
  completed_at: to,
});
const job = (id, name, conclusion, steps) => ({
  id,
  name,
  status: conclusion === null ? "in_progress" : "completed",
  conclusion,
  started_at: steps.length === 0 ? null : "2026-12-01T00:00:00Z",
  steps,
});
const LOG = [
  "2026-12-01T00:00:01.0000000Z setting up",
  "2026-12-01T00:00:04.0000000Z ##[group]bun test",
  "2026-12-01T00:00:05.0000000Z bun test",
  "2026-12-01T00:00:07.0000000Z ##[error]expected 1",
  "2026-12-01T00:00:08.0000000Z ##[group]Post",
  "2026-12-01T00:00:09.0000000Z cleanup",
  "2026-12-01T00:00:11.0000000Z Cleaning up orphan processes",
].join("\n");
const steps = [
  step(1, "Set up job", "success", "2026-12-01T00:00:00Z", "2026-12-01T00:00:02Z"),
  step(2, "bun test", "failure", "2026-12-01T00:00:04Z", "2026-12-01T00:00:07Z"),
  step(3, "Post", "success", "2026-12-01T00:00:08Z", "2026-12-01T00:00:10Z"),
];

// ---- inlined from upstream tests/fake.ts (helper file is not shipped) ----
const TOKEN = "ghp_test_secret_token_value";
const json = (body, status = 200, headers = {}) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", ...headers },
  });
const on = (method, path, reply) => (req) =>
  req.method === method &&
  path.test(new URL(req.url).pathname + new URL(req.url).search)
    ? reply(req)
    : undefined;
const fakeDeps = (routes, origin = "git@github.com:acme/widgets.git") => {
  const seen = [];
  const slept = [];
  const gitCalls = [];
  const gitEnvs = [];
  const deps = {
    token: () => Promise.resolve(TOKEN),
    originRepo: () => Promise.resolve(origin),
    sleep: (ms) => {
      slept.push(ms);
      return Promise.resolve();
    },
    now: () => 1_700_000_000_000,
    env: () => ({
      PATH: "/usr/bin",
      HOME: "/home/u",
      GH_TOKEN: TOKEN,
      GITHUB_TOKEN: TOKEN,
    }),
    git: (args, cwd, env) => {
      const call = { args, cwd };
      gitCalls.push(call);
      gitEnvs.push(env);
      return Promise.resolve({ code: 0, stdout: "", stderr: "" });
    },
    fetch: (url, init) => {
      const headers = new Headers(init.headers);
      const req = {
        method: init.method ?? "GET",
        url,
        auth: headers.get("authorization"),
        contentType: headers.get("content-type"),
        body: typeof init.body === "string" ? JSON.parse(init.body) : undefined,
        bytes: init.body instanceof Uint8Array ? init.body : undefined,
      };
      seen.push(req);
      for (const route of routes) {
        const res = route(req);
        if (res) return Promise.resolve(res);
      }
      return Promise.resolve(
        json({ message: `unrouted ${req.method} ${url}` }, 418),
      );
    },
  };
  return { deps, seen, slept, gitCalls, gitEnvs };
};

// Equivalent of the upstream test's client(jobs, logs): the real shipped transport
// (createGitHub over the inlined fake fetch), with only the runLogOps surface bound.
const client = (jobs, logs = {}) => {
  const fake = fakeDeps([
    on("GET", /\/runs\/9\/(attempts\/\d+\/)?jobs/, () =>
      json({ total_count: jobs.length, jobs }),
    ),
    on("GET", /\/runs\/9$/, () =>
      json({ id: 9, status: "in_progress", conclusion: null }),
    ),
    on("GET", /\/actions\/jobs\/\d+$/, (r) =>
      json(
        jobs.find((j) => r.url.endsWith(`/jobs/${Reflect.get(j, "id")}`)),
      ),
    ),
    on(
      "GET",
      /\/jobs\/\d+\/logs$/,
      (r) =>
        logs[Number(/jobs\/(\d+)\/logs/.exec(r.url)?.[1])]?.clone() ??
        new Response(LOG),
    ),
  ]);
  const gh = createGitHub({ ...defaultDeps(), ...fake.deps });
  const bound = bind({ run: runLogOps(gh) });
  return { gh: bound, seen: fake.seen };
};

// ---- the two cases commit 30269caa6e added ----
const runEmptyLogCase = async () => {
  const dir = outDir; // upstream mkdtempSync; Rust passes an existing temp dir
  const { gh } = client(
    [job(1, "build", "failure", steps), job(2, "lint", "failure", steps)],
    { 1: new Response(""), 2: new Response("\n  \n") },
  );
  const shapeItems = [];
  for (const shape of [
    {},
    { full: true },
    { grep: "error" },
    { output: dir },
    { jobId: 1 },
  ]) {
    const res = await gh.run.logs({ runId: 9, ...shape });
    shapeItems.push(res.items[0]);
  }
  const both = await gh.run.logs({ runId: 9 });
  return {
    caseId,
    shapeItems,
    secondJob: both.items[1],
    itemCount: both.items.length,
  };
};

const runGrepNoMatchCase = async () => {
  const { gh } = client([job(1, "build", "failure", steps)]);
  const res = await gh.run.logs({ runId: 9, grep: "no such line" });
  return { caseId, item0: res.items[0], itemCount: res.items.length };
};

let result;
if (caseId === "empty_log") result = await runEmptyLogCase();
else if (caseId === "grep_no_match") result = await runGrepNoMatchCase();
else throw new Error(`unknown case: ${caseId}`);

console.log(JSON.stringify(result));
"##;

fn run_js(bun: &std::path::Path, case: &str, dir: &std::path::Path) -> Value {
    let script = dir.join("github-run-logs-probe.mjs");
    std::fs::write(&script, RUN_LOGS_JS).expect("write run-logs probe");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    let run_logs_ts = skills_root().join("github/scripts/src/run-logs.ts");
    assert!(
        run_logs_ts.is_file(),
        "shipped github run-logs.ts missing: {}",
        run_logs_ts.display()
    );

    let output = Command::new(bun)
        .arg(&script)
        .arg(&run_logs_ts)
        .arg(&out_dir)
        .arg(case)
        .current_dir(dir)
        .output()
        .expect("run run-logs bun probe");

    assert!(
        output.status.success(),
        "run-logs probe case {case} exited {:?}:\n{}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    serde_json::from_slice(&output.stdout).expect("parse run-logs probe JSON")
}

#[test]
fn empty_log_download_is_that_jobs_error_for_tail_full_grep_output_and_job_id() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let out = run_js(&bun, "empty_log", dir.path());

    // Upstream case "an empty log download is that job's empty_log error, for tail, full, grep and
    // output alike (#16530)": every input shape reports job 1's empty download as the same
    // empty_log error carrying that job's conclusion.
    let expected_job1 = json!({
        "jobId": 1,
        "name": "build",
        "conclusion": "failure",
        "error": {
            "kind": "empty_log",
            "message": "the log download for job 1 (failure) returned an empty body",
        },
    });

    let shapes = out["shapeItems"].as_array().expect("shapeItems array");
    assert_eq!(
        shapes.len(),
        5,
        "default tail, full, grep, output and jobId shapes"
    );
    for (index, item) in shapes.iter().enumerate() {
        assert_eq!(
            item, &expected_job1,
            "shape {index} items[0] must be the job 1 empty_log error"
        );
    }

    // The default run reads both jobs. Upstream:
    //   expect(both.items[1]).toMatchObject({ jobId: 2, error: { kind: "empty_log" } });
    // The second empty job is its own error item: one job's failure never drops the other.
    assert_eq!(out["itemCount"], json!(2));
    assert_eq!(out["secondJob"]["jobId"], json!(2));
    assert_eq!(out["secondJob"]["name"], json!("lint"));
    assert_eq!(out["secondJob"]["conclusion"], json!("failure"));
    assert_eq!(out["secondJob"]["error"]["kind"], json!("empty_log"));
    let message = out["secondJob"]["error"]["message"]
        .as_str()
        .expect("second job error message string");
    assert!(message.contains("job 2"), "message names job 2: {message}");
    assert!(
        message.contains("(failure)"),
        "message carries the job conclusion: {message}"
    );
}

#[test]
fn grep_with_no_match_on_non_empty_log_is_a_clean_empty_result() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let out = run_js(&bun, "grep_no_match", dir.path());

    // Upstream case "a grep that matches nothing on a non-empty log stays a clean empty result":
    //   expect(res.items[0]).toEqual({
    //     jobId: 1, name: "build", conclusion: "failure",
    //     totalLines: 7, truncated: false, lines: [],
    //   });
    assert_eq!(out["itemCount"], json!(1));
    let expected = json!({
        "jobId": 1,
        "name": "build",
        "conclusion": "failure",
        "totalLines": 7,
        "truncated": false,
        "lines": [],
    });
    assert_eq!(&out["item0"], &expected);
}
