# senpi v2026.12.20 sync ledger — slice `catalog`

Range: `SENPI_CATALOG_PIN` `47333c26cdba` (`v2026.11.23`) to `7c2bffbac4e2` (`v2026.12.20`).
Input: the catalog rows of `docs/upstream-compare/2026-12-20-commit-verdicts.tsv`.

## Catalog diff

- `tools/golden/pin.mjs`: `SENPI_CATALOG_PIN` is `7c2bffbac4e2d4906386fbcf3dfae1dee6954f98`; `SENPI_PIN` is unchanged.
- `crates/maho-ai/data/models.json`: regenerated with `SENPI_SRC=<senpi at v2026.12.20> bun tools/golden/gen-models.mjs`.
  42 providers, 1,992 to 2,011 rows: 284 added, 265 removed, 272 modified. The five `gpt-6.3-astra*` rows that were
  copied by hand from `v2026.12.16` are generated rows again; their `input` is now `text, image, audio, video`.
- `crates/maho-ai/src/types.rs`: `InputModality` gains `Audio` (senpi `types.ts` `input: ("text" | "image" | "audio" |
  "video")[]`), so the Astra rows deserialize. Only the modality value is ported; sending audio content
  (senpi `734e040691`, `3c46189417`) stays `port`.
- `crates/maho-ai/src/models_generated.rs` `CLASSIFIER_MODELS_JSON`: senpi `CLASSIFIER_MODELS` without its empty
  providers, 5 providers, 75 to 93 models.
- `crates/maho-ai/src/providers/data/model_data_manifest.json`: senpi `packages/ai/src/providers/data/.manifest.json`
  verbatim (`generatedAt` `2026-12-20T01:26:19.030Z`, epoch `1_797_729_979_030`).
- Not changed:
  - `crates/maho-ai/data/image-models.json` predates senpi's unified catalog (senpi#9948), and `gen-models.mjs` does not write it.
  - `providers/data/meta.json` and `radius.json`: senpi now keys these by `chat:<id>`, and their rows changed in
    separate behavior commits (the Meta contributor rows left; the Radius router aliases left with senpi#8508,
    `0aeca752da`). Those rows stay `port`, so both files keep their v2026.11.23 rows.

## Tests and defaults that named removed rows

senpi#2584 (`packages/ai/test/catalog-model.ts`) picks "a current model with property X" from the catalog instead
of naming an id. It is ported as `crates/maho-ai/tests/support/catalog_model.rs` (`catalog_model_where`), and the
integration tests that named a removed row now use the same fixtures as senpi's tests.

| Test | Removed row | Now |
| --- | --- | --- |
| `tests/openai_completions/tool_choice.rs` | `groq` `qwen/qwen3.6-27b` | `groqReasoningModel` with the Qwen3.6 27B ladder inline |
| same | `zai` `glm-5.2` (8 tests) | `zaiGlm52Model`: a current zai row with the `glm-5.2` id and ladder |
| same | `opencode-go` `kimi-k2.7-code` (3 tests) | `openCodeGoReasoningModel` |
| `tests/openai_completions/thinking_matrix.rs` | `alibaba-token-plan` `deepseek-v3.2`, `openrouter` `xiaomi/mimo-v2.5` | `getAlibabaDeepSeekReasoner`, `getOpenRouterMiMoReasoner` |
| `tests/openai_responses.rs` | `github-copilot` `gpt-5-mini` | `catalogModel` for a reasoning Copilot Responses model |
| same | `openai` `gpt-5-pro` | `gpt-5.2-pro` without a medium effort, as senpi's test |
| `tests/google_thinking_wire_audit.rs` | `google-vertex` `gemini-2.5-flash` | a current Vertex row with the 2.5 id and the removed row's empty ladder |
| `tests/openai_completions/tool_choice.rs` Z.AI `max_tokens` | `zai` `glm-5-turbo`, `glm-5.2` | every current zai completions row (`zaiModels()`) |
| `src/api/anthropic_messages.rs` cache checkpoints | `anthropic` `claude-sonnet-4-5` | `catalogModel("anthropic", "anthropic-messages")` |
| `src/api/mistral_producer_capture_tests.rs` | `mistral` `devstral-medium-latest` | a current Mistral row pinned to the recorded id and cost, as senpi's test |

The unit tests that only need a base model of one provider move to a current row with the same api, reasoning flag,
ladder and compat: `anthropic` `claude-sonnet-4-5` to
`claude-opus-4-5`, and `openai` `gpt-4` to `gpt-4.1`. `gpt-5` and `gpt-5-mini` have no same-shape row left, so
they move to `gpt-5.4`, senpi's default Responses test model. `src/model_catalog.rs` moves from `deepseek-v4-flash`
to `deepseek-v4-flash-0731`, as upstream mhc `f24753d52a` does.

Count and price assertions follow the new rows: 93 classifier models, 16 Anthropic `claude-*` rows, `gpt-daybreak-blue-latest` at 5/30. The budget-thinking xhigh case and the OpenAI off-unsupported list use senpi's current picks (`claude-haiku-4-5`, `gpt-5.2-pro`/`gpt-5.4-pro`/`gpt-5.5-pro`), and the Responses producer capture keeps the recorded `gpt-5` id and price on a current row.

The new `google` `gemini-helium` row advertises native XHIGH with no generation in its id, so senpi `4c614ed33b` (#9025) is ported with it: `uses_google_thinking_level` (`src/api/google_shared.rs`) takes the discrete path for such a row, and `tests/google_thinking_xhigh_catalog.rs` gains senpi's synthetic case.

`crates/maho-core/src/model_resolver.rs` `DEFAULT_MODEL_PER_PROVIDER`: the `nvidia`, `fireworks`, `together`
and four `xiaomi*` defaults named ids that neither catalog ships. They now carry senpi `model-resolver.ts`
`defaultModelPerProvider` values, as upstream mhc `f24753d52a` does.

## Verdicts

`ported` in `docs/upstream-compare/2026-12-20-commit-verdicts.tsv`:

- senpi catalog refreshes `48b508ad13`, `163315b09d`, `a76075a980`, `7fc4b90643`, `e274f5c4bc`, `cbbef21ca4`,
  `87bd610af0`, `16baf8d558`, `24550fe8e9`, `a3ba75966f`, `a1a4b58518`, `35b7669889`, `1ca6ff5e1c`
- senpi `4c614ed33b` (native XHIGH on named Google releases)
- upstream mhc `c247b3b099` (catalog at senpi `cb62f86`, superseded by `v2026.12.20`) and `f24753d52a` (catalog
  lookups and defaults)
