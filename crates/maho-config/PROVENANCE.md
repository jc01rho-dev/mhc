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
  body and the blocks inside it accept it (it moved from `root()` into `sections()`); `load` puts
  the union of every raw layer's list into the view (`collect_exclude_models`, the same
  `collect_union` helper `disabled_skills` uses), so a project layer can add patterns and never
  remove the user's. A key no layer sets stays absent from the view.
- Tests: `tests/load.rs` (`exclude_models_is_the_union_of_every_layer_in_first_seen_order`,
  `a_project_file_cannot_take_a_pattern_off_the_users_exclude_models`,
  `the_view_has_no_exclude_models_when_no_layer_sets_it`,
  `exclude_models_in_harness_blocks_and_profiles_joins_the_union`,
  `schema_accepts_exclude_models_in_every_section_container`).
- No SUL source was opened.
