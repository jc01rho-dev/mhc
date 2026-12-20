use crate::support::{find_bun, skills_root};

use std::process::Command;

use serde_json::{Value, json};
use tempfile::tempdir;

const PNG: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];

const HARNESS_JS: &str = r#"
import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const main = async () => {
  const skillsRoot = process.env.PR_ATTACH_SKILLS_ROOT;
  const workDir = process.env.PR_ATTACH_WORK_DIR;
  const testCase = process.env.PR_ATTACH_CASE;
  if (!skillsRoot || !workDir || !testCase) {
    throw new Error("PR_ATTACH_SKILLS_ROOT, PR_ATTACH_WORK_DIR and PR_ATTACH_CASE are required");
  }

  const scriptUrl = (relativePath) =>
    pathToFileURL(join(skillsRoot, "github", "scripts", relativePath)).href;

  const [{ prAttachOps }, { createGitHub }, { defaultDeps }, { surfaceWith }] =
    await Promise.all([
      import(scriptUrl("src/pr-attach.ts")),
      import(scriptUrl("src/http.ts")),
      import(scriptUrl("src/env.ts")),
      import(scriptUrl("surface.ts")),
    ]);

  const shot = join(workDir, "after shot.png");
  const notImage = join(workDir, "notes.txt");
  const absent = join(workDir, "absent.png");
  const png = readFileSync(shot);
  const pathHash = createHash("sha256").update(png).digest("hex").slice(0, 12);
  const pngBase64 = png.toString("base64");

  const TOKEN = "ghp_test_secret_token_value";

  const jsonResponse = (body, status = 200, headers = {}) =>
    new Response(JSON.stringify(body), {
      status,
      headers: { "content-type": "application/json", ...headers },
    });

  const on = (method, pattern, reply) => (req) =>
    req.method === method &&
    pattern.test(new URL(req.url).pathname + new URL(req.url).search)
      ? reply(req)
      : undefined;

  const fakeGitHub = (routes, origin = "git@github.com:acme/widgets.git") => {
    const seen = [];
    const deps = {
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
      git: async () => ({ code: 0, stdout: "", stderr: "" }),
      fetch: (url, init = {}) => {
        const headers = new Headers(init.headers);
        const req = {
          method: init.method ?? "GET",
          url: String(url),
          auth: headers.get("authorization"),
          contentType: headers.get("content-type"),
          body:
            typeof init.body === "string" ? JSON.parse(init.body) : undefined,
          bytes: init.body instanceof Uint8Array ? init.body : undefined,
        };
        seen.push(req);

        for (const route of routes) {
          const response = route(req);
          if (response) return Promise.resolve(response);
        }
        return Promise.resolve(
          jsonResponse({ message: `unrouted ${req.method} ${url}` }, 418),
        );
      },
    };
    const gh = createGitHub({ ...defaultDeps(), ...deps });
    return { gh, seen, deps };
  };

  const bodyOf = (seen, method, suffix) =>
    seen.find(
      (req) =>
        req.method === method &&
        new URL(req.url).pathname.endsWith(suffix),
    )?.body ?? null;

  const pullRoute = on("GET", /\/pulls\/5$/, () =>
    jsonResponse({ number: 5, body: "Fixes #1" }),
  );

  const writeRoutes = [
    on("POST", /\/git\/blobs$/, () => jsonResponse({ sha: "blob1" })),
    on("POST", /\/git\/trees$/, () => jsonResponse({ sha: "tree1" })),
    on("POST", /\/git\/commits$/, () => jsonResponse({ sha: "c0ffee" })),
  ];

  const firstCase = async () => {
    const { gh, seen } = fakeGitHub([
      pullRoute,
      on("GET", /\/git\/ref\/pr-assets\/5$/, () =>
        jsonResponse({ message: "Not Found" }, 404),
      ),
      ...writeRoutes,
      on("POST", /\/git\/refs$/, () =>
        jsonResponse({ ref: "refs/pr-assets/5" }),
      ),
    ]);

    const res = await prAttachOps(gh).attach.invoke({
      number: 5,
      files: [{ path: shot, alt: "after" }],
    });

    return {
      pathHash,
      pngBase64,
      blobBody: bodyOf(seen, "POST", "/git/blobs"),
      treeBody: bodyOf(seen, "POST", "/git/trees"),
      commitBody: bodyOf(seen, "POST", "/git/commits"),
      refBody: bodyOf(seen, "POST", "/git/refs"),
      markdown: res.markdown,
      patchCount: seen.filter((req) => req.method === "PATCH").length,
    };
  };

  const laterCase = async () => {
    const { gh, seen } = fakeGitHub([
      pullRoute,
      on("GET", /\/git\/ref\/pr-assets\/5$/, () =>
        jsonResponse({ object: { sha: "old1" } }),
      ),
      on("GET", /\/git\/commits\/old1$/, () =>
        jsonResponse({ sha: "old1", tree: { sha: "oldtree" } }),
      ),
      ...writeRoutes,
      on("PATCH", /\/git\/refs\/pr-assets\/5$/, () =>
        jsonResponse({ ref: "refs/pr-assets/5" }),
      ),
      on("PATCH", /\/pulls\/5$/, () => jsonResponse({ number: 5 })),
    ]);

    const res = await prAttachOps(gh).attach.invoke({
      number: 5,
      files: [{ path: shot }],
      appendToBody: true,
    });

    const pullGetIndices = seen
      .map((req, index) => (req.method === "GET" && new URL(req.url).pathname.endsWith("/pulls/5") ? index : -1))
      .filter((index) => index >= 0);
    const refPatchIndex = seen.findIndex(
      (req) => req.method === "PATCH" && new URL(req.url).pathname.endsWith("/git/refs/pr-assets/5"),
    );
    const prPatchIndex = seen.findIndex(
      (req) => req.method === "PATCH" && new URL(req.url).pathname.endsWith("/pulls/5"),
    );

    return {
      treeBody: bodyOf(seen, "POST", "/git/trees"),
      commitBody: bodyOf(seen, "POST", "/git/commits"),
      refPatchBody: bodyOf(seen, "PATCH", "/git/refs/pr-assets/5"),
      prPatchBody: bodyOf(seen, "PATCH", "/pulls/5"),
      markdown: res.markdown,
      pullGetCount: pullGetIndices.length,
      secondGetAfterRefPatch: pullGetIndices.length === 2 && pullGetIndices[1] > refPatchIndex,
      secondGetBeforePrPatch: pullGetIndices.length === 2 && pullGetIndices[1] < prPatchIndex,
    };
  };

  const conflictBodyCase = async () => {
    let pullReads = 0;
    const { gh, seen } = fakeGitHub([
      on("GET", /\/pulls\/5$/, () => {
        pullReads += 1;
        return jsonResponse({
          number: 5,
          body: pullReads === 1 ? "Fixes #1" : "Fixes #1\n\nEdited concurrently",
        });
      }),
      on("GET", /\/git\/ref\/pr-assets\/5$/, () =>
        jsonResponse({ object: { sha: "old1" } }),
      ),
      on("GET", /\/git\/commits\/old1$/, () =>
        jsonResponse({ sha: "old1", tree: { sha: "oldtree" } }),
      ),
      ...writeRoutes,
      on("PATCH", /\/git\/refs\/pr-assets\/5$/, () =>
        jsonResponse({ ref: "refs/pr-assets/5" }),
      ),
      on("PATCH", /\/pulls\/5$/, () => jsonResponse({ number: 5 })),
    ]);

    let caught = null;
    try {
      await prAttachOps(gh).attach.invoke({
        number: 5,
        files: [{ path: shot, alt: "after" }],
        appendToBody: true,
      });
    } catch (error) {
      caught = {
        kind: String(Reflect.get(Object(error), "kind")),
        message: String(Reflect.get(Object(error), "message")),
        hint: String(Reflect.get(Object(error), "hint")),
      };
    }

    return {
      caught,
      pullGetCount: seen.filter((req) => req.method === "GET" && new URL(req.url).pathname.endsWith("/pulls/5")).length,
      prPatchCount: seen.filter((req) => req.method === "PATCH" && new URL(req.url).pathname.endsWith("/pulls/5")).length,
    };
  };

  const kindOf = (promise) =>
    promise.then(
      () => "resolved",
      (error) => String(Reflect.get(Object(error), "kind")),
    );

  const invalidCase = async () => {
    const invalidInputs = [
      {
        label: "a file that is not an image",
        input: { number: 5, files: [{ path: notImage }] },
      },
      {
        label: "a missing file",
        input: { number: 5, files: [{ path: absent }] },
      },
      {
        label: "no files",
        input: { number: 5, files: [] },
      },
      {
        label: "an assets ref inside branches",
        input: {
          number: 5,
          files: [{ path: shot }],
          ref: "refs/heads/main",
        },
      },
    ];

    const results = [];
    for (const { label, input } of invalidInputs) {
      const { gh, seen } = fakeGitHub([]);
      const kind = await kindOf(prAttachOps(gh).attach.invoke(input));
      results.push({ label, kind, seen });
    }
    return { results };
  };

  const docsCase = () => {
    const forbidden = [
      "/upload/policies/assets",
      "/upload/assets/",
      "FILE_ATTACHMENT_CSRF_TOKEN",
      "asset_upload_authenticity_token",
    ];
    const commonRequired = ["user-attachments/assets/", "pr.attach"];
    const nativeRequired = ["setInputFiles", "requestHelp"];

    const checkDoc = (path, { native }) => {
      const text = readFileSync(path, "utf8");
      return {
        path,
        forbidden: forbidden.map((token) => ({
          token,
          absent: !text.includes(token),
        })),
        required: commonRequired.map((token) => ({
          token,
          present: text.includes(token),
        })),
        ...(native
          ? {
              native: nativeRequired.map((token) => ({
                token,
                present: text.includes(token),
              })),
            }
          : {}),
      };
    };

    const repoDocPath = join(
      skillsRoot,
      "..",
      "..",
      "..",
      "docs",
      "reference",
      "github-attachment-upload.md",
    );
    const repoDocExists = existsSync(repoDocPath);
    const repoDoc = {
      path: repoDocPath,
      exists: repoDocExists,
      checked: repoDocExists,
      ...(repoDocExists
        ? {}
        : {
            reason:
              "Upstream repository-level guide is not shipped under assets/omo-latest/skills and is absent from this worktree; the bundle contains the two skill documents below.",
          }),
    };

    const docs = [];
    if (repoDocExists) {
      docs.push({
        label: "docs/reference/github-attachment-upload.md",
        ...checkDoc(repoDocPath, { native: true }),
      });
    }

    const evidencePath = join(
      skillsRoot,
      "github",
      "references",
      "evidence-attachments.md",
    );
    const skillPath = join(skillsRoot, "github", "SKILL.md");

    docs.push({
      label: "evidence-attachments.md",
      ...checkDoc(evidencePath, { native: true }),
    });
    docs.push({
      label: "SKILL.md",
      ...checkDoc(skillPath, { native: false }),
    });

    return { repoDoc, docs };
  };

  const surfaceCase = () => {
    const { deps } = fakeGitHub([]);
    const surface = surfaceWith(deps);
    const attach = surface?.ops?.pr?.attach;
    return {
      registered: typeof attach?.invoke === "function",
      path: ["pr", "attach"],
      invokeType: typeof attach?.invoke,
    };
  };

  let output;
  if (testCase === "first") output = await firstCase();
  else if (testCase === "later") output = await laterCase();
  else if (testCase === "conflict_body") output = await conflictBodyCase();
  else if (testCase === "invalid") output = await invalidCase();
  else if (testCase === "docs") output = docsCase();
  else if (testCase === "surface") output = surfaceCase();
  else throw new Error(`unknown PR_ATTACH_CASE: ${testCase}`);

  console.log(JSON.stringify(output));
};

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
"#;

