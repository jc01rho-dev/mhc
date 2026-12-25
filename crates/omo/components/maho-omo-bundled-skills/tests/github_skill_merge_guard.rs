//! Port of the upstream `merge-guard.test.ts` cases from omo commits 2a48bc467f,
//! bf6c36089c and 548d57bbed ("github-skill: merge guard on pr.merge").
//!
//! The bundle ships the skill's `src/` but drops upstream `tests/`, so the upstream bun cases are
//! re-executed here against the shipped github scripts. The upstream `fake.ts` helpers are
//! inlined below because that helper file is not shipped. One bun probe runs every case and
//! prints a JSON object; this module asserts what the upstream `expect(...)` calls assert.

use crate::support::{find_bun, skills_root};

use std::process::Command;

use serde_json::{Value, json};
use tempfile::tempdir;

const MERGE_GUARD_JS: &str = r##"
// Inline port of upstream github/scripts/tests/merge-guard.test.ts plus the
// fakeDeps/json/on/openGuard helpers from tests/fake.ts.
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const sdkPath = process.argv[2];

const scriptsDir = dirname(sdkPath); // .../github/scripts
const urlOf = (p) => pathToFileURL(p).href;

const { createClient } = await import(urlOf(sdkPath));

const json = (body, status = 200, headers = {}) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", ...headers },
  });

const TOKEN = "ghp_test_secret_token_value";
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

const on =
  (method, path, reply) =>
  (req) =>
    req.method === method &&
    path.test(new URL(req.url).pathname + new URL(req.url).search)
      ? reply(req)
      : undefined;

const openGuard = [
  on("GET", /\/actions\/variables\/[A-Z_]+$/, () => json({ message: "Not Found" }, 404)),
  on("GET", /\/pulls\/\d+$/, () => json({ head: { sha: "b".repeat(40) } })),
  on("GET", /\/commits\/[0-9a-f]{40}\/status$/, () => json({ state: "pending", statuses: [] })),
  on("GET", /^\/repos\/acme\/widgets$/, () =>
    json({ default_branch: "main", allow_merge_commit: true, allow_squash_merge: true, allow_rebase_merge: true }),
  ),
];

const HEAD = "a".repeat(40);
const merged = on("PUT", /\/pulls\/5\/merge$/, () => json({ merged: true, sha: "c".repeat(40) }));
const variable = (name, value) =>
  on("GET", new RegExp(`/actions/variables/${name}$`), () => json({ name, value }));
const freeze = (body) => variable("MERGE_FREEZE", JSON.stringify(body));
const client = (routes) => {
  const fake = fakeDeps([...routes, merged, ...openGuard]);
  return { gh: createClient(fake.deps), seen: fake.seen };
};
const refusal = (p) =>
  p.then(
    () => {
      throw new Error("the merge was not refused");
    },
    (e) => ({ kind: e.kind, message: e.message }),
  );
const mergeCalls = (seen) => seen.filter((r) => r.method === "PUT").length;

const cases = {};

cases.frozen_refuses_before_merge = async () => {
  const { gh, seen } = client([freeze({ allow: [7], owner: "release-owner", reason: "main is red" })]);
  const err = await refusal(gh.pr.merge({ number: 5, matchHeadSha: HEAD }));
  return { err, mergeCalls: mergeCalls(seen) };
};

cases.allowed_pr_merges = async () => {
  const { gh, seen } = client([freeze({ allow: [5] })]);
  const res = await gh.pr.merge({ number: 5, matchHeadSha: HEAD });
  return { res, mergeCalls: mergeCalls(seen) };
};

cases.expired_freeze_merges = async () => {
  const expired = client([freeze({ allow: [], expires: "2000-01-01T00:00:00Z" })]);
  const res = await expired.gh.pr.merge({ number: 5, matchHeadSha: HEAD });
  return { res };
};

cases.unreadable_freeze_refuses = async () => {
  const broken = client([variable("MERGE_FREEZE", "{not json")]);
  const err = await refusal(broken.gh.pr.merge({ number: 5, matchHeadSha: HEAD }));
  return { err };
};

cases.auto_merge_refused = async () => {
  const { gh, seen } = client([freeze({ allow: [] })]);
  const err = await refusal(gh.pr.merge({ number: 5, auto: true, method: "merge", matchHeadSha: HEAD }));
  return { err, hasPost: seen.some((r) => r.method === "POST") };
};

cases.server_status_refuses = async () => {
  const { gh } = client([
    on("GET", new RegExp(`/commits/${HEAD}/status$`), () =>
      json({ statuses: [{ context: "merge-guard", state: "failure", description: "repo frozen by the owner" }] }),
    ),
  ]);
  const err = await refusal(gh.pr.merge({ number: 5, matchHeadSha: HEAD }));
  return { err };
};

