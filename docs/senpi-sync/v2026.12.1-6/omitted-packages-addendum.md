# senpi v2026.11.23..v2026.12.1-6 — omitted package changelogs addendum

Range: `47333c26cdba` (v2026.11.23) to `95fd841bbee2` (v2026.12.1-6).
Method: [`docs/senpi-sync/README.md`](../README.md).

The round ledger in [`README.md`](README.md) collected only
`packages/coding-agent/CHANGELOG.md` (268 entries). The same tag range also changed
changelogs in five other packages, carrying **37 further entries** that the ledger never
enumerated. One of them is senpi#7393 (upstream fix `1178134c69`, merged as `a609748347`
in PR #7393, already fixed on the fork in PR #704), which was lost from the ledger because
of that omission.

This addendum is the record of those 37 entries and their verdicts. It complements the
268-row ledger; it does not replace any row there.

## Measurement

```bash
: "${MIRROR:?Set MIRROR to the senpi bare repository}"
BASE=47333c26cd   # v2026.11.23
HEAD=95fd841bbe   # v2026.12.1-6

GIT_PAGER=cat git --git-dir=$MIRROR diff --name-only $BASE $HEAD -- ':(glob)packages/*/CHANGELOG.md'
GIT_PAGER=cat git --git-dir=$MIRROR diff -U0 $BASE $HEAD -- ':(glob)packages/*/CHANGELOG.md' | grep -c '^+- '
GIT_PAGER=cat git --git-dir=$MIRROR log --first-parent --merges --oneline $BASE..$HEAD -- ':(glob)packages/*/src/**' | wc -l
```

| package changelog | bullets added in range |
|---|---:|
| `packages/coding-agent` | 268 |
| `packages/ai` | 20 |
| `packages/senpi-codemode` | 14 |
| `packages/agent` | 2 |
| `packages/tui` | 1 |
| `packages/server` | 0 (release headings only) |
| **total** | **305** |

`git diff --name-only` lists 6 `packages/*/CHANGELOG.md` files; the `grep -c '^+- '`
count over all of them is 305, of which 268 are coding-agent rows already in `README.md`
and **37** are below. First-parent merges touching `packages/*/src/**` in the range: 227
(of 309 first-parent merges, 353 first-parent commits, 1433 non-merge commits on all paths).

## Verdict vocabulary

- `FIXED-BY/#N` — fixed on the fork in PR #N.
- `covered` — present in mhc; the note names the file read.
- `gap` / `partial` — all / part of the entry is missing; tracked in #725.
- `n/a` — the affected subsystem is not in the fork.

## The 37 omitted entries

