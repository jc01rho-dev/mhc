//! Port of upstream
//! `packages/shared-skills/skills/github/scripts/tests/repo-collaborators.test.ts`
//! (commit b101c805d2, "feat(github-skill): add and remove repository collaborators, list invitations").
//!
//! The bundle ships the skill's `src/` but drops upstream `tests/`, so the four upstream bun cases
//! are re-executed here against the shipped `src/repo-people.ts`. The `fakeDeps`/`json`/`on` helpers
//! from upstream `tests/fake.ts` are inlined in the embedded probe because that helper file is not
//! shipped. Each `#[test]` runs one case under bun and asserts the same method, path, body and
//! result the upstream `expect(...)` calls do, one by one.

use crate::support::{find_bun, skills_root};

use std::process::Command;

use serde_json::{Value, json};

const REPO_COLLABORATORS_JS: &str = r#"
// Inline port of upstream tests/repo-collaborators.test.ts (commit b101c805d2) plus the
// fakeDeps/json/on helpers it imports from tests/fake.ts; the bundle ships src/ but not tests/.
import { pathToFileURL } from "node:url";
import { dirname, join } from "node:path";

const peoplePath = process.argv[2];
const caseId = process.argv[3];
if (!peoplePath || !caseId) {
  console.error(
    "usage: bun <probe> <absolute path to github/scripts/src/repo-people.ts> <case-id>",
  );
  process.exit(2);
}

const srcDir = dirname(peoplePath);
const peopleUrl = pathToFileURL(peoplePath).href;
const httpUrl = pathToFileURL(join(srcDir, "http.ts")).href;
const envUrl = pathToFileURL(join(srcDir, "env.ts")).href;

const { repoPeopleOps } = await import(peopleUrl);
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

// Equivalent to upstream fakeDeps/fakeGitHub: the real createGitHub over defaultDeps with the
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
        body:
          typeof init?.body === "string" ? JSON.parse(init.body) : undefined,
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

const runCase = async (routes, act) => {
  const { gh, seen } = fakeGitHub(routes);
  const result = await act(repoPeopleOps(gh));
  const requests = seen.map((r) => {
    const out = { method: r.method, path: new URL(r.url).pathname };
    if (r.body !== undefined) out.body = r.body;
    return out;
  });
  return { requests, result };
};

const CASES = {
  // upstream: "addCollaborator sends GitHub's name for the permission and reports the pending invitation"
  "add-write-invited": {
    routes: [
      on("PUT", /\/collaborators\/halloncream$/, () =>
        json(
          {
            id: 42,
            invitee: { login: "halloncream" },
            permissions: "write",
            created_at: "2026-12-03T00:00:00Z",
          },
          201,
        ),
      ),
    ],
    act: (ops) =>
      ops.addCollaborator.invoke({
        repo: "acme/widgets",
        user: "halloncream",
        permission: "write",
      }),
  },
  // upstream: "addCollaborator without a permission sends no body and reports access GitHub granted at once"
  "add-no-permission-active": {
    routes: [
      on("PUT", /\/collaborators\/ann$/, () =>
        new Response(null, { status: 204 }),
      ),
    ],
    act: (ops) =>
      ops.addCollaborator.invoke({ repo: "acme/widgets", user: "ann" }),
  },
  // upstream: "removeCollaborator deletes the user's access"
  "remove-collaborator": {
    routes: [
      on("DELETE", /\/collaborators\/ann$/, () =>
        new Response(null, { status: 204 }),
      ),
    ],
    act: (ops) =>
      ops.removeCollaborator.invoke({ repo: "acme/widgets", user: "ann" }),
  },
  // upstream: "invitations lists who is still invited, with the permission and whether it expired"
  "invitations-list": {
    routes: [
      on("GET", /\/repos\/acme\/widgets\/invitations/, () =>
        json([
          {
            id: 42,
            invitee: { login: "halloncream" },
            permissions: "write",
            created_at: "2026-12-03T00:00:00Z",
            expired: false,
          },
        ]),
      ),
    ],
    act: (ops) => ops.invitations.invoke({ repo: "acme/widgets" }),
  },
};

const def = CASES[caseId];
if (!def) {
  console.error(`unknown case id: ${caseId}`);
  process.exit(2);
}

const { requests, result } = await runCase(def.routes, def.act);
console.log(JSON.stringify({ case: caseId, requests, result }));
"#;