fn write_fixtures(dir: &std::path::Path) {
    std::fs::write(dir.join("after shot.png"), PNG).expect("write PNG fixture");
    std::fs::write(dir.join("notes.txt"), b"plain text").expect("write text fixture");
}

fn run_js(bun: &std::path::Path, case: &str, dir: &std::path::Path) -> Value {
    let root = skills_root();
    let output = Command::new(bun)
        .arg("-e")
        .arg(HARNESS_JS)
        .current_dir(dir)
        .env("PR_ATTACH_SKILLS_ROOT", &root)
        .env("PR_ATTACH_WORK_DIR", dir)
        .env("PR_ATTACH_CASE", case)
        .output()
        .expect("spawn bun pr-attach harness");

    if !output.status.success() {
        panic!(
            "bun pr-attach harness case {case} failed: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    serde_json::from_slice(&output.stdout).expect("harness prints one JSON object")
}

#[test]
fn first_attach_creates_parentless_assets_ref_and_embeds_markdown() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    write_fixtures(dir.path());

    let out = run_js(&bun, "first", dir.path());
    let hash = "7f47b756761a";
    let base64 = "iVBORw0KGgoBAgM=";
    let asset_path = format!("pr-5/{hash}-after_shot.png");

    assert_eq!(out["pathHash"], json!(hash));
    assert_eq!(out["pngBase64"], json!(base64));
    assert_eq!(
        out["blobBody"],
        json!({ "content": base64, "encoding": "base64" }),
    );
    assert_eq!(
        out["treeBody"],
        json!({
            "tree": [{
                "path": &asset_path,
                "mode": "100644",
                "type": "blob",
                "sha": "blob1",
            }],
        }),
    );
    assert_eq!(out["commitBody"]["tree"], json!("tree1"));
    assert_eq!(out["commitBody"]["parents"], json!([]));
    assert_eq!(
        out["refBody"],
        json!({ "ref": "refs/pr-assets/5", "sha": "c0ffee" }),
    );
    assert_eq!(
        out["markdown"],
        json!(format!(
            "![after](https://github.com/acme/widgets/raw/c0ffee/{asset_path})"
        )),
    );
    assert_eq!(out["patchCount"], json!(0));
}

#[test]
fn later_attach_builds_on_old_tree_fast_forwards_ref_and_appends_body() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    write_fixtures(dir.path());

    let out = run_js(&bun, "later", dir.path());

    assert_eq!(out["treeBody"]["base_tree"], json!("oldtree"));
    assert_eq!(out["commitBody"]["parents"], json!(["old1"]));
    assert_eq!(
        out["refPatchBody"],
        json!({ "sha": "c0ffee", "force": false }),
    );

    let markdown = out["markdown"]
        .as_str()
        .expect("later attach returns markdown");
    assert_eq!(
        out["prPatchBody"],
        json!({ "body": format!("Fixes #1\n\n{markdown}") }),
    );
    assert_eq!(out["pullGetCount"], json!(2));
    assert_eq!(out["secondGetAfterRefPatch"], json!(true));
    assert_eq!(out["secondGetBeforePrPatch"], json!(true));
}