| package | release | PR | entry | verdict/note |
|---|---|---|---|---|
| `packages/agent` | 2026.11.30-4 | #7313 | `Agent.onTransportActivity(listener)` reports the active request's keep-alive bytes to callers ([#7313](https://github.com/code-yeongyu/senpi/pull/7313)). | **covered** — maho-agent already exposes `on_transport_activity` (`crates/maho-agent/src/agent.rs`, `transport_silence.rs` cite senpi#5018) |
| `packages/agent` | 2026.11.25 | #5721 | A request at thinking-off to a model that has no thinking-off is sent at the model's lowest supported level ([#5721](https://github.com/code-yeongyu/senpi/pull/5721)) | **FIXED-BY/#731** |
| `packages/ai` | 2026.12.1-6 | #7990 | `isClassifierRefusal` also recognizes a policy block delivered as error text: the "safeguards flagged this message/session" notice and OpenAI's cyber-flag wording, after typed stop details. It reads only provider stop/error fields (`stopDetails`, and `errorMessage` of a provider error, never a local failure); message content and tool output that quote the wording are never a refusal ([#7990](https://github.com/code-yeongyu/senpi/pull/7990)) | **covered** — `crates/maho-ai/src/utils/stop_details.rs:55` |
| `packages/ai` | 2026.11.30-4 | #3399 | The TPS notice and persisted timing measure summarized thinking from the response start instead of the first summary chunk ([#3399](https://github.com/code-yeongyu/senpi/issues/3399)) | **partial** — response_timing.rs and tps.rs start at the response start only when a reasoning token count exists or no thinking streamed; the reasoningSummarized marker is missing, so Bedrock summaries (and Anthropic ones without thinking_tokens) still start at the first summary chunk (#725) |
| `packages/ai` | 2026.11.30-4 | - | OpenAI-compatible streams no longer repeatedly serialize the growing `reasoning_details` signature. Completed and interrupted thinking blocks retain the same replay data. | **gap** — openai_completions.rs still parses and re-serializes the whole growing thinking_signature for every reasoning_details item; the per-block accumulator serialized once at block end is missing (#725) |
| `packages/ai` | 2026.11.30-4 | #7268 | OpenAI Responses, ChatGPT subscription and Azure reuse the same cache key when only the tail after a marked stable prompt prefix changes ([#7268](https://github.com/code-yeongyu/senpi/pull/7268)). | **FIXED-BY/#734** |
| `packages/ai` | 2026.11.30-4 | #7361 | Explain account- and model-scoped credit refusals and tell users to add credit or choose another configured provider ([#7361](https://github.com/code-yeongyu/senpi/pull/7361)). | **FIXED-BY/#731** |
| `packages/ai` | 2026.11.30-4 | #7393 | Tool-call recovery accepts overlapping native tool calls (monotonic starts, completions in any order), so Kimi and Claude Responses streams that start several calls before closing them no longer fail with `Invalid native tool call event order` and lose every call ([#7393](https://github.com/code-yeongyu/senpi/pull/7393), closes [#2203](https://github.com/code-yeongyu/senpi/issues/2203); from [#2320](https://github.com/code-yeongyu/senpi/pull/2320) by @nahwan-kim) | **FIXED-BY/#704** — upstream 1178134c69, merged as a609748347 (#7393); fixed on fork in PR #704 |
| `packages/ai` | 2026.11.30-4 | #7825 | Gemini 3/4 no longer rejects a session resumed after another provider's tool calls: historical unsigned tool calls are replayed as text, prefixed model ids are recognized, and user text after tool results keeps `functionResponse` parts last ([#7825](https://github.com/code-yeongyu/senpi/pull/7825)) | **FIXED-BY/#727** — trailing response order; unsigned replay and prefixed IDs were already present |
| `packages/ai` | 2026.11.30 | - | The bundled model catalog is refreshed from models.dev and the providers' model listings (`alibaba-token-plan`, `amazon-bedrock`, `anthropic`, `azure-openai-responses`, `baseten`, `cloudflare-ai-gateway`, `cloudflare-workers-ai`, `fireworks`, `github-copilot`, `google`, `huggingface`, `mistral`, `nvidia`, `openai`, `opencode`, `opencode-go`, `openrouter`, `qwen-token-plan`, `qwen-token-plan-cn`, `qwen-token-plan-individual`, `radius`, `together`, `venice`, `vercel-ai-gateway`, `zai`, `zai-coding-cn`). | **covered** — `crates/maho-ai/data/models.json` is generated at senpi v2026.12.20 (`PINS.md`), later than this entry |
| `packages/ai` | 2026.11.30 | - | The OpenGateway model catalog now matches the gateway: it removes `anthropic/claude-sonnet-4-5`; updates limits, prices, or capabilities for 2 models. | **covered** — `crates/maho-ai/data/models.json` is generated at senpi v2026.12.20 (`PINS.md`), later than this entry |
| `packages/ai` | 2026.11.30 | - | Models their providers retired upstream leave the catalog with this refresh, among them GitHub Copilot `gpt-5-mini`, `gpt-5.4`, `gpt-5.4-mini`, `gpt-5.5`, `gpt-5.6-terra`, `claude-opus-4.7` and `claude-opus-5`; Mistral `devstral-medium-latest` and `pixtral-12b`; Alibaba/Qwen Token Plan `deepseek-v3.2` and `deepseek-v4-flash`; Workers AI `@cf/moonshotai/kimi-k2.6`; and OpenAI `gpt-4.1-nano`, `gpt-4o-2024-05-13` and `o4-mini` (with their `-fast` variants). Pick a current model if one of these is configured. | **covered** — `crates/maho-ai/data/models.json` is generated at senpi v2026.12.20 (`PINS.md`), later than this entry |
| `packages/ai` | 2026.11.28-1 | - | The OpenGateway model catalog now matches the gateway: it updates limits, prices, or capabilities for 2 models. | **covered** — `crates/maho-ai/data/models.json` is generated at senpi v2026.12.20 (`PINS.md`), later than this entry |
| `packages/ai` | 2026.11.25 | #7214 | Assistant errors can identify the local accounts that require sign-in ([#7214](https://github.com/code-yeongyu/senpi/pull/7214)). | **covered** — main ledger row 253 (#7214, ported) |
| `packages/ai` | 2026.11.25 | #7407 | `Models.logout` accepts `expectedLoginId` and refuses with `ModelsError` code `stale_login`, changing nothing, when the stored sign-in is not that one; credential stores can implement `deleteLogin` ([#7407](https://github.com/code-yeongyu/senpi/pull/7407)) | **covered** — main ledger row 247 (#7407, ported) |
| `packages/ai` | 2026.11.25 | - | The OpenGateway model catalog now matches the gateway: it updates limits, prices, or capabilities for 1 models. | **covered** — `crates/maho-ai/data/models.json` is generated at senpi v2026.12.20 (`PINS.md`), later than this entry |
| `packages/ai` | 2026.11.25 | #5721 | Kimi K3.1 Pro rows declare `supportsDisabledThinking: false`, a thinking-off turn there no longer sends `thinking: disabled`, and a disabled-thinking rejection is non-retryable even inside a gateway 5xx ([#5721](https://github.com/code-yeongyu/senpi/pull/5721)) | **FIXED-BY/#731** |
| `packages/ai` | 2026.11.25 | #7216 | Google Vertex login now rejects blank project IDs and locations before saving credentials ([#7216](https://github.com/code-yeongyu/senpi/pull/7216)). | **FIXED-BY/#727** — `google_vertex.rs` validates both fields |
| `packages/ai` | 2026.11.25 | #7362 | Retry confirmed HTTP 408s and reset connections on the same model before trying the fallback chain. Mistral now reports the actual HTTP status, so a 400 that quotes a 408 does not trigger a timeout retry ([#7362](https://github.com/code-yeongyu/senpi/pull/7362)). | **FIXED-BY/#731** |
| `packages/ai` | 2026.11.25 | #4608 | OpenAI Completions, Responses, Azure Responses, and Codex SSE streams now count keep-alive comments as transport activity while waiting for model output ([#4608](https://github.com/code-yeongyu/senpi/issues/4608)). | **covered** — `crates/maho-ai/src/api/openai_responses.rs:160` |
| `packages/ai` | 2026.11.25 | #7420 | Cursor stream retries are no longer settled by a closed earlier attempt's late `end`, `error`, `trailers` or `data` event, so a stall retry reaches the server instead of exhausting the retry budget ([#7420](https://github.com/code-yeongyu/senpi/pull/7420)) | **covered** — `cursor_agent.rs` awaits each `run_attempt` with its own transport and response body before retrying (#712) |
| `packages/ai` | 2026.11.24 | - | The OpenGateway model catalog now matches the gateway: it removes `openai/gpt-4-turbo`, `openai/o1`, `openai/o3-mini`, `openai/o4-mini`; updates limits, prices, or capabilities for 2 models. | **covered** — `crates/maho-ai/data/models.json` is generated at senpi v2026.12.20 (`PINS.md`), later than this entry |
| `packages/senpi-codemode` | 2026.12.1-6 | #7986 | Stopping, aborting or timing out an eval cell closes the `Bun.WebView`s it opened (including one still launching) and ends their Chrome once no other view uses it; `interrupt { background: "stop" }` names the detached cells of the interrupted turn ([#7986](https://github.com/code-yeongyu/senpi/pull/7986), [#7984](https://github.com/code-yeongyu/senpi/issues/7984)) | **covered (partial)** — main ledger row 3 (#7986, partial): interrupt background stop + WebView Chrome exit |
| `packages/senpi-codemode` | 2026.12.1-3 | #7975 | Stopping a JS cell retires its whole process tree on a loaded host: the stop's own process-table reads are no longer killed as the cell's children, which let a forked grandchild escape ([#7975](https://github.com/code-yeongyu/senpi/pull/7975)) | **gap** — process-tree.js runs its own ps through the cell-capturing Bun.spawn, so worker-shell-capture.js:201 tracks it as a cell child that the stop can kill; spawnAsEngine/isEngineSpawn is missing (#725) |
| `packages/senpi-codemode` | 2026.12.1-2 | #7867 | `eval_cells.stop_all` extension RPC: stops every detached cell and delivers each notice at the next turn instead of starting one ([#7867](https://github.com/code-yeongyu/senpi/pull/7867)) | **covered** — main ledger row 21 (#7867, ported) |
| `packages/senpi-codemode` | 2026.12.1-2 | #7950 | The JavaScript kernel installs the `omowright/secret-resolver/v1` hook, backed by the reserved `__secret_fill__` bridge call, so omowright's `fillSecret` resolves references through the session's registered resolvers ([#7950](https://github.com/code-yeongyu/senpi/pull/7950)) | **covered** — main ledger row 24 (#7950, ported) |
| `packages/senpi-codemode` | 2026.12.1-2 | #7084 | `/stop all` and `stop_session` stop every detached eval cell (and the `agent()` fan-outs and workflow runs inside it) without waking the stopped session ([#7084](https://github.com/code-yeongyu/senpi/pull/7084)) | **covered** — main ledger rows 16-18 (#7084, ported) |
| `packages/senpi-codemode` | 2026.12.1 | #7901 | Eval kernels (js, py, rb, jl) and their children never inherit the names listed in `<BRAND>_ENGINE_ONLY_ENV`, and while such a list is set the JS kernel always runs in its own process, whatever `isolation.js` or `SENPI_CODEMODE_JS_ISOLATION` says ([#7901](https://github.com/code-yeongyu/senpi/pull/7901)) | **covered** — `crates/maho-codemode/src/config/feature_settings.rs:43` |
| `packages/senpi-codemode` | 2026.11.30-4 | #7347 | An idle Python eval kernel no longer keeps exited children of dropped `Popen` handles as zombies ([#7347](https://github.com/code-yeongyu/senpi/pull/7347)) | **n/a** — the fork has no Python kernel |
| `packages/senpi-codemode` | 2026.11.30 | #7773 | An idle JavaScript eval kernel gives its memory back after 30 minutes by default, but only when nothing a cell started (a server, a timer, a child process, a socket) is still alive in it. A kernel holding such work stays, state intact. `memory.idleParkMinutes: 0` turns this off ([#7773](https://github.com/code-yeongyu/senpi/pull/7773), part of [#7770](https://github.com/code-yeongyu/senpi/issues/7770)) | **partial** — session_manager.rs parks only when memory.idleParkMinutes is set above 0; the 30-minute default and the retire offer that keeps a kernel with live servers, timers, children or sockets are missing (#725) |
| `packages/senpi-codemode` | 2026.11.29 | #7681 | Every codemode bridge route requires the session bearer token; the Python kernel's permission and kill-guard checks send it ([#7681](https://github.com/code-yeongyu/senpi/pull/7681)) | **covered** — `crates/maho-codemode/src/bridge/http_server.rs:115` |
| `packages/senpi-codemode` | 2026.11.27 | #7276 | Source files an eval cell writes without a `write` or `edit` call go through the write hooks when the cell settles, and the cell result lists them with what the hooks appended, such as diagnostics ([#7276](https://github.com/code-yeongyu/senpi/pull/7276)) | **gap** — only the report_tool_result API exists and no production code calls it; the eval cell path has no written-file scan, settle-time write hooks or writtenFiles result (#725) |
| `packages/senpi-codemode` | 2026.11.27 | #7489 | `jsCells.typescript` (off by default): a JS eval cell written in TypeScript runs with its types erased in place, so bindings persist and errors keep the submitted line and column; constructs that generate runtime code are refused with their position ([#7489](https://github.com/code-yeongyu/senpi/pull/7489)). | **FIXED-BY/#732** |
| `packages/senpi-codemode` | 2026.11.27 | #7489 | `jsCells.scope` (off by default): `await using s = scope()` with `s.serve`, `s.spawn`, `s.tempDir` and `s.monitor` closes what a cell opened when the block exits, and a stopped or timed-out cell's scoped watches are stopped by the host ([#7489](https://github.com/code-yeongyu/senpi/pull/7489)). | **FIXED-BY/#732** |
| `packages/senpi-codemode` | 2026.11.27 | #7536 | `statusTicker` setting (default `true`): `false` stops the once-per-second refresh of a detached cell's elapsed label in the footer status, which still shows on detach, updates when the set of detached cells changes, and clears when the last one settles ([#7536](https://github.com/code-yeongyu/senpi/pull/7536)) | **FIXED-BY/#727** — `status_ticker` defaults to true |
| `packages/senpi-codemode` | 2026.11.27 | #7489 | A JS eval cell with a block holding `using` / `await using` followed by a statement on the same line, or ending in a bare `using` declaration, now runs and disposes its resources instead of failing with `Unexpected identifier 'using'` ([#7489](https://github.com/code-yeongyu/senpi/pull/7489)). | **FIXED-BY/#732** |
| `packages/tui` | 2026.11.27 | #7494 | `encodeProgramResume` builds an OSC 7577 Program Resume report ([#7494](https://github.com/code-yeongyu/senpi/pull/7494)) | **covered** — main ledger row 239 (#7494, ported); `crates/maho-tui/src/program_resume.rs` |