fn run_case(bun: &std::path::Path, case_id: &str) -> Value {
    let temp = tempfile::tempdir().expect("tempdir for repo-collaborators probe");
    let script = temp.path().join("github-repo-collaborators.mjs");
    std::fs::write(&script, REPO_COLLABORATORS_JS).expect("write repo-collaborators probe script");

    let people_ts = skills_root().join("github/scripts/src/repo-people.ts");
    assert!(
        people_ts.is_file(),
        "shipped github repo-people.ts missing: {}",
        people_ts.display()
    );

    let output = Command::new(bun)
        .arg(&script)
        .arg(&people_ts)
        .arg(case_id)
        .output()
        .expect("run repo-collaborators bun probe");

    assert!(
        output.status.success(),
        "repo-collaborators probe case {case_id} exited {:?}:\n{}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    serde_json::from_slice(&output.stdout).expect("parse repo-collaborators probe JSON")
}

#[test]
fn add_collaborator_maps_write_to_push_and_reports_pending_invitation() {
    let Some(bun) = find_bun() else {
        return;
    };

    let out = run_case(&bun, "add-write-invited");

    // upstream: expect(where(seen[0])).toBe("PUT /repos/acme/widgets/collaborators/halloncream");
    //           expect(seen[0]?.body).toEqual({ permission: "push" });
    let requests = out["requests"].as_array().expect("requests array");
    assert_eq!(requests.len(), 1, "expected one request: {out}");
    let req = &requests[0];
    assert_eq!(req["method"], json!("PUT"));
    assert_eq!(
        req["path"],
        json!("/repos/acme/widgets/collaborators/halloncream")
    );
    assert_eq!(req["body"], json!({ "permission": "push" }));

    // upstream: expect(out).toEqual({ repo: "acme/widgets", user: "halloncream",
    //   status: "invited", invitation: 42, permission: "write" });
    assert_eq!(
        out["result"],
        json!({
            "repo": "acme/widgets",
            "user": "halloncream",
            "status": "invited",
            "invitation": 42,
            "permission": "write",
        })
    );
}

#[test]
fn add_collaborator_without_permission_sends_no_body_and_reports_active() {
    let Some(bun) = find_bun() else {
        return;
    };

    let out = run_case(&bun, "add-no-permission-active");

    // upstream: expect(where(seen[0])).toBe("PUT /repos/acme/widgets/collaborators/ann");
    let requests = out["requests"].as_array().expect("requests array");
    assert_eq!(requests.len(), 1, "expected one request: {out}");
    let req = &requests[0];
    assert_eq!(req["method"], json!("PUT"));
    assert_eq!(req["path"], json!("/repos/acme/widgets/collaborators/ann"));

    // upstream: expect(seen[0]?.body).toBeUndefined();
    assert!(
        req.get("body").is_none(),
        "no request body expected without a permission: {req}"
    );

    // upstream: expect(out).toEqual({ repo: "acme/widgets", user: "ann", status: "active" });
    assert_eq!(
        out["result"],
        json!({
            "repo": "acme/widgets",
            "user": "ann",
            "status": "active",
        })
    );
}

#[test]
fn remove_collaborator_deletes_the_users_access() {
    let Some(bun) = find_bun() else {
        return;
    };

    let out = run_case(&bun, "remove-collaborator");

    // upstream: expect(where(seen[0])).toBe("DELETE /repos/acme/widgets/collaborators/ann");
    let requests = out["requests"].as_array().expect("requests array");
    assert_eq!(requests.len(), 1, "expected one request: {out}");
    let req = &requests[0];
    assert_eq!(req["method"], json!("DELETE"));
    assert_eq!(req["path"], json!("/repos/acme/widgets/collaborators/ann"));

    // upstream: expect(out).toEqual({ repo: "acme/widgets", user: "ann", removed: true });
    assert_eq!(
        out["result"],
        json!({
            "repo": "acme/widgets",
            "user": "ann",
            "removed": true,
        })
    );
}

#[test]
fn invitations_list_reports_permission_and_expiry_of_pending_invites() {
    let Some(bun) = find_bun() else {
        return;
    };

    let out = run_case(&bun, "invitations-list");

    // upstream: expect(where(seen[0])).toBe("GET /repos/acme/widgets/invitations");
    let requests = out["requests"].as_array().expect("requests array");
    assert_eq!(requests.len(), 1, "expected one request: {out}");
    let req = &requests[0];
    assert_eq!(req["method"], json!("GET"));
    assert_eq!(req["path"], json!("/repos/acme/widgets/invitations"));

    // upstream: expect(out).toEqual({ repo: "acme/widgets", items: [{ id: 42,
    //   user: "halloncream", permission: "write", createdAt: "...", expired: false }],
    //   truncated: false });
    assert_eq!(
        out["result"],
        json!({
            "repo": "acme/widgets",
            "items": [
                {
                    "id": 42,
                    "user": "halloncream",
                    "permission": "write",
                    "createdAt": "2026-12-03T00:00:00Z",
                    "expired": false,
                }
            ],
            "truncated": false,
        })
    );
}