cases.override_records_before_merge = async () => {
  const { gh, seen } = client([
    freeze({ allow: [] }),
    on("GET", /^\/user$/, () => json({ login: "release-owner" })),
    on("POST", /\/issues\/5\/comments$/, () => json({ id: 1 }, 201)),
  ]);
  const res = await gh.pr.merge({ number: 5, matchHeadSha: HEAD, overrideGuard: "hotfix approved by the owner" });
  const comment = seen.findIndex((r) => r.method === "POST" && r.url.endsWith("/issues/5/comments"));
  const put = seen.findIndex((r) => r.method === "PUT");
  return {
    res,
    comment,
    put,
    body: String(Reflect.get(Object(seen[comment]?.body), "body") ?? ""),
  };
};

cases.guard_reports_without_merging = async () => {
  const { gh, seen } = client([
    freeze({ allow: [9] }),
    on("GET", /\/pulls\/5$/, () => json({ head: { sha: HEAD } })),
  ]);
  const verdict = await gh.pr.guard({ number: 5 });
  return { verdict, mergeCalls: mergeCalls(seen) };
};

const only = process.argv[3];
const out = {};
for (const [name, run] of Object.entries(cases)) {
  if (only && only !== name) continue;
  out[name] = await run();
}
console.log(JSON.stringify(out));
"##;

fn run_all_cases(bun: &std::path::Path, dir: &std::path::Path) -> Value {
    let script = dir.join("github-merge-guard-probe.mjs");
    std::fs::write(&script, MERGE_GUARD_JS).expect("write merge-guard probe");
    let sdk_ts = skills_root().join("github/scripts/sdk.ts");
    assert!(
        sdk_ts.is_file(),
        "shipped github sdk.ts missing: {}",
        sdk_ts.display()
    );

    let output = Command::new(bun)
        .arg(&script)
        .arg(&sdk_ts)
        .current_dir(dir)
        .output()
        .expect("run merge-guard bun probe");
    assert!(
        output.status.success(),
        "merge-guard probe exited {:?}:\n{}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("parse merge-guard probe JSON")
}

#[test]
fn merge_guard_refuses_frozen_repo_and_honors_allow_expiry_override_and_status() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    let out = run_all_cases(&bun, dir.path());

    // a frozen repository refuses every PR the freeze does not allow, before the merge API is called
    let frozen = &out["frozen_refuses_before_merge"];
    assert_eq!(frozen["err"]["kind"], json!("forbidden"));
    let message = frozen["err"]["message"]
        .as_str()
        .expect("refusal message string");
    assert!(
        message.contains("frozen by release-owner"),
        "message: {message}"
    );
    assert!(
        message.contains("#7"),
        "message names allowed PR: {message}"
    );
    assert_eq!(frozen["mergeCalls"], json!(0));

    // the PR the freeze allows merges during the freeze
    let allowed = &out["allowed_pr_merges"];
    assert_eq!(allowed["mergeCalls"], json!(1));
    assert_eq!(allowed["res"]["merged"], json!(true));
    assert_eq!(
        allowed["res"]["guard"],
        json!({ "refusals": [], "overriddenBy": null, "reason": null })
    );

    // an expired freeze no longer refuses
    assert_eq!(out["expired_freeze_merges"]["res"]["merged"], json!(true));

    // an unreadable one refuses everything
    let broken = out["unreadable_freeze_refuses"]["err"]["message"]
        .as_str()
        .expect("broken freeze refusal message");
    assert!(broken.contains("not valid JSON"), "message: {broken}");

    // auto-merge is refused the same way and no POST is attempted
    assert_eq!(out["auto_merge_refused"]["err"]["kind"], json!("forbidden"));
    assert_eq!(out["auto_merge_refused"]["hasPost"], json!(false));

    // a failing server-side merge-guard status on the PR head refuses
    let server = out["server_status_refuses"]["err"]["message"]
        .as_str()
        .expect("server status refusal message");
    assert!(
        server.contains("repo frozen by the owner"),
        "message: {server}"
    );

    // an override merges and records who overrode which refusals on the PR first
    let override_case = &out["override_records_before_merge"];
    assert_eq!(override_case["res"]["merged"], json!(true));
    assert_eq!(
        override_case["res"]["guard"],
        json!({
            "refusals": [
                "acme/widgets is frozen; allowed PRs: none"
            ],
            "overriddenBy": "release-owner",
            "reason": "hotfix approved by the owner"
        })
    );
    let comment = override_case["comment"].as_i64().expect("comment index");
    let put = override_case["put"].as_i64().expect("put index");
    assert!(comment >= 0, "override comment was not posted");
    assert!(
        comment < put,
        "override comment must be posted before the merge PUT"
    );
    let body = override_case["body"]
        .as_str()
        .expect("override comment body");
    assert!(body.contains("@release-owner"), "body: {body}");

    // pr.guard reports the verdict without merging
    let guard = &out["guard_reports_without_merging"];
    assert_eq!(guard["verdict"]["ok"], json!(false));
    assert_eq!(guard["verdict"]["fixForward"], json!(false));
    assert_eq!(guard["mergeCalls"], json!(0));
}