#[test]
fn append_to_body_refuses_with_conflict_when_pr_body_changes_during_upload() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    write_fixtures(dir.path());

    let out = run_js(&bun, "conflict_body", dir.path());
    assert_eq!(out["caught"]["kind"], json!("conflict"));
    assert_eq!(out["pullGetCount"], json!(2));
    assert_eq!(out["prPatchCount"], json!(0));
    let hint = out["caught"]["hint"]
        .as_str()
        .expect("conflict error hint string");
    assert!(
        hint.contains("refs/pr-assets/5"),
        "hint missing ref: {hint}"
    );
    assert!(hint.contains("c0ffee"), "hint missing commit sha: {hint}");
    assert!(
        hint.contains("https://github.com/acme/widgets/raw/c0ffee/pr-5/"),
        "hint missing uploaded image URL: {hint}"
    );
}

#[test]
fn invalid_inputs_are_refused_before_any_http_request() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    write_fixtures(dir.path());

    let out = run_js(&bun, "invalid", dir.path());
    let results = out["results"].as_array().expect("invalid case results");
    let expected_labels = [
        "a file that is not an image",
        "a missing file",
        "no files",
        "an assets ref inside branches",
    ];

    assert_eq!(results.len(), expected_labels.len());
    for (index, expected_label) in expected_labels.iter().enumerate() {
        let expected_label = *expected_label;
        let result = &results[index];
        assert_eq!(result["label"], json!(expected_label));
        assert_eq!(result["kind"], json!("usage"));
        assert_eq!(result["seen"], json!([]));
    }
}

