# MIT-licensed skills (relicensed from lazycodex)

These skill directories were replaced with the MIT-licensed copies published in
`code-yeongyu/lazycodex` @ `75b017473c71d669dd9aed0a10e950e70724b283`
(`plugins/omo/skills/<name>`). License text: `LICENSES/lazycodex-MIT.txt`
(Copyright (c) 2026 Yeongyu Kim). `ast-grep` also carries its own `LICENSE`
(upstream `code-yeongyu/ast-grep-skill`, MIT).

| Skill | Changes made in mhc |
| --- | --- |
| coding-agent-sessions | Removed Codex-only `agents/` role files and the "Codex Harness Tool Compatibility" section |
| data-scientist | same |
| debugging | same |
| lsp-setup | same |
| remove-ai-slops | same; restored a top-level heading |
| git-master | same; frontmatter `description` rewritten by mhc |
| ast-grep | same |
| ultrawork | rewritten clean-room (todo 15, MIT) as the contract loaded on `/skill:ultrawork`, with on-demand `references/*.md`; the injected directive is `crates/maho-ultrawork/contract/core.md` |
| ulw-execute | same; Codex harness compatibility table replaced by mhc delegation notes |
| ulw-loop | same; driven through `mhc ulw-loop` (the `--codex-goal-json` flag keeps its historical name) |
| ulw-plan | same; planning delegated to `task` children |
| ulw-research | same; research lanes on `task`/teams |

The `ultrawork` and `ulw-*` rows were added on 2026-10-27 from the same
lazycodex commit; their manifest entries carry the source
`lazycodex@75b01747:plugins/omo/skills/<name>/<path> (MIT)`.

No content from the SUL-1.0 OmO upstream (`assets/omo-latest` previous bytes,
`oh-my-openagent`) remains in these directories.

## Clean-room skills (2026-10-26)

Written by implementers who were given only a functional spec and the MIT base
(lazycodex @ 75b01747) and never read the SUL-1.0 versions. Each directory has a
`CLEANROOM.md` with inputs and a requirement checklist.

| Skill | Base | Notes |
| --- | --- | --- |
| browser | lazycodex MIT | engine guard rewritten (connected/builtin/none policy, ask-before-irreversible) |
| ultimate-browsing | lazycodex MIT | broadened routing scope |
| frontend | lazycodex MIT / Apache-2.0 parts | capability additions only; base refinements kept |
| init-deep | lazycodex MIT (matrix/templates) | full rewrite; state in `.mhc/init-deep/` |
| refactor, review-work, visual-qa, programming | lazycodex MIT | Codex-only parts removed, base features kept |
| dag-library, visualize, adversarial-plan | none | written from spec only; MIT (c) 2026 Indo Yoon. `adversarial-plan` replaces `hyperplan` |
| give-me-tips (2026-10-27) | none | written from spec only; MIT (c) 2026 Indo Yoon; `tests/static-check.mjs` |
| onboarding (2026-10-27) | none | written from spec only; MIT (c) 2026 Indo Yoon; ships `scripts/savings-estimate.mjs`, `scripts/init-deep-gate.mjs` and `tests/` (replacing `qa-validator.sh` / `qa-savings-fixture.sh`) |

## Ported from openclaw (2026-12-24)

| Skill | Source | Changes made in mhc |
| --- | --- | --- |
| test-audit | `openclaw/openclaw` @ `a05f2cf174d3cfd347633f213d8ec741e6e74ce0`, `.agents/skills/test-audit/` (MIT, Copyright (c) 2026 OpenClaw Foundation; the skill carries its `LICENSE`) | frontmatter `description` rewritten; links to openclaw docs and skills replaced by the `programming` and `review-work` skills; pnpm/Vitest/openclaw gate commands replaced by the repository's own checks |

## Removed

- `mass-ulw` (2026-10-27): dropped from the bundle and listed under `retired` in
  `manifest.json`; graph work goes through the `workflow` tool directly.
