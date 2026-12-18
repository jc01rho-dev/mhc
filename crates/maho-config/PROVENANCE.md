# Provenance — maho-config

- Method: **C** (clean room). Written from `docs/cleanroom/specs/config.md` and
  `docs/cleanroom/specs/config-keys.md` only, plus MIT code already in the tree
  (`maho-support`, `maho-core`, `maho-ext-api`, `maho-ext-config-reload`).
- Spec commit: 790aad31 (see `docs/cleanroom/provenance/phase1-env.txt` for the environment
  manifest of the implementing checkout).
- No SUL source (`crates/omo/**`, OmO/COMP checkouts, `assets/omo.schema.json`) was available
  in the implementing checkout.
- Decisions taken on the spec's open questions: the OpenCode import plan
  (`2026-07-opencode-config-unification`) is not implemented; `OCX_PROFILE` and
  `OPENCODE_CONFIG_DIR` are still read; the on-disk names (`~/.omo`, `omo.jsonc`, migration ids,
  lock and journal formats) and the hot-reload registration id `omo` are kept for compatibility.
- License: MIT.

## Unit config-keys-5152

- Method: **C** (clean room). Spec commit: 0be789b7 (`docs/cleanroom/specs/config-keys.md`,
  section "Delta (omo v5.1.52)", D1).
- Change: `memory.projection` defaults become `max_entries_per_directory = 0` and
  `max_bytes = 40960`; the `projection` object default carries both values. Tests added in
  `tests/load.rs` for every given/when/then case of D1 plus the invalid-value pruning case.
- No SUL source was opened.

## Unit config-keys-b (model_pad)

- Method: **C** (clean room). Spec: `docs/cleanroom/specs/config-keys.md`, "Delta (omo v5.1.52)"
  D2, copied at commit 0c0e537.
- Change: optional strict `model_pad.labels.{daily,geeky,normal,heavy}` (strings, no defaults),
  accepted at top level, in typed harness blocks and in profiles. Tests in `tests/load.rs`
  (`model_pad_*`, `file_without_model_pad_*`, `schema_model_pad_*`) follow D2's tests.
- No SUL source was opened.

## Unit config-exclude-union (upstream 6101c7b27, fe8f8dc9e)

- Method: **C** (clean room). Read of upstream commit messages and diffs only; the Rust here is
  written against `docs/cleanroom/specs/config.md` §5/§9/§17 and `config-keys.md`.
- Change: `exclude_models` is a section key, so the root, the three typed harness blocks, a profile
  body and the blocks inside it accept it (upstream moved it from `root()` into `sections()`; this
  fork's `schema.rs` had no `exclude_models` field, so it is added to `sections()` only); `load`
  puts the union of every raw layer's list into the view (`collect_exclude_models`, the same
  `collect_union` helper `disabled_skills` uses), so a project layer can add patterns and never
  remove the user's. A list of blank entries only reads as `[]`; a key no layer sets stays absent.
- Tests: `tests/load.rs` (`exclude_models_is_the_union_of_every_layer_in_first_seen_order`,
  `a_project_file_cannot_take_a_pattern_off_the_users_exclude_models`,
  `the_view_has_no_exclude_models_when_no_layer_sets_it`,
  `exclude_models_of_blank_entries_only_reads_as_an_empty_list`,
  `exclude_models_in_harness_blocks_and_profiles_joins_the_union`,
  `schema_accepts_exclude_models_in_every_section_container`).
- No SUL source was opened.

## Unit config-load-cache (upstream 6531941a1, c774d91d6, 6ca2f6b50)

- Method: **C** (clean room). Written from the upstream commit messages and diffs; the spec side
  is `docs/cleanroom/specs/config.md` §4 and `docs/perf-divergences.md`
  (`lat-cfgcache/load-native-cached`).
- Change: `maho_config::load_native_cached(cwd, env) -> Arc<LoadResult>` reuses the previous load
  of a `cwd` while the whole environment, the account home, the candidate list from the loader's
  own path walk and each candidate's modification time, length, permissions and (unix) device,
  inode and status-change time match. A load is kept only when every file's modification and
  status-change times are at least 2 s old (coarse file times), the load read exactly the stamped
  candidates, each present or absent as stamped, and a stamp taken after the load still matches
  (no file created, edited or removed while it ran). At most 64 cwds are kept; a new one past that
  starts the cache over. `load_native_cached_at` takes the judging time so a test can settle files
  it just wrote.
- Callers: `maho-skills::disabled_skills` (the `before_agent_start`, skill tool and `/skill`
  reader) reads through the cache. `maho-format::Settings::load` keeps the cache of its own that
  main took first (`docs/perf-divergences.md` format/lat-3), so it is not routed here.
- Tests: `tests/load.rs` (`load_native_cached_*`, eight cases: reuse, edit, same-length swap
  with the old time, recent status change, create, delete, per-cwd, another environment) and
  `src/load.rs` unit tests (a user file created or removed while loading is not kept; the cap).
- No SUL source was opened.
