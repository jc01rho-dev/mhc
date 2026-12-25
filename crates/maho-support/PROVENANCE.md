# Provenance — maho-support

- Method: **C** (clean room). Written from `docs/cleanroom/specs/utils.md` only.
- Spec commit: see `docs/cleanroom/provenance/phase1-env.txt` (base commit recorded there).
- No SUL source (`crates/omo/**` or OmO/COMP checkouts) was available in the implementing
  checkout; the environment manifest lists every file that was present.
- License: MIT.
- Delta (#602): `src/http.rs` is ported from the MIT upstream mhc (`7c2d534daa`,
  `crates/maho-support/src/http.rs`), not from the clean-room spec.
- Exception: `src/dir_link.rs` and its `dir_link_*` tests are not clean room; they are ported from
  upstream mhc (`Indosaram/mhc` 7c2d534daa, MIT).
- Delta (omo v5.1.52): `canonicalize_lenient` / `contains_path` follow symlinks before `..`
  (utils.md "Delta" D1), written from that delta section only; tests `delta_d1_*` in
  `tests/support.rs` follow its numbered tests 1-7.