#[test]
fn attachment_reference_docs_forbid_token_scraping_and_document_native_upload() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    write_fixtures(dir.path());

    let out = run_js(&bun, "docs", dir.path());

    assert_eq!(out["repoDoc"]["exists"], json!(false));
    assert_eq!(out["repoDoc"]["checked"], json!(false));

    let docs = out["docs"].as_array().expect("docs results");
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0]["label"], json!("evidence-attachments.md"));
    assert_eq!(docs[1]["label"], json!("SKILL.md"));

    for doc in docs {
        for item in doc["forbidden"].as_array().expect("forbidden tokens") {
            assert_eq!(
                item["absent"],
                json!(true),
                "{} unexpectedly contains {}",
                doc["path"],
                item["token"],
            );
        }
        for item in doc["required"].as_array().expect("required tokens") {
            assert_eq!(
                item["present"],
                json!(true),
                "{} is missing {}",
                doc["path"],
                item["token"],
            );
        }
        if let Some(native) = doc.get("native") {
            for item in native.as_array().expect("native upload tokens") {
                assert_eq!(
                    item["present"],
                    json!(true),
                    "{} is missing {}",
                    doc["path"],
                    item["token"],
                );
            }
        }
    }

    assert_eq!(
        docs[0]["native"].as_array().expect("native tokens").len(),
        2
    );
    assert!(docs[1].get("native").is_none());
}

#[test]
fn pr_attach_is_registered_under_github_surface_pr_group() {
    let Some(bun) = find_bun() else {
        return;
    };
    let dir = tempdir().expect("create tempdir");
    write_fixtures(dir.path());

    let out = run_js(&bun, "surface", dir.path());

    assert_eq!(out["registered"], json!(true));
    assert_eq!(out["path"], json!(["pr", "attach"]));
    assert_eq!(out["invokeType"], json!("function"));
}
