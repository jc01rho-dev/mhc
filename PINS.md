# Source pins

These revisions are the behavior of record. Ports, parity ledgers and golden fixtures refer to these exact commits; a pin moves only by an explicit sync change.

| Source | Short | Full commit | Location |
| --- | --- | --- | --- |
| senpi | 47333c26c | 47333c26cdba96631d64317284a06ca6e0aab68e | code-yeongyu/senpi |
| oh-my-openagent | c51872786e | c51872786ef640cf78891a02993d959c366bd72d | code-yeongyu/oh-my-openagent |
| oh-my-pi | f59bbac3d | f59bbac3d56e8b485fef466388b1cb5be4b93123 | can1357/oh-my-pi (MIT; LSP mux design in crates/maho-lsp, task model in crates/maho-task, mnemopi memory engine in crates/maho-memory, Chromium discovery and browser/computer tool surface in crates/maho-browser, telemetry export and usage stats in crates/maho-telemetry, pi-iso rcopy backend and task worktree isolation in crates/maho-isolation, agentic-commit git tools in crates/maho-git, terminal launch and multiplexer detection in crates/maho-team, setup wizard step model in crates/maho-onboarding, `/init` context-file scope in crates/maho-context-files) |
| omowright | a019fdf | a019fdfbc337bd917d10b8f3d64026b3549e0b2c | code-yeongyu/omowright (MIT; CDP transport, page model and snapshot world in crates/maho-browser) |
| pi-cua-integration | 9ba0c9e | 9ba0c9e23f13a7fc834c28c65e8733b40a162163 | code-yeongyu/pi-cua-integration (MIT; desktop computer-use daemon in crates/maho-browser) |
| pi-agent-teams | 235fac8 | 235fac8622faed4b0f048ca285237189f590bc5a | tmustier/pi-agent-teams (MIT; team model and completion notices in crates/maho-team) |
| pi-interactive-subagents | c100577 | c100577ebf7393a11d098ad9810ec6c269dcfc30 | HazAT/pi-interactive-subagents (MIT; tmux pane split/close in crates/maho-team) |
| pi-tmux | 53af731 | 53af731148c4cd5f5132a7f02900ecbb5817fbb4 | JokerQianwei/pi-tmux (MIT; design reference for crates/maho-team) |
| omo-components (COMP) | 93b78ac | 93b78ac1cc8d488d124da7ed1d19f678e93fb0fd | (private checkout) |

The senpi row is release `v2026.11.23` (`47333c26cd`), the engine omo v5.1.84 ships; its sync ledgers are `docs/senpi-sync/v2026.11.23/*.md`. The golden fixtures (`tools/golden/pin.mjs` `SENPI_PIN` and the CI checkout) stay at `v2026.11.21-2` (`f01af13491`) until they are regenerated.

Upstream `v2026.12.1-6` (`95fd841bbee2`) is measured but not pinned: `docs/senpi-sync/v2026.12.1-6/README.md` carries a verdict for all 268 entries (43 `ported`, 204 `port`, 19 `n/a`, 2 `unmeasured`). The row moves only when the `port` rows are ported, because this row means "latest upstream whose behaviour has been ported", not "latest upstream released".

The oh-my-openagent row is release `v5.1.188` (`c51872786e`). Unlike the senpi row, it names the omo release the fork now tracks, not a fully ported one (owner decision, 2026-12-24): a behaviour is ported only where a ledger or a commit says so.

- Up to `v5.1.84`: `docs/omo-sync/v5.1.83/*.md` and `docs/omo-sync/v5.1.84/*.md`; every v5.1.83 row is ported, n/a or excluded, and each v5.1.84 row names its verdict, with the remaining gaps listed per track in `thread-core.md`, `thread-gateway.md`, `thread-remote.md` and `omo-sdk.md`.
- `v5.1.85`..`v5.1.165`: `docs/omo-sync/v5.1.90/open-scope.md`, `docs/upstream-compare/` baselines and `tracks/2026-12-21/`. The rows still marked `port` in the 2026-12-21 tracks are collected in issue #591; the older `open-scope.md` rows have not been re-audited against the current tree.
- `v5.1.166`..`v5.1.188`: not ported. Issues #576-#592 are the porting agenda. They were grouped from upstream commit subjects and changed paths and have not been checked against the fork code, so check each one before implementing it.

