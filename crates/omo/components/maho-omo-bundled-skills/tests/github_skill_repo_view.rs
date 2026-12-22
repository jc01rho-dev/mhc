//! Port of upstream `packages/shared-skills/skills/github/scripts/tests/repo-view.test.ts`
//! (commit 963d67b859, "fix(github-skill): repo.view returns the fork parent and source").
//!
//! The bundle ships the skill's `src/` but drops upstream `tests/`, so the upstream bun test is
//! re-executed here against the shipped module. The upstream `fakeGitHub`/`json`/`on` helpers from
//! `tests/fake.ts` and the `repoJson` fixture from `tests/repo-fixture.ts` are inlined below because
//! those helper files are not shipped.

use crate::support::{find_bun, skills_root};

use std::process::Command;

const REPO_VIEW_PROBE_JS: &str = r#"
// Inline port of upstream tests/repo-view.test.ts plus the minimal fakeGitHub/json/on/repoJson
// helpers it imports (tests/fake.ts, tests/repo-fixture.ts); the bundle ships src/ but not tests/.
import { pathToFileURL } from "node:url";
import { dirname, join } from "node:path";

const reposPath = process.argv[2];
if (!reposPath) {
  console.error("usage: bun <probe> <absolute path to github/scripts/src/repos.ts>");
  process.exit(2);
}

const srcDir = dirname(reposPath);
const reposUrl = pathToFileURL(reposPath).href;
const httpUrl = pathToFileURL(join(srcDir, "http.ts")).href;
const envUrl = pathToFileURL(join(srcDir, "env.ts")).href;

const { repoOps } = await import(reposUrl);
const { createGitHub } = await import(httpUrl);
const { defaultDeps } = await import(envUrl);

// ---- inlined from upstream tests/fake.ts ----
const TOKEN = "ghp_test_secret_token_value";

const json = (body, status = 200, headers = {}) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", ...headers },
  });

const on =
  (method, path, reply) =>
  (req) =>
    req.method === method &&
    path.test(new URL(req.url).pathname + new URL(req.url).search)
      ? reply(req)
      : undefined;

// Equivalent to upstream fakeGitHub(routes): the real createGitHub over defaultDeps with the
// transport (fetch), token, origin repo, clock and git stubbed, so no network or git process runs.
const fakeGitHub = (routes, origin = "git@github.com:acme/widgets.git") => {
  const seen = [];
  const deps = {
    ...defaultDeps(),
    token: () => Promise.resolve(TOKEN),
    originRepo: () => Promise.resolve(origin),
    sleep: () => Promise.resolve(),
    now: () => 1_700_000_000_000,
    env: () => ({
      PATH: "/usr/bin",
      HOME: "/home/u",
      GH_TOKEN: TOKEN,
      GITHUB_TOKEN: TOKEN,
    }),
    git: () => Promise.resolve({ code: 0, stdout: "", stderr: "" }),
    fetch: (url, init) => {
      const headers = new Headers(init?.headers);
      const req = {
        method: init?.method ?? "GET",
        url,
        auth: headers.get("authorization"),
        contentType: headers.get("content-type"),
        body: typeof init?.body === "string" ? JSON.parse(init.body) : undefined,
        bytes: init?.body instanceof Uint8Array ? init.body : undefined,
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
  return { gh: createGitHub(deps), seen };
};

// ---- inlined from upstream tests/repo-fixture.ts ----
const repoJson = (over = {}) => ({
  full_name: "acme/widgets",
  default_branch: "main",
  visibility: "public",
  private: false,
  archived: false,
  fork: false,
  topics: [],
  html_url: "https://github.com/acme/widgets",
  allow_squash_merge: true,
  ...over,
});

// ---- upstream test: "a fork reports its parent and source as owner/name" ----
const forkRoutes = [
  on("GET", /^\/repos\/acme\/widgets$/, () =>
    json(
      repoJson({
        fork: true,
        parent: { full_name: "up/widgets" },
        source: { full_name: "root/widgets" },
      }),
    ),
  ),
];
const { gh: forkGh } = fakeGitHub(forkRoutes);
const forkView = await repoOps(forkGh).view.invoke({});

// ---- upstream test: "a repository that is not a fork has no parent or source" ----
const nonForkRoutes = [
  on("GET", /^\/repos\/acme\/widgets$/, () => json(repoJson())),
];
const { gh: nonForkGh } = fakeGitHub(nonForkRoutes);
const nonForkView = await repoOps(nonForkGh).view.invoke({});

const result = {
  fork: {
    fork: forkView.fork,
    parent: forkView.parent,
    source: forkView.source,
  },
  nonFork: {
    parent: nonForkView.parent,
    source: nonForkView.source,
  },
};

console.log(JSON.stringify(result));
"#;

#[test]
fn repo_view_returns_fork_parent_and_source_and_null_when_not_fork() {
    let Some(bun) = find_bun() else {
        return;
    };

    let temp = tempfile::tempdir().expect("tempdir for repo-view probe");
    let script = temp.path().join("github-repo-view-probe.mjs");
    std::fs::write(&script, REPO_VIEW_PROBE_JS).expect("write repo-view probe");

    let repos_ts = skills_root().join("github/scripts/src/repos.ts");
    assert!(
        repos_ts.is_file(),
        "shipped github repos.ts missing: {}",
        repos_ts.display()
    );

    let output = Command::new(&bun)
        .arg(&script)
        .arg(&repos_ts)
        .output()
        .expect("run repo-view bun probe");

    assert!(
        output.status.success(),
        "repo-view probe exited {:?}:\n{}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let v: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse repo-view probe JSON");

    // Upstream case "a fork reports its parent and source as owner/name":
    //   expect(view).toMatchObject({ fork: true, parent: "up/widgets", source: "root/widgets" });
    let fork_case = &v["fork"];
    assert_eq!(
        fork_case["fork"].as_bool(),
        Some(true),
        "fork.fork was not true: {fork_case}"
    );
    assert_eq!(
        fork_case["parent"].as_str(),
        Some("up/widgets"),
        "fork.parent mismatch: {fork_case}"
    );
    assert_eq!(
        fork_case["source"].as_str(),
        Some("root/widgets"),
        "fork.source mismatch: {fork_case}"
    );

    // Upstream case "a repository that is not a fork has no parent or source":
    //   expect(view.parent).toBeNull();
    //   expect(view.source).toBeNull();
    let non_fork_case = &v["nonFork"];
    assert!(
        non_fork_case["parent"].is_null(),
        "non-fork parent should be null: {non_fork_case}"
    );
    assert!(
        non_fork_case["source"].is_null(),
        "non-fork source should be null: {non_fork_case}"
    );
}