- `hyperplan` (2026-10-26): replaced by `adversarial-plan`.

## Still SUL-1.0

`github` (2026-12-07) is SUL-1.0 in full: `skills/github/**` is a copy of omo
`f266518aa656bc0cd2ba5bf1bcfa2a673f36d94` (v5.1.101) `packages/shared-skills/skills/github`,
filtered by `skill-source-filter.mjs` (drops `.npmignore`, `*.test.ts` and test directories) and
byte-identical apart from one local edit: line 3 of `SKILL.md` names `git-master` instead of the
upstream `git`, so the pointer resolves inside this bundle.
On 2026-12-21 the deltas of later omo commits were applied on top of that copy: `963d67b859`
(repo.view fork parent and source), `b101c805d2` (collaborators and invitations), `30269caa6e`
(run.logs `empty_log`), `90fd6fb64a` (`pr.attach`, adding `scripts/src/pr-attach.ts`), `a0d5787408`
(user-attachments flow) and the setup-node pin of `2c19d723a3` in `references/workflows.md`. The
files they touch are v5.1.101 plus those deltas, not any single upstream revision.
It is not a clean-room rewrite and carries no MIT base; its per-file source fields in
`manifest.json` record the upstream revision and license.

The skill ships hand-written TypeScript under `scripts/` (including `scripts/src/sealed-box.ts`,
`salsa20.ts`, `poly1305.ts`, `blake2b.ts`) that handles GitHub tokens. It is carried as an
upstream byte copy and has had no independent security review in this repository. Upstream's own
tests for that code (`*.test.ts` and `scripts/tests/`) are dropped by the filter, so the staged
bundle carries no coverage of the crypto or token paths either. The behaviour the 2026-12-21
deltas change is covered from the Rust side instead:
`crates/omo/components/maho-omo-bundled-skills/tests/github_skill_*.rs` run the shipped modules
under bun with a stubbed HTTP layer and port the upstream test cases of those commits.

No whole skill under `assets/omo-latest/skills` is SUL-1.0 apart from `github`. One subtree is: `frontend/scripts/detect/**` and `frontend/references/perfection/detect.md` (the detect SDK) are copied from oh-my-openagent v5.1.52 (`354bcf9fc4`) plus the 2026-12-21 `hover-layout-shift` rules from `d6cd0295df` (v5.1.152) and stay SUL-1.0 (`frontend/scripts/detect/LICENSE.md`, `frontend/ATTRIBUTION.md` section 6). The MIT profile (`package-native --mit`) stages no skills, so they never ship there. Out of scope
for this file: the runtime crates under `crates/omo/**` (for example
`maho-omo-skill-pointers`,
`maho-omo-onboarding`, `maho-omo-init-deep-advisor`) remain
`LicenseRef-SUL-1.0`, as does the pool-root developer doc
`assets/omo-latest/skills/AGENTS.md` (`poolDocs`), which is not a skill.

## Sync to omo v5.1.52 (2026-10-30)

Skills updated from `code-yeongyu/lazycodex` @ `e809c369053cd5eba7c6008c3dcdde8ac672f505`
(2026-10-28, "sync Codex marketplace v5.1.51"; before the v5.1.52 tag, and its
`plugins/omo/skills/<name>` files are byte-equal to the v5.1.52 contract). Changed
files carry the manifest source `lazycodex@e809c369:plugins/omo/skills/<name>/<path> (MIT)`;
mhc adaptations listed above are kept.

| Skill | lazycodex SHA | Notes |
| --- | --- | --- |
| ast-grep | e809c369 | downloaded `sg` goes to the user cache (`OMO_AST_GREP_BIN_DIR`, else XDG/LOCALAPPDATA `omo-ast-grep/bin`), never the skill dir |
| coding-agent-sessions | e809c369 | finder runs with `python3 -B` and sets `sys.dont_write_bytecode` before importing its package |
| ulw-research | e809c369 | scripts and references byte-equal to lazycodex@e809c369; `SKILL.md` follows the new router + `references/research-collection.md` / `research-delivery.md` split with the mhc tool notes (`task`/`team_create`/`workflow`, `mhc ulw-loop`) re-applied in those references; `AGENTS.md` keeps the mhc single-copy notes |