Excluded on purpose: omo #14367 (v5.1.80, `agent_with_model`, refusing a call-site `model` for builtin agents such as `explore`, `librarian`, `plan-*` and the reviewers). The OmOMeow fleet passes a model to builtin agents, so this refusal is never ported; see `docs/omo-sync/v5.1.83/senpi-task-core.md`.

## Pin roles

- `PINS.md` senpi row: latest upstream commit whose behavior has been ported (parity baseline).
- `tools/golden/pin.mjs` `SENPI_PIN`: commit the golden fixtures were generated from, except a case under `tools/golden/cases/` that names a later commit in its own `pin` field.
- `tools/golden/pin.mjs` `SENPI_CATALOG_PIN`: senpi commit `crates/maho-ai/data/models.json` is generated from (currently v2026.12.20, `7c2bffbac4`); it may lead the parity pin, see docs/divergences.md CAT-1. The classifier catalog (`CLASSIFIER_MODELS_JSON` in `crates/maho-ai/src/models_generated.rs`) and `crates/maho-ai/src/providers/data/model_data_manifest.json` follow the same commit; `providers/data/meta.json` and `radius.json` still carry the v2026.11.23 rows, see `docs/senpi-sync/v2026.12.20/catalog.md`.
- `.github/workflows/ci.yml` `SENPI_PIN`: must equal pin.mjs (fixtures checkout).
- `tools/golden/faux-common.mjs` `OMO_PIN` (`77f3067f15`): omo commit the faux fixtures were recorded from; it moves only when they are regenerated.
- `tools/parity-audit.mjs` `OMO_PIN` (`354bcf9fc4`): omo file set the parity ledgers enumerate; it moves only when the ledgers carry rows for the newer files.

## User extensions

Git extensions live under `~/.omo/agent/git/github.com/<owner>/<name>`.

| Extension | Short | Full commit | License |
| --- | --- | --- | --- |
| code-yeongyu/pi-webfetch | 8a4743d | 8a4743da6a1f32a6a53f4ddae9484c32c78adcd5 | MIT |
| code-yeongyu/pi-nested-agents-md | 998d31f | 998d31fcc0385e526132f05c2fa22a47ca3d8a21 | MIT |
| code-yeongyu/pi-websearch | ddf5f5d | ddf5f5d21de57ee3e80f1a6f96aff21a9dd34662 | MIT |
| code-yeongyu/pi-goal | 6937ce1 | 6937ce1d9ae2f9c3da11041cdf953ebe01303668 | MIT |
| code-yeongyu/pi-ast-grep | 4a7d1be | 4a7d1beee684d96a6890e5fc55710bb63fecca85 | MIT |
| code-yeongyu/pi-comment-checker | 0a38dd8 | 0a38dd8ff362be1b6020f2baba7b5723cbc5ea76 | MIT |
| code-yeongyu/pi-lsp-client | fc8f612 | fc8f6124d0022ba8e6ed4e0678007c42d0f5e74e | MIT (ported into crates/maho-lsp) |
| code-yeongyu/go-claude-code-comment-checker | 311565f | 311565fc9380579449ae34a8ab4c2cd386da840c | MIT (binary lookup in crates/maho-comment-checker) |
| code-yeongyu/pi-rules | 12ad906 | 12ad906f0b29e949ebbd1f89d8f85789578aa6e6 | MIT |
| DevNewbie1826/omo-zcode-oauth | a6f4c27 | a6f4c27a830abb6da65382898b805fa7a8ae306f | MIT (keep its notice) |

The local extensions in `~/.omo/agent/extensions` (orca-agent-status, orca-prefill, orca-titlebar-spinner, herdr-agent-state, ferryx-agent-state, quiet-model-profile) are unversioned files; their ports record a content hash in their parity fragment.