## Browser skill sync to omo v5.1.84 (2026-11-27)

Docs follow `code-yeongyu/lazycodex` @ `ebf7c57` (2026-11-26, "sync Codex marketplace v5.1.84"; MIT), which
carries omo `a160f55ea5`, `9ae70c3e1a`, `9bdd640262` and `3dda9ef757`. The engine runtime moved with them:
`manifest.json` `browserRuntime` pins omowright v0.3.13 (`4335cea0c5`), the release omo v5.1.90 resolves.
Manifest sources keep their clean-room label; the bytes below are what changed.

| File | Notes |
| --- | --- |
| browser/SKILL.md, references/commands.md, references/install.md | three-way merge over lazycodex@75b01747 (the clean-room base), so only the mhc adaptations survive as differences: upstream's BrowserSkill 0.5 shared-control contract, wait and token-budget rules and the doctor state table are taken; the `OMO_BROWSER_ENGINE` engine policy (SKILL.md Step 0), the typed guard errors in `commands.md` and the install note are kept. The OmO Desktop built-in browser (`connectBuiltinBrowser()`, `references/desktop.md`) is not ported: the clean-room guard removed it (`browser/CLEANROOM.md` R1) and `OMO_BROWSER_ENGINE=builtin` hands the browser to the host's own tools |
| browser/references/owned-engine/*, references/recipes/1password.md, ATTRIBUTION.md | byte-equal to lazycodex@ebf7c57 (no mhc adaptation) |
| browser/scripts/omowright.mjs | after the staged runtime, a `node_modules/omowright` checkout resolves in the stager's layout order (`src/index.ts`, `src/index.js`, `dist/index.js`), and only together with the page bundle the entry reads at import time |
| visual-qa/references/browser-setup.md, debugging/references/tools/browser-qa.md | byte-equal to lazycodex@ebf7c57 |
| ultimate-browsing/SKILL.md | the one-line `connectPipe` browser path from lazycodex@ebf7c57; the mhc routing text is kept |

## Sync to omo v5.1.152 (2026-12-21)

The MIT skills below follow `code-yeongyu/lazycodex` @ `1010e52` (2026-12-18, "sync Codex marketplace
v5.1.152"; MIT), which carries omo `2c19d723a3`, `4e4f2ce0a8` and `d6cd0295df` (plus `37047912f8`,
a wording fix inside the new Dribbble row of `frontend/SKILL.md`). Each file is the lazycodex@`4cd5bd4`
-> lazycodex@`1010e52` delta (v5.1.149 -> v5.1.152) merged three-way over the fork's file, so the mhc
adaptations and the clean-room wording stay; a file the fork held byte-equal to lazycodex@`4cd5bd4` is
now byte-equal to lazycodex@`1010e52`. The merged text comes only from lazycodex and the fork's own
files. New files carry the manifest source `lazycodex@1010e52a5bfed0ccead96f020ac0ec5e3391fab2:plugins/omo/skills/<name>/<path> (MIT)`;
changed files keep their label.

| Skill | What changed |
| --- | --- |
| browser | `references/commands.md`, `references/install.md` and `ATTRIBUTION.md` for BrowserSkill 0.7 (omo `2c19d723a3`); the `OMO_BROWSER_ENGINE` policy and the typed guard errors are kept |
| ultimate-browsing | insane-search v0.19 defenses (omo `4e4f2ce0a8`): 3 new engine modules (`content_safety.py`, `field_extract.py`, `url_masking.py`) and the matching `__init__.py`, `__main__.py`, `fetch_chain.py`, `result_schema.py`, `engine/AGENTS.md`, `SKILL.md`, `ATTRIBUTION.md` and `references/insane-search/{README,twitter}.md`. lazycodex ships no engine tests for them, so the upstream cases run from `crates/omo/components/maho-omo-bundled-skills/tests/ultimate_browsing_engine.rs` against the shipped modules |
| ulw-research | insane-research v2.14 verification gates (omo `4e4f2ce0a8`): `SKILL.md`, `ATTRIBUTION.md` and `references/{epistemic,fact-ledger,report-gates,research-collection,research-delivery}.md`; the mhc tool notes are kept |
| frontend | design upstream upgrade (omo `d6cd0295df`): 85 design references added (among them the Dribbble guide `references/design/dribbble.md`) and 40 removed (the whole `references/ui-ux-db/` database, which left with ui-ux-pro-max, and the retired `image-to-code`, `imagegen-*`, `stitch-*` and older `*-skill.md` style notes); `SKILL.md`, `references/design/` index and guides, `references/designpowers/UPSTREAM.md`, `references/perfection/craft-floor.md` and `ATTRIBUTION.md` follow. `references/design/taste-skill.md` is adapted from MIT `taste-skill` v2.6.0 to drop unshipped external CLI scripts (`style.mjs`/`look.mjs`/`button.mjs`/`gate.mjs`) and wire the workflow to `taste-copywriting.md` and the bundled `frontend/scripts/` commands |
| visual-qa | `SKILL.md`: the detect pre-check reports `hover-layout-shift`, mapped to G2/H5 (omo `d6cd0295df`) |
| programming | `scripts/typescript/check-test-junk-rules.ts`: the TypeScript `fixed-sleep` pattern is now the one in lazycodex@`6c2725f` (v5.1.144, byte-equal line), which carries omo `20ea026494`, `6e145d6811`, `99b816311b`, `221745f0e0` and `810b26b5f3`: any non-zero delay expression is a fixed sleep, a zero-delay tick yield is not, also across a line break or behind comments |

Not ported: the `coding-agent-sessions` part of omo `2c19d723a3` (`scripts/vendor/surface/**`). The
fork still ships the Python session finder; the TypeScript surface SDK that commit updates arrived with
omo `1991b8c6a6`, which was never ported.

## Sync to omo v5.1.188 (2026-12-24)

`programming` and `debugging` follow `code-yeongyu/lazycodex` @ `465376e` (2026-12-23, "sync Codex marketplace
v5.1.188"; MIT, full id `465376e25bd62a965d5b8a4fb0c11f011bbd53ba`). omo publishes these fixes there, so the text comes from the MIT copy and
the fork's own files. Every changed file was compared with lazycodex@`465376e` and is byte-equal to it, except for
the mhc adaptations below; changed files keep their manifest label.

| Skill | Differences from lazycodex@`465376e` |
| --- | --- |
| debugging | `SKILL.md`, `scripts/dap.mjs` (formatting) and four references keep their mhc wording |
| programming, kept | the references' `README.md` files, `scripts/*/new-project.ts` (no final newline) and the `typescript/unstable/*` imports of `scripts/typescript/check-no-excuse-rules.ts` |
| programming, fixed by mhc | `scripts/go/check-no-excuse-rules.sh`: the upstream line count never ended on a block comment left open on its line; it is now a scanner that also reads strings. `scripts/typescript/check-no-excuse-rules.ts`: the line count reads comment markers in strings, templates and regular expressions as text. Go templates: the test-file exclusion pattern, the module in `local-prefixes`, one lint run in CI, `ErrorContext` where a context is in scope. `references/go/golangci-strict.md`: the configuration passes `golangci-lint config verify` (v2.16.0). Smaller fixes in `references/go/{bootstrap,bubbletea-v2}.md`, `references/rust-ub/{README,miri-sanitizers-loom}.md` and `references/typescript/{backend-hono,error-handling}.md` |

`github` stays SUL-1.0: `references/git-flows.md` and `scripts/src/{merge-guard,merge,pulls-write}.ts` are byte-equal to
omo `c51872786e` (v5.1.188).
